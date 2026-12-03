//! API keys are not part of the on-disk config.
//!
//! `config.json` keeps preferences at mode 0600. Secrets go through a
//! [`SecretStore`]. On macOS that store is the login Keychain
//! (`keychain.rs`); tests use an in-memory store so they never touch the
//! real Keychain.

use crate::config::Config;
use std::collections::HashSet;

pub const KEYCHAIN_SERVICE: &str = "app.correctr";

const BUILTIN_IDS: &[&str] = &["openai", "gemini", "anthropic"];

pub fn provider_account(id: &str) -> String {
    format!("provider:{id}")
}

pub fn custom_account(id: &str) -> String {
    format!("custom:{id}")
}

pub trait SecretStore {
    fn get(&self, account: &str) -> Result<Option<String>, String>;
    fn set(&self, account: &str, secret: &str) -> Result<(), String>;
    fn delete(&self, account: &str) -> Result<(), String>;
}

/// Config as it is allowed to hit the disk: no API keys.
pub fn redact(cfg: &Config) -> Config {
    let mut out = cfg.clone();
    out.api_keys.clear();
    for provider in &mut out.custom_providers {
        provider.api_key.clear();
    }
    out
}

/// Copy non-empty secrets out of `cfg` into the store and clear them from
/// `cfg`. Returns whether `cfg` changed and so should be written back.
/// On failure, secrets that were already copied stay in the store and are
/// also still removed from `cfg`; the caller reloads the file when this
/// returns `Err` so a failed migration cannot drop a key that is only on disk.
pub fn migrate_plaintext(cfg: &mut Config, store: &dyn SecretStore) -> Result<bool, String> {
    let mut changed = false;
    let ids: Vec<String> = cfg.api_keys.keys().cloned().collect();
    for id in ids {
        let key = cfg
            .api_keys
            .get(&id)
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        if key.is_empty() {
            if cfg.api_keys.remove(&id).is_some() {
                changed = true;
            }
            continue;
        }
        store.set(&provider_account(&id), &key)?;
        cfg.api_keys.remove(&id);
        changed = true;
    }
    for provider in &mut cfg.custom_providers {
        let key = provider.api_key.trim().to_string();
        if key.is_empty() {
            if !provider.api_key.is_empty() {
                provider.api_key.clear();
                changed = true;
            }
            continue;
        }
        store.set(&custom_account(&provider.id), &key)?;
        provider.api_key.clear();
        changed = true;
    }
    Ok(changed)
}

/// Fill empty secret fields from the store. A value already in `cfg` (a
/// plaintext key that could not be migrated) is left alone.
pub fn hydrate(cfg: &mut Config, store: &dyn SecretStore) -> Result<(), String> {
    let mut ids: Vec<String> = BUILTIN_IDS.iter().map(|id| (*id).to_string()).collect();
    for id in cfg.api_keys.keys() {
        if !ids.iter().any(|existing| existing == id) {
            ids.push(id.clone());
        }
    }
    for id in ids {
        let current = cfg.api_keys.get(&id).map(|value| value.trim().to_string());
        if current.as_deref().is_some_and(|value| !value.is_empty()) {
            continue;
        }
        if let Some(key) = store.get(&provider_account(&id))? {
            let key = key.trim().to_string();
            if !key.is_empty() {
                cfg.api_keys.insert(id, key);
            }
        }
    }
    for provider in &mut cfg.custom_providers {
        if !provider.api_key.trim().is_empty() {
            continue;
        }
        if let Some(key) = store.get(&custom_account(&provider.id))? {
            let key = key.trim().to_string();
            if !key.is_empty() {
                provider.api_key = key;
            }
        }
    }
    Ok(())
}

/// Write the current secrets and delete ones that were removed.
/// `previous_custom_ids` are the custom provider ids currently on disk, so a
/// provider that disappeared can have its Keychain item removed.
pub fn persist_secrets(
    cfg: &Config,
    previous_custom_ids: &[String],
    store: &dyn SecretStore,
) -> Result<(), String> {
    let mut seen_builtin = HashSet::new();
    for id in BUILTIN_IDS {
        seen_builtin.insert((*id).to_string());
        match nonempty(cfg.api_keys.get(*id)) {
            Some(key) => store.set(&provider_account(id), key)?,
            None => store.delete(&provider_account(id))?,
        }
    }
    for (id, key) in &cfg.api_keys {
        if seen_builtin.contains(id) {
            continue;
        }
        match nonempty(Some(key)) {
            Some(secret) => store.set(&provider_account(id), secret)?,
            None => store.delete(&provider_account(id))?,
        }
    }

    let current: HashSet<&str> = cfg.custom_providers.iter().map(|p| p.id.as_str()).collect();
    for id in previous_custom_ids {
        if !current.contains(id.as_str()) {
            store.delete(&custom_account(id))?;
        }
    }
    for provider in &cfg.custom_providers {
        match nonempty(Some(&provider.api_key)) {
            Some(key) => store.set(&custom_account(&provider.id), key)?,
            None => store.delete(&custom_account(&provider.id))?,
        }
    }
    Ok(())
}

