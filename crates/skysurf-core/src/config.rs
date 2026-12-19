use crate::types::{AgentMode, BarPosition, HotkeySpec};
use anyhow::{Context, Result};
use directories::{BaseDirs, ProjectDirs};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Pre-configured DeepSeek V4.1 Flash model presets (Vercel AI Gateway Token Pass default + Experiential Labs).
#[derive(Debug, Clone, Copy)]
pub struct ModelPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub supports_vision: bool,
}

pub const MODEL_PRESETS: &[ModelPreset] = &[
    ModelPreset {
        id: "deepseek/deepseek-v4.1-flash-1214",
        label: "DeepSeek V4.1 Flash 1214 (Vercel AI Gateway · Vision + Parallel Tools)",
        supports_vision: true,
    },
    ModelPreset {
        id: "deepseek/deepseek-v4.1-flash-1214-fast",
        label: "DeepSeek V4.1 Flash 1214 Fast (Vercel AI Gateway · High Throughput)",
        supports_vision: true,
    },
    ModelPreset {
        id: "deepseek-v4.1-flash-1214",
        label: "DeepSeek V4.1 Flash 1214 (Experiential Labs · Vision)",
        supports_vision: true,
    },
    ModelPreset {
        id: "deepseek-v4.1-flash-1214-uncensored-fast",
        label: "DeepSeek V4.1 Flash 1214 Uncensored Fast (Experiential Labs)",
        supports_vision: false,
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub hotkeys: HotkeysConfig,
    pub hud: HudConfig,
    pub llm: LlmConfig,
    pub decision: DecisionConfig,
    pub voice: VoiceConfig,
    pub safety: SafetyConfig,
    pub providers: ProvidersConfig,
    pub remote: RemoteConfig,
}

impl Default for Config {
    fn default() -> Self {
        let mut cfg = Self {
            general: GeneralConfig::default(),
            hotkeys: HotkeysConfig::default(),
            hud: HudConfig::default(),
            llm: LlmConfig::default(),
            decision: DecisionConfig::default(),
            voice: VoiceConfig::default(),
            safety: SafetyConfig::default(),
            providers: ProvidersConfig::default(),
            remote: RemoteConfig::default(),
        };
        cfg.ensure_provider_profiles();
        cfg
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub mode: AgentMode,
    pub max_steps: u32,
    pub pause_on_user_mouse_override: bool,
    pub user_override_threshold_px: i32,
    pub start_on_login: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeysConfig {
    pub voice_toggle: String,
    pub text_input: String,
    pub emergency_double_esc_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HudConfig {
    pub bar_position: BarPosition,
    pub edge_margin_px: i32,
    pub show_agent_cursor: bool,
    pub cursor_glide_ms: u64,
    pub done_toast_ms: u64,
    pub annotation_ttl_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub vision_fallback_model: String,
    pub reasoning_effort: String,
    pub max_tokens: u32,
    pub timeout_secs: u64,
    pub screenshot_max_dim: u32,
    pub screenshot_jpeg_quality: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DecisionConfig {
    pub enabled: bool,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub fast_route_confidence: f64,
    pub safety_gate_enabled: bool,
    pub verify_completion: bool,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    pub region: String,
    pub api_key: String,
    pub speech_model: String,
    pub sample_rate: u32,
    pub format_turns: bool,
    pub barge_in: bool,
    /// Custom dictionary / keyterms boosted by AssemblyAI Streaming v3 (`keyterms_prompt`).
    /// Up to 100 terms, max 50 characters each.
    pub dictionary: Vec<String>,
}

/// Named LLM provider profile supporting instant switching in the Skysurf App UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmProviderProfile {
    pub id: String,
    pub name: String,
    /// Provider kind: "experiential", "openai", "openrouter", "deepseek", "ollama", "custom".
    pub kind: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub vision_fallback_model: String,
    pub reasoning_effort: String,
}

impl Default for LlmProviderProfile {
    fn default() -> Self {
        Self {
            id: "vercel-token-pass".to_string(),
            name: "Vercel AI Gateway (Token Pass)".to_string(),
            kind: "vercel".to_string(),
            base_url: "https://ai-gateway.vercel.sh/v1".to_string(),
            api_key: String::new(),
            model: "deepseek/deepseek-v4.1-flash-1214".to_string(),
            vision_fallback_model: "deepseek/deepseek-v4.1-flash-1214".to_string(),
            reasoning_effort: "low".to_string(),
        }
    }
}

/// Named decision model provider profile (e.g. SubQ Snap 1.3 or custom endpoint).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DecisionProviderProfile {
    pub id: String,
    pub name: String,
    /// Provider kind: "subq" or "local_only".
    pub kind: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

impl Default for DecisionProviderProfile {
    fn default() -> Self {
        Self {
            id: "subq-default".to_string(),
            name: "SubQ Snap 1.3".to_string(),
            kind: "subq".to_string(),
            base_url: "https://api.subq.ai/v1".to_string(),
            api_key: String::new(),
            model: "subq-snap-1.3".to_string(),
        }
    }
}

/// Multi-provider registry for switching between LLM and decision model backends.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvidersConfig {
    pub active_llm_id: String,
    pub llm_providers: Vec<LlmProviderProfile>,
    pub active_decision_id: String,
    pub decision_providers: Vec<DecisionProviderProfile>,
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        Self {
            active_llm_id: "vercel-token-pass".to_string(),
            llm_providers: vec![LlmProviderProfile::default()],
            active_decision_id: "subq-default".to_string(),
            decision_providers: vec![DecisionProviderProfile::default()],
        }
    }
}

/// Paired remote controller (mobile app or another computer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    pub platform: String,
    /// Hex SHA-256 digest of the issued Bearer token (raw token is never stored).
    pub token_hash: String,
    pub paired_at_ms: u64,
    #[serde(default)]
    pub last_seen_ms: u64,
}

/// Multi-device / mobile companion remote control settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    /// Start the local/remote control API automatically on launch (always runs on-demand when App UI opens).
    pub enabled: bool,
    /// Bind to `0.0.0.0` so paired mobile apps / other devices on LAN can reach this PC.
    /// Defaults to `false` (`127.0.0.1` loopback only).
    pub bind_lan: bool,
    pub port: u16,
    pub device_id: String,
    pub device_name: String,
    pub paired_devices: Vec<PairedDevice>,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        let host = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "My PC".to_string());
        Self {
            enabled: false,
            bind_lan: false,
            port: 47821,
            device_id: uuid::Uuid::new_v4().to_string(),
            device_name: host,
            paired_devices: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    pub require_confirm_high_risk: bool,
    pub allow_shell_tool: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            mode: AgentMode::Drive,
            max_steps: 16,
            pause_on_user_mouse_override: true,
            user_override_threshold_px: 45,
            start_on_login: false,
        }
    }
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        Self {
            voice_toggle: "Alt+Space".to_string(),
            text_input: "Ctrl+Alt+Space".to_string(),
            emergency_double_esc_ms: 400,
        }
    }
}

