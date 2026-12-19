use crate::actions::{Annotation, MouseButton, RiskLevel};
use crate::types::{AgentMode, BarPosition};
use serde::{Deserialize, Serialize};

/// Visual phase of the floating Skysurf HUD status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HudPhase {
    #[default]
    Hidden,
    Listening,
    Routing,
    Thinking,
    Acting,
    Confirming,
    TextInput,
    Paused,
    Done,
    Error,
}

/// System tray visual state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TrayState {
    #[default]
    Idle,
    Listening,
    Acting,
    Confirming,
    Error,
}

/// Active or recent tool call rendered inside the HUD bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallBadge {
    pub icon: String,
    pub label: String,
    pub tier: String,
    pub elapsed_ms: Option<u64>,
    pub ok: Option<bool>,
}

/// Pending high-risk action confirmation shown inline in the HUD bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfirmPrompt {
    pub id: String,
    /// Monotonic numeric identity carried by HUD click hit-regions. A click resolves a
    /// confirmation only when its input time is not earlier than the render that installed
    /// the hit regions, so a click made while an earlier prompt was visible is discarded.
    #[serde(default)]
    pub prompt_id: u64,
    pub summary: String,
    pub reason: String,
    pub risk: RiskLevel,
}

/// Animated Skysurf agent cursor state on the full-screen transparent overlay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CursorVisualState {
    pub visible: bool,
    /// Current rendered cursor position in normalized 0..1000 space.
    pub x: f32,
    pub y: f32,
    /// Interpolation origin (0..1000).
    pub from_x: f32,
    pub from_y: f32,
    /// Interpolation target (0..1000).
    pub target_x: f32,
    pub target_y: f32,
    pub move_started_ms: u64,
    pub move_duration_ms: u64,
    /// Optional pill tag rendered next to the agent cursor (e.g. `Clicking "Settings"`).
    pub action_tag: Option<String>,
}

impl Default for CursorVisualState {
    fn default() -> Self {
        Self {
            visible: false,
            x: 500.0,
            y: 500.0,
            from_x: 500.0,
            from_y: 500.0,
            target_x: 500.0,
            target_y: 500.0,
            move_started_ms: 0,
            move_duration_ms: 170,
            action_tag: None,
        }
    }
}

/// Expanding click ripple ring animation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClickRipple {
    pub x: f32,
    pub y: f32,
    pub button: MouseButton,
    pub double_click: bool,
    pub created_at_ms: u64,
    pub duration_ms: u64,
}

/// Drag motion arc visualization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DragTrail {
    pub from_x: f32,
    pub from_y: f32,
    pub to_x: f32,
    pub to_y: f32,
    pub created_at_ms: u64,
    pub duration_ms: u64,
}

/// Complete live HUD pill state rendered by `skysurf-ui`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HudState {
    pub phase: HudPhase,
    pub mode: AgentMode,
    pub position: BarPosition,
    /// Primary headline text shown in the pill (live transcript, current action, done summary, etc.).
    pub headline: String,
    /// Secondary subtitle / status detail (e.g., "SubQ Snap · 94ms", "Step 2/16 · DeepSeek V4.1 Flash").
    pub subtitle: Option<String>,
    /// Current step index & maximum steps.
    pub step: u32,
    pub max_steps: u32,
    /// Active tool call badge if executing.
    pub active_tool: Option<ToolCallBadge>,
    /// Rolling audio energy bars (0.0..=1.0, up to 16 bars) for the live voice waveform.
    pub audio_levels: Vec<f32>,
    /// Text buffer when typing directly in the unified composer bar.
    pub text_input: String,
    /// True when the composer text field is focused for typing (clears status placeholder on input).
    pub text_focused: bool,
    /// True when the microphone is muted via the bar's mute toggle.
    pub mic_muted: bool,
    /// Currently hovered interactive HUD control (UI-local visual feedback).
    #[serde(default, skip_serializing)]
    pub hovered: Option<HudHitAction>,
    /// Pending confirmation prompt when in `HudPhase::Confirming`.
    pub confirm: Option<ConfirmPrompt>,
    /// Monotonic state revision assigned by the engine so delayed HUD publishes cannot
    /// overwrite newer snapshots on the native shell.
    #[serde(default)]
    pub revision: u64,
    /// Monotonic animation time in milliseconds.
    pub tick_ms: u64,
    /// Total elapsed task time in milliseconds.
    pub task_elapsed_ms: u64,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            phase: HudPhase::Hidden,
            mode: AgentMode::Drive,
            position: BarPosition::Top,
            headline: String::new(),
            subtitle: None,
            step: 0,
            max_steps: 16,
            active_tool: None,
            audio_levels: vec![0.08; 12],
            text_input: String::new(),
            text_focused: false,
            mic_muted: false,
            hovered: None,
            confirm: None,
            revision: 0,
            tick_ms: 0,
            task_elapsed_ms: 0,
        }
    }
}

impl HudState {
    pub fn tray_state(&self) -> TrayState {
        match self.phase {
            HudPhase::Hidden | HudPhase::Done | HudPhase::Paused => TrayState::Idle,
            HudPhase::Listening | HudPhase::TextInput => TrayState::Listening,
            HudPhase::Routing | HudPhase::Thinking | HudPhase::Acting => TrayState::Acting,
            HudPhase::Confirming => TrayState::Confirming,
            HudPhase::Error => TrayState::Error,
        }
    }
}

/// Combined state for the full-screen transparent overlay (cursor + ripples + annotations).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OverlayState {
    pub cursor: CursorVisualState,
    pub ripples: Vec<ClickRipple>,
    pub drag_trails: Vec<DragTrail>,
    pub annotations: Vec<Annotation>,
    pub tick_ms: u64,
}

/// Interactive button hit targets inside the floating HUD pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HudHitAction {
    Stop,
    PauseOrResume,
    /// Carries the exact `ConfirmPrompt::prompt_id` shown when the user clicked Allow.
    AllowConfirm(u64),
    /// Carries the exact `ConfirmPrompt::prompt_id` shown when the user clicked Cancel.
    DenyConfirm(u64),
    CycleMode,
    /// Click the composer text area to focus typing immediately.
    OpenTextInput,
    /// Click the right-side Send (↑) button to submit typed text.
    SubmitTextInput,
    /// Click the microphone button to mute/unmute (or start voice if idle).
    ToggleMicMute,
    Dismiss,
}
