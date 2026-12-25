//! API keys are not part of the on-disk config.
//!
//! `config.json` keeps preferences at mode 0600. Secrets go through a
//! [`SecretStore`]. On macOS that store is the login Keychain
//! (`keychain.rs`); tests use an in-memory store so they never touch the
//! real Keychain.

use crate::config::Config;
use std::collections::BTreeSet;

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
///
/// Every account whose key ends up in `cfg` is added to `known`. An account
/// that could not be read is not, so [`persist_secrets`] will not mistake its
/// empty field for a key the user cleared.
pub fn hydrate(
    cfg: &mut Config,
    store: &dyn SecretStore,
    known: &mut BTreeSet<String>,
) -> Result<(), String> {
    let mut ids: Vec<String> = BUILTIN_IDS.iter().map(|id| (*id).to_string()).collect();
    for id in cfg.api_keys.keys() {
        if !ids.iter().any(|existing| existing == id) {
            ids.push(id.clone());
        }
    }
    for id in ids {
        let current = cfg.api_keys.get(&id).map(|value| value.trim().to_string());
        if current.as_deref().is_some_and(|value| !value.is_empty()) {
            known.insert(provider_account(&id));
            continue;
        }
        if let Some(key) = store.get(&provider_account(&id))? {
            let key = key.trim().to_string();
            if !key.is_empty() {
                known.insert(provider_account(&id));
                cfg.api_keys.insert(id, key);
            }
        }
    }
    for provider in &mut cfg.custom_providers {
        if !provider.api_key.trim().is_empty() {
            known.insert(custom_account(&provider.id));
            continue;
        }
        if let Some(key) = store.get(&custom_account(&provider.id))? {
            let key = key.trim().to_string();
            if !key.is_empty() {
                known.insert(custom_account(&provider.id));
                provider.api_key = key;
            }
        }
    }
    Ok(())
}

/// Write the current secrets and delete the ones the user removed.
///
/// An empty key is deleted only if its account is in `known`, meaning this
/// session loaded or saved it. Otherwise it may be empty because the Keychain
/// could not be read, and deleting it would destroy a key the user still has.
/// `previous_custom_ids` are the custom provider ids currently on disk, so a
/// provider that disappeared can have its Keychain item removed.
pub fn persist_secrets(
    cfg: &Config,
    previous_custom_ids: &[String],
    store: &dyn SecretStore,
    known: &mut BTreeSet<String>,
) -> Result<(), String> {
    let builtin = cfg
        .api_keys
        .iter()
        .map(|(id, key)| (provider_account(id), key));
    let custom = cfg
        .custom_providers
        .iter()
        .map(|provider| (custom_account(&provider.id), &provider.api_key));
    let mut present = BTreeSet::new();
    for (account, key) in builtin.chain(custom) {
        if let Some(key) = nonempty(key) {
            store.set(&account, key)?;
            known.insert(account.clone());
            present.insert(account);
        }
    }

    let mut removed: BTreeSet<String> = known.difference(&present).cloned().collect();
    removed.extend(
        previous_custom_ids
            .iter()
            .filter(|id| !cfg.custom_providers.iter().any(|p| &p.id == *id))
            .map(|id| custom_account(id)),
    );
    for account in removed {
        store.delete(&account)?;
        known.remove(&account);
    }
    Ok(())
}