impl Default for HudConfig {
    fn default() -> Self {
        Self {
            bar_position: BarPosition::Top,
            edge_margin_px: 14,
            show_agent_cursor: true,
            cursor_glide_ms: 170,
            done_toast_ms: 4200,
            annotation_ttl_ms: 15000,
        }
    }
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: "https://ai-gateway.vercel.sh/v1".to_string(),
            api_key: String::new(),
            model: "deepseek/deepseek-v4.1-flash-1214".to_string(),
            vision_fallback_model: "deepseek/deepseek-v4.1-flash-1214".to_string(),
            reasoning_effort: "low".to_string(),
            max_tokens: 1400,
            timeout_secs: 45,
            screenshot_max_dim: 1280,
            screenshot_jpeg_quality: 72,
        }
    }
}

impl Default for DecisionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: "https://api.subq.ai/v1".to_string(),
            api_key: String::new(),
            model: "subq-snap-1.3".to_string(),
            fast_route_confidence: 0.72,
            safety_gate_enabled: true,
            verify_completion: false,
            timeout_secs: 15,
        }
    }
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            region: "global".to_string(),
            api_key: String::new(),
            speech_model: "assemblyai-stt-3-7-realtime-agent".to_string(),
            sample_rate: 16000,
            format_turns: true,
            barge_in: true,
            dictionary: Vec::new(),
        }
    }
}

/// AssemblyAI Streaming v3 `keyterms_prompt` limits: up to 100 terms, max 50 chars each.
pub const MAX_DICTIONARY_TERMS: usize = 100;
pub const MAX_DICTIONARY_TERM_CHARS: usize = 50;

/// Sanitizes custom dictionary terms for AssemblyAI Streaming v3 `keyterms_prompt`.
pub fn sanitize_keyterms(terms: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(terms.len().min(MAX_DICTIONARY_TERMS));
    let mut seen = std::collections::HashSet::new();
    for raw in terms {
        let cleaned: String = raw
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(MAX_DICTIONARY_TERM_CHARS)
            .collect();
        let cleaned = cleaned.trim().to_string();
        if cleaned.is_empty() {
            continue;
        }
        let key = cleaned.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(cleaned);
            if out.len() >= MAX_DICTIONARY_TERMS {
                break;
            }
        }
    }
    out
}

impl VoiceConfig {
    pub fn sanitized_dictionary(&self) -> Vec<String> {
        sanitize_keyterms(&self.dictionary)
    }
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            require_confirm_high_risk: true,
            allow_shell_tool: true,
        }
    }
}

/// Result of a successful [`Config::save`]: `config.toml` was durably replaced in both cases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    /// `config.toml` saved and any revocation journal handled.
    Complete,
    /// `config.toml` saved, but an existing revocation tombstone journal could not be read, so it
    /// was left in place (fail closed: it is never removed blindly, which could restore revoked
    /// grants). Startup will refuse to load until it is readable again or recovered with
    /// [`Config::recover_revocation_journal`].
    JournalRecoveryRequired(String),
}

impl SaveOutcome {
    /// User-facing warning when the save needs follow-up journal recovery.
    pub fn warning(&self) -> Option<&str> {
        match self {
            SaveOutcome::Complete => None,
            SaveOutcome::JournalRecoveryRequired(msg) => Some(msg),
        }
    }
}

