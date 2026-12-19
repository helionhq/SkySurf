use skysurf_core::{AgentMode, BarPosition, HudHitAction};

/// Keystrokes captured by the HUD pill while it is in `HudPhase::TextInput`.
#[derive(Debug, Clone)]
pub enum TextKeyEvent {
    Char(char),
    Backspace,
    Submit,
    Escape,
}

/// Only the fields explicitly edited by the user in the native Win32 Quick Settings dialog.
/// Routed to the application coordinator so all configuration persistence flows through a single
/// serialized writer (never competing with Control Center saves, pairing, or revocation).
#[derive(Debug, Clone, Default)]
pub struct QuickSettingsPatch {
    pub base_active_llm_id: String,
    pub base_active_decision_id: String,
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
