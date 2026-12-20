//! User settings persisted as JSON in the app config directory.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_GATEWAY_URL: &str = "https://ai-gateway.vercel.sh/v1";
pub const DEFAULT_GATEWAY_MODEL: &str = "deepseek/deepseek-v4.1-flash-1214";
pub const DEFAULT_CHATGPT_MODEL: &str = "gpt-6.1-terra";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    /// Any OpenAI-compatible Chat Completions endpoint (Vercel AI Gateway by default).
    #[default]
    Gateway,
    /// ChatGPT subscription through the Codex Responses backend (OAuth sign-in).
    Chatgpt,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewaySettings {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// Optional `reasoning_effort` ("", "low", "medium", "high").
    pub reasoning_effort: String,
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_GATEWAY_URL.into(),
            api_key: String::new(),
            model: DEFAULT_GATEWAY_MODEL.into(),
            reasoning_effort: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatgptAuth {
    pub access: String,
    pub refresh: String,
    /// Epoch milliseconds.
    pub expires: i64,
    pub account_id: String,
    pub email: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatgptSettings {
    pub model: String,
    /// "low" | "medium" | "high" (empty = model default).
    pub reasoning_effort: String,
    pub auth: Option<ChatgptAuth>,
}

impl Default for ChatgptSettings {
    fn default() -> Self {
        Self {
            model: DEFAULT_CHATGPT_MODEL.into(),
            reasoning_effort: "low".into(),
            auth: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    pub assemblyai_key: String,
    /// Start listening as soon as a session opens.
    pub enabled: bool,
    /// Custom vocabulary boosted by AssemblyAI (names, apps, jargon).
    pub keyterms: Vec<String>,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            assemblyai_key: String::new(),
            enabled: true,
            keyterms: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub provider: Provider,
    pub gateway: GatewaySettings,
    pub chatgpt: ChatgptSettings,
    pub voice: VoiceSettings,
    pub hotkey: String,
    pub allow_shell: bool,
    pub max_steps: u32,
    pub custom_instructions: String,
    pub launch_at_login: bool,
    pub onboarded: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            provider: Provider::Gateway,
            gateway: GatewaySettings::default(),
            chatgpt: ChatgptSettings::default(),
            voice: VoiceSettings::default(),
            hotkey: "Alt+Space".into(),
            allow_shell: true,
            max_steps: 80,
            custom_instructions: String::new(),
            launch_at_login: true,
            onboarded: false,
        }
    }
}

impl Settings {
    pub fn path(config_dir: &Path) -> PathBuf {
        config_dir.join("settings.json")
    }

    /// Loads settings, importing keys from the old Skysurf config on first run.
    pub fn load(config_dir: &Path) -> Settings {
        let path = Self::path(config_dir);
        if let Ok(text) = std::fs::read_to_string(&path) {
            match serde_json::from_str::<Settings>(&text) {
                Ok(s) => return s.with_env_fallbacks(),
                Err(e) => {
                    tracing::warn!(
                        "settings.json unreadable ({e}); keeping a backup and using defaults"
                    );
                    let _ = std::fs::copy(&path, path.with_extension("json.bak"));
                }
            }
        }
        let mut s = Settings::default();
        if let Some(legacy) = import_legacy() {
            s = legacy;
        }
        let s = s.with_env_fallbacks();
        let _ = s.save(config_dir);
        s
    }

    fn with_env_fallbacks(mut self) -> Self {
        if self.gateway.api_key.trim().is_empty() {
            if let Ok(k) = std::env::var("AI_GATEWAY_API_KEY") {
                self.gateway.api_key = k;
            }
        }
        if self.voice.assemblyai_key.trim().is_empty() {
            if let Ok(k) = std::env::var("ASSEMBLYAI_API_KEY") {
                self.voice.assemblyai_key = k;
            }
        }
        self
    }

    pub fn save(&self, config_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(config_dir).context("create config dir")?;
        let path = Self::path(config_dir);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?).context("write settings")?;
        std::fs::rename(&tmp, &path).context("replace settings")?;
        Ok(())
    }

    pub fn is_model_ready(&self) -> bool {
        match self.provider {
            Provider::Gateway => {
                !self.gateway.api_key.trim().is_empty() && !self.gateway.model.trim().is_empty()
            }
            Provider::Chatgpt => self.chatgpt.auth.is_some(),
        }
    }

    pub fn has_voice(&self) -> bool {
        !self.voice.assemblyai_key.trim().is_empty()
    }

    pub fn model_label(&self) -> String {
        match self.provider {
            Provider::Gateway => self.gateway.model.clone(),
            Provider::Chatgpt => format!("{} (ChatGPT)", self.chatgpt.model),
        }
    }
}

/// Reads the config written by Skysurf 0.1 (`%APPDATA%\Skysurf\config.toml`) so existing keys
/// carry over.
fn import_legacy() -> Option<Settings> {
    let candidates = legacy_paths();
    let text = candidates
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())?;
    let v: toml::Value = toml::from_str(&text).ok()?;
    let mut s = Settings::default();
    let get = |section: &str, key: &str| -> Option<String> {
        v.get(section)?
            .get(key)?
            .as_str()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    if let Some(url) = get("llm", "base_url") {
        if !url.contains("anthropic.com") {
            s.gateway.base_url = url;
        }
    }
    if let Some(key) = get("llm", "api_key") {
        s.gateway.api_key = key;
    }
    if let Some(model) = get("llm", "model") {
        s.gateway.model = model;
    }
    if let Some(key) = get("voice", "api_key") {
        s.voice.assemblyai_key = key;
    }
    if let Some(terms) = v
        .get("voice")
        .and_then(|x| x.get("dictionary"))
        .and_then(|d| d.as_array())
    {
        s.voice.keyterms = terms
            .iter()
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect();
    }
    if let Some(hk) = get("hotkeys", "voice_toggle") {
        s.hotkey = hk;
    }
    // Preferences the user may have turned off in 0.1 must stay off after upgrading.
    let get_bool = |section: &str, key: &str| {
        v.get(section)
            .and_then(|t| t.get(key))
            .and_then(|b| b.as_bool())
    };
    if let Some(allow) = get_bool("safety", "allow_shell_tool") {
        s.allow_shell = allow;
    }
    if let Some(start) = get_bool("general", "start_on_login") {
        s.launch_at_login = start;
    }
    tracing::info!("imported settings from Skysurf 0.1 config");
    Some(s)
}

fn legacy_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("skysurf.toml"));
        }
    }
    #[cfg(windows)]
    if let Ok(appdata) = std::env::var("APPDATA") {
        out.push(PathBuf::from(appdata).join("Skysurf").join("config.toml"));
    }
    #[cfg(not(windows))]
    if let Ok(home) = std::env::var("HOME") {
        out.push(
            PathBuf::from(home)
                .join(".config")
                .join("skysurf")
                .join("config.toml"),
        );
    }
    out
}

/// Shared, persisted settings.
pub struct SettingsStore {
    dir: PathBuf,
    inner: parking_lot::RwLock<Settings>,
}

impl SettingsStore {
    pub fn open(dir: PathBuf) -> Self {
        let s = Settings::load(&dir);
        Self {
            dir,
            inner: parking_lot::RwLock::new(s),
        }
    }

    pub fn get(&self) -> Settings {
        self.inner.read().clone()
    }

    /// Applies `f`, saves, and returns the new settings.
    pub fn update(&self, f: impl FnOnce(&mut Settings)) -> Result<Settings> {
        let mut guard = self.inner.write();
        let mut next = guard.clone();
        f(&mut next);
        next.save(&self.dir)?;
        *guard = next.clone();
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_use_defaults() {
        let s: Settings = serde_json::from_str(r#"{"gateway":{"api_key":"k"}}"#).unwrap();
        assert_eq!(s.gateway.api_key, "k");
        assert_eq!(s.gateway.model, DEFAULT_GATEWAY_MODEL);
        assert_eq!(s.hotkey, "Alt+Space");
        assert!(s.is_model_ready());
    }
}