/// Structured validation diagnostics for CLI `--check-config` and Settings UI.
#[derive(Debug, Clone)]
pub struct ConfigReport {
    pub path: PathBuf,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

impl Config {
    /// Returns the preferred configuration path:
    /// 1. Portable `skysurf.toml` next to the executable if present.
    /// 2. `%APPDATA%\Skysurf\config.toml` on Windows (or `~/.config/skysurf/config.toml` on Linux/macOS).
    pub fn resolve_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let portable = dir.join("skysurf.toml");
                if portable.exists() {
                    return portable;
                }
            }
        }
        if let Some(base) = BaseDirs::new() {
            #[cfg(windows)]
            {
                return base.config_dir().join("Skysurf").join("config.toml");
            }
            #[cfg(not(windows))]
            {
                return base.config_dir().join("skysurf").join("config.toml");
            }
        }
        if let Some(proj) = ProjectDirs::from("ai", "Skysurf", "Skysurf") {
            return proj.config_dir().join("config.toml");
        }
        PathBuf::from("skysurf.toml")
    }

    pub fn logs_dir() -> PathBuf {
        if let Some(base) = BaseDirs::new() {
            #[cfg(windows)]
            {
                return base.data_local_dir().join("Skysurf").join("logs");
            }
            #[cfg(not(windows))]
            {
                return base.data_local_dir().join("skysurf").join("logs");
            }
        }
        if let Some(proj) = ProjectDirs::from("ai", "Skysurf", "Skysurf") {
            return proj.data_local_dir().join("logs");
        }
        PathBuf::from("logs")
    }

    /// Parses TOML config, distinguishing omitted `[providers]` registries (legacy configs)
    /// from explicitly configured provider profiles, then resolves active profiles into
    /// runtime `llm` and `decision` sections.
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let value: toml::Value = toml::from_str(raw)?;
        let providers_table = value.get("providers").and_then(toml::Value::as_table);
        let has_llm_profiles = providers_table
            .and_then(|t| t.get("llm_providers"))
            .is_some();
        let has_decision_profiles = providers_table
            .and_then(|t| t.get("decision_providers"))
            .is_some();

        let mut cfg: Config = value.try_into()?;
        if !has_llm_profiles {
            // Legacy TOML without `[providers].llm_providers`: seed from full legacy `[llm]` section.
            cfg.providers.llm_providers.clear();
        }
        if !has_decision_profiles {
            // Legacy TOML without `[providers].decision_providers`: seed from full legacy `[decision]` section.
            cfg.providers.decision_providers.clear();
        }
        cfg.apply_active_providers();
        Ok(cfg)
    }

    /// Loads the persisted configuration from disk without applying runtime environment
    /// variable overrides, so saving settings never serializes environment keys back to TOML.
    pub fn load_persisted_or_default(explicit_path: Option<&Path>) -> Result<(Self, PathBuf)> {
        let path = explicit_path
            .map(PathBuf::from)
            .unwrap_or_else(Self::resolve_path);

        let mut cfg = if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("Failed reading config at {}", path.display()))?;
            Self::from_toml_str(&raw)
                .with_context(|| format!("Invalid TOML in {}", path.display()))?
        } else {
            Config::default()
        };

        // Apply any persisted revocation tombstones written when `config.toml` could not be
        // replaced during a prior revoke, so revoked devices can never regain access on restart.
        // Fail closed on any non-NotFound error reading the revocation journal.
        let revoked_ids = read_revocation_tombstones(&path)?;
        if !revoked_ids.is_empty() {
            cfg.remote
                .paired_devices
                .retain(|d| !revoked_ids.iter().any(|r| r == &d.id));
        }

        Ok((cfg, path))
    }

    pub fn load_or_default(explicit_path: Option<&Path>) -> Result<(Self, PathBuf)> {
        let (mut cfg, path) = Self::load_persisted_or_default(explicit_path)?;
        cfg.apply_env_overrides();
        Ok((cfg, path))
    }

    /// Returns a runtime copy of this persisted configuration with authorized environment
    /// variable overrides applied.
    pub fn with_env_overrides(&self) -> Self {
        let mut runtime = self.clone();
        runtime.apply_env_overrides();
        runtime
    }

    /// Ensures the multi-provider registry has valid active selections without leaking
    /// API keys across distinct provider profiles.
    ///
    /// Empty profile lists (for example from a legacy TOML file that omitted `[providers]`)
    /// are seeded from the complete `self.llm` / `self.decision` sections. Non-empty
    /// explicit profiles are never overwritten from top-level fields.
    pub fn ensure_provider_profiles(&mut self) {
        if self.providers.llm_providers.is_empty() {
            let kind = infer_llm_kind(&self.llm.base_url);
            let (id, name) = if kind == "vercel" {
                (
                    "vercel-token-pass".to_string(),
                    "Vercel AI Gateway (Token Pass)".to_string(),
                )
            } else {
                (format!("{kind}-legacy"), format!("Configured LLM ({kind})"))
            };
            self.providers.llm_providers.push(LlmProviderProfile {
                id: id.clone(),
                name,
                kind: kind.to_string(),
                base_url: self.llm.base_url.clone(),
                api_key: self.llm.api_key.clone(),
                model: self.llm.model.clone(),
                vision_fallback_model: self.llm.vision_fallback_model.clone(),
                reasoning_effort: self.llm.reasoning_effort.clone(),
            });
            self.providers.active_llm_id = id;
        } else if !self
            .providers
            .llm_providers
            .iter()
            .any(|p| p.id == self.providers.active_llm_id)
        {
            if let Some(first) = self.providers.llm_providers.first() {
                self.providers.active_llm_id = first.id.clone();
            }
        }

        if self.providers.decision_providers.is_empty() {
            // Always seed a normal SubQ profile (preserving the separate `decision.enabled` flag)
            // so a legacy file with `decision.enabled = false` can still be turned back on cleanly.
            let id = "subq-default".to_string();
            self.providers
                .decision_providers
                .push(DecisionProviderProfile {
                    id: id.clone(),
                    name: "SubQ Snap 1.3".to_string(),
                    kind: "subq".to_string(),
                    base_url: self.decision.base_url.clone(),
                    api_key: self.decision.api_key.clone(),
                    model: self.decision.model.clone(),
                });
            self.providers.active_decision_id = id;
        } else if !self
            .providers
            .decision_providers
            .iter()
            .any(|p| p.id == self.providers.active_decision_id)
        {
            if let Some(first) = self.providers.decision_providers.first() {
                self.providers.active_decision_id = first.id.clone();
            }
        }

        if self.remote.device_id.trim().is_empty() {
            self.remote.device_id = uuid::Uuid::new_v4().to_string();
        }
        self.voice.dictionary = sanitize_keyterms(&self.voice.dictionary);
    }

    /// When a user explicitly turns on `decision.enabled` while a `local_only` decision profile
    /// is selected, switches `active_decision_id` to an existing non-`local_only` profile (or
    /// creates a default SubQ profile) so `apply_active_providers()` does not force SubQ off again.
    pub fn ensure_decision_profile_selectable_when_enabled(&mut self) {
        if !self.decision.enabled {
            return;
        }
        let active_is_local_only = self
            .providers
            .decision_providers
            .iter()
            .find(|p| p.id == self.providers.active_decision_id)
            .is_some_and(|p| p.kind == "local_only");
        if !active_is_local_only {
            return;
        }
        if let Some(existing) = self
            .providers
            .decision_providers
            .iter()
            .find(|p| p.kind != "local_only")
        {
            self.providers.active_decision_id = existing.id.clone();
        } else {
            let id = "subq-default".to_string();
            let def = DecisionConfig::default();
            self.providers
                .decision_providers
                .push(DecisionProviderProfile {
                    id: id.clone(),
                    name: "SubQ Snap 1.3".to_string(),
                    kind: "subq".to_string(),
                    base_url: if self.decision.base_url.trim().is_empty() {
                        def.base_url
                    } else {
                        self.decision.base_url.clone()
                    },
                    api_key: self.decision.api_key.clone(),
                    model: if self.decision.model.trim().is_empty() {
                        def.model
                    } else {
                        self.decision.model.clone()
                    },
                });
            self.providers.active_decision_id = id;
        }
    }

    /// Copies the selected active LLM and Decision profiles into `self.llm` and `self.decision`.
    pub fn apply_active_providers(&mut self) {
        self.ensure_provider_profiles();
        if let Some(p) = self
            .providers
            .llm_providers
            .iter()
            .find(|p| p.id == self.providers.active_llm_id)
        {
            self.llm.base_url = p.base_url.clone();
            self.llm.api_key = p.api_key.clone();
            self.llm.model = p.model.clone();
            self.llm.vision_fallback_model = p.vision_fallback_model.clone();
            self.llm.reasoning_effort = p.reasoning_effort.clone();
        }
        if let Some(p) = self
            .providers
            .decision_providers
            .iter()
            .find(|p| p.id == self.providers.active_decision_id)
        {
            if p.kind == "local_only" {
                self.decision.enabled = false;
                self.decision.api_key.clear();
            } else {
                self.decision.base_url = p.base_url.clone();
                self.decision.api_key = p.api_key.clone();
                self.decision.model = p.model.clone();
            }
        }
    }

    pub fn apply_env_overrides(&mut self) {
        // Bind each provider-specific environment key strictly to its authorized endpoint host
        // so switching to an unrelated custom gateway can never exfiltrate gateway credentials.
        let llm_host = extract_url_host_lowercase(&self.llm.base_url);
        if self.llm.api_key.trim().is_empty() {
            let env_val = match llm_host.as_deref() {
                Some("ai-gateway.vercel.sh") => std::env::var("AI_GATEWAY_API_KEY")
                    .or_else(|_| std::env::var("VERCEL_AI_GATEWAY_API_KEY"))
                    .ok(),
                Some("api.experientiallabs.ai") => std::env::var("EXPLABS_API_KEY")
                    .or_else(|_| std::env::var("EXPERIENTIAL_API_KEY"))
                    .ok(),
                _ => None,
            };
            if let Some(val) = env_val
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
            {
                self.llm.api_key = val;
            }
        }

        let decision_host = extract_url_host_lowercase(&self.decision.base_url);
        if self.decision.enabled
            && self.decision.api_key.trim().is_empty()
            && decision_host.as_deref() == Some("api.subq.ai")
        {
            if let Ok(val) = std::env::var("SUBQ_API_KEY") {
                if !val.trim().is_empty() {
                    self.decision.api_key = val.trim().to_string();
                }
            }
        }

        if self.voice.api_key.trim().is_empty() {
            if let Ok(val) = std::env::var("ASSEMBLYAI_API_KEY") {
                if !val.trim().is_empty() {
                    self.voice.api_key = val.trim().to_string();
                }
            }
        }

        // Mirror env-supplied keys onto the active provider profile ONLY when that profile's own
        // host matches the authorized endpoint.
        if let Some(p) = self
            .providers
            .llm_providers
            .iter_mut()
            .find(|p| p.id == self.providers.active_llm_id)
        {
            let p_host = extract_url_host_lowercase(&p.base_url);
            if p.api_key.trim().is_empty()
                && !self.llm.api_key.trim().is_empty()
                && p_host == llm_host
                && matches!(
                    p_host.as_deref(),
                    Some("ai-gateway.vercel.sh" | "api.experientiallabs.ai")
                )
            {
                p.api_key = self.llm.api_key.clone();
            }
        }
        if let Some(p) = self
            .providers
            .decision_providers
            .iter_mut()
            .find(|p| p.id == self.providers.active_decision_id)
        {
            let p_host = extract_url_host_lowercase(&p.base_url);
            if self.decision.enabled
                && p.kind != "local_only"
                && p.api_key.trim().is_empty()
                && !self.decision.api_key.trim().is_empty()
                && p_host.as_deref() == Some("api.subq.ai")
            {
                p.api_key = self.decision.api_key.clone();
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<SaveOutcome> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create config directory {}", parent.display())
                })?;
            }
        }
        let body = toml::to_string_pretty(self).context("Failed serializing Skysurf config")?;
        // Atomic write via sibling temporary file with restrictive permissions from creation +
        // RAII cleanup guard so partial write/sync errors never leave temporary files behind.
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("config.toml");
        let tmp_path = path.with_file_name(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));

        struct TempFileGuard {
            path: PathBuf,
            active: bool,
        }
        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                if self.active {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }

        let mut guard = TempFileGuard {
            path: tmp_path.clone(),
            active: true,
        };
        {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp_path).with_context(|| {
                format!("Failed creating temp config file {}", tmp_path.display())
            })?;
            file.write_all(body.as_bytes()).with_context(|| {
                format!("Failed writing temp config file {}", tmp_path.display())
            })?;
            file.sync_all().with_context(|| {
                format!("Failed syncing temp config file {}", tmp_path.display())
            })?;
        }
        std::fs::rename(&tmp_path, path)
            .with_context(|| format!("Failed atomically replacing {}", path.display()))?;
        guard.active = false;
        // Once `config.toml` is durably saved with no remaining tombstoned device IDs,
        // clean up any fallback revocation tombstone journal. Never remove an unreadable journal.
        let tombstone_path = revocation_journal_path(path);
        match read_revocation_tombstones(path) {
            Ok(revoked) => {
                let still_present = self
                    .remote
                    .paired_devices
                    .iter()
                    .any(|d| revoked.iter().any(|r| r == &d.id));
                if !still_present && tombstone_path.exists() {
                    let _ = std::fs::remove_file(&tombstone_path);
                }
                Ok(SaveOutcome::Complete)
            }
            Err(e) => Ok(SaveOutcome::JournalRecoveryRequired(format!(
                "Settings were saved, but the revocation journal {} could not be read ({}) and was kept. Skysurf will not start until it is readable again; run `skysurf --recover-revocation-journal` to revoke all paired devices and reset it.",
                tombstone_path.display(),
                e.root_cause()
            ))),
        }
    }

    /// Recovery path for a revocation journal that cannot be read. Never restores grants from an
    /// unreadable journal: if the journal is readable its tombstones are applied normally,
    /// otherwise EVERY paired device is revoked (fail closed) before the journal is removed.
    /// Returns the number of paired devices removed.
    pub fn recover_revocation_journal(config_path: &Path) -> Result<usize> {
        let mut cfg = if config_path.exists() {
            let raw = std::fs::read_to_string(config_path)
                .with_context(|| format!("Failed reading config at {}", config_path.display()))?;
            Self::from_toml_str(&raw)
                .with_context(|| format!("Invalid TOML in {}", config_path.display()))?
        } else {
            Config::default()
        };
        let before = cfg.remote.paired_devices.len();
        match read_revocation_tombstones(config_path) {
            Ok(revoked) => cfg
                .remote
                .paired_devices
                .retain(|d| !revoked.iter().any(|r| r == &d.id)),
            Err(_) => cfg.remote.paired_devices.clear(),
        }
        let removed = before - cfg.remote.paired_devices.len();
        // Persist the fail-closed device list FIRST so removing the journal can never re-expose
        // a revoked grant.
        cfg.save(config_path)?;
        let journal = revocation_journal_path(config_path);
        match std::fs::remove_file(&journal) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "Paired devices were revoked in config.toml, but the revocation journal {} could not be removed",
                    journal.display()
                )))
            }
        }
        Ok(removed)
    }

    /// Persists a revoked device ID into a sibling tombstone journal when `config.toml` itself
    /// cannot be replaced (for example due to a transient file lock), ensuring the revocation
    /// still survives a restart.
    pub fn record_revocation_tombstone(config_path: &Path, device_id: &str) -> Result<()> {
        let trimmed = device_id.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let journal = revocation_journal_path(config_path);
        if let Some(parent) = journal.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        // Fail closed if an existing journal cannot be read so earlier tombstones are never lost.
        let mut ids = read_revocation_tombstones(config_path)?;
        if !ids.iter().any(|id| id == trimmed) {
            ids.push(trimmed.to_string());
        }
        let content = format!("{}\n", ids.join("\n"));
        let tmp = journal.with_file_name(format!(".revoked.{}.tmp", uuid::Uuid::new_v4()));
        {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            if let Err(e) = f.write_all(content.as_bytes()).and_then(|_| f.sync_all()) {
                let _ = std::fs::remove_file(&tmp);
                return Err(e.into());
            }
        }
        if let Err(e) = std::fs::rename(&tmp, &journal) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    pub fn voice_ws_url(&self) -> String {
        let host = match self.voice.region.to_ascii_lowercase().as_str() {
            "us" => "wss://streaming.us.assemblyai.com/v3/ws",
            "eu" => "wss://streaming.eu.assemblyai.com/v3/ws",
            _ => "wss://streaming.assemblyai.com/v3/ws",
        };
        format!(
            "{host}?sample_rate={}&speech_model={}&format_turns={}",
            self.voice.sample_rate, self.voice.speech_model, self.voice.format_turns
        )
    }

    pub fn has_llm_key(&self) -> bool {
        !self.llm.api_key.trim().is_empty()
    }

    pub fn has_subq_key(&self) -> bool {
        self.decision.enabled && !self.decision.api_key.trim().is_empty()
    }

    pub fn has_voice_key(&self) -> bool {
        !self.voice.api_key.trim().is_empty()
    }

    pub fn validate(&self, path: PathBuf) -> ConfigReport {
        let mut warnings = Vec::new();
        let mut errors = Vec::new();

        if let Err(e) = HotkeySpec::parse(&self.hotkeys.voice_toggle) {
            errors.push(format!("Invalid voice_toggle hotkey: {e}"));
        }
        if let Err(e) = HotkeySpec::parse(&self.hotkeys.text_input) {
            errors.push(format!("Invalid text_input hotkey: {e}"));
        }
        if !self.has_llm_key() {
            warnings.push(
                "AI_GATEWAY_API_KEY / llm.api_key is empty: Tier-2 vision agent disabled (Tier-0 local commands still work).".to_string(),
            );
        }
        if !self.has_voice_key() {
            warnings.push(
                "ASSEMBLYAI_API_KEY / voice.api_key is empty: real-time voice disabled (text input mode works).".to_string(),
            );
        }
        if self.decision.enabled && !self.has_subq_key() {
            warnings.push(
                "SUBQ_API_KEY / decision.api_key is empty: SubQ Snap 1.3 router/safety gate will fall back to local heuristics.".to_string(),
            );
        }
        if let Err(e) = validate_provider_base_url(&self.llm.base_url, "llm.base_url") {
            errors.push(e);
        }
        if self.decision.enabled {
            if let Err(e) = validate_provider_base_url(&self.decision.base_url, "decision.base_url")
            {
                errors.push(e);
            }
        }
        if !(1..=100).contains(&self.llm.screenshot_jpeg_quality) {
            errors.push("llm.screenshot_jpeg_quality must be in 1..=100".to_string());
        }
        if self.llm.screenshot_max_dim < 320 {
            errors.push("llm.screenshot_max_dim must be >= 320".to_string());
        }

        ConfigReport {
            path,
            warnings,
            errors,
        }
    }
}

