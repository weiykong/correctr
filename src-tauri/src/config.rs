use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

pub const APP_DIR: &str = "Correctr";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub prompt: String, // template with {text}
    #[serde(default)]
    pub builtin: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomProvider {
    pub id: String,
    pub name: String,
    pub base_url: String,
    /// Not written to disk. Empty on disk; hydrated from the Keychain.
    #[serde(default)]
    pub api_key: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_provider")]
    pub provider: String, // "openai" | "gemini" | "anthropic" | custom id
    #[serde(default)]
    pub openai_model: String,
    #[serde(default)]
    pub gemini_model: String,
    #[serde(default)]
    pub anthropic_model: String,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default = "default_languages")]
    pub languages: Vec<String>,
    #[serde(default = "default_preview_before_replace")]
    pub preview_before_replace: bool,
    #[serde(default)]
    pub auto_paste: bool,
    #[serde(default)]
    pub hotkey: String,
    #[serde(default)]
    pub autorun: bool,
    #[serde(default)]
    pub custom_providers: Vec<CustomProvider>,
    #[serde(default)]
    pub skills: Vec<Skill>,
    /// Provider id → key. Kept in memory only; `save` strips this before writing.
    #[serde(default)]
    pub api_keys: HashMap<String, String>,
    #[serde(default)]
    pub models: HashMap<String, Vec<String>>, // provider id -> known/fetched model ids
    // ── Live correction (local model, corrects typos while typing) ──
    /// Master switch. Opt-in like `autorun`: an always-on keystroke watcher
    /// is a surprise, so the user has to ask for it — explicitly, in the tray.
    #[serde(default)]
    pub live_correction: bool,
    /// Bundle ids where live correction never watches keystrokes
    /// (password managers, terminals with sensitive input, …).
    #[serde(default)]
    pub live_excluded_apps: Vec<String>,
    /// A single Backspace within this many ms after an auto-fix reverts it.
    #[serde(default = "default_live_undo_window_ms")]
    pub live_undo_window_ms: u64,
}

fn default_provider() -> String {
    "openai".into()
}

fn default_languages() -> Vec<String> {
    vec![
        "French".into(),
        "English".into(),
        "Chinese".into(),
        "Spanish".into(),
    ]
}

fn default_preview_before_replace() -> bool {
    true
}

fn default_live_undo_window_ms() -> u64 {
    1500
}

impl Default for Config {
    fn default() -> Self {
        Config {
            provider: default_provider(),
            openai_model: String::new(),
            gemini_model: String::new(),
            anthropic_model: String::new(),
            temperature: None,
            languages: default_languages(),
            preview_before_replace: true,
            // Replacing the selection is the whole point of the hotkey; leaving
            // the result on the clipboard is a surprise, not a safe default.
            auto_paste: true,
            hotkey: "Ctrl+Cmd+C".into(),
            // Opt-in: a menu-bar app silently adding a LaunchAgent entry is a
            // surprise, so the user has to ask for it.
            autorun: false,
            custom_providers: Vec::new(),
            skills: default_skills(),
            api_keys: HashMap::new(),
            models: HashMap::new(),
            live_correction: false,
            live_excluded_apps: Vec::new(),
            live_undo_window_ms: default_live_undo_window_ms(),
        }
    }
}

pub fn config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_DIR)
        .join("config.json")
}

fn read_config_file() -> Config {
    let path = config_path();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Config::default(),
        Err(err) => {
            log::error!("could not read {}: {err}", path.display());
            return Config::default();
        }
    };
    match serde_json::from_str(&text) {
        Ok(cfg) => cfg,
        Err(err) => {
            log::error!(
                "config.json is not valid ({err}); using defaults and leaving the file untouched"
            );
            Config::default()
        }
    }
}

