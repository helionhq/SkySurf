use crate::prompts::{build_quick_answer_prompt, build_system_prompt};
use crate::router::{route_utterance, RoutePlan};
use crate::safety::{
    evaluate_action_safety_with_launch, is_shell_interpreter_app, LaunchResolution,
};
use crate::session::AgentSession;
use anyhow::{anyhow, Result};
use parking_lot::{Mutex, RwLock};
use serde_json::json;
use skysurf_ai::{
    all_tool_definitions, guide_tool_definitions, ChatMessage, ContentPart, ExperientialClient,
    SubqClient, VoiceEvent,
};
use skysurf_core::{
    now_epoch_ms, signature_diff, ActionOutcome, AgentAction, AgentMode, Annotation, BarPosition,
    Config, ConfirmPrompt, DesktopSnapshot, HudHitAction, HudPhase, HudState, PlatformBackend,
    ScreenFrame, ToolCallBadge, UiElement, WindowInfo,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

/// Outcome of executing a single user voice or text command.
#[derive(Debug, Clone)]
pub struct TaskResult {
    pub completed: bool,
    pub cancelled: bool,
    pub summary: String,
    pub steps_taken: u32,
    pub tier_used: String,
    pub elapsed_ms: u64,
}

struct PendingConfirm {
    prompt_id: u64,
    owner_run_id: u64,
    tx: oneshot::Sender<bool>,
}

struct ActiveRun {
    run_id: u64,
    owner_device_id: Option<String>,
    cancel: CancellationToken,
    action_cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    resume_notify: Arc<Notify>,
    barge_in_queue: Arc<Mutex<Vec<String>>>,
}

struct AdmittedDeviceRun {
    run_id: u64,
    device_id: String,
    cancel: CancellationToken,
    action_cancel: Arc<AtomicBool>,
    resume_notify: Arc<Notify>,
}

/// Synchronized run lifecycle + native action admission state.
/// Keeping active-run ownership, in-flight action count, and stop-completion HUD restore under
/// one lock guarantees Stop can never report `stopped: true` before a newly admitted backend call.
#[derive(Default)]
struct RunState {
    active: Option<ActiveRun>,
    admitted_device_runs: Vec<AdmittedDeviceRun>,
    in_flight_actions: usize,
    pending_stop_restore: Option<(u64, bool)>,
    /// Monotonic sequence bumped whenever in-flight action state or Stop transitions occur,
    /// allowing clients to discard stale pre-Stop status/SSE samples.
    action_state_seq: u64,
}

/// Immutable config + provider-client revision swapped atomically so a command never mixes
/// capture/safety settings from one revision with AI clients from another.
struct EngineRevision {
    config: Config,
    llm: Option<Arc<ExperientialClient>>,
    subq: Option<Arc<SubqClient>>,
}

impl EngineRevision {
    fn from_config(config: Config) -> Self {
        let llm = build_llm_client(&config);
        let subq = build_subq_client(&config);
        Self { config, llm, subq }
    }
}

enum ConfirmResult {
    Allowed,
    Denied,
    NonInteractive(String),
}

/// Returns why an `OpenApp` must be blocked up front under `safety.allow_shell_tool = false`,
/// judging the requested name and the FIRST platform-resolved candidate (which every launch
/// attempts; fail closed when it is unresolvable). Later fallback candidates are only attempted
/// if earlier ones fail, so the platform applies the same policy to each of them at the moment
/// a launch actually reaches it.
fn open_app_shell_block_reason(
    name_or_path: &str,
    candidates: &[Option<String>],
    cfg: &Config,
) -> Option<String> {
    if cfg.safety.allow_shell_tool {
        return None;
    }
    if is_shell_interpreter_app(name_or_path) {
        return Some(format!(
            "launching shell/interpreter `{name_or_path}` is disabled (safety.allow_shell_tool = false)"
        ));
    }
    match candidates.first()? {
        None => Some(format!(
            "the launch target of `{name_or_path}` could not be verified while shell/interpreter launches are disabled (safety.allow_shell_tool = false)"
        )),
        Some(t) if is_shell_interpreter_app(t) => Some(format!(
            "`{name_or_path}` resolves to shell/interpreter `{t}`, which is disabled (safety.allow_shell_tool = false)"
        )),
        Some(_) => None,
    }
}

/// Waits while `paused` is true, registering for `resume_notify` BEFORE rechecking `paused`
/// so a concurrent `notify_waiters()` from Resume can never be lost. Returns `true` if cancelled.
async fn wait_while_paused(
    paused: &AtomicBool,
    resume_notify: &Notify,
    cancel: &CancellationToken,
) -> bool {
    while paused.load(Ordering::SeqCst) {
        let notified = resume_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !paused.load(Ordering::SeqCst) {
            return false;
        }
        tokio::select! {
            _ = cancel.cancelled() => return true,
            _ = notified => {}
        }
    }
    false
}

/// Core orchestrator wiring Tier-0 Local Fast Path, Tier-1 SubQ Snap 1.3,
/// Tier-2 DeepSeek V4.1 Flash (Vercel AI Gateway / OpenAI-compatible), AssemblyAI v3 voice events,
/// safety confirmations, visual HUD updates, and desktop platform execution.
///
/// Lock order (never invert): `run_state` -> `pending_confirm` -> `hud`.
pub struct AgentEngine {
    backend: Arc<dyn PlatformBackend>,
    revision: RwLock<Arc<EngineRevision>>,
    hud: Mutex<HudState>,
    run_state: Mutex<RunState>,
    /// Serializes desktop execution so a replacement run never drives alongside a cancelling run.
    run_serial: tokio::sync::Mutex<()>,
    pending_confirm: Mutex<Option<PendingConfirm>>,
    next_run_id: AtomicU64,
    next_prompt_id: AtomicU64,
    /// False in headless one-shot CLI mode (`--run`) where no interactive confirmation UI exists.
    interactive: AtomicBool,
    /// Operator-imposed mode ceiling (CLI `--guide` / `--dry-run`): when set, any run that would
    /// otherwise execute in `Drive` (global mode OR a per-run/remote override) runs in this mode.
    mode_ceiling: Mutex<Option<AgentMode>>,
    last_dispatched_voice_turn: Mutex<Option<u64>>,
    started_instant: Instant,
}

impl AgentEngine {
    pub fn new(backend: Arc<dyn PlatformBackend>, config: Config) -> Self {
        let initial_hud = HudState {
            phase: HudPhase::Hidden,
            mode: config.general.mode,
            position: config.hud.bar_position,
            max_steps: config.general.max_steps,
            ..HudState::default()
        };
        let rev = Arc::new(EngineRevision::from_config(config));
        Self {
            backend,
            revision: RwLock::new(rev),
            hud: Mutex::new(initial_hud),
            run_state: Mutex::new(RunState::default()),
            run_serial: tokio::sync::Mutex::new(()),
            pending_confirm: Mutex::new(None),
            next_run_id: AtomicU64::new(0),
            next_prompt_id: AtomicU64::new(0),
            interactive: AtomicBool::new(true),
            mode_ceiling: Mutex::new(None),
            last_dispatched_voice_turn: Mutex::new(None),
            started_instant: Instant::now(),
        }
    }

    /// Configures whether interactive confirmation prompts are available (set `false` in `--run`).
    pub fn set_interactive(&self, interactive: bool) {
        self.interactive.store(interactive, Ordering::Release);
    }

    /// Imposes a non-input mode ceiling (`Guide` or `DryRun`) for the whole process lifetime, so
    /// neither the configured mode nor a per-run override (e.g. a paired device requesting
    /// `Drive`) can reach native input. `Drive` / `None` clears the ceiling.
    pub fn set_mode_ceiling(&self, ceiling: Option<AgentMode>) {
        *self.mode_ceiling.lock() = ceiling.filter(|m| *m != AgentMode::Drive);
    }

    /// Applies the operator mode ceiling to a requested run mode.
    fn clamp_to_mode_ceiling(&self, requested: AgentMode) -> AgentMode {
        match *self.mode_ceiling.lock() {
            Some(ceiling) if requested == AgentMode::Drive => ceiling,
            _ => requested,
        }
    }

    /// True if a native OS action is still unwinding on the backend.
    pub fn has_in_flight_action(&self) -> bool {
        self.run_state.lock().in_flight_actions > 0
    }

    /// Atomically returns `(in_flight, action_state_seq)` so HTTP status/SSE snapshots can be
    /// ordered strictly against `POST /api/v1/stop` responses.
    pub fn action_state_snapshot(&self) -> (bool, u64) {
        let rs = self.run_state.lock();
        (rs.in_flight_actions > 0, rs.action_state_seq)
    }

    /// Atomically publishes `runtime_cfg` (with `device_id` removed) BEFORE acquiring `run_state`
    /// to cancel all admitted/active runs for `device_id`. Combined with checking live device
    /// membership under `run_state` during command admission, a revoked device can neither
    /// continue an existing run nor admit a new one after revocation.
    /// The live runtime mode is preserved atomically (see [`Self::update_config_preserving_mode`]).
    pub fn revoke_device(&self, device_id: &str, runtime_cfg: Config) -> bool {
        self.update_config_preserving_mode(runtime_cfg);
        self.cancel_runs_for_device(device_id)
    }

    pub fn config_snapshot(&self) -> Config {
        self.revision.read().config.clone()
    }

    pub fn update_config(&self, config: Config) {
        self.install_config(config, false);
    }

    /// Publishes `config` while keeping the CURRENT live `general.mode`, read and applied under
    /// the same revision write lock so a concurrent `set_mode` (tray, CLI override, explicit
    /// Control Center selection) can never be overwritten by a stale snapshot.
    pub fn update_config_preserving_mode(&self, config: Config) {
        self.install_config(config, true);
    }

    fn install_config(&self, config: Config, preserve_live_mode: bool) {
        let position = config.hud.bar_position;
        let max_steps = config.general.max_steps;
        let mut next_rev = EngineRevision::from_config(config);
        let mode = {
            let mut w = self.revision.write();
            if preserve_live_mode {
                next_rev.config.general.mode = w.config.general.mode;
            }
            let mode = next_rev.config.general.mode;
            *w = Arc::new(next_rev);
            mode
        };
        {
            let mut h = self.hud.lock();
            h.mode = mode;
            h.position = position;
            h.max_steps = max_steps;
        }
        self.push_hud();
    }

    pub fn set_mode(&self, mode: AgentMode) {
        {
            let mut w = self.revision.write();
            let mut next_cfg = w.config.clone();
            next_cfg.general.mode = mode;
            *w = Arc::new(EngineRevision {
                config: next_cfg,
                llm: w.llm.clone(),
                subq: w.subq.clone(),
            });
        }
        {
            let mut h = self.hud.lock();
            h.mode = mode;
        }
        self.push_hud();
    }

    pub fn cycle_mode(&self) -> AgentMode {
        let next = self.revision.read().config.general.mode.next();
        self.set_mode(next);
        next
    }

    pub fn set_bar_position(&self, pos: BarPosition) {
        {
            let mut w = self.revision.write();
            let mut next_cfg = w.config.clone();
            next_cfg.hud.bar_position = pos;
            *w = Arc::new(EngineRevision {
                config: next_cfg,
                llm: w.llm.clone(),
                subq: w.subq.clone(),
            });
        }
        {
            let mut h = self.hud.lock();
            h.position = pos;
        }
        self.push_hud();
    }

    pub fn current_hud_state(&self) -> HudState {
        self.hud.lock().clone()
    }

    pub fn is_busy(&self) -> bool {
        self.run_state.lock().active.is_some()
    }

    pub fn is_hud_visible(&self) -> bool {
        self.hud.lock().phase != HudPhase::Hidden
    }

    pub fn is_text_input_open(&self) -> bool {
        let h = self.hud.lock();
        h.phase == HudPhase::TextInput || h.text_focused
    }

    pub fn is_mic_muted(&self) -> bool {
        self.hud.lock().mic_muted
    }

    pub fn set_mic_muted(&self, muted: bool) {
        self.set_hud(|h| {
            h.mic_muted = muted;
            if muted {
                h.audio_levels = vec![0.06; 12];
            }
        });
    }

    pub fn toggle_mic_muted(&self) -> bool {
        let next = !self.is_mic_muted();
        self.set_mic_muted(next);
        next
    }

    pub fn is_confirming(&self) -> bool {
        self.pending_confirm.lock().is_some()
    }

    /// Cancels all active and queued desktop runs admitted for `device_id` when that paired
    /// device is revoked, preventing previously admitted remote commands from starting or
    /// continuing after revocation. Returns `true` if a native action is still unwinding.
    pub fn cancel_runs_for_device(&self, device_id: &str) -> bool {
        let (cancelled_active, still_in_flight, hud_snap) = {
            let mut rs = self.run_state.lock();
            for entry in &rs.admitted_device_runs {
                if entry.device_id == device_id {
                    entry.action_cancel.store(true, Ordering::Release);
                    entry.cancel.cancel();
                    entry.resume_notify.notify_waiters();
                }
            }
            let active_matches = rs
                .active
                .as_ref()
                .is_some_and(|r| r.owner_device_id.as_deref() == Some(device_id));
            if !active_matches {
                return rs.in_flight_actions > 0;
            }
            let stopped_run = rs.active.take();
            let stopped_run_id = stopped_run.as_ref().map(|r| r.run_id).unwrap_or(0);
            if let Some(run) = stopped_run {
                run.action_cancel.store(true, Ordering::Release);
                run.cancel.cancel();
                run.resume_notify.notify_waiters();
            }
            {
                let mut pc = self.pending_confirm.lock();
                if pc
                    .as_ref()
                    .is_some_and(|p| p.owner_run_id == stopped_run_id)
                {
                    if let Some(pending) = pc.take() {
                        let _ = pending.tx.send(false);
                    }
                }
            }
            let in_flight = rs.in_flight_actions > 0;
            rs.action_state_seq = rs.action_state_seq.wrapping_add(1);
            if in_flight {
                rs.pending_stop_restore = Some((stopped_run_id, false));
            }
            let snap = {
                let mut h = self.hud.lock();
                h.active_tool = None;
                h.confirm = None;
                if h.phase != HudPhase::Hidden {
                    h.phase = HudPhase::Done;
                    h.headline = if in_flight {
                        "Stopping revoked device action...".to_string()
                    } else {
                        "Stopped (device revoked)".to_string()
                    };
                    h.subtitle = None;
                }
                h.revision = h.revision.wrapping_add(1).max(1);
                h.tick_ms = self.started_instant.elapsed().as_millis() as u64;
                h.clone()
            };
            (true, in_flight, Some(snap))
        };
        if cancelled_active {
            self.backend.hide_agent_cursor();
            if let Some(snap) = hud_snap {
                self.backend.update_hud(snap);
            }
        }
        still_in_flight
    }

    /// Interrupts ONLY the currently running task and returns the bar cleanly to ready/idle
    /// (with the `×` close button next to the mic). Does NOT hide/close the bar.
    /// Synchronized with native action admission so it can never report `stopped: true` while
    /// a newly admitted backend call is about to launch.
    /// Returns `(still_in_flight, action_state_seq)`.
    pub fn interrupt_task_with_seq(&self, keep_listening: bool) -> (bool, u64) {
        self.interrupt_task_for_owner_with_seq(keep_listening, None)
            .expect("local interrupt cannot fail device authorization")
    }

    /// Same as `interrupt_task_with_seq`, but when `owner_device_id` is `Some(dev_id)`, verifies
    /// paired-device membership INSIDE `run_state` (linearized with `revoke_device`) before
    /// interrupting the active run so a revoked device cannot interrupt successor work.
    /// Returns `None` if `owner_device_id` has been revoked.
    pub fn interrupt_task_for_owner_with_seq(
        &self,
        keep_listening: bool,
        owner_device_id: Option<&str>,
    ) -> Option<(bool, u64)> {
        info!(keep_listening, "Interrupting active task");
        let (still_in_flight, seq, hud_snap) = {
            let mut rs = self.run_state.lock();
            if let Some(dev_id) = owner_device_id {
                let authorized = self
                    .revision
                    .read()
                    .config
                    .remote
                    .paired_devices
                    .iter()
                    .any(|d| d.id == dev_id);
                if !authorized {
                    return None;
                }
            }
            let stopped_run = rs.active.take();
            let stopped_run_id = stopped_run.as_ref().map(|r| r.run_id).unwrap_or(0);
            if let Some(run) = stopped_run {
                run.action_cancel.store(true, Ordering::Release);
                run.cancel.cancel();
                run.resume_notify.notify_waiters();
            }
            // Cancel pending confirmation only while holding `run_state` so a replacement run
            // cannot interleave and have its prompt erased.
            {
                let mut pc = self.pending_confirm.lock();
                if let Some(pending) = pc.take() {
                    let _ = pending.tx.send(false);
                }
            }
            let in_flight = rs.in_flight_actions > 0;
            rs.action_state_seq = rs.action_state_seq.wrapping_add(1);
            let seq = rs.action_state_seq;
            if in_flight {
                rs.pending_stop_restore = Some((stopped_run_id, keep_listening));
            } else {
                rs.pending_stop_restore = None;
            }
            let snap = {
                let mut h = self.hud.lock();
                h.active_tool = None;
                h.confirm = None;
                if in_flight {
                    h.phase = HudPhase::Done;
                    h.headline = "Stopping active action...".to_string();
                    h.subtitle = None;
                } else if keep_listening && !h.mic_muted {
                    h.phase = HudPhase::Listening;
                    h.headline = "Listening...".to_string();
                    h.subtitle = None;
                } else {
                    h.phase = HudPhase::Done;
                    h.headline = "Stopped".to_string();
                    h.subtitle = None;
                }
                h.revision = h.revision.wrapping_add(1).max(1);
                h.tick_ms = self.started_instant.elapsed().as_millis() as u64;
                h.clone()
            };
            (in_flight, seq, snap)
        };
        self.backend.hide_agent_cursor();
        self.backend.update_hud(hud_snap);
        Some((still_in_flight, seq))
    }

    pub fn interrupt_task(&self, keep_listening: bool) -> bool {
        self.interrupt_task_with_seq(keep_listening).0
    }

    /// Immediately cancels any active task, denies pending confirmations, hides the visual cursor,
    /// and leaves the bar open in idle state (showing the close `×` button).
    /// Returns `true` if an in-flight native action is still unwinding after cancellation.
    pub fn emergency_stop(&self) -> bool {
        self.interrupt_task_with_seq(false).0
    }

    /// Same as `emergency_stop`, also checking optional paired-device membership atomically
    /// under `run_state` and returning `Some((in_flight, action_state_seq))`, or `None` if revoked.
    pub fn emergency_stop_for_owner(&self, owner_device_id: Option<&str>) -> Option<(bool, u64)> {
        self.interrupt_task_for_owner_with_seq(false, owner_device_id)
    }

    /// Shows the HUD bar in Listening state ready for real-time voice capture.
    pub fn begin_listening(&self) {
        *self.last_dispatched_voice_turn.lock() = None;
        self.set_hud(|h| {
            h.phase = HudPhase::Listening;
            h.headline = "Listening...".to_string();
            h.subtitle = None;
            h.active_tool = None;
            h.confirm = None;
            h.mic_muted = false;
            h.audio_levels = vec![0.08; 12];
        });
    }

    /// Pushes a live microphone RMS energy sample (`0.0..=1.0`) into the HUD waveform.
    pub fn push_audio_level(&self, rms: f32) {
        let clamped = rms.clamp(0.04, 1.0);
        let mut should_push = false;
        {
            let mut h = self.hud.lock();
            if h.phase == HudPhase::Listening {
                if h.audio_levels.len() >= 12 {
                    h.audio_levels.remove(0);
                }
                h.audio_levels.push(clamped);
                h.tick_ms = self.started_instant.elapsed().as_millis() as u64;
                should_push = true;
            }
        }
        if should_push {
            self.push_hud();
        }
    }

    /// Processes an incoming AssemblyAI v3 Streaming event using the session's negotiated
    /// `format_turns` setting.
    /// Returns `Some(utterance)` when a deduplicated final user command is ready to execute.
    pub fn handle_voice_event(
        &self,
        event: VoiceEvent,
        session_format_turns: bool,
    ) -> Option<String> {
        match event {
            VoiceEvent::SessionStarted { session_id } => {
                debug!(%session_id, "AssemblyAI v3 voice session started");
                None
            }
            VoiceEvent::SpeechStarted => {
                if self.is_mic_muted() {
                    return None;
                }
                let barge_in = self.revision.read().config.voice.barge_in;
                let busy = self.is_busy();
                let text_open = self.is_text_input_open();
                if barge_in && busy {
                    self.set_hud(|h| {
                        if h.phase != HudPhase::Confirming {
                            h.subtitle = Some("Hearing you, speak to redirect...".to_string());
                        }
                    });
                } else if !busy && !text_open {
                    // Wake cleanly from Done/Error back into active Listening as the user speaks again
                    self.set_hud(|h| {
                        if matches!(h.phase, HudPhase::Done | HudPhase::Error) {
                            h.phase = HudPhase::Listening;
                            h.headline = "Listening...".to_string();
                        }
                    });
                }
                None
            }
            VoiceEvent::PartialTranscript { text, .. } => {
                if !text.trim().is_empty() && !self.is_mic_muted() {
                    // Read busy state BEFORE acquiring `hud` lock to preserve strict lock order.
                    let busy = self.is_busy();
                    self.set_hud(|h| {
                        if matches!(
                            h.phase,
                            HudPhase::Listening | HudPhase::Done | HudPhase::Error
                        ) && !h.text_focused
                        {
                            h.phase = HudPhase::Listening;
                            h.headline = text.clone();
                        } else if busy && h.phase != HudPhase::Confirming {
                            h.subtitle = Some(format!("Hearing: \"{text}\""));
                        }
                    });
                }
                None
            }
            VoiceEvent::FinalTranscript {
                text,
                formatted,
                turn_order,
                ..
            } => {
                // Reject delayed transcripts arriving for pre-mute audio while muted.
                if self.is_mic_muted() {
                    return None;
                }
                let clean = text.trim();
                if clean.is_empty() {
                    return None;
                }

                // AssemblyAI v3 with format_turns=true emits both unformatted and formatted
                // end_of_turn frames for the same turn_order. Use the session's negotiated flag.
                if session_format_turns && !formatted {
                    self.set_hud(|h| {
                        if h.phase == HudPhase::Listening && !h.text_focused {
                            h.headline = clean.to_string();
                        }
                    });
                    return None;
                }

                {
                    let mut last = self.last_dispatched_voice_turn.lock();
                    if *last == Some(turn_order) {
                        return None;
                    }
                    *last = Some(turn_order);
                }

                // Check for vocal confirmation when a safety prompt is open
                // When a safety confirmation prompt is on screen, allow spoken denial/cancellation
                // (fail-closed) but NEVER approve via delayed speech, so a finalized utterance from
                // an earlier turn cannot approve a displaced confirmation prompt. Explicit click on
                // the visible Allow button (bound to prompt_id + click timestamp) is required.
                if self.is_confirming() {
                    let lower = clean.to_ascii_lowercase();
                    if matches!(
                        lower.trim_end_matches(['.', '!', '?', ',']),
                        "no" | "cancel" | "stop" | "deny" | "abort" | "don't"
                    ) || matches!(
                        crate::fast_path::try_match_fast_path(clean),
                        Some(crate::fast_path::FastPathMatch::Cancel)
                    ) {
                        self.resolve_confirmation(false);
                    }
                    return None;
                }

                // If already executing a task and barge-in is active, use the exact same
                // cancellation parser as the fast path before queuing a live redirect!
                let barge_in = self.revision.read().config.voice.barge_in;
                let should_stop = {
                    let rs = self.run_state.lock();
                    if let Some(run) = rs.active.as_ref() {
                        if matches!(
                            crate::fast_path::try_match_fast_path(clean),
                            Some(crate::fast_path::FastPathMatch::Cancel)
                        ) {
                            true
                        } else if barge_in {
                            info!(redirect = clean, "Queued live voice barge-in redirect");
                            run.barge_in_queue.lock().push(clean.to_string());
                            return None;
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if should_stop {
                    self.emergency_stop();
                    return None;
                }

                Some(clean.to_string())
            }
            VoiceEvent::Error { message } => {
                warn!(%message, "AssemblyAI voice stream error");
                if self.is_confirming() {
                    // Preserve Allow/Cancel buttons while a safety prompt is pending.
                    self.set_hud(|h| {
                        if h.phase == HudPhase::Confirming {
                            h.subtitle = Some(format!("Voice disconnected ({message})"));
                        }
                    });
                } else {
                    self.show_error(format!("Voice error: {message}"));
                }
                None
            }
            VoiceEvent::Terminated => {
                let is_listening = self.hud.lock().phase == HudPhase::Listening;
                if is_listening {
                    self.hide_hud();
                }
                None
            }
        }
    }

    /// Focuses the unified bar's composer text input so the user can type immediately.
    /// Does not steal focus or hide a pending safety confirmation prompt.
    pub fn open_text_input(&self) {
        self.set_hud(|h| {
            if h.phase == HudPhase::Confirming {
                return;
            }
            h.text_focused = true;
            if matches!(h.phase, HudPhase::Hidden | HudPhase::Done | HudPhase::Error) {
                h.phase = HudPhase::TextInput;
                h.headline.clear();
                h.subtitle = None;
                h.active_tool = None;
                h.confirm = None;
            }
        });
    }

    pub fn push_text_char(&self, ch: char) {
        self.set_hud(|h| {
            if (h.phase == HudPhase::TextInput || h.text_focused)
                && !ch.is_control()
                && h.text_input.len() < 400
            {
                h.text_input.push(ch);
            }
        });
    }

    pub fn pop_text_char(&self) {
        self.set_hud(|h| {
            if h.phase == HudPhase::TextInput || h.text_focused {
                h.text_input.pop();
            }
        });
    }

    /// Submits the current text input buffer and returns the command text if non-empty.
    pub fn take_text_input(&self) -> Option<String> {
        let mut h = self.hud.lock();
        if h.phase != HudPhase::TextInput && !h.text_focused {
            return None;
        }
        let text = h.text_input.trim().to_string();
        h.text_input.clear();
        h.text_focused = false;
        if text.is_empty() {
            if h.phase == HudPhase::TextInput {
                h.phase = HudPhase::Hidden;
            }
            drop(h);
            self.push_hud();
            None
        } else {
            drop(h);
            self.push_hud();
            Some(text)
        }
    }

    /// Blurs inline text focus (or hides the bar if it was opened purely for typing).
    pub fn cancel_text_input(&self) {
        let mut h = self.hud.lock();
        h.text_input.clear();
        h.text_focused = false;
        if h.phase == HudPhase::TextInput {
            h.phase = HudPhase::Hidden;
        }
        drop(h);
        self.push_hud();
    }

    pub fn hide_hud(&self) {
        self.set_hud(|h| {
            h.phase = HudPhase::Hidden;
            h.text_input.clear();
            h.text_focused = false;
            h.active_tool = None;
            h.confirm = None;
        });
    }

    pub fn show_error(&self, msg: impl Into<String>) {
        let msg = msg.into();
        self.set_hud(|h| {
            h.phase = HudPhase::Error;
            h.headline = msg;
            h.subtitle = Some("Click × or press Esc to dismiss".to_string());
            h.active_tool = None;
            h.confirm = None;
        });
    }

    /// Resolves the active confirmation prompt. When `expected_prompt_id` is `Some(id)`,
    /// only resolves if that exact prompt is still active (preventing a late click from
    /// approving a replacement confirmation prompt).
    pub fn resolve_confirmation_for(&self, expected_prompt_id: Option<u64>, allow: bool) -> bool {
        let mut slot = self.pending_confirm.lock();
        let matches = match (slot.as_ref(), expected_prompt_id) {
            (Some(p), Some(id)) => p.prompt_id == id,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if !matches {
            return false;
        }
        if let Some(pending) = slot.take() {
            let _ = pending.tx.send(allow);
            return true;
        }
        false
    }

    pub fn resolve_confirmation(&self, allow: bool) {
        let _ = self.resolve_confirmation_for(None, allow);
    }

    /// Handles clicks on interactive buttons inside the floating HUD bar.
    pub fn handle_hud_hit(&self, hit: HudHitAction) {
        match hit {
            HudHitAction::Stop => {
                self.emergency_stop();
            }
            HudHitAction::PauseOrResume => {
                // Release `run_state` lock BEFORE calling `set_hud` to prevent lock-order deadlock.
                let toggled = {
                    let rs = self.run_state.lock();
                    rs.active.as_ref().map(|run| {
                        let was_paused = run.paused.fetch_xor(true, Ordering::SeqCst);
                        if was_paused {
                            run.resume_notify.notify_waiters();
                        }
                        was_paused
                    })
                };
                if let Some(was_paused) = toggled {
                    if was_paused {
                        self.set_hud(|h| {
                            h.phase = HudPhase::Acting;
                            h.subtitle = Some("Resumed".to_string());
                        });
                    } else {
                        self.set_hud(|h| {
                            h.phase = HudPhase::Paused;
                            h.headline = "Paused".to_string();
                            h.subtitle = Some("Click Resume or Stop".to_string());
                        });
                    }
                }
            }
            HudHitAction::AllowConfirm(prompt_id) => {
                let _ = self.resolve_confirmation_for(Some(prompt_id), true);
            }
            HudHitAction::DenyConfirm(prompt_id) => {
                let _ = self.resolve_confirmation_for(Some(prompt_id), false);
            }
            HudHitAction::CycleMode => {
                let _ = self.cycle_mode();
            }
            HudHitAction::OpenTextInput => {
                self.open_text_input();
            }
            HudHitAction::SubmitTextInput | HudHitAction::ToggleMicMute => {
                // Handled at the app coordinator level where voice & task spawning live.
            }
            HudHitAction::Dismiss => self.hide_hud(),
        }
    }

    /// Executes a user command through the full 3-Tier Hybrid Brain using the current global mode.
    pub async fn execute_command(&self, utterance: String) -> Result<TaskResult> {
        self.execute_command_for_owner(utterance, None, None).await
    }

    /// Executes a user command with an optional per-run `mode_override` (used by remote/companion
    /// requests so a single command's mode never mutates desktop-wide configuration).
    pub async fn execute_command_with_mode(
        &self,
        utterance: String,
        mode_override: Option<AgentMode>,
    ) -> Result<TaskResult> {
        self.execute_command_for_owner(utterance, mode_override, None)
            .await
    }

    /// Executes a user command tagged with an optional `owner_device_id` so revoking a paired
    /// device immediately cancels any queued or active command submitted by that device.
    pub async fn execute_command_for_owner(
        &self,
        utterance: String,
        mode_override: Option<AgentMode>,
        owner_device_id: Option<String>,
    ) -> Result<TaskResult> {
        let utterance = utterance.trim().to_string();
        if utterance.is_empty() {
            self.hide_hud();
            return Ok(TaskResult {
                completed: true,
                cancelled: false,
                summary: String::new(),
                steps_taken: 0,
                tier_used: "none".to_string(),
                elapsed_ms: 0,
            });
        }

        let run_id = self.next_run_id.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = CancellationToken::new();
        let action_cancel = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let barge_in_queue = Arc::new(Mutex::new(Vec::<String>::new()));

        // Atomically verify paired-device membership (ordered strictly with `revoke_device`),
        // replace any prior run, cancel it, and deny ONLY the displaced run's own pending
        // confirmation under fixed lock order: `run_state` -> `pending_confirm` -> `hud`.
        {
            let mut rs = self.run_state.lock();
            if let Some(ref dev_id) = owner_device_id {
                let authorized = self
                    .revision
                    .read()
                    .config
                    .remote
                    .paired_devices
                    .iter()
                    .any(|d| d.id == *dev_id);
                if !authorized {
                    return Err(anyhow!("Device access revoked"));
                }
                rs.admitted_device_runs.push(AdmittedDeviceRun {
                    run_id,
                    device_id: dev_id.clone(),
                    cancel: cancel.clone(),
                    action_cancel: action_cancel.clone(),
                    resume_notify: resume_notify.clone(),
                });
            }
            rs.pending_stop_restore = None;
            let replaced_prev = rs.active.replace(ActiveRun {
                run_id,
                owner_device_id: owner_device_id.clone(),
                cancel: cancel.clone(),
                action_cancel: action_cancel.clone(),
                paused: paused.clone(),
                resume_notify: resume_notify.clone(),
                barge_in_queue: barge_in_queue.clone(),
            });
            if let Some(prev) = replaced_prev {
                prev.action_cancel.store(true, Ordering::Release);
                prev.cancel.cancel();
                prev.resume_notify.notify_waiters();
                let mut pc = self.pending_confirm.lock();
                if pc.as_ref().is_some_and(|p| p.owner_run_id == prev.run_id) {
                    if let Some(pending) = pc.take() {
                        let _ = pending.tx.send(false);
                    }
                }
            }
        }

        struct DeviceRunCleanup<'a> {
            run_state: &'a Mutex<RunState>,
            run_id: u64,
        }
        impl Drop for DeviceRunCleanup<'_> {
            fn drop(&mut self) {
                self.run_state
                    .lock()
                    .admitted_device_runs
                    .retain(|e| e.run_id != self.run_id);
            }
        }
        let _dev_cleanup = DeviceRunCleanup {
            run_state: &self.run_state,
            run_id,
        };

        // Wait for any cancelling prior run to exit desktop execution before this run starts.
        let _serial_guard = tokio::select! {
            _ = cancel.cancelled() => {
                return Ok(TaskResult {
                    completed: false,
                    cancelled: true,
                    summary: "Superseded or cancelled".to_string(),
                    steps_taken: 0,
                    tier_used: "cancelled".to_string(),
                    elapsed_ms: 0,
                });
            }
            guard = self.run_serial.lock() => guard
        };

        if cancel.is_cancelled() {
            return Ok(TaskResult {
                completed: false,
                cancelled: true,
                summary: "Cancelled".to_string(),
                steps_taken: 0,
                tier_used: "cancelled".to_string(),
                elapsed_ms: 0,
            });
        }

        // Wire this run's action-level cancellation flag and reset cached monitor/pointer context.
        self.backend.reset_coord_context();
        self.backend.set_action_cancel(Some(action_cancel.clone()));

        let task_started = Instant::now();
        let result = self
            .run_command_inner(
                run_id,
                &utterance,
                mode_override,
                task_started,
                cancel.clone(),
                paused,
                resume_notify,
                barge_in_queue,
            )
            .await;

        self.backend.set_action_cancel(None);

        // Only clear `active` if it is still THIS run (a newer run or Stop may have taken it).
        let was_replaced = {
            let mut rs = self.run_state.lock();
            match rs.active.as_ref() {
                Some(r) if r.run_id == run_id => {
                    rs.active = None;
                    false
                }
                _ => true,
            }
        };
        if was_replaced {
            return result;
        }
        self.backend.hide_agent_cursor();

        // Stay open in idle state (with the `×` close button next to the mic) so Skysurf
        // never shuts itself down after completing one command.
        match &result {
            Ok(res) => {
                self.set_hud(|h| {
                    if h.phase != HudPhase::Hidden {
                        h.phase = HudPhase::Done;
                        h.headline = res.summary.clone();
                        h.subtitle = None;
                        h.active_tool = None;
                        h.confirm = None;
                        h.task_elapsed_ms = res.elapsed_ms;
                    }
                });
            }
            Err(err) => {
                error!(error = %err, "Skysurf command execution failed");
                if self.is_hud_visible() {
                    self.show_error(format!("{err}"));
                }
            }
        }

        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_command_inner(
        &self,
        run_id: u64,
        utterance: &str,
        mode_override: Option<AgentMode>,
        task_started: Instant,
        cancel: CancellationToken,
        paused: Arc<AtomicBool>,
        resume_notify: Arc<Notify>,
        barge_in_queue: Arc<Mutex<Vec<String>>>,
    ) -> Result<TaskResult> {
        // Capture ONE atomic revision of config + AI clients so settings and provider clients
        // always agree throughout this run.
        let rev = self.revision.read().clone();
        let cfg = &rev.config;
        let llm_snapshot = rev.llm.as_deref();
        let subq_snapshot = rev.subq.as_deref();
        let active_mode = self.clamp_to_mode_ceiling(mode_override.unwrap_or(cfg.general.mode));

        self.set_hud(|h| {
            h.phase = HudPhase::Routing;
            h.headline = utterance.to_string();
            h.subtitle = Some(if cfg.has_subq_key() {
                "Routing · SubQ Snap 1.3".to_string()
            } else {
                "Routing...".to_string()
            });
            h.step = 0;
            h.max_steps = cfg.general.max_steps;
            h.active_tool = None;
            h.confirm = None;
            h.task_elapsed_ms = 0;
        });

        let active_win = self.backend.active_window();
        let active_win_title = active_win.as_ref().map(|w| w.title.as_str());
        let open_window_titles: Vec<String> = self
            .backend
            .list_windows()
            .into_iter()
            .take(10)
            .map(|w| format!("{} [{}]", w.title, w.process_name))
            .collect();

        let plan = tokio::select! {
            _ = cancel.cancelled() => {
                return Ok(TaskResult {
                    completed: false,
                    cancelled: true,
                    summary: "Stopped".to_string(),
                    steps_taken: 0,
                    tier_used: "cancelled".to_string(),
                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                });
            }
            p = route_utterance(
                utterance,
                active_mode,
                active_win_title,
                &open_window_titles,
                cfg,
                subq_snapshot,
            ) => p
        };

        match plan {
            RoutePlan::Cancel => Ok(TaskResult {
                completed: true,
                cancelled: true,
                summary: "Cancelled".to_string(),
                steps_taken: 0,
                tier_used: "Fast local".to_string(),
                elapsed_ms: task_started.elapsed().as_millis() as u64,
            }),

            RoutePlan::InstantAction {
                action,
                summary,
                tier_label,
                ..
            } => {
                let stopped = || TaskResult {
                    completed: false,
                    cancelled: true,
                    summary: "Stopped".to_string(),
                    steps_taken: 0,
                    tier_used: tier_label.to_string(),
                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                };
                let launch_targets = match &action {
                    AgentAction::OpenApp { name_or_path, .. } => {
                        // Cancellation-aware: Stop must not wait on (possibly slow) shortcut
                        // resolution while this run holds run serialization.
                        let resolved = tokio::select! {
                            _ = cancel.cancelled() => return Ok(stopped()),
                            r = self.backend.resolve_app_targets(name_or_path) => r,
                        };
                        if let Some(msg) = open_app_shell_block_reason(name_or_path, &resolved, cfg)
                        {
                            return Err(anyhow!("{msg}"));
                        }
                        Some(resolved)
                    }
                    _ => None,
                };
                let launch = match &launch_targets {
                    Some(resolved) => LaunchResolution::Candidates(resolved),
                    None => LaunchResolution::RequestedNameOnly,
                };
                // Publish Acting only while this run still owns the active slot.
                if !self.set_hud_if_owner(run_id, &cancel, |h| {
                    h.phase = HudPhase::Acting;
                    h.step = 1;
                    h.headline = action.hud_label();
                    h.subtitle = Some(format!("⚡ {tier_label}"));
                    h.active_tool = Some(ToolCallBadge {
                        icon: action.icon_kind().to_string(),
                        label: action.hud_label(),
                        tier: tier_label.to_string(),
                        elapsed_ms: None,
                        ok: None,
                    });
                }) {
                    return Ok(stopped());
                }

                let verdict = tokio::select! {
                    _ = cancel.cancelled() => {
                        return Ok(TaskResult {
                            completed: false,
                            cancelled: true,
                            summary: "Stopped".to_string(),
                            steps_taken: 0,
                            tier_used: tier_label.to_string(),
                            elapsed_ms: task_started.elapsed().as_millis() as u64,
                        });
                    }
                    v = evaluate_action_safety_with_launch(
                        utterance,
                        &action,
                        None,
                        &[],
                        active_win.as_ref(),
                        cfg,
                        subq_snapshot,
                        launch,
                    ) => v
                };
                if verdict.require_confirmation {
                    match self
                        .request_user_confirmation(
                            run_id,
                            &action,
                            &verdict.reason,
                            verdict.risk_level,
                            &cancel,
                        )
                        .await
                    {
                        ConfirmResult::Allowed => {}
                        ConfirmResult::Denied => {
                            return Ok(TaskResult {
                                completed: false,
                                cancelled: true,
                                summary: "Action cancelled by user".to_string(),
                                steps_taken: 0,
                                tier_used: tier_label.to_string(),
                                elapsed_ms: task_started.elapsed().as_millis() as u64,
                            });
                        }
                        ConfirmResult::NonInteractive(msg) => {
                            return Err(anyhow!("{msg}"));
                        }
                    }
                }

                let outcome = self
                    .execute_single_action(
                        run_id,
                        &cancel,
                        &action,
                        active_mode,
                        cfg,
                        launch_targets.as_deref(),
                    )
                    .await;
                if cancel.is_cancelled() && !outcome.ok {
                    return Ok(TaskResult {
                        completed: false,
                        cancelled: true,
                        summary: "Stopped".to_string(),
                        steps_taken: 0,
                        tier_used: tier_label.to_string(),
                        elapsed_ms: task_started.elapsed().as_millis() as u64,
                    });
                }
                let elapsed_ms = task_started.elapsed().as_millis() as u64;
                if outcome.ok {
                    Ok(TaskResult {
                        completed: true,
                        cancelled: false,
                        summary,
                        steps_taken: 1,
                        tier_used: tier_label.to_string(),
                        elapsed_ms,
                    })
                } else {
                    Err(anyhow!("{}", outcome.message))
                }
            }

            RoutePlan::AgentLoop {
                effective_mode,
                needs_screenshot,
                needs_ui_tree,
                quick_answer_only,
                route_label,
                ..
            } => {
                let llm = llm_snapshot.ok_or_else(|| {
                    anyhow!("Missing LLM API key. Open Skysurf App or set AI_GATEWAY_API_KEY.")
                })?;

                if quick_answer_only {
                    return self
                        .run_quick_answer(
                            utterance,
                            needs_screenshot,
                            cfg,
                            llm,
                            &route_label,
                            task_started,
                            &cancel,
                        )
                        .await;
                }

                self.run_vision_agent_loop(
                    run_id,
                    utterance,
                    effective_mode,
                    needs_screenshot,
                    needs_ui_tree,
                    &route_label,
                    cfg,
                    llm,
                    subq_snapshot,
                    task_started,
                    cancel,
                    paused,
                    resume_notify,
                    barge_in_queue,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_quick_answer(
        &self,
        utterance: &str,
        needs_screenshot: bool,
        cfg: &Config,
        llm: &ExperientialClient,
        route_label: &str,
        task_started: Instant,
        cancel: &CancellationToken,
    ) -> Result<TaskResult> {
        self.set_hud(|h| {
            h.phase = HudPhase::Thinking;
            h.headline = utterance.to_string();
            h.subtitle = Some(format!("{route_label} · {}", cfg.llm.model));
        });

        let mut parts = vec![ContentPart::text(utterance.to_string())];
        if needs_screenshot {
            if let Ok(frame) = self
                .backend
                .capture_screen(
                    cfg.llm.screenshot_max_dim,
                    cfg.llm.screenshot_jpeg_quality,
                    None,
                )
                .await
            {
                parts.push(ContentPart::from_frame(&frame, Some("auto")));
            }
        }

        let messages = vec![
            ChatMessage::system(build_quick_answer_prompt()),
            ChatMessage::user_multimodal(parts),
        ];

        let resp = tokio::select! {
            _ = cancel.cancelled() => {
                return Ok(TaskResult {
                    completed: false,
                    cancelled: true,
                    summary: "Stopped".to_string(),
                    steps_taken: 0,
                    tier_used: "cancelled".to_string(),
                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                });
            }
            r = llm.complete(&messages, &[], false) => r?
        };

        let answer = resp
            .content
            .unwrap_or_else(|| "Done".to_string())
            .trim()
            .to_string();

        Ok(TaskResult {
            completed: true,
            cancelled: false,
            summary: answer,
            steps_taken: 1,
            tier_used: resp.model_used,
            elapsed_ms: task_started.elapsed().as_millis() as u64,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_vision_agent_loop(
        &self,
        run_id: u64,
        utterance: &str,
        effective_mode: AgentMode,
        initial_needs_screenshot: bool,
        initial_needs_ui_tree: bool,
        route_label: &str,
        cfg: &Config,
        llm: &ExperientialClient,
        subq: Option<&SubqClient>,
        task_started: Instant,
        cancel: CancellationToken,
        paused: Arc<std::sync::atomic::AtomicBool>,
        resume_notify: Arc<Notify>,
        barge_in_queue: Arc<Mutex<Vec<String>>>,
    ) -> Result<TaskResult> {
        let tools = match effective_mode {
            AgentMode::Guide => guide_tool_definitions(),
            AgentMode::Drive | AgentMode::DryRun => {
                all_tool_definitions(cfg.safety.allow_shell_tool)
            }
        };
        let system_prompt = build_system_prompt(effective_mode, cfg.safety.allow_shell_tool);
        let mut session = AgentSession::new(system_prompt);

        let (initial_snapshot, _) = self
            .capture_desktop_snapshot(
                cfg,
                initial_needs_screenshot,
                initial_needs_ui_tree,
                None,
                &cancel,
            )
            .await;
        let mut settle_prev_frame = initial_snapshot.frame.clone();
        let mut safety_frame = initial_snapshot.frame.clone();
        let mut observed_monitor_bounds = initial_snapshot.monitor.bounds;
        let mut last_ui_elements: Vec<UiElement> = initial_snapshot.ui_elements.clone();
        let mut last_active_window: Option<WindowInfo> = initial_snapshot.active_window.clone();
        session.push_initial_turn(utterance, &initial_snapshot);

        let max_steps = cfg.general.max_steps.max(1);
        let mut steps_taken = 0u32;
        let mut model_used = cfg.llm.model.clone();
        let mut current_goal = utterance.to_string();

        for step in 1..=max_steps {
            if cancel.is_cancelled() {
                return Ok(TaskResult {
                    completed: false,
                    cancelled: true,
                    summary: "Stopped".to_string(),
                    steps_taken,
                    tier_used: model_used,
                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                });
            }

            // Respect pause state (either from HUD Pause button or physical user mouse override)
            if wait_while_paused(&paused, &resume_notify, &cancel).await {
                return Ok(TaskResult {
                    completed: false,
                    cancelled: true,
                    summary: "Stopped".to_string(),
                    steps_taken,
                    tier_used: model_used,
                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                });
            }

            // Drain any live voice barge-in redirects before planning and update active goal
            {
                let mut q = barge_in_queue.lock();
                for redirect in q.drain(..) {
                    current_goal = format!("{current_goal} (updated: {redirect})");
                    session.inject_user_barge_in(&redirect);
                }
            }

            self.set_hud(|h| {
                h.phase = HudPhase::Thinking;
                h.step = step;
                h.max_steps = max_steps;
                h.headline = if step == 1 {
                    utterance.to_string()
                } else {
                    format!("Planning step {step}...")
                };
                h.subtitle = Some(if step == 1 {
                    format!("{route_label} · {}", cfg.llm.model)
                } else {
                    format!("Step {step}/{max_steps} · {model_used}")
                });
                h.task_elapsed_ms = task_started.elapsed().as_millis() as u64;
            });

            let response = tokio::select! {
                _ = cancel.cancelled() => {
                    return Ok(TaskResult {
                        completed: false,
                        cancelled: true,
                        summary: "Stopped".to_string(),
                        steps_taken,
                        tier_used: model_used,
                        elapsed_ms: task_started.elapsed().as_millis() as u64,
                    });
                }
                res = llm.complete(session.messages(), &tools, true) => res?
            };

            model_used = response.model_used.clone();
            session.push_assistant_response(&response);

            // Check if a live voice redirect arrived while awaiting the model response.
            let redirects_after_llm: Vec<String> = barge_in_queue.lock().drain(..).collect();
            if !redirects_after_llm.is_empty() {
                for tc in &response.tool_calls {
                    session.push_tool_result(
                        &tc.id,
                        &tc.name,
                        json!({"ok": false, "skipped": true, "message": "Skipped: user provided a live redirect."}).to_string(),
                    );
                }
                for r in redirects_after_llm {
                    current_goal = format!("{current_goal} (updated: {r})");
                    session.inject_user_barge_in(&r);
                }
                continue;
            }

            // If model answered directly without tool calls, finish cleanly
            if response.tool_calls.is_empty() {
                let summary = response
                    .content
                    .unwrap_or_else(|| "Done".to_string())
                    .trim()
                    .to_string();
                return Ok(TaskResult {
                    completed: true,
                    cancelled: false,
                    summary: if summary.is_empty() {
                        "Completed".to_string()
                    } else {
                        summary
                    },
                    steps_taken: steps_taken.max(1),
                    tier_used: model_used,
                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                });
            }

            let mut need_refresh_screen = false;
            // Summary of the last action in this batch that actually EXECUTED successfully
            // (kept separate from the HUD's pending tool label so skipped/blocked calls are never
            // reported as completed).
            let mut last_action_summary = String::new();
            let mut redirected_mid_batch = false;
            // Set when an explicit full-monitor `read_screen` in this batch captured (and committed)
            // a DIFFERENT monitor than the one whose screenshot planned this batch's coordinates.
            let mut read_moved_monitor = false;
            // Retain EVERY explicit `read_screen` observation in call order and deliver them
            // after all tool results in this assistant turn (OpenAI tool-call protocol invariant).
            let mut pending_read_screen_obs: Vec<(DesktopSnapshot, Option<String>)> = Vec::new();
            const MAX_EXPLICIT_READS_PER_BATCH: usize = crate::session::MAX_ACTIVE_SCREENSHOTS;

            // Execute all parallel tool calls from this turn sequentially with live HUD telemetry
            for (tc_idx, tc) in response.tool_calls.iter().enumerate() {
                if cancel.is_cancelled() {
                    return Ok(TaskResult {
                        completed: false,
                        cancelled: true,
                        summary: "Stopped".to_string(),
                        steps_taken,
                        tier_used: model_used,
                        elapsed_ms: task_started.elapsed().as_millis() as u64,
                    });
                }

                // Check for pending redirects before dispatching each remaining action (including `done`).
                let pending_redirects: Vec<String> = barge_in_queue.lock().drain(..).collect();
                if !pending_redirects.is_empty() {
                    for rem in &response.tool_calls[tc_idx..] {
                        session.push_tool_result(
                            &rem.id,
                            &rem.name,
                            json!({"ok": false, "skipped": true, "message": "Skipped: user provided a live redirect."}).to_string(),
                        );
                    }
                    for r in pending_redirects {
                        current_goal = format!("{current_goal} (updated: {r})");
                        session.inject_user_barge_in(&r);
                    }
                    redirected_mid_batch = true;
                    break;
                }

                // Honor manual Pause between tool calls regardless of mouse override.
                if wait_while_paused(&paused, &resume_notify, &cancel).await {
                    return Ok(TaskResult {
                        completed: false,
                        cancelled: true,
                        summary: "Stopped while paused".to_string(),
                        steps_taken,
                        tier_used: model_used,
                        elapsed_ms: task_started.elapsed().as_millis() as u64,
                    });
                }

                // Check if the user physically moved the mouse while Skysurf was driving
                if effective_mode == AgentMode::Drive
                    && cfg.general.pause_on_user_mouse_override
                    && self.backend.take_user_mouse_override()
                {
                    paused.store(true, Ordering::SeqCst);
                    self.set_hud(|h| {
                        h.phase = HudPhase::Paused;
                        h.headline = "Paused · you took control".to_string();
                        h.subtitle = Some("Click Resume to continue or Stop to cancel".to_string());
                    });
                    if wait_while_paused(&paused, &resume_notify, &cancel).await {
                        return Ok(TaskResult {
                            completed: false,
                            cancelled: true,
                            summary: "Stopped after manual takeover".to_string(),
                            steps_taken,
                            tier_used: model_used,
                            elapsed_ms: task_started.elapsed().as_millis() as u64,
                        });
                    }
                    // Screen may have changed while user had control: mark remaining calls skipped and replan.
                    for rem in &response.tool_calls[tc_idx..] {
                        session.push_tool_result(
                            &rem.id,
                            &rem.name,
                            json!({
                                "ok": false,
                                "skipped": true,
                                "interrupted_by_user": true,
                                "message": "Skipped: user took control and then resumed; inspect the updated screen before acting."
                            })
                            .to_string(),
                        );
                    }
                    need_refresh_screen = true;
                    break;
                }

                let action = match tc.to_action() {
                    Ok(a) => a,
                    Err(e) => {
                        session.push_tool_result(
                            &tc.id,
                            &tc.name,
                            json!({"ok": false, "error": format!("Invalid tool args: {e}")})
                                .to_string(),
                        );
                        continue;
                    }
                };

                // Terminal `done` tool finishes immediately (only when no pending redirect exists)
                if let AgentAction::Done { summary } = &action {
                    session.push_tool_result(
                        &tc.id,
                        &tc.name,
                        json!({"ok": true, "summary": summary}).to_string(),
                    );
                    return Ok(TaskResult {
                        completed: true,
                        cancelled: false,
                        summary: summary.clone(),
                        steps_taken: steps_taken.max(1),
                        tier_used: model_used,
                        elapsed_ms: task_started.elapsed().as_millis() as u64,
                    });
                }

                // Enforce the exact advertised Guide tool set (including blocking GetClipboard)
                if effective_mode == AgentMode::Guide && !action.is_allowed_in_guide() {
                    session.push_tool_result(
                        &tc.id,
                        &tc.name,
                        json!({
                            "ok": false,
                            "error": "Blocked in GUIDE mode: only annotate, clear_annotations, read_screen, list_windows, move_mouse, wait, and done are permitted."
                        })
                        .to_string(),
                    );
                    continue;
                }

                // Enforce allow_shell_tool on shell/script interpreter launches via open_app too,
                // applied to the platform-RESOLVED target(s) (Start-menu shortcuts / aliases).
                let launch_targets = match &action {
                    AgentAction::OpenApp { name_or_path, .. } => {
                        let resolved = tokio::select! {
                            _ = cancel.cancelled() => {
                                return Ok(TaskResult {
                                    completed: false,
                                    cancelled: true,
                                    summary: "Stopped".to_string(),
                                    steps_taken,
                                    tier_used: model_used,
                                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                                });
                            }
                            r = self.backend.resolve_app_targets(name_or_path) => r,
                        };
                        if let Some(msg) = open_app_shell_block_reason(name_or_path, &resolved, cfg)
                        {
                            session.push_tool_result(
                                &tc.id,
                                &tc.name,
                                json!({"ok": false, "error": format!("Blocked: {msg}")})
                                    .to_string(),
                            );
                            continue;
                        }
                        Some(resolved)
                    }
                    _ => None,
                };

                // Update HUD live with EVERY tool call (without mutating desktop-wide mode), but
                // only while this run still owns the active slot.
                let label = action.hud_label();
                if !self.set_hud_if_owner(run_id, &cancel, |h| {
                    h.phase = HudPhase::Acting;
                    h.step = step;
                    h.headline = label.clone();
                    h.subtitle = Some(format!(
                        "Step {step}/{max_steps} · {}",
                        if effective_mode == AgentMode::DryRun {
                            "Dry Run preview"
                        } else {
                            &model_used
                        }
                    ));
                    h.active_tool = Some(ToolCallBadge {
                        icon: action.icon_kind().to_string(),
                        label: label.clone(),
                        tier: model_used.clone(),
                        elapsed_ms: None,
                        ok: None,
                    });
                    h.task_elapsed_ms = task_started.elapsed().as_millis() as u64;
                }) {
                    return Ok(TaskResult {
                        completed: false,
                        cancelled: true,
                        summary: "Stopped".to_string(),
                        steps_taken,
                        tier_used: model_used,
                        elapsed_ms: task_started.elapsed().as_millis() as u64,
                    });
                }

                // Handle `read_screen` directly so tool success/failure matches actual capture result.
                // Retain each successful explicit read in call order and defer injecting user
                // observation images until AFTER every tool result in this assistant turn.
                if let AgentAction::ReadScreen { region } = &action {
                    if pending_read_screen_obs.len() >= MAX_EXPLICIT_READS_PER_BATCH {
                        self.set_hud(|h| {
                            if let Some(badge) = &mut h.active_tool {
                                badge.elapsed_ms = Some(0);
                                badge.ok = Some(false);
                            }
                            h.task_elapsed_ms = task_started.elapsed().as_millis() as u64;
                        });
                        session.push_tool_result(
                            &tc.id,
                            &tc.name,
                            json!({
                                "ok": false,
                                "error": format!(
                                    "Screen read omitted: per-batch image budget ({MAX_EXPLICIT_READS_PER_BATCH}) reached; request this region in the next turn."
                                )
                            })
                            .to_string(),
                        );
                        continue;
                    }
                    let cap_started = Instant::now();
                    let (snap, actual_region) = self
                        .capture_desktop_snapshot(cfg, true, true, *region, &cancel)
                        .await;
                    let cap_ms = cap_started.elapsed().as_millis() as u64;
                    steps_taken += 1;
                    if snap.frame.is_some() {
                        // The read committed its source monitor as the live coordinate grid; if
                        // that differs from the monitor used to plan this batch, remaining
                        // coordinate actions must not run against the new grid.
                        if snap.monitor.bounds != observed_monitor_bounds {
                            read_moved_monitor = true;
                        }
                        settle_prev_frame = snap.frame.clone();
                        // Only full-screen captures represent the full target window for safety review.
                        if region.is_none() {
                            safety_frame = snap.frame.clone();
                        }
                        last_ui_elements = snap.ui_elements.clone();
                        last_active_window = snap.active_window.clone();
                        self.set_hud(|h| {
                            if let Some(badge) = &mut h.active_tool {
                                badge.elapsed_ms = Some(cap_ms);
                                badge.ok = Some(true);
                            }
                            h.task_elapsed_ms = task_started.elapsed().as_millis() as u64;
                        });
                        session.push_tool_result(
                            &tc.id,
                            &tc.name,
                            json!({
                                "ok": true,
                                "message": if region.is_some() { "Captured zoomed screen region" } else { "Captured screen" },
                                "elapsed_ms": cap_ms
                            })
                            .to_string(),
                        );
                        let note = actual_region.map(|[rx, ry, rw, rh]| {
                            format!(
                                "Zoomed crop of screen region x={rx:.0}, y={ry:.0}, w={rw:.0}, h={rh:.0} (all action and annotation coordinates remain on the 0..1000 full-monitor grid):"
                            )
                        });
                        pending_read_screen_obs.push((snap, note));
                    } else {
                        self.set_hud(|h| {
                            if let Some(badge) = &mut h.active_tool {
                                badge.elapsed_ms = Some(cap_ms);
                                badge.ok = Some(false);
                            }
                            h.task_elapsed_ms = task_started.elapsed().as_millis() as u64;
                        });
                        session.push_tool_result(
                            &tc.id,
                            &tc.name,
                            json!({
                                "ok": false,
                                "error": "Screen capture failed or display geometry changed before commit; image unavailable.",
                                "elapsed_ms": cap_ms
                            })
                            .to_string(),
                        );
                    }
                    continue;
                }

                // If an explicit read in this batch captured a different monitor, or a previous
                // action changed focus/window (`safety_frame.is_none()`) and the foreground window
                // moved to a DIFFERENT monitor than the one whose screenshot produced this batch's
                // coordinates, stop the batch before executing any coordinate-bearing action so
                // clicks/scrolls never land on the wrong screen. Already-delivered read results and
                // their images are preserved and attached during the replan refresh.
                let uses_coords = matches!(
                    action,
                    AgentAction::Click { .. }
                        | AgentAction::Drag { .. }
                        | AgentAction::MoveMouse { .. }
                        | AgentAction::Annotate { .. }
                        | AgentAction::Scroll { x: Some(_), .. }
                        | AgentAction::Scroll { y: Some(_), .. }
                );
                if uses_coords {
                    let monitor_changed = read_moved_monitor
                        || (safety_frame.is_none()
                            && self.backend.active_monitor().bounds != observed_monitor_bounds);
                    if monitor_changed {
                        self.set_hud(|h| {
                            if let Some(badge) = &mut h.active_tool {
                                badge.ok = Some(false);
                            }
                        });
                        for rem in &response.tool_calls[tc_idx..] {
                            session.push_tool_result(
                                &rem.id,
                                &rem.name,
                                json!({
                                    "ok": false,
                                    "skipped": true,
                                    "message": "Skipped: the active monitor changed since this batch was planned; inspect the updated screen before using coordinates."
                                })
                                .to_string(),
                            );
                        }
                        need_refresh_screen = true;
                        break;
                    }
                }

                // Safety checkpoint gate (Drive mode only, cancellation-aware)
                if effective_mode == AgentMode::Drive {
                    // If a previous action in this batch changed window/desktop state and
                    // invalidated `safety_frame`, refresh ONLY the visual screenshot for SubQ
                    // WITHOUT committing new monitor bounds (so pending batch coordinates keep
                    // their observed monitor). If capture reveals a different monitor on a
                    // coordinate action, stop the batch so the model replans on the new screen.
                    if safety_frame.is_none()
                        && cfg.safety.require_confirm_high_risk
                        && cfg.decision.safety_gate_enabled
                        && subq.is_some()
                        && action.mutates_desktop()
                    {
                        let fresh_res = tokio::select! {
                            _ = cancel.cancelled() => {
                                return Ok(TaskResult {
                                    completed: false,
                                    cancelled: true,
                                    summary: "Stopped".to_string(),
                                    steps_taken,
                                    tier_used: model_used,
                                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                                });
                            }
                            res = self.backend.capture_screen(
                                cfg.llm.screenshot_max_dim,
                                cfg.llm.screenshot_jpeg_quality,
                                None,
                            ) => res
                        };
                        if let Ok(fresh_frame) = fresh_res {
                            let fresh_mon = if fresh_frame.monitor_bounds.width > 0
                                && fresh_frame.monitor_bounds.height > 0
                            {
                                fresh_frame.monitor_bounds
                            } else {
                                self.backend.active_monitor().bounds
                            };
                            if uses_coords && fresh_mon != observed_monitor_bounds {
                                for rem in &response.tool_calls[tc_idx..] {
                                    session.push_tool_result(
                                        &rem.id,
                                        &rem.name,
                                        json!({
                                            "ok": false,
                                            "skipped": true,
                                            "message": "Skipped: foreground window moved to a different monitor; inspect the updated screen before using coordinates."
                                        })
                                        .to_string(),
                                    );
                                }
                                need_refresh_screen = true;
                                break;
                            }
                            safety_frame = Some(fresh_frame);
                            last_active_window = self.backend.active_window();
                        }
                    }
                    let shot_b64 = safety_frame.as_ref().map(ScreenFrame::to_base64);
                    let verdict = tokio::select! {
                        _ = cancel.cancelled() => {
                            return Ok(TaskResult {
                                completed: false,
                                cancelled: true,
                                summary: "Stopped".to_string(),
                                steps_taken,
                                tier_used: model_used,
                                elapsed_ms: task_started.elapsed().as_millis() as u64,
                            });
                        }
                        v = evaluate_action_safety_with_launch(
                            &current_goal,
                            &action,
                            shot_b64.as_deref(),
                            &last_ui_elements,
                            last_active_window.as_ref(),
                            cfg,
                            subq,
                            match &launch_targets {
                                Some(resolved) => LaunchResolution::Candidates(resolved),
                                None => LaunchResolution::RequestedNameOnly,
                            },
                        ) => v
                    };
                    if verdict.require_confirmation {
                        match self
                            .request_user_confirmation(
                                run_id,
                                &action,
                                &verdict.reason,
                                verdict.risk_level,
                                &cancel,
                            )
                            .await
                        {
                            ConfirmResult::Allowed => {}
                            ConfirmResult::Denied => {
                                session.push_tool_result(
                                    &tc.id,
                                    &tc.name,
                                    json!({"ok": false, "denied_by_user": true, "message": "User denied confirmation for this action."}).to_string(),
                                );
                                return Ok(TaskResult {
                                    completed: false,
                                    cancelled: true,
                                    summary: format!("Denied: {label}"),
                                    steps_taken,
                                    tier_used: model_used,
                                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                                });
                            }
                            ConfirmResult::NonInteractive(msg) => {
                                return Err(anyhow!("{msg}"));
                            }
                        }
                    }
                }

                let outcome = self
                    .execute_single_action(
                        run_id,
                        &cancel,
                        &action,
                        effective_mode,
                        cfg,
                        launch_targets.as_deref(),
                    )
                    .await;
                if cancel.is_cancelled() && !outcome.ok {
                    return Ok(TaskResult {
                        completed: false,
                        cancelled: true,
                        summary: "Stopped".to_string(),
                        steps_taken,
                        tier_used: model_used,
                        elapsed_ms: task_started.elapsed().as_millis() as u64,
                    });
                }
                steps_taken += 1;

                // If the action can change desktop layout or focus, invalidate cached UIA
                // targets AND the safety-review screenshot immediately so a later click in the
                // same batch cannot rely on stale UIA or visual evidence from the previous window
                // (while keeping `settle_prev_frame` intact for the post-action settle check).
                if action.mutates_desktop()
                    || matches!(
                        action,
                        AgentAction::FocusWindow { .. }
                            | AgentAction::OpenApp { .. }
                            | AgentAction::OpenUrl { .. }
                            | AgentAction::WindowControl { .. }
                            | AgentAction::PressKeys { .. }
                    )
                {
                    last_ui_elements.clear();
                    safety_frame = None;
                    last_active_window = self.backend.active_window();
                }

                // If the user physically grabbed the mouse mid-glide/click, pause cleanly instead of failing
                if !outcome.ok
                    && effective_mode == AgentMode::Drive
                    && cfg.general.pause_on_user_mouse_override
                    && self.backend.take_user_mouse_override()
                {
                    paused.store(true, Ordering::SeqCst);
                    self.set_hud(|h| {
                        h.phase = HudPhase::Paused;
                        h.headline = "Paused · you took control".to_string();
                        h.subtitle = Some("Click Resume to continue or Stop to cancel".to_string());
                    });
                    if wait_while_paused(&paused, &resume_notify, &cancel).await {
                        return Ok(TaskResult {
                            completed: false,
                            cancelled: true,
                            summary: "Stopped after manual takeover".to_string(),
                            steps_taken,
                            tier_used: model_used,
                            elapsed_ms: task_started.elapsed().as_millis() as u64,
                        });
                    }
                    session.push_tool_result(
                        &tc.id,
                        &tc.name,
                        json!({
                            "ok": false,
                            "interrupted_by_user": true,
                            "message": "User moved the mouse and then resumed; inspect the updated screen before acting."
                        })
                        .to_string(),
                    );
                    // Answer every remaining tool call in this assistant turn so the OpenAI
                    // tool-call/result contract remains valid when replanning after Resume.
                    for rem in &response.tool_calls[tc_idx + 1..] {
                        session.push_tool_result(
                            &rem.id,
                            &rem.name,
                            json!({
                                "ok": false,
                                "skipped": true,
                                "interrupted_by_user": true,
                                "message": "Skipped: earlier action interrupted by user mouse takeover."
                            })
                            .to_string(),
                        );
                    }
                    need_refresh_screen = true;
                    break;
                }

                if outcome.needs_refresh_screenshot {
                    need_refresh_screen = true;
                }
                if outcome.ok {
                    last_action_summary = label.clone();
                }

                // Update tool badge with completion latency
                self.set_hud(|h| {
                    if let Some(badge) = &mut h.active_tool {
                        badge.elapsed_ms = Some(outcome.elapsed_ms);
                        badge.ok = Some(outcome.ok);
                    }
                    h.task_elapsed_ms = task_started.elapsed().as_millis() as u64;
                });

                session.push_tool_result(
                    &tc.id,
                    &tc.name,
                    json!({
                        "ok": outcome.ok,
                        "message": outcome.message,
                        "data": outcome.data,
                        "elapsed_ms": outcome.elapsed_ms
                    })
                    .to_string(),
                );
            }

            if cancel.is_cancelled() {
                return Ok(TaskResult {
                    completed: false,
                    cancelled: true,
                    summary: "Stopped".to_string(),
                    steps_taken,
                    tier_used: model_used,
                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                });
            }

            // Refresh screen after mutating actions (with brief UI settle check) while keeping
            // any explicit `read_screen` captures from this batch intact in call order.
            if need_refresh_screen || redirected_mid_batch {
                if effective_mode == AgentMode::Drive {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            return Ok(TaskResult {
                                completed: false,
                                cancelled: true,
                                summary: "Stopped".to_string(),
                                steps_taken,
                                tier_used: model_used,
                                elapsed_ms: task_started.elapsed().as_millis() as u64,
                            });
                        }
                        _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                    }
                }
                let (mut snap, _) = self
                    .capture_desktop_snapshot(cfg, true, true, None, &cancel)
                    .await;

                // If screen hasn't visibly settled yet after an action in Drive mode, give it one brief 250ms retry
                if effective_mode == AgentMode::Drive && !cancel.is_cancelled() {
                    if let (Some(prev), Some(curr)) = (&settle_prev_frame, &snap.frame) {
                        if signature_diff(&prev.luma_signature, &curr.luma_signature) < 0.004 {
                            tokio::select! {
                                _ = cancel.cancelled() => {
                                    return Ok(TaskResult {
                                        completed: false,
                                        cancelled: true,
                                        summary: "Stopped".to_string(),
                                        steps_taken,
                                        tier_used: model_used,
                                        elapsed_ms: task_started.elapsed().as_millis() as u64,
                                    });
                                }
                                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                            }
                            let (retry_snap, _) = self
                                .capture_desktop_snapshot(cfg, true, true, None, &cancel)
                                .await;
                            snap = retry_snap;
                        }
                    }
                }

                // Optional fast SubQ Snap 1.3 visual completion verifier (saves a full LLM round-trip!)
                // Cancellation-aware and checks the CURRENT revised goal after any voice redirect.
                let mut late_redirects_during_verify: Vec<String> = Vec::new();
                if !redirected_mid_batch
                    && !cancel.is_cancelled()
                    && cfg.decision.verify_completion
                    && effective_mode == AgentMode::Drive
                    && step >= 2
                {
                    if let (Some(client), Some(frame)) = (subq, &snap.frame) {
                        let b64 = frame.to_base64();
                        let verified = tokio::select! {
                            _ = cancel.cancelled() => {
                                return Ok(TaskResult {
                                    completed: false,
                                    cancelled: true,
                                    summary: "Stopped".to_string(),
                                    steps_taken,
                                    tier_used: model_used,
                                    elapsed_ms: task_started.elapsed().as_millis() as u64,
                                });
                            }
                            res = client.verify_goal_completed(&current_goal, &last_action_summary, &b64) => res
                        };
                        if cancel.is_cancelled() {
                            return Ok(TaskResult {
                                completed: false,
                                cancelled: true,
                                summary: "Stopped".to_string(),
                                steps_taken,
                                tier_used: model_used,
                                elapsed_ms: task_started.elapsed().as_millis() as u64,
                            });
                        }
                        // Discard a positive verdict if the user redirected while awaiting SubQ.
                        late_redirects_during_verify = barge_in_queue.lock().drain(..).collect();
                        if late_redirects_during_verify.is_empty() {
                            if let Ok((done, prob, ms)) = verified {
                                debug!(done, prob, ms, "SubQ completion verification");
                                if done && prob >= 0.88 {
                                    let summary = if last_action_summary.is_empty() {
                                        format!("Done: {current_goal}")
                                    } else {
                                        format!("Done: {last_action_summary}")
                                    };
                                    return Ok(TaskResult {
                                        completed: true,
                                        cancelled: false,
                                        summary,
                                        steps_taken,
                                        tier_used: format!("{model_used} + SubQ"),
                                        elapsed_ms: task_started.elapsed().as_millis() as u64,
                                    });
                                }
                            }
                        }
                    }
                }

                settle_prev_frame = snap.frame.clone();
                safety_frame = snap.frame.clone();
                observed_monitor_bounds = snap.monitor.bounds;
                last_ui_elements = snap.ui_elements.clone();
                last_active_window = snap.active_window.clone();
                // Preserve any explicit `read_screen` crops from this batch before the automatic refresh.
                pending_read_screen_obs.push((snap, None));
                session.push_screen_observations(&pending_read_screen_obs);
                for r in late_redirects_during_verify {
                    current_goal = format!("{current_goal} (updated: {r})");
                    session.inject_user_barge_in(&r);
                }
            } else if !pending_read_screen_obs.is_empty() {
                // All tool results for this assistant turn have been pushed; now attach every
                // deferred `read_screen` visual observation in call order as a trailing user message.
                // The next batch plans from these reads, so its monitor guard must compare against
                // the monitor the latest read represents (this batch's guard already ran).
                if let Some((snap, _)) = pending_read_screen_obs.last() {
                    observed_monitor_bounds = snap.monitor.bounds;
                }
                session.push_screen_observations(&pending_read_screen_obs);
            }
        }

        Ok(TaskResult {
            completed: false,
            cancelled: false,
            summary: format!("Reached step limit ({max_steps}). Stop or refine request."),
            steps_taken,
            tier_used: model_used,
            elapsed_ms: task_started.elapsed().as_millis() as u64,
        })
    }

    async fn capture_desktop_snapshot(
        &self,
        cfg: &Config,
        capture_image: bool,
        capture_ui_tree: bool,
        region: Option<[f32; 4]>,
        cancel: &CancellationToken,
    ) -> (DesktopSnapshot, Option<[f32; 4]>) {
        let mut monitor = self.backend.active_monitor();
        let active_window = self.backend.active_window();
        let open_windows = self.backend.list_windows();
        let expected_hwnd = active_window.as_ref().map(|w| w.hwnd);

        if cancel.is_cancelled() {
            return (
                DesktopSnapshot {
                    active_window,
                    open_windows,
                    monitor,
                    frame: None,
                    ui_elements: Vec::new(),
                },
                region,
            );
        }

        let mut committed_monitor_bounds = monitor.bounds;
        let frame = if capture_image {
            let mut accepted: Option<ScreenFrame> = None;
            // Retry once if a concurrent display layout change rejected the coordinate commit.
            for attempt in 0..2 {
                if cancel.is_cancelled() {
                    break;
                }
                match self
                    .backend
                    .capture_screen(
                        cfg.llm.screenshot_max_dim,
                        cfg.llm.screenshot_jpeg_quality,
                        region,
                    )
                    .await
                {
                    Ok(f) => {
                        let source_mon =
                            if f.monitor_bounds.width > 0 && f.monitor_bounds.height > 0 {
                                f.monitor_bounds
                            } else {
                                monitor.bounds
                            };
                        if cancel.is_cancelled() {
                            break;
                        }
                        // Commit the accepted frame's ACTUAL source monitor full bounds (so a
                        // focus change between lookups never maps monitor B clicks onto monitor A)
                        // while atomically verifying the display epoch.
                        if self
                            .backend
                            .commit_capture_bounds_for_epoch(source_mon, f.display_epoch)
                        {
                            committed_monitor_bounds = source_mon;
                            monitor.bounds = source_mon;
                            accepted = Some(f);
                            break;
                        }
                        warn!(
                            attempt,
                            "Discarded screenshot whose coordinate context was rejected by display change"
                        );
                    }
                    Err(err) => {
                        warn!(error = %err, "Screen capture failed");
                        break;
                    }
                }
            }
            accepted
        } else {
            None
        };

        // Derive the actual normalized crop bounds from the returned frame's physical
        // `capture_bounds` vs `committed_monitor_bounds` (so crops expanded/shifted by minimum
        // pixel clamping match both the UI tree filter and the observation note).
        let actual_region = if region.is_some() {
            if let Some(f) = &frame {
                if committed_monitor_bounds.width > 0
                    && committed_monitor_bounds.height > 0
                    && f.capture_bounds != committed_monitor_bounds
                {
                    let rx = ((f.capture_bounds.x - committed_monitor_bounds.x) as f32
                        / committed_monitor_bounds.width as f32
                        * 1000.0)
                        .clamp(0.0, 1000.0);
                    let ry = ((f.capture_bounds.y - committed_monitor_bounds.y) as f32
                        / committed_monitor_bounds.height as f32
                        * 1000.0)
                        .clamp(0.0, 1000.0);
                    let rw = (f.capture_bounds.width as f32
                        / committed_monitor_bounds.width as f32
                        * 1000.0)
                        .clamp(0.0, 1000.0 - rx);
                    let rh = (f.capture_bounds.height as f32
                        / committed_monitor_bounds.height as f32
                        * 1000.0)
                        .clamp(0.0, 1000.0 - ry);
                    Some([rx, ry, rw, rh])
                } else {
                    region
                }
            } else {
                region
            }
        } else {
            None
        };

        // Always normalize UI elements on the 0..1000 full-monitor grid of the ACTUAL screenshot
        // monitor, scoping to `actual_region` when a zoomed crop was returned.
        let mut ui_elements = if capture_ui_tree && !cancel.is_cancelled() {
            self.backend
                .capture_ui_elements(committed_monitor_bounds, expected_hwnd)
                .await
        } else {
            Vec::new()
        };
        if let Some([rx, ry, rw, rh]) = actual_region {
            let rx2 = rx + rw;
            let ry2 = ry + rh;
            ui_elements.retain(|el| {
                let ex1 = el.norm_x as f32;
                let ey1 = el.norm_y as f32;
                let ex2 = ex1 + el.norm_w as f32;
                let ey2 = ey1 + el.norm_h as f32;
                ex2 >= rx && ex1 <= rx2 && ey2 >= ry && ey1 <= ry2
            });
        }

        (
            DesktopSnapshot {
                active_window,
                open_windows,
                monitor,
                frame,
                ui_elements,
            },
            actual_region,
        )
    }

    async fn request_user_confirmation(
        &self,
        run_id: u64,
        action: &AgentAction,
        reason: &str,
        risk: skysurf_core::RiskLevel,
        cancel: &CancellationToken,
    ) -> ConfirmResult {
        if !self.interactive.load(Ordering::Acquire) {
            return ConfirmResult::NonInteractive(format!(
                "Action requires interactive confirmation (unavailable in headless --run mode): {} ({reason})",
                action.confirmation_summary()
            ));
        }
        let id = Uuid::new_v4().to_string();
        let prompt_id = self.next_prompt_id.fetch_add(1, Ordering::Relaxed) + 1;
        let summary = action.confirmation_summary();
        let (tx, rx) = oneshot::channel::<bool>();

        // Publish `PendingConfirm` and `HudPhase::Confirming` ONLY if this run still owns
        // `run_state.active` and has not been cancelled/superseded.
        let hud_snap = {
            let rs = self.run_state.lock();
            if cancel.is_cancelled() || rs.active.as_ref().map(|r| r.run_id) != Some(run_id) {
                return ConfirmResult::Denied;
            }
            *self.pending_confirm.lock() = Some(PendingConfirm {
                prompt_id,
                owner_run_id: run_id,
                tx,
            });
            let mut h = self.hud.lock();
            h.phase = HudPhase::Confirming;
            // Remove composer focus so Enter approves deliberately rather than submitting a hidden draft.
            h.text_focused = false;
            h.headline = format!("Confirm: {summary}");
            h.subtitle = Some(reason.to_string());
            h.confirm = Some(ConfirmPrompt {
                id,
                prompt_id,
                summary,
                reason: reason.to_string(),
                risk,
            });
            h.revision = h.revision.wrapping_add(1).max(1);
            h.tick_ms = self.started_instant.elapsed().as_millis() as u64;
            h.clone()
        };
        self.backend.update_hud(hud_snap);

        let decision = tokio::select! {
            _ = cancel.cancelled() => false,
            res = rx => res.unwrap_or(false),
        };

        // Only clean up the pending sender and visible HUD prompt if THIS wait still owns them.
        {
            let mut slot = self.pending_confirm.lock();
            if slot.as_ref().is_some_and(|p| p.prompt_id == prompt_id) {
                *slot = None;
            }
        }
        let post_snap = {
            let rs = self.run_state.lock();
            let mut h = self.hud.lock();
            if h.confirm.as_ref().is_some_and(|c| c.prompt_id == prompt_id) {
                h.confirm = None;
                if decision && rs.active.as_ref().map(|r| r.run_id) == Some(run_id) {
                    h.phase = HudPhase::Acting;
                }
                h.revision = h.revision.wrapping_add(1).max(1);
                h.tick_ms = self.started_instant.elapsed().as_millis() as u64;
                Some(h.clone())
            } else {
                None
            }
        };
        if let Some(snap) = post_snap {
            self.backend.update_hud(snap);
        }
        if decision {
            ConfirmResult::Allowed
        } else {
            ConfirmResult::Denied
        }
    }

    async fn execute_single_action(
        &self,
        run_id: u64,
        cancel: &CancellationToken,
        action: &AgentAction,
        mode: AgentMode,
        cfg: &Config,
        reviewed_launch: Option<&[Option<String>]>,
    ) -> ActionOutcome {
        // Synchronize native action admission with `interrupt_task` / `cancel_runs_for_device`
        // under `run_state`: if Stop won, skip backend dispatch; if admission wins, `in_flight_actions`
        // is already incremented so Stop reports `in_flight: true` and restores HUD when we unwind.
        {
            let mut rs = self.run_state.lock();
            if cancel.is_cancelled() || rs.active.as_ref().map(|r| r.run_id) != Some(run_id) {
                return ActionOutcome::failure("Action cancelled before dispatch", 0);
            }
            rs.in_flight_actions += 1;
            rs.action_state_seq = rs.action_state_seq.wrapping_add(1);
        }
        struct InFlightGuard<'a> {
            engine: &'a AgentEngine,
        }
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                let hud_snap = {
                    let mut rs = self.engine.run_state.lock();
                    rs.in_flight_actions = rs.in_flight_actions.saturating_sub(1);
                    rs.action_state_seq = rs.action_state_seq.wrapping_add(1);
                    if rs.in_flight_actions == 0 && rs.active.is_none() {
                        if let Some((_, keep_listening)) = rs.pending_stop_restore.take() {
                            let mut h = self.engine.hud.lock();
                            if h.phase != HudPhase::Hidden {
                                h.active_tool = None;
                                h.confirm = None;
                                if keep_listening && !h.mic_muted {
                                    h.phase = HudPhase::Listening;
                                    h.headline = "Listening...".to_string();
                                } else {
                                    h.phase = HudPhase::Done;
                                    h.headline = "Stopped".to_string();
                                }
                                h.subtitle = None;
                                h.revision = h.revision.wrapping_add(1).max(1);
                                h.tick_ms =
                                    self.engine.started_instant.elapsed().as_millis() as u64;
                                Some(h.clone())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(snap) = hud_snap {
                    self.engine.backend.update_hud(snap);
                }
            }
        }
        let _guard = InFlightGuard { engine: self };

        let started = Instant::now();
        let elapsed = || started.elapsed().as_millis() as u64;

        // DryRun simulates mutating actions cleanly without sending OS input
        if mode == AgentMode::DryRun && action.mutates_desktop() {
            return ActionOutcome::success_no_refresh(
                format!("[Dry Run] Would execute: {}", action.hud_label()),
                elapsed(),
            );
        }

        match action {
            AgentAction::Click {
                x,
                y,
                button,
                clicks,
                label,
            } => match self
                .backend
                .click(*x, *y, *button, *clicks, label.as_deref())
                .await
            {
                Ok(()) => ActionOutcome::success(format!("Clicked ({x:.0}, {y:.0})"), elapsed()),
                Err(e) => ActionOutcome::failure(format!("Click failed: {e}"), elapsed()),
            },

            AgentAction::MoveMouse { x, y, label } => {
                let move_os = mode == AgentMode::Drive;
                match self
                    .backend
                    .move_mouse(*x, *y, move_os, label.as_deref())
                    .await
                {
                    Ok(()) => ActionOutcome::success_no_refresh(
                        format!("Moved cursor to ({x:.0}, {y:.0})"),
                        elapsed(),
                    ),
                    Err(e) => ActionOutcome::failure(format!("Move failed: {e}"), elapsed()),
                }
            }

            AgentAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                label,
            } => match self
                .backend
                .drag(*from_x, *from_y, *to_x, *to_y, label.as_deref())
                .await
            {
                Ok(()) => ActionOutcome::success("Drag completed", elapsed()),
                Err(e) => ActionOutcome::failure(format!("Drag failed: {e}"), elapsed()),
            },

            AgentAction::TypeText { text, submit } => {
                match self.backend.type_text(text, *submit).await {
                    Ok(()) => ActionOutcome::success(
                        format!(
                            "Typed {} chars{}",
                            text.chars().count(),
                            if *submit { " + Enter" } else { "" }
                        ),
                        elapsed(),
                    ),
                    Err(e) => ActionOutcome::failure(format!("Type failed: {e}"), elapsed()),
                }
            }

            AgentAction::PressKeys { keys } => match self.backend.press_keys(keys).await {
                Ok(()) => ActionOutcome::success(format!("Pressed {keys}"), elapsed()),
                Err(e) => ActionOutcome::failure(format!("Key press failed: {e}"), elapsed()),
            },

            AgentAction::Scroll {
                x,
                y,
                delta_y,
                delta_x,
            } => match self.backend.scroll(*x, *y, *delta_y, *delta_x).await {
                Ok(()) => ActionOutcome::success("Scrolled", elapsed()),
                Err(e) => ActionOutcome::failure(format!("Scroll failed: {e}"), elapsed()),
            },

            AgentAction::OpenApp { name_or_path, args } => {
                // Always enforce the current live shell permission at dispatch time so turning
                // shell execution off while awaiting confirmation blocks the launch immediately.
                if !self.revision.read().config.safety.allow_shell_tool
                    && is_shell_interpreter_app(name_or_path)
                {
                    return ActionOutcome::failure(
                        "Shell/interpreter launch is disabled in config",
                        elapsed(),
                    );
                }
                // Bind the launch to the candidate targets the safety decision was made on.
                let launched = match reviewed_launch {
                    Some(reviewed) => {
                        self.backend
                            .open_app_reviewed(name_or_path, args, reviewed)
                            .await
                    }
                    None => self.backend.open_app(name_or_path, args).await,
                };
                match launched {
                    Ok(msg) => ActionOutcome::success(msg, elapsed()),
                    Err(e) => ActionOutcome::failure(format!("Open app failed: {e}"), elapsed()),
                }
            }

            AgentAction::OpenUrl { url } => match self.backend.open_url(url).await {
                Ok(()) => ActionOutcome::success(format!("Opened {url}"), elapsed()),
                Err(e) => ActionOutcome::failure(format!("Open URL failed: {e}"), elapsed()),
            },

            AgentAction::FocusWindow { title_query } => {
                match self.backend.focus_window(title_query).await {
                    Ok(msg) => ActionOutcome::success(msg, elapsed()),
                    Err(e) => {
                        ActionOutcome::failure(format!("Focus window failed: {e}"), elapsed())
                    }
                }
            }

            AgentAction::ListWindows => {
                let wins = self.backend.list_windows();
                let mut out = ActionOutcome::success_no_refresh(
                    format!("Found {} open windows", wins.len()),
                    elapsed(),
                );
                out.data = Some(serde_json::to_value(wins).unwrap_or(json!([])));
                out
            }

            AgentAction::GetClipboard => match self.backend.get_clipboard() {
                Ok(text) => {
                    let mut out = ActionOutcome::success_no_refresh("Read clipboard", elapsed());
                    out.data = Some(json!({ "text": text }));
                    out
                }
                Err(e) => ActionOutcome::failure(format!("Clipboard read failed: {e}"), elapsed()),
            },

            AgentAction::SetClipboard { text } => match self.backend.set_clipboard(text) {
                Ok(()) => ActionOutcome::success_no_refresh("Updated clipboard", elapsed()),
                Err(e) => ActionOutcome::failure(format!("Clipboard write failed: {e}"), elapsed()),
            },

            AgentAction::Annotate {
                kind,
                x,
                y,
                width,
                height,
                to_x,
                to_y,
                label,
                color,
                duration_ms,
            } => {
                let ann = Annotation {
                    id: Uuid::new_v4().to_string(),
                    kind: *kind,
                    x: *x,
                    y: *y,
                    width: *width,
                    height: *height,
                    to_x: *to_x,
                    to_y: *to_y,
                    label: label.clone(),
                    color: *color,
                    // Preserve explicit 0 (sticky until cleared); use config default only when omitted.
                    duration_ms: duration_ms.unwrap_or(cfg.hud.annotation_ttl_ms),
                    created_at_ms: now_epoch_ms(),
                };
                self.backend.add_annotation(ann);
                ActionOutcome::success_no_refresh("Annotation displayed on screen", elapsed())
            }

            AgentAction::ClearAnnotations => {
                self.backend.clear_annotations();
                ActionOutcome::success_no_refresh("Cleared annotations", elapsed())
            }

            AgentAction::ReadScreen { .. } => {
                ActionOutcome::success("Screen capture completed", elapsed())
            }

            AgentAction::RunCommand { command, shell } => {
                if !self.revision.read().config.safety.allow_shell_tool {
                    return ActionOutcome::failure("Shell tool is disabled in config", elapsed());
                }
                match self.backend.run_command(command, shell).await {
                    Ok(cmd_out) => {
                        let mut out = ActionOutcome {
                            ok: cmd_out.exit_code == 0,
                            message: format!("Exited with code {}", cmd_out.exit_code),
                            data: Some(json!({
                                "exit_code": cmd_out.exit_code,
                                "stdout": cmd_out.stdout,
                                "stderr": cmd_out.stderr,
                            })),
                            elapsed_ms: elapsed(),
                            needs_refresh_screenshot: false,
                        };
                        if !out.ok && !cmd_out.stderr.is_empty() {
                            out.message = format!(
                                "Exit {}: {}",
                                cmd_out.exit_code,
                                cmd_out.stderr.chars().take(180).collect::<String>()
                            );
                        }
                        out
                    }
                    Err(e) => ActionOutcome::failure(format!("Command failed: {e}"), elapsed()),
                }
            }

            AgentAction::MediaControl { command, repeat } => {
                match self.backend.media_control(*command, *repeat).await {
                    Ok(()) => ActionOutcome::success_no_refresh("Media command sent", elapsed()),
                    Err(e) => {
                        ActionOutcome::failure(format!("Media control failed: {e}"), elapsed())
                    }
                }
            }

            AgentAction::WindowControl { command } => {
                match self.backend.window_control(*command).await {
                    Ok(()) => ActionOutcome::success("Window command executed", elapsed()),
                    Err(e) => {
                        ActionOutcome::failure(format!("Window control failed: {e}"), elapsed())
                    }
                }
            }

            AgentAction::Wait { ms } => {
                let capped = (*ms).clamp(50, 5000);
                tokio::time::sleep(Duration::from_millis(capped)).await;
                ActionOutcome::success(format!("Waited {capped}ms"), elapsed())
            }

            AgentAction::Done { summary } => ActionOutcome::success_no_refresh(summary, elapsed()),
        }
    }

    /// Applies `f` to the HUD only if `run_id` still owns `run_state.active` and is not cancelled
    /// (checked under the `run_state` lock, then `hud`, matching the confirmation prompt's order).
    /// Returns `false` without touching the HUD when ownership was lost.
    fn set_hud_if_owner(
        &self,
        run_id: u64,
        cancel: &CancellationToken,
        f: impl FnOnce(&mut HudState),
    ) -> bool {
        let snapshot = {
            let rs = self.run_state.lock();
            if cancel.is_cancelled() || rs.active.as_ref().map(|r| r.run_id) != Some(run_id) {
                return false;
            }
            let mut h = self.hud.lock();
            f(&mut h);
            h.revision = h.revision.wrapping_add(1).max(1);
            h.tick_ms = self.started_instant.elapsed().as_millis() as u64;
            h.clone()
        };
        self.backend.update_hud(snapshot);
        true
    }

    fn set_hud(&self, f: impl FnOnce(&mut HudState)) {
        let snapshot = {
            let mut h = self.hud.lock();
            f(&mut h);
            h.revision = h.revision.wrapping_add(1).max(1);
            h.tick_ms = self.started_instant.elapsed().as_millis() as u64;
            h.clone()
        };
        self.backend.update_hud(snapshot);
    }

    fn push_hud(&self) {
        let snapshot = {
            let mut h = self.hud.lock();
            h.revision = h.revision.wrapping_add(1).max(1);
            h.tick_ms = self.started_instant.elapsed().as_millis() as u64;
            h.clone()
        };
        self.backend.update_hud(snapshot);
    }
}

fn build_llm_client(cfg: &Config) -> Option<Arc<ExperientialClient>> {
    if !cfg.has_llm_key() {
        return None;
    }
    match ExperientialClient::new(cfg.llm.clone()) {
        Ok(c) => Some(Arc::new(c)),
        Err(e) => {
            warn!(error = %e, "Could not initialize Experiential Labs client");
            None
        }
    }
}

fn build_subq_client(cfg: &Config) -> Option<Arc<SubqClient>> {
    if !cfg.has_subq_key() {
        return None;
    }
    match SubqClient::new(cfg.decision.clone()) {
        Ok(c) => Some(Arc::new(c)),
        Err(e) => {
            warn!(error = %e, "Could not initialize SubQ Snap 1.3 client");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skysurf_core::MockPlatformBackend;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_json_server(responses: Vec<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(responses)));

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 65536];
                let _ = stream.read(&mut buf).await;
                let body = queue.lock().pop_front().unwrap_or_else(|| {
                    r#"{"choices":[{"message":{"role":"assistant","content":"Done"}}]}"#.to_string()
                });
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn operator_mode_ceiling_blocks_per_run_drive_override() {
        let backend = Arc::new(MockPlatformBackend::new());
        let engine = AgentEngine::new(backend.clone(), Config::default());
        engine.set_mode_ceiling(Some(AgentMode::DryRun));
        let _ = engine
            .execute_command_with_mode("open notepad".into(), Some(AgentMode::Drive))
            .await;
        assert!(
            !backend.calls.lock().iter().any(|c| c.kind == "open_app"),
            "a Drive override must not reach native actions under a Dry Run ceiling"
        );
    }

    #[test]
    fn open_app_shell_block_applies_to_resolved_targets() {
        let mut cfg = Config::default();
        cfg.safety.allow_shell_tool = false;
        let ps = vec![Some(
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe".to_string(),
        )];
        assert!(open_app_shell_block_reason("My Tools", &ps, &cfg).is_some());
        assert!(open_app_shell_block_reason("My Tools", &[None], &cfg).is_some());
        let np = vec![Some("notepad.exe".to_string())];
        assert!(open_app_shell_block_reason("notepad", &np, &cfg).is_none());
        // A verified first candidate proceeds; an unresolved or interpreter FALLBACK is refused
        // by the platform only if the launch actually reaches it.
        let np_then_unresolved = vec![Some("notepad.exe".to_string()), None];
        assert!(open_app_shell_block_reason("notepad", &np_then_unresolved, &cfg).is_none());
        cfg.safety.allow_shell_tool = true;
        assert!(open_app_shell_block_reason("My Tools", &ps, &cfg).is_none());
    }

    #[tokio::test]
    async fn tier0_fast_command_executes_without_api_keys() {
        let backend = Arc::new(MockPlatformBackend::new());
        let engine = AgentEngine::new(backend.clone(), Config::default());

        let res = engine.execute_command("open notepad".into()).await.unwrap();
        assert!(res.completed);
        assert_eq!(res.tier_used, "Fast local");
        let calls = backend.calls.lock();
        assert!(calls
            .iter()
            .any(|c| c.kind == "open_app" && c.detail.contains("notepad")));
    }

    #[tokio::test]
    async fn tier2_parallel_tool_calls_and_annotations_end_to_end() {
        let llm_resp_1 = json!({
            "id": "chatcmpl-1",
            "model": "deepseek-v4.1-flash-1214",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "click",
                                "arguments": r#"{"x": 450, "y": 220, "label": "Search box"}"#
                            }
                        },
                        {
                            "id": "call_2",
                            "type": "function",
                            "function": {
                                "name": "type_text",
                                "arguments": r#"{"text": "dark mode", "submit": true}"#
                            }
                        }
                    ]
                }
            }]
        })
        .to_string();

        let llm_resp_2 = json!({
            "id": "chatcmpl-2",
            "model": "deepseek-v4.1-flash-1214",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_3",
                            "type": "function",
                            "function": {
                                "name": "annotate",
                                "arguments": r#"{"kind": "circle", "x": 620, "y": 310, "width": 45, "label": "Dark Mode", "color": "emerald"}"#
                            }
                        },
                        {
                            "id": "call_4",
                            "type": "function",
                            "function": {
                                "name": "done",
                                "arguments": r#"{"summary": "Enabled dark mode in Settings"}"#
                            }
                        }
                    ]
                }
            }]
        })
        .to_string();

        let base_url = spawn_mock_json_server(vec![llm_resp_1, llm_resp_2]).await;

        let mut cfg = Config::default();
        cfg.llm.base_url = base_url;
        cfg.llm.api_key = "xpl_test_key".into();
        cfg.decision.enabled = false;

        let backend = Arc::new(MockPlatformBackend::new());
        // Supply trusted UIA metadata for the Search box so safety review approves the click immediately.
        backend.mock_ui_elements.lock().push(UiElement {
            id: "e1".into(),
            name: "Search box".into(),
            role: "Edit".into(),
            norm_x: 400,
            norm_y: 200,
            norm_w: 100,
            norm_h: 40,
            center_x: 450,
            center_y: 220,
            enabled: true,
            focused: false,
            value: None,
        });
        let engine = AgentEngine::new(backend.clone(), cfg);

        let res = engine
            .execute_command("Turn on dark mode in Settings".into())
            .await
            .unwrap();
        assert!(res.completed);
        assert_eq!(res.summary, "Enabled dark mode in Settings");
        assert_eq!(res.steps_taken, 3);

        let calls = backend.calls.lock();
        assert!(calls
            .iter()
            .any(|c| c.kind == "click" && c.detail.contains("Search box")));
        assert!(calls
            .iter()
            .any(|c| c.kind == "type_text" && c.detail.contains("dark mode")));
        assert!(calls.iter().any(|c| c.kind == "annotate"));
    }

    #[tokio::test]
    async fn voice_deduplicates_unformatted_and_formatted_turns() {
        let backend = Arc::new(MockPlatformBackend::new());
        let engine = AgentEngine::new(backend, Config::default());
        engine.begin_listening();

        // Unformatted final frame arrives first when session format_turns=true -> wait for formatted
        let first = engine.handle_voice_event(
            VoiceEvent::FinalTranscript {
                text: "open notepad".into(),
                formatted: false,
                confidence: 0.95,
                turn_order: 1,
            },
            true,
        );
        assert!(first.is_none());

        // Formatted final frame arrives -> dispatches once
        let second = engine.handle_voice_event(
            VoiceEvent::FinalTranscript {
                text: "Open Notepad.".into(),
                formatted: true,
                confidence: 0.98,
                turn_order: 1,
            },
            true,
        );
        assert_eq!(second.as_deref(), Some("Open Notepad."));

        // Duplicate turn_order ignored
        let dup = engine.handle_voice_event(
            VoiceEvent::FinalTranscript {
                text: "Open Notepad.".into(),
                formatted: true,
                confidence: 0.98,
                turn_order: 1,
            },
            true,
        );
        assert!(dup.is_none());

        // Delayed final transcript while mic is muted is rejected
        engine.set_mic_muted(true);
        let muted = engine.handle_voice_event(
            VoiceEvent::FinalTranscript {
                text: "yes".into(),
                formatted: true,
                confidence: 0.99,
                turn_order: 2,
            },
            true,
        );
        assert!(muted.is_none());
    }

    #[tokio::test]
    async fn sticky_annotation_preserves_zero_duration_and_non_interactive_confirm_fails_fast() {
        let backend = Arc::new(MockPlatformBackend::new());
        let cfg = Config::default();
        let engine = AgentEngine::new(backend.clone(), cfg.clone());
        // Install an active run entry so execute_single_action admission check passes.
        let run_id = engine.next_run_id.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = CancellationToken::new();
        engine.run_state.lock().active = Some(ActiveRun {
            run_id,
            owner_device_id: None,
            cancel: cancel.clone(),
            action_cancel: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            resume_notify: Arc::new(Notify::new()),
            barge_in_queue: Arc::new(Mutex::new(Vec::new())),
        });
        let out = engine
            .execute_single_action(
                run_id,
                &cancel,
                &AgentAction::Annotate {
                    kind: skysurf_core::AnnotationKind::Callout,
                    x: 500.0,
                    y: 500.0,
                    width: 100.0,
                    height: 50.0,
                    to_x: None,
                    to_y: None,
                    label: Some("Sticky note".into()),
                    color: skysurf_core::AnnotationColor::White,
                    duration_ms: Some(0),
                },
                AgentMode::Drive,
                &cfg,
                None,
            )
            .await;
        engine.run_state.lock().active = None;
        assert!(out.ok);
        assert_eq!(backend.overlay_snapshot().annotations[0].duration_ms, 0);

        // Headless --run mode fails cleanly instead of blocking forever on confirmation.
        engine.set_interactive(false);
        let err = engine
            .execute_command("close window".into())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("interactive confirmation"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn read_screen_in_tool_batch_appends_observation_after_all_tool_results() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let recorded_srv = recorded.clone();

        let resp_1 = json!({
            "id": "chatcmpl-batch-1",
            "model": "deepseek-v4.1-flash-1214",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_read",
                            "type": "function",
                            "function": {
                                "name": "read_screen",
                                "arguments": r#"{"reason":"inspect window"}"#
                            }
                        },
                        {
                            "id": "call_list",
                            "type": "function",
                            "function": {
                                "name": "list_windows",
                                "arguments": r#"{}"#
                            }
                        }
                    ]
                }
            }]
        })
        .to_string();
        let resp_2 = json!({
            "id": "chatcmpl-batch-2",
            "model": "deepseek-v4.1-flash-1214",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_done",
                        "type": "function",
                        "function": {
                            "name": "done",
                            "arguments": r#"{"summary":"Checked screen and windows"}"#
                        }
                    }]
                }
            }]
        })
        .to_string();
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(vec![
            resp_1, resp_2,
        ])));

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut raw = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let end = pos + 4;
                            header_end = Some(end);
                            let head = String::from_utf8_lossy(&raw[..end]);
                            for line in head.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            let body_bytes = &raw[end..end + content_len];
                            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(body_bytes)
                            {
                                recorded_srv.lock().push(val);
                            }
                            break;
                        }
                    }
                }
                let body = queue.lock().pop_front().unwrap_or_else(|| {
                    r#"{"choices":[{"message":{"role":"assistant","content":"Done"}}]}"#.to_string()
                });
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let mut cfg = Config::default();
        cfg.llm.base_url = format!("http://{addr}/v1");
        cfg.llm.api_key = "xpl_test_key".into();
        cfg.decision.enabled = false;

        let backend = Arc::new(MockPlatformBackend::new());
        let engine = AgentEngine::new(backend, cfg);
        let res = engine
            .execute_command("inspect the open windows on screen".into())
            .await
            .unwrap();
        assert!(res.completed);

        let reqs = recorded.lock();
        assert!(reqs.len() >= 2, "expected at least 2 LLM requests");
        let msgs = reqs[1]["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs
            .iter()
            .map(|m| m["role"].as_str().unwrap_or(""))
            .collect();
        // Find the assistant tool-call message and verify BOTH tool results precede the user observation.
        let assist_idx = roles.iter().rposition(|r| *r == "assistant").unwrap();
        assert_eq!(roles.get(assist_idx + 1), Some(&"tool"));
        assert_eq!(roles.get(assist_idx + 2), Some(&"tool"));
        assert_eq!(roles.get(assist_idx + 3), Some(&"user"));
    }
}