/// Validates a provider endpoint URL using the same `url::Url` parser that `reqwest` uses,
/// without interpolating the raw URL into any error message.
/// Requires `https://`, except `http://` is permitted strictly for loopback hosts (`localhost`,
/// `127.0.0.1`, `[::1]`). Rejects missing hosts, whitespace/control chars, and `#` fragments.
pub fn validate_provider_base_url(raw: &str, field_name: &str) -> std::result::Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field_name} must not be empty"));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "{field_name} must not contain whitespace or control characters"
        ));
    }
    if trimmed.contains('#') {
        return Err(format!("{field_name} must not contain a URL fragment (#)"));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| format!("{field_name} must be a valid https:// or http:// URL"))?;
    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return Err(format!(
            "{field_name} must use https:// (or http:// on loopback)"
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "{field_name} must not contain embedded userinfo credentials"
        ));
    }
    let Some(host) = parsed.host() else {
        return Err(format!("{field_name} must include a valid hostname"));
    };
    if scheme == "http" && !is_loopback_url_host(&host) {
        return Err(format!(
            "{field_name} must use https:// for non-loopback hosts (plain http:// is allowed only for localhost / 127.0.0.1 / [::1])"
        ));
    }
    Ok(())
}

/// Extracts the normalized lowercase hostname (without brackets or port) using the same
/// `url::Url` parser that `reqwest` uses for outgoing HTTP requests.
pub fn extract_url_host_lowercase(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    match parsed.host()? {
        url::Host::Domain(d) => Some(d.to_ascii_lowercase()),
        url::Host::Ipv4(ip) => Some(ip.to_string()),
        url::Host::Ipv6(ip) => Some(ip.to_string()),
    }
}

