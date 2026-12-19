use skysurf_core::{AgentMode, BarPosition, Config, HudHitAction};

/// Keystrokes captured by the HUD pill while it is in `HudPhase::TextInput`.
#[derive(Debug, Clone)]
pub enum TextKeyEvent {
    Char(char),
    Backspace,
    Submit,
    Escape,
}

/// Events emitted by the native shell (hotkeys, HUD clicks, tray menu, settings window).
// `ConfigUpdated` carries the full config by value (contract); events are rare, so the larger
// enum size is irrelevant.
#[allow(clippy::large_enum_variant)]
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
    ConfigUpdated(Config),
}
