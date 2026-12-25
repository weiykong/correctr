use crate::config::{self, Config, CustomProvider};
use crate::providers::{self, Kind, Resolved};
use std::env;

pub fn resolve(cfg: &Config) -> Resolved {
    if let Some(custom) = cfg.custom_providers.iter().find(|c| c.id == cfg.provider) {
        return Resolved {
            id: custom.id.clone(),
            name: custom.name.clone(),
            kind: Kind::OpenAi,
            base_url: custom.base_url.trim_end_matches('/').to_string(),
            api_key: custom.api_key.clone(),
            model: custom.model.clone(),
            temperature: cfg.temperature,
            // Local OpenAI-compatible servers often have no key. The UI says so.
            requires_key: false,
        };
    }
    if let Some(def) = providers::find_provider(&cfg.provider) {
        let api_key = cfg
            .api_keys
            .get(def.id)
            .cloned()
            .filter(|k| !k.trim().is_empty())
            .or_else(|| {
                def.env_keys
                    .iter()
                    .find_map(|k| env::var(k).ok())
                    .filter(|v| !v.trim().is_empty())
            })
            .unwrap_or_default();
        let model = match def.id {
            "openai" => &cfg.openai_model,
            "gemini" => &cfg.gemini_model,
            "anthropic" => &cfg.anthropic_model,
            _ => "",
        };
        return Resolved {
            id: def.id.to_string(),
            name: def.name.to_string(),
            kind: def.kind,
            base_url: def.base_url.trim_end_matches('/').to_string(),
            api_key,
            model: if model.trim().is_empty() {
                def.default_model.to_string()
            } else {
                model.to_string()
            },
            temperature: cfg.temperature,
            requires_key: def.requires_key,
        };
    }
    // Fallback: first provider with a key, else openai
    let def = providers::find_provider("openai").unwrap();
    Resolved {
        id: def.id.to_string(),
        name: def.name.to_string(),
        kind: def.kind,
        base_url: def.base_url.to_string(),
        api_key: String::new(),
        model: def.default_model.to_string(),
        temperature: cfg.temperature,
        requires_key: def.requires_key,
    }
}

pub fn correct_prompt(text: &str) -> String {
    format!(
        "You're a language enhancer expert. Fix grammar, spelling, and clarity while preserving \
         the language and formatting of the input. Return ONLY the corrected text.\n\nText:\n{text}"
    )
}

pub fn translate_prompt(text: &str, lang: &str) -> String {
    format!(
        "You're a translator expert. Translate accurately, preserving formatting. Return ONLY the \
         translated text to {lang}.\n\nText:\n{text}"
    )
}

pub fn add_custom_provider(
    cfg: &mut Config,
    name: String,
    base_url: String,
    api_key: String,
    model: String,
) -> CustomProvider {
    let mut id = config::slugify(&name);
    let mut n = 2;
    while cfg.custom_providers.iter().any(|c| c.id == id) {
        id = format!("{}-{}", config::slugify(&name), n);
        n += 1;
    }
    let provider = CustomProvider {
        id,
        name,
        base_url: base_url.trim_end_matches('/').to_string(),
        api_key,
        model,
    };
    cfg.custom_providers.push(provider.clone());
    provider
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_provider_is_resolved_as_openai_compatible() {
        let mut cfg = Config::default();
        let p = add_custom_provider(
            &mut cfg,
            "My Gateway".into(),
            "https://gw.example/v1/".into(),
            "k1".into(),
            "m1".into(),
        );
        assert_eq!(p.id, "my-gateway");
        assert_eq!(p.base_url, "https://gw.example/v1");
        cfg.provider = p.id.clone();
        let r = resolve(&cfg);
        assert_eq!(r.kind, Kind::OpenAi);
        assert_eq!(r.api_key, "k1");
        assert_eq!(r.model, "m1");
        assert!(!r.requires_key);
    }

    #[test]
    fn duplicate_custom_names_get_unique_ids() {
        let mut cfg = Config::default();
        let a = add_custom_provider(
            &mut cfg,
            "Local".into(),
            "http://x".into(),
            "k".into(),
            "m".into(),
        );
        let b = add_custom_provider(
            &mut cfg,
            "Local".into(),
            "http://y".into(),
            "k".into(),
            "m".into(),
        );
        assert_eq!(a.id, "local");
        assert_eq!(b.id, "local-2");
    }

    #[test]
    fn preset_uses_configured_key_and_default_model() {
        let mut cfg = Config {
            provider: "anthropic".into(),
            ..Config::default()
        };
        cfg.api_keys.insert("anthropic".into(), "sk-ant".into());
        let r = resolve(&cfg);
        assert_eq!(r.kind, Kind::Anthropic);
        assert_eq!(r.api_key, "sk-ant");
        assert!(r.requires_key);
        assert_eq!(r.model, "claude-sonnet-4-5"); // empty per-provider model -> default
        cfg.anthropic_model = "claude-haiku-4-5".into();
        assert_eq!(resolve(&cfg).model, "claude-haiku-4-5");
    }

    #[test]
    fn local_custom_provider_may_omit_a_key() {
        let mut cfg = Config::default();
        let p = add_custom_provider(
            &mut cfg,
            "LM Studio".into(),
            "http://127.0.0.1:1234/v1".into(),
            String::new(),
            "local-model".into(),
        );
        cfg.provider = p.id;
        let r = resolve(&cfg);
        assert!(!r.requires_key);
        assert!(r.api_key.is_empty());
        assert!(providers::missing_key_error(&r).is_none());
    }

    #[test]
    fn prompts_embed_text_and_language() {
        assert!(correct_prompt("helo world").contains("helo world"));
        let p = translate_prompt("bonjour", "English");
        assert!(p.contains("English"));
        assert!(p.contains("bonjour"));
    }
}