fn write_config_file(cfg: &Config) -> std::io::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(cfg)?;
    fs::write(&path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Keychain accounts whose key this session has loaded or saved. Only these
/// may be deleted when their key is empty; see `secrets::persist_secrets`.
#[cfg(target_os = "macos")]
static KNOWN_KEYS: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Load preferences and fill API keys from the Keychain.
///
/// The string is a warning for the user when a key could not be moved or read.
/// The returned config is still usable.
pub fn load() -> (Config, Option<String>) {
    #[cfg(target_os = "macos")]
    {
        let mut cfg = read_config_file();
        let store = crate::keychain::KeychainStore;
        let mut known = KNOWN_KEYS.lock().unwrap();
        match crate::secrets::migrate_plaintext(&mut cfg, &store) {
            Ok(changed) => {
                if changed {
                    if let Err(err) = write_config_file(&cfg) {
                        let _ = crate::secrets::hydrate(&mut cfg, &store, &mut known);
                        return (
                            cfg,
                            Some(format!(
                                "API keys are in the Keychain, but config.json could not be updated ({err})."
                            )),
                        );
                    }
                }
                if let Err(err) = crate::secrets::hydrate(&mut cfg, &store, &mut known) {
                    return (
                        cfg,
                        Some(format!(
                            "Could not read API keys from the Keychain ({err})."
                        )),
                    );
                }
                (cfg, None)
            }
            Err(err) => {
                // `cfg` may have had earlier keys removed after a partial copy.
                // Re-read the file, which was not rewritten, and overlay whatever
                // did make it into the Keychain.
                let mut fresh = read_config_file();
                let _ = crate::secrets::hydrate(&mut fresh, &store, &mut known);
                (
                    fresh,
                    Some(format!(
                        "Could not move API keys into the Keychain ({err}). They are still in config.json."
                    )),
                )
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        (read_config_file(), None)
    }
}

/// Persist preferences. On macOS, API keys are written to the Keychain and
/// stripped from the file. A Keychain failure leaves the file unchanged.
pub fn save(cfg: &Config) -> std::io::Result<()> {
    let previous_custom_ids: Vec<String> = read_config_file()
        .custom_providers
        .iter()
        .map(|provider| provider.id.clone())
        .collect();
    #[cfg(target_os = "macos")]
    {
        crate::secrets::persist_secrets(
            cfg,
            &previous_custom_ids,
            &crate::keychain::KeychainStore,
            &mut KNOWN_KEYS.lock().unwrap(),
        )
        .map_err(std::io::Error::other)?;
        write_config_file(&crate::secrets::redact(cfg))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = previous_custom_ids;
        write_config_file(cfg)
    }
}

fn skill(id: &str, name: &str, desc: &str, prompt: &str) -> Skill {
    Skill {
        id: id.into(),
        name: name.into(),
        description: desc.into(),
        prompt: prompt.into(),
        builtin: true,
    }
}

pub fn default_skills() -> Vec<Skill> {
    vec![
        skill(
            "token-saver",
            "Token Saver",
            "Compress text to cut tokens",
            "Compress the following text. Remove filler words, redundant phrases, and pleasantries. \
             Keep all technical terms, names, numbers, and key facts. Output the shorter version only.\n\nText:\n{text}",
        ),
        skill(
            "debug-helper",
            "Debug Helper",
            "Analyze code and suggest fixes",
            "You are a code debugger. Analyze the code below. List each bug or issue as:\n\
             - LINE: issue → fix\n\nIf no bugs found, say \"No issues found.\" Output ONLY the bug list.\n\nCode:\n{text}",
        ),
        skill(
            "explain-code",
            "Explain Code",
            "Explain what code does, concisely",
            "Explain what the following code does, in at most 6 bullet points, no preamble.\n\nCode:\n{text}",
        ),
        skill(
            "commit-message",
            "Git Commit Message",
            "Write a conventional commit message",
            "Write ONE conventional commit message (type(scope): subject, max 72 chars) for the \
             following diff or description. Output only the commit line.\n\nInput:\n{text}",
        ),
        skill(
            "json-cleaner",
            "JSON Cleaner",
            "Reformat and validate JSON",
            "Reformat the JSON below as pretty-printed, valid JSON. Output ONLY the JSON, no \
             markdown fences, no commentary.\n\nJSON:\n{text}",
        ),
    ]
}

#[allow(dead_code)]
pub fn builtin_skills() -> Vec<Skill> {
    default_skills()
}

pub fn fill_template(template: &str, text: &str) -> String {
    template.replace("{text}", text)
}

pub fn slugify(name: &str) -> String {
    let slug: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "custom".into()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("My Gateway"), "my-gateway");
        assert_eq!(slugify("  LM Studio!! "), "lm-studio");
        assert_eq!(slugify("!!!"), "custom");
    }

    #[test]
    fn fill_template_basic() {
        assert_eq!(fill_template("Fix:\n{text}", "helo"), "Fix:\nhelo");
    }

    #[test]
    fn config_roundtrip() {
        let cfg = Config::default();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.provider, cfg.provider);
        assert_eq!(back.hotkey, cfg.hotkey);
        assert_eq!(back.autorun, cfg.autorun);
        assert_eq!(back.languages, cfg.languages);
        assert_eq!(back.skills.len(), cfg.skills.len());
    }

    #[test]
    fn autorun_is_opt_in_and_roundtrips() {
        assert!(!Config::default().autorun);
        let cfg = Config {
            autorun: true,
            ..Config::default()
        };
        let back: Config = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(back.autorun);
    }

    #[test]
    fn partial_json_falls_back_to_defaults() {
        let cfg: Config = serde_json::from_str(r#"{"provider":"gemini"}"#).unwrap();
        assert_eq!(cfg.provider, "gemini");
        assert_eq!(cfg.languages, default_languages());
        assert!(cfg.preview_before_replace);
    }

    #[test]
    fn live_correction_is_opt_in_and_roundtrips() {
        assert!(!Config::default().live_correction);
        let cfg = Config {
            live_correction: true,
            live_excluded_apps: vec!["com.apple.Terminal".into()],
            ..Config::default()
        };
        let back: Config = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(back.live_correction);
        assert_eq!(
            back.live_excluded_apps,
            vec!["com.apple.Terminal".to_string()]
        );
        assert_eq!(back.live_undo_window_ms, 1500);
    }
}