fn nonempty(value: Option<&String>) -> Option<&str> {
    value
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CustomProvider;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct MemoryStore {
        inner: Mutex<HashMap<String, String>>,
    }

    impl MemoryStore {
        fn new() -> Self {
            Self {
                inner: Mutex::new(HashMap::new()),
            }
        }
    }

    impl SecretStore for MemoryStore {
        fn get(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.inner.lock().unwrap().get(account).cloned())
        }

        fn set(&self, account: &str, secret: &str) -> Result<(), String> {
            self.inner
                .lock()
                .unwrap()
                .insert(account.to_string(), secret.to_string());
            Ok(())
        }

        fn delete(&self, account: &str) -> Result<(), String> {
            self.inner.lock().unwrap().remove(account);
            Ok(())
        }
    }

    struct RejectStore;

    impl SecretStore for RejectStore {
        fn get(&self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn set(&self, _: &str, _: &str) -> Result<(), String> {
            Err("keychain denied".into())
        }
        fn delete(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn sample() -> Config {
        let mut cfg = Config::default();
        cfg.api_keys.insert("openai".into(), "sk-live".into());
        cfg.custom_providers.push(CustomProvider {
            id: "local".into(),
            name: "Local".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            api_key: "local-secret".into(),
            model: "llama".into(),
        });
        cfg
    }

    #[test]
    fn redacted_json_has_no_secret() {
        let json = serde_json::to_string(&redact(&sample())).unwrap();
        assert!(!json.contains("sk-live"));
        assert!(!json.contains("local-secret"));
        assert!(json.contains("local"));
        assert!(json.contains("llama"));
    }

    #[test]
    fn migrate_then_hydrate_roundtrips_without_keeping_plaintext() {
        let store = MemoryStore::new();
        let mut cfg = sample();
        assert!(migrate_plaintext(&mut cfg, &store).unwrap());
        assert!(cfg.api_keys.is_empty());
        assert!(cfg.custom_providers[0].api_key.is_empty());
        assert!(!migrate_plaintext(&mut cfg, &store).unwrap());

        hydrate(&mut cfg, &store).unwrap();
        assert_eq!(
            cfg.api_keys.get("openai").map(String::as_str),
            Some("sk-live")
        );
        assert_eq!(cfg.custom_providers[0].api_key, "local-secret");
    }

    #[test]
    fn failed_migration_leaves_the_plaintext_in_place() {
        let mut cfg = sample();
        let err = migrate_plaintext(&mut cfg, &RejectStore).unwrap_err();
        assert!(err.contains("denied"));
        assert_eq!(
            cfg.api_keys.get("openai").map(String::as_str),
            Some("sk-live")
        );
        assert_eq!(cfg.custom_providers[0].api_key, "local-secret");
    }

    #[test]
    fn persist_removes_cleared_and_deleted_secrets() {
        let store = MemoryStore::new();
        let cfg = sample();
        persist_secrets(&cfg, &["gone".into()], &store).unwrap();
        store.set(&custom_account("gone"), "stale").unwrap();
        // The id was not current, so the next persist deletes it. Seed it
        // first, then persist again with the same previous-id list.
        persist_secrets(&cfg, &["gone".into()], &store).unwrap();
        assert_eq!(
            store.get(&provider_account("openai")).unwrap().as_deref(),
            Some("sk-live")
        );
        assert!(store.get(&custom_account("gone")).unwrap().is_none());

        let mut cleared = cfg.clone();
        cleared.api_keys.clear();
        cleared.custom_providers[0].api_key.clear();
        persist_secrets(&cleared, &["local".into()], &store).unwrap();
        assert!(store.get(&provider_account("openai")).unwrap().is_none());
        assert!(store.get(&custom_account("local")).unwrap().is_none());
    }

    #[test]
    fn disk_roundtrip_restores_keys_from_the_store() {
        let store = MemoryStore::new();
        let cfg = sample();
        persist_secrets(&cfg, &[], &store).unwrap();
        let json = serde_json::to_string(&redact(&cfg)).unwrap();
        assert!(!json.contains("sk-live"));
        let mut loaded: Config = serde_json::from_str(&json).unwrap();
        hydrate(&mut loaded, &store).unwrap();
        assert_eq!(
            loaded.api_keys.get("openai").map(String::as_str),
            Some("sk-live")
        );
        assert_eq!(loaded.custom_providers[0].api_key, "local-secret");
        assert_eq!(loaded.provider, cfg.provider);
    }
}
