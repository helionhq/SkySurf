use parking_lot::Mutex;
use skysurf_core::{AgentMode, BarPosition, Config, HudHitAction};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;

/// Keystrokes captured by the HUD pill while it is in `HudPhase::TextInput`.
#[derive(Debug, Clone)]
pub enum TextKeyEvent {
    Char(char),
    Backspace,
    Submit,
    Escape,
}

/// Snapshot of the persisted field values that Quick Settings loaded when it opened, used
/// inside the coordinator's commit lock to detect concurrent edits to the same field.
#[derive(Debug, Clone, Default)]
pub struct QuickSettingsBaseline {
    pub active_llm_id: String,
    pub active_decision_id: String,
    pub llm_api_key: String,
    pub llm_model: String,
    pub llm_reasoning_effort: String,
    pub voice_api_key: String,
    pub decision_api_key: String,
    pub decision_enabled: bool,
    pub voice_hotkey: String,
    pub text_hotkey: String,
    pub bar_position: BarPosition,
    pub mode: AgentMode,
}

impl QuickSettingsBaseline {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            active_llm_id: cfg.providers.active_llm_id.clone(),
            active_decision_id: cfg.providers.active_decision_id.clone(),
            llm_api_key: cfg.llm.api_key.clone(),
            llm_model: cfg.llm.model.clone(),
            llm_reasoning_effort: cfg.llm.reasoning_effort.clone(),
            voice_api_key: cfg.voice.api_key.clone(),
            decision_api_key: cfg.decision.api_key.clone(),
            decision_enabled: cfg.decision.enabled,
            voice_hotkey: cfg.hotkeys.voice_toggle.clone(),
            text_hotkey: cfg.hotkeys.text_input.clone(),
            bar_position: cfg.hud.bar_position,
            mode: cfg.general.mode,
        }
    }
}

/// Shared one-shot reply slot carrying the coordinator's commit result back to Quick Settings.
pub type QuickSettingsReply = Arc<Mutex<Option<SyncSender<std::result::Result<(), String>>>>>;

/// Only the fields explicitly edited by the user in the native Win32 Quick Settings dialog.
/// Routed to the application coordinator so all configuration persistence flows through a single
/// serialized writer (never competing with Control Center saves, pairing, or revocation).
#[derive(Debug, Clone, Default)]
pub struct QuickSettingsPatch {
    pub baseline: QuickSettingsBaseline,
    pub llm_api_key: Option<String>,
    pub llm_model: Option<String>,
    pub llm_reasoning_effort: Option<String>,
    pub voice_api_key: Option<String>,
    pub decision_api_key: Option<String>,
    pub decision_enabled: Option<bool>,
    pub voice_hotkey: Option<String>,
    pub text_hotkey: Option<String>,
    pub bar_position: Option<BarPosition>,
    pub mode: Option<AgentMode>,
    /// Optional reply channel so the Quick Settings dialog stays open until the coordinator
    /// confirms the save committed or returns an error to display with the draft intact.
    pub reply: Option<QuickSettingsReply>,
}

impl QuickSettingsPatch {
    /// Sends the commit outcome back to the Quick Settings dialog if it is awaiting confirmation.
    pub fn respond(&self, res: std::result::Result<(), String>) {
        if let Some(slot) = &self.reply {
            if let Some(tx) = slot.lock().take() {
                let _ = tx.send(res);
            }
        }
    }
}

/// Events emitted by the native shell (hotkeys, HUD clicks, tray menu, settings window).
#[derive(Debug, Clone)]
pub enum ShellEvent {
    ToggleVoiceHotkey,
    TextInputHotkey,
    EmergencyStop,
    HudHit(HudHitAction),
    TextInputKey(TextKeyEvent),
    TraySetMode(AgentMode),
    TraySetBarPosition(BarPosition),
    TrayClearAnnotations,
    TrayOpenApp,
    TrayOpenSettings,
    TrayOpenLogs,
    TrayToggleStartup(bool),
    TrayQuit,
    QuickSettingsSubmitted(Box<QuickSettingsPatch>),
}
