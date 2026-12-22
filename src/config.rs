use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_API_URL: &str = "http://localhost:11434/v1/chat/completions";
pub const DEFAULT_WS_URL: &str = "ws://127.0.0.1:8080/ws";
pub const DEFAULT_MODEL: &str = "llama3.2-vision";

/// Persistent HUD/endpoint settings stored under `%APPDATA%\commet\config.json`
/// so restarting the app never wipes the API key, endpoint, model or screen mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedSettings {
    pub is_ws: bool,
    pub continuous_stream: bool,
    pub url: String,
    pub model: String,
    pub api_key: String,
}

impl Default for SavedSettings {
    fn default() -> Self {
        Self {
            is_ws: false,
            continuous_stream: false,
            url: DEFAULT_API_URL.to_string(),
            model: DEFAULT_MODEL.to_string(),
            api_key: String::new(),
        }
    }
}

pub fn config_path() -> PathBuf {
    if let Ok(custom) = std::env::var("COMMET_CONFIG_PATH") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("commet").join("config.json");
        }
    }
    std::env::current_dir()
        .unwrap_or_default()
        .join("commet-config.json")
}

/// Loads saved settings, returning `None` when no config exists or it cannot be parsed.
pub fn load() -> Option<SavedSettings> {
    let path = config_path();
    match load_from(&path) {
        Ok(settings) => Some(settings),
        Err(err) => {
            if path.exists() {
                tracing::warn!(
                    "Failed to read saved settings from {}: {err:#}",
                    path.display()
                );
            }
            None
        }
    }
}

pub fn load_from(path: &Path) -> Result<SavedSettings> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut settings: SavedSettings =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    if settings.url.trim().is_empty() {
        settings.url = if settings.is_ws {
            DEFAULT_WS_URL.to_string()
        } else {
            DEFAULT_API_URL.to_string()
        };
    }
    if settings.model.trim().is_empty() {
        settings.model = DEFAULT_MODEL.to_string();
    }
    Ok(settings)
}

pub fn save(settings: &SavedSettings) -> Result<()> {
    save_to(&config_path(), settings)
}

pub fn save_to(path: &Path, settings: &SavedSettings) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
    }
    let json = serde_json::to_string_pretty(settings)?;
    // Atomic replace so a crash mid-save cannot leave a truncated config file.
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

/// Persists the HUD endpoint settings right after the user clicks "Apply & Connect".
pub fn persist_endpoint(
    is_ws: bool,
    continuous_stream: bool,
    url: &str,
    model: &str,
    api_key: &str,
) {
    let mut settings = load().unwrap_or_default();
    settings.is_ws = is_ws;
    settings.continuous_stream = continuous_stream;
    settings.url = url.to_string();
    settings.model = model.to_string();
    settings.api_key = api_key.to_string();
    if let Err(err) = save(&settings) {
        tracing::warn!("Failed to save settings: {err:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_preserves_api_key_and_endpoint() {
        let path = std::env::temp_dir().join(format!(
            "commet-config-test-{}-{:?}.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_file(&path);

        let settings = SavedSettings {
            is_ws: false,
            continuous_stream: true,
            url: "https://example.test/v1/chat/completions".to_string(),
            model: "test-model".to_string(),
            api_key: "secret-key-123".to_string(),
        };
        save_to(&path, &settings).expect("save settings");
        let loaded = load_from(&path).expect("load settings");
        assert_eq!(loaded.url, settings.url);
        assert_eq!(loaded.model, settings.model);
        assert_eq!(loaded.api_key, "secret-key-123");
        assert!(loaded.continuous_stream);

        // Overwrite (atomic replace) must work when the file already exists.
        let mut updated = loaded.clone();
        updated.api_key = "rotated-key".to_string();
        save_to(&path, &updated).expect("overwrite settings");
        assert_eq!(load_from(&path).unwrap().api_key, "rotated-key");

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn missing_fields_in_older_config_get_defaults() {
        let path = std::env::temp_dir().join(format!(
            "commet-config-partial-{}-{:?}.json",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::write(&path, r#"{"api_key":"only-key"}"#).unwrap();
        let loaded = load_from(&path).expect("load partial settings");
        assert_eq!(loaded.api_key, "only-key");
        assert_eq!(loaded.url, DEFAULT_API_URL);
        assert_eq!(loaded.model, DEFAULT_MODEL);
        let _ = fs::remove_file(&path);
    }
}