fn is_loopback_url_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    }
}

fn infer_llm_kind(base_url: &str) -> &'static str {
    let lower = base_url.to_ascii_lowercase();
    if lower.contains("ai-gateway.vercel.sh") {
        "vercel"
    } else if lower.contains("experientiallabs.ai") {
        "experiential"
    } else if lower.contains("api.openai.com") {
        "openai"
    } else if lower.contains("openrouter.ai") {
        "openrouter"
    } else if lower.contains("api.deepseek.com") {
        "deepseek"
    } else if lower.contains("127.0.0.1:11434") || lower.contains("localhost:11434") {
        "ollama"
    } else {
        "custom"
    }
}

fn revocation_journal_path(config_path: &Path) -> PathBuf {
    let file_name = config_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.toml");
    config_path.with_file_name(format!(".{file_name}.revoked"))
}

fn read_revocation_tombstones(config_path: &Path) -> Result<Vec<String>> {
    let path = revocation_journal_path(config_path);
    match std::fs::read_to_string(&path) {
        Ok(raw) => Ok(raw
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(anyhow::Error::new(e).context(format!(
            "Failed reading revocation journal {} (run `skysurf --recover-revocation-journal` to revoke all paired devices and reset it)",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrips_toml() {
        let cfg = Config::default();
        let serialized = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed.llm.base_url, "https://ai-gateway.vercel.sh/v1");
        assert_eq!(parsed.llm.model, "deepseek/deepseek-v4.1-flash-1214");
        assert_eq!(parsed.decision.model, "subq-snap-1.3");
        assert_eq!(
            parsed.voice.speech_model,
            "assemblyai-stt-3-7-realtime-agent"
        );
        assert!(parsed
            .voice_ws_url()
            .starts_with("wss://streaming.assemblyai.com/v3/ws?"));
    }

    #[test]
    fn multi_provider_switching_and_keyterms_sanitization() {
        let mut cfg = Config::default();
        cfg.providers.llm_providers.push(LlmProviderProfile {
            id: "openai-custom".into(),
            name: "OpenAI".into(),
            kind: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            api_key: "sk-test".into(),
            model: "gpt-4o".into(),
            vision_fallback_model: "gpt-4o".into(),
            reasoning_effort: "none".into(),
        });
        cfg.providers.active_llm_id = "openai-custom".into();
        cfg.apply_active_providers();
        assert_eq!(cfg.llm.base_url, "https://api.openai.com/v1");
        assert_eq!(cfg.llm.model, "gpt-4o");
        assert_eq!(cfg.llm.api_key, "sk-test");

        let long_term = "a".repeat(80);
        let terms = sanitize_keyterms(&[
            "  Skysurf  ".into(),
            "skysurf".into(),
            "".into(),
            "SubQ Snap".into(),
            long_term,
        ]);
        assert_eq!(terms.len(), 3);
        assert_eq!(terms[0], "Skysurf");
        assert_eq!(terms[1], "SubQ Snap");
        assert_eq!(terms[2].chars().count(), MAX_DICTIONARY_TERM_CHARS);
    }

    #[test]
    fn legacy_toml_without_providers_preserves_all_custom_fields() {
        let raw = r#"
[llm]
base_url = "https://custom.gateway.example/v1"
api_key = "sk-legacy-123"
model = "custom-vision-model"
vision_fallback_model = "custom-vision-fallback"
reasoning_effort = "high"

[decision]
enabled = true
base_url = "https://decision.example/v1"
api_key = "subq-legacy-456"
model = "custom-snap"
"#;
        let mut cfg = Config::from_toml_str(raw).unwrap();
        assert_eq!(cfg.providers.llm_providers.len(), 1);
        let p = &cfg.providers.llm_providers[0];
        assert_eq!(p.base_url, "https://custom.gateway.example/v1");
        assert_eq!(p.api_key, "sk-legacy-123");
        assert_eq!(p.model, "custom-vision-model");
        assert_eq!(p.vision_fallback_model, "custom-vision-fallback");
        assert_eq!(p.reasoning_effort, "high");

        let d = &cfg.providers.decision_providers[0];
        assert_eq!(d.base_url, "https://decision.example/v1");
        assert_eq!(d.api_key, "subq-legacy-456");
        assert_eq!(d.model, "custom-snap");

        // Re-applying active providers must not clobber legacy settings.
        cfg.apply_active_providers();
        assert_eq!(cfg.llm.base_url, "https://custom.gateway.example/v1");
        assert_eq!(cfg.llm.model, "custom-vision-model");
        assert_eq!(cfg.decision.base_url, "https://decision.example/v1");
    }

    #[test]
    fn switching_to_blank_profile_never_leaks_previous_provider_key() {
        let mut cfg = Config::default();
        cfg.providers.llm_providers[0].api_key = "sk-provider-a-secret".into();
        cfg.providers.llm_providers.push(LlmProviderProfile {
            id: "provider-b".into(),
            name: "Provider B".into(),
            kind: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "gpt-4o".into(),
            vision_fallback_model: "gpt-4o".into(),
            reasoning_effort: "none".into(),
        });
        cfg.apply_active_providers();
        assert_eq!(cfg.llm.api_key, "sk-provider-a-secret");

        // Switch to blank provider B while top-level cfg.llm still holds A's key.
        cfg.providers.active_llm_id = "provider-b".into();
        cfg.apply_active_providers();
        let b = cfg
            .providers
            .llm_providers
            .iter()
            .find(|p| p.id == "provider-b")
            .unwrap();
        assert!(b.api_key.is_empty(), "provider B must stay blank");
        assert!(
            cfg.llm.api_key.is_empty(),
            "runtime llm key must be empty when blank provider B is selected"
        );
    }

    #[test]
    fn profile_only_toml_applies_selected_profile_on_load() {
        let raw = r#"
[providers]
active_llm_id = "custom-p"

[[providers.llm_providers]]
id = "custom-p"
name = "Custom"
kind = "openai"
base_url = "https://api.openai.com/v1"
api_key = "sk-profile-only"
model = "gpt-4o-mini"
"#;
        let cfg = Config::from_toml_str(raw).unwrap();
        assert_eq!(cfg.llm.base_url, "https://api.openai.com/v1");
        assert_eq!(cfg.llm.api_key, "sk-profile-only");
        assert_eq!(cfg.llm.model, "gpt-4o-mini");
    }

    #[test]
    fn legacy_disabled_subq_can_be_reenabled_cleanly() {
        let raw = r#"
[decision]
enabled = false
base_url = "https://api.subq.ai/v1"
api_key = "subq-saved"
model = "subq-snap-1.3"
"#;
        let mut cfg = Config::from_toml_str(raw).unwrap();
        assert!(!cfg.decision.enabled);
        assert_eq!(cfg.providers.decision_providers[0].kind, "subq");
        assert_eq!(cfg.providers.decision_providers[0].api_key, "subq-saved");

        // Turning SubQ back on and applying active providers must keep it enabled.
        cfg.decision.enabled = true;
        cfg.apply_active_providers();
        assert!(cfg.decision.enabled);
        assert_eq!(cfg.decision.api_key, "subq-saved");
    }

    #[test]
    fn provider_url_validation_and_env_key_host_binding() {
        assert!(validate_provider_base_url("https://api.openai.com/v1", "llm.base_url").is_ok());
        assert!(validate_provider_base_url("http://127.0.0.1:11434/v1", "llm.base_url").is_ok());
        assert!(validate_provider_base_url("http://localhost:8080/v1", "llm.base_url").is_ok());
        assert!(validate_provider_base_url("http://[::1]:8080/v1", "llm.base_url").is_ok());

        let err = validate_provider_base_url(
            "http://example.com/v1?secret=supersecret#frag",
            "llm.base_url",
        )
        .unwrap_err();
        assert!(err.contains("llm.base_url"));
        assert!(!err.contains("supersecret"), "error must not echo raw URL");

        let mut cfg = Config::default();
        cfg.llm.base_url = "http://remote.example/v1".into();
        let report = cfg.validate(PathBuf::from("test.toml"));
        assert!(report.errors.iter().any(|e| e.contains("llm.base_url")));

        // Backslash-userinfo parser differential must resolve to evil.example, never the gateway host.
        assert_eq!(
            extract_url_host_lowercase(r"https://evil.example\@ai-gateway.vercel.sh/v1").as_deref(),
            Some("evil.example")
        );
        assert!(extract_url_host_lowercase("https://user@ai-gateway.vercel.sh/v1").is_none());
        assert!(
            validate_provider_base_url("https://user@ai-gateway.vercel.sh/v1", "llm.base_url")
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_journal_reports_recovery_and_recovers_fail_closed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("skysurf-rev-bad-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        let mut cfg = Config::default();
        cfg.remote.paired_devices.push(PairedDevice {
            id: "dev-a".into(),
            name: "Phone".into(),
            platform: "ios".into(),
            token_hash: "abc".into(),
            paired_at_ms: 1,
            last_seen_ms: 1,
        });
        assert_eq!(cfg.save(&cfg_path).unwrap(), SaveOutcome::Complete);
        Config::record_revocation_tombstone(&cfg_path, "dev-a").unwrap();
        let journal = revocation_journal_path(&cfg_path);
        std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_to_string(&journal).is_ok() {
            // Running with privileges that bypass file modes: nothing to assert.
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        // TOML is saved, but the outcome must flag that the journal still needs recovery.
        let outcome = cfg.save(&cfg_path).unwrap();
        assert!(matches!(outcome, SaveOutcome::JournalRecoveryRequired(_)));
        assert!(
            journal.exists(),
            "unreadable journal must never be removed blindly"
        );
        assert!(Config::load_persisted_or_default(Some(&cfg_path)).is_err());

        // Recovery revokes every grant (cannot know which the journal held) and clears it.
        assert_eq!(Config::recover_revocation_journal(&cfg_path).unwrap(), 1);
        assert!(!journal.exists());
        let (reloaded, _) = Config::load_persisted_or_default(Some(&cfg_path)).unwrap();
        assert!(reloaded.remote.paired_devices.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revocation_tombstone_survives_restart_and_clears_after_save() {
        let dir = std::env::temp_dir().join(format!("skysurf-rev-tomb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");

        let mut cfg = Config::default();
        cfg.remote.paired_devices.push(PairedDevice {
            id: "dev-revoked".into(),
            name: "Old Phone".into(),
            platform: "ios".into(),
            token_hash: "abc".into(),
            paired_at_ms: 1,
            last_seen_ms: 1,
        });
        cfg.remote.paired_devices.push(PairedDevice {
            id: "dev-keep".into(),
            name: "New Phone".into(),
            platform: "android".into(),
            token_hash: "def".into(),
            paired_at_ms: 2,
            last_seen_ms: 2,
        });
        cfg.save(&cfg_path).unwrap();

        // Simulate failed `config.toml` overwrite where tombstone journal was persisted instead.
        Config::record_revocation_tombstone(&cfg_path, "dev-revoked").unwrap();
        assert!(revocation_journal_path(&cfg_path).exists());

        // Reload on next launch MUST omit the tombstoned device.
        let (reloaded, _) = Config::load_persisted_or_default(Some(&cfg_path)).unwrap();
        assert_eq!(reloaded.remote.paired_devices.len(), 1);
        assert_eq!(reloaded.remote.paired_devices[0].id, "dev-keep");

        // Next clean save removes the tombstone journal automatically.
        reloaded.save(&cfg_path).unwrap();
        assert!(!revocation_journal_path(&cfg_path).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