fn nonempty(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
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

        hydrate(&mut cfg, &store, &mut BTreeSet::new()).unwrap();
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
        let mut known = BTreeSet::new();
        let store = MemoryStore::new();
        let cfg = sample();
        persist_secrets(&cfg, &["gone".into()], &store, &mut known).unwrap();
        store.set(&custom_account("gone"), "stale").unwrap();
        // The id was not current, so the next persist deletes it. Seed it
        // first, then persist again with the same previous-id list.
        persist_secrets(&cfg, &["gone".into()], &store, &mut known).unwrap();
        assert_eq!(
            store.get(&provider_account("openai")).unwrap().as_deref(),
            Some("sk-live")
        );
        assert!(store.get(&custom_account("gone")).unwrap().is_none());

        let mut cleared = cfg.clone();
        cleared.api_keys.clear();
        cleared.custom_providers[0].api_key.clear();
        persist_secrets(&cleared, &["local".into()], &store, &mut known).unwrap();
        assert!(store.get(&provider_account("openai")).unwrap().is_none());
        assert!(store.get(&custom_account("local")).unwrap().is_none());
    }

    #[test]
    fn disk_roundtrip_restores_keys_from_the_store() {
        let store = MemoryStore::new();
        let cfg = sample();
        persist_secrets(&cfg, &[], &store, &mut BTreeSet::new()).unwrap();
        let json = serde_json::to_string(&redact(&cfg)).unwrap();
        assert!(!json.contains("sk-live"));
        let mut loaded: Config = serde_json::from_str(&json).unwrap();
        hydrate(&mut loaded, &store, &mut BTreeSet::new()).unwrap();
        assert_eq!(
            loaded.api_keys.get("openai").map(String::as_str),
            Some("sk-live")
        );
        assert_eq!(loaded.custom_providers[0].api_key, "local-secret");
        assert_eq!(loaded.provider, cfg.provider);
    }

    /// Reads fail for one account, as when the user denies its prompt.
    struct DeniedStore<'a>(&'a MemoryStore, String);

    impl SecretStore for DeniedStore<'_> {
        fn get(&self, account: &str) -> Result<Option<String>, String> {
            if account == self.1 {
                return Err("keychain denied".into());
            }
            self.0.get(account)
        }
        fn set(&self, account: &str, secret: &str) -> Result<(), String> {
            self.0.set(account, secret)
        }
        fn delete(&self, account: &str) -> Result<(), String> {
            self.0.delete(account)
        }
    }

    #[test]
    fn keys_that_could_not_be_read_survive_a_later_save() {
        for denied in [provider_account("openai"), custom_account("local")] {
            let store = MemoryStore::new();
            persist_secrets(&sample(), &[], &store, &mut BTreeSet::new()).unwrap();

            // Launch with access denied, then save once access works again.
            let mut known = BTreeSet::new();
            let mut cfg = redact(&sample());
            hydrate(&mut cfg, &DeniedStore(&store, denied.clone()), &mut known).unwrap_err();
            persist_secrets(&cfg, &["local".into()], &store, &mut known).unwrap();

            let stored = |account: &str| store.get(account).unwrap();
            assert_eq!(
                stored(&provider_account("openai")).as_deref(),
                Some("sk-live"),
                "{denied} denied"
            );
            assert_eq!(
                stored(&custom_account("local")).as_deref(),
                Some("local-secret"),
                "{denied} denied"
            );
        }
    }

    #[test]
    fn clearing_a_loaded_key_deletes_it() {
        let store = MemoryStore::new();
        persist_secrets(&sample(), &[], &store, &mut BTreeSet::new()).unwrap();

        let mut known = BTreeSet::new();
        let mut cfg = redact(&sample());
        hydrate(&mut cfg, &store, &mut known).unwrap();
        cfg.api_keys.remove("openai");
        cfg.custom_providers[0].api_key.clear();
        persist_secrets(&cfg, &["local".into()], &store, &mut known).unwrap();

        assert!(store.inner.lock().unwrap().is_empty());
    }

    #[test]
    fn removing_a_provider_deletes_its_key_even_if_unread() {
        let store = MemoryStore::new();
        persist_secrets(&sample(), &[], &store, &mut BTreeSet::new()).unwrap();

        let mut cfg = redact(&sample());
        cfg.custom_providers.clear();
        persist_secrets(&cfg, &["local".into()], &store, &mut BTreeSet::new()).unwrap();

        assert!(store.get(&custom_account("local")).unwrap().is_none());
        assert!(store.get(&provider_account("openai")).unwrap().is_some());
    }
}
