#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod server;

use anyhow::{Context, Result};
use clap::Parser;
use server::{start_control_server, ControlHooks, ControlServerHandle, ControlState, HistoryEntry};
use skysurf_agent::AgentEngine;
use skysurf_ai::{
    AssemblyAiClient, ExperientialClient, SubqClient, VoiceEvent, VoiceSessionHandle,
};
use skysurf_core::{
    now_epoch_ms, AgentMode, Annotation, AnnotationColor, AnnotationKind, BarPosition, ClickRipple,
    Config, ConfirmPrompt, CursorVisualState, DragTrail, HotkeySpec, HudHitAction, HudPhase,
    HudState, MouseButton, OverlayState, PlatformBackend, RiskLevel, SaveOutcome, ToolCallBadge,
    TrayState,
};
use skysurf_ui::SkysurfRenderer;
use skysurf_win::{
    MicCaptureGuard, QuickSettingsPatch, ShellEvent, TextKeyEvent, WinPlatformBackend,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use tracing_subscriber::{fmt, EnvFilter};

/// In Windows release builds (`windows_subsystem = "windows"`), GUI executables do not inherit
/// console handles automatically, which causes stdout/stderr to be dropped silently for CLI flags
/// like `--check-config`, `--run`, `--help`, and `--version`. Attach to the parent console ONLY
/// when explicit CLI flags are passed so normal tray launches stay silent.
#[cfg(windows)]
fn attach_parent_console_if_cli() {
    let is_cli = std::env::args_os().skip(1).any(|arg| {
        let s = arg.to_string_lossy();
        matches!(
            s.as_ref(),
            "-h" | "--help"
                | "-V"
                | "--version"
                | "--check-config"
                | "--run"
                | "--render-demo"
                | "--recover-revocation-journal"
        ) || s.starts_with("--run=")
            || s.starts_with("--render-demo=")
    });
    if is_cli {
        #[link(name = "kernel32")]
        extern "system" {
            fn AttachConsole(dw_process_id: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(not(windows))]
fn attach_parent_console_if_cli() {}

#[derive(Debug, Parser)]
#[command(
    name = "skysurf",
    version,
    about = "Skysurf: Ultra-lightweight native Windows desktop AI agent"
)]
struct Cli {
    /// Optional explicit path to config.toml
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Validate configuration and optionally test configured API keys
    #[arg(long)]
    check_config: bool,

    /// Launch directly with the Skysurf App Control Center window open
    #[arg(long)]
    open_app: bool,

    /// Run a single command directly and exit
    #[arg(long)]
    run: Option<String>,

    /// Force Guide mode (on-screen annotations only) for this process; no run can use Drive
    #[arg(long)]
    guide: bool,

    /// Force Dry-Run mode (plan without clicking or typing) for this process; no run can use Drive
    #[arg(long)]
    dry_run: bool,

    /// Render PNG previews of all HUD pill states, overlay annotations, and tray icons into DIR
    #[arg(long, value_name = "DIR")]
    render_demo: Option<PathBuf>,

    /// Recover from an unreadable device revocation journal by revoking ALL paired devices
    /// (fail closed), then removing the journal, and exit
    #[arg(long)]
    recover_revocation_journal: bool,
}

struct ActiveVoiceSession {
    id: u64,
    handle: VoiceSessionHandle,
    _mic_guard: MicCaptureGuard,
    muted: Arc<AtomicBool>,
    /// Cleared immediately on session removal so late transcripts in flight cannot launch
    /// new commands while awaiting graceful WebSocket teardown.
    dispatch_enabled: Arc<AtomicBool>,
    forward_task: tokio::task::JoinHandle<()>,
    reader_task: tokio::task::JoinHandle<()>,
    level_task: tokio::task::JoinHandle<()>,
}

static NEXT_VOICE_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_VOICE_CONNECT_GEN: AtomicU64 = AtomicU64::new(1);

struct PendingVoiceConnect {
    gen_id: u64,
    cancel: CancellationToken,
}

struct VoiceStartupFailure {
    gen_id: u64,
    error: String,
}

/// Unified lock state covering both active and connecting voice sessions so mute clicks,
/// session publication, and dismissal serialize atomically without race windows.
#[derive(Default)]
struct VoiceState {
    active: Option<ActiveVoiceSession>,
    connecting: Option<PendingVoiceConnect>,
}

fn take_active_and_disable(vs: &mut VoiceState) -> Option<ActiveVoiceSession> {
    let session = vs.active.take()?;
    session.dispatch_enabled.store(false, Ordering::Release);
    session.reader_task.abort();
    Some(session)
}

async fn cancel_and_take_voice(
    voice_state: &Arc<AsyncMutex<VoiceState>>,
) -> Option<ActiveVoiceSession> {
    let mut vs = voice_state.lock().await;
    if let Some(pending) = vs.connecting.take() {
        pending.cancel.cancel();
    }
    take_active_and_disable(&mut vs)
}

/// Pushes the latest saved custom dictionary terms to the active voice session in strict
/// chronological order without holding `voice_state` across any network wait.
fn spawn_keyterms_sync(
    runtime_handle: &tokio::runtime::Handle,
    voice_state: Arc<AsyncMutex<VoiceState>>,
    keyterms_sync_lock: Arc<AsyncMutex<()>>,
    engine: Arc<AgentEngine>,
) {
    runtime_handle.spawn(async move {
        let _sync_guard = keyterms_sync_lock.lock().await;
        let ctrl = {
            let vs = voice_state.lock().await;
            vs.active.as_ref().map(|s| s.handle.control_handle())
        };
        if let Some(ctrl) = ctrl {
            let terms = engine.config_snapshot().voice.sanitized_dictionary();
            let _ = tokio::time::timeout(Duration::from_secs(2), ctrl.update_keyterms(terms)).await;
        }
    });
}

struct ShellControlHooks {
    backend: WinPlatformBackend,
    engine: Arc<AgentEngine>,
    voice_state: Arc<AsyncMutex<VoiceState>>,
    dict_rev: Arc<AtomicU64>,
    keyterms_sync_lock: Arc<AsyncMutex<()>>,
    runtime_handle: tokio::runtime::Handle,
}

impl ControlHooks for ShellControlHooks {
    fn on_config_saved(&self, cfg: &Config) {
        self.backend.apply_config(cfg);
        self.dict_rev.fetch_add(1, Ordering::SeqCst);
        spawn_keyterms_sync(
            &self.runtime_handle,
            self.voice_state.clone(),
            self.keyterms_sync_lock.clone(),
            self.engine.clone(),
        );
    }

    fn set_startup_enabled(&self, enabled: bool) -> Result<()> {
        self.backend.set_startup_enabled(enabled)
    }

    fn is_startup_enabled(&self) -> bool {
        self.backend.is_startup_enabled()
    }
}

fn main() -> Result<()> {
    attach_parent_console_if_cli();
    let cli = Cli::parse();
    init_logging();

    // Fast path for offline visual UI demo rendering
    if let Some(out_dir) = &cli.render_demo {
        render_visual_demo(out_dir)?;
        return Ok(());
    }

    // Only the long-running tray instance takes the per-config exclusive OS file lock, and it does
    // so BEFORE its authoritative config load so two Skysurf tray instances cannot run concurrently
    // against the same `config.toml` (preventing stale paired-device grants and competing Control
    // Center listeners on fallback ports). One-shot `--run` and `--check-config` never take it.
    let cfg_path_hint = cli.config.clone().unwrap_or_else(Config::resolve_path);

    if cli.recover_revocation_journal {
        // Writes config.toml, so it must not race a running tray instance.
        let _lock = acquire_instance_lock(&cfg_path_hint)?;
        let removed = Config::recover_revocation_journal(&cfg_path_hint)?;
        println!(
            "Recovered revocation journal for {} ({removed} paired device(s) revoked). Re-pair any devices you still trust.",
            cfg_path_hint.display()
        );
        return Ok(());
    }

    let is_tray_instance = !cli.check_config && cli.run.is_none();
    let _instance_lock = if is_tray_instance {
        Some(acquire_instance_lock(&cfg_path_hint)?)
    } else {
        None
    };

    // Keep persisted on-disk config separate from runtime environment overrides so unrelated
    // saves never leak env-derived API keys into `config.toml`.
    let (persisted_cfg, cfg_path) = Config::load_persisted_or_default(Some(&cfg_path_hint))?;
    let mut runtime_cfg = persisted_cfg.with_env_overrides();
    if cli.guide {
        runtime_cfg.general.mode = AgentMode::Guide;
    } else if cli.dry_run {
        runtime_cfg.general.mode = AgentMode::DryRun;
    }

    // Build a lean 2-worker Tokio runtime tailored for dual-core laptops (e.g. i7-6600U / 8GB RAM)
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("skysurf-rt")
        .enable_all()
        .build()
        .context("Failed to initialize Tokio runtime")?;

    if cli.check_config {
        return runtime.block_on(run_check_config(&runtime_cfg, &cfg_path));
    }

    let (win_backend, shell_rx) = WinPlatformBackend::new(runtime_cfg.clone())?;
    let backend_arc = Arc::new(win_backend.clone());
    let engine = Arc::new(AgentEngine::new(backend_arc.clone(), runtime_cfg.clone()));
    // `--guide` / `--dry-run` are operator guarantees, not just defaults: enforce them as a
    // ceiling that tray/Control Center mode changes and per-run remote overrides cannot lift.
    if cli.guide {
        engine.set_mode_ceiling(Some(AgentMode::Guide));
    } else if cli.dry_run {
        engine.set_mode_ceiling(Some(AgentMode::DryRun));
    }

    // One-shot CLI command mode: run non-interactively so actions requiring user confirmation
    // fail cleanly with a descriptive error instead of waiting forever without a shell loop.
    if let Some(command) = cli.run {
        engine.set_interactive(false);
        let res = runtime.block_on(engine.execute_command(command))?;
        println!(
            "[{}] {} ({} steps, {}ms)",
            res.tier_used, res.summary, res.steps_taken, res.elapsed_ms
        );
        return Ok(());
    }

    info!(
        config = %cfg_path.display(),
        base_url = %runtime_cfg.llm.base_url,
        model = %runtime_cfg.llm.model,
        subq = runtime_cfg.has_subq_key(),
        voice = runtime_cfg.has_voice_key(),
        dictionary_terms = runtime_cfg.voice.sanitized_dictionary().len(),
        "Starting Skysurf native tray agent"
    );

    // Ensure config file exists using the clean persisted config (never writing env overrides).
    if !cfg_path.exists() {
        if let Err(err) = persisted_cfg.save(&cfg_path) {
            warn!(
                path = %cfg_path.display(),
                error = %err,
                "Failed creating initial config file"
            );
        }
    }

    let voice_state: Arc<AsyncMutex<VoiceState>> = Arc::new(AsyncMutex::new(VoiceState::default()));
    let dict_rev = Arc::new(AtomicU64::new(0));
    let keyterms_sync_lock = Arc::new(AsyncMutex::new(()));
    let hooks = Arc::new(ShellControlHooks {
        backend: win_backend.clone(),
        engine: engine.clone(),
        voice_state: voice_state.clone(),
        dict_rev: dict_rev.clone(),
        keyterms_sync_lock: keyterms_sync_lock.clone(),
        runtime_handle: runtime.handle().clone(),
    });
    let control_state = Arc::new(ControlState::new(
        engine.clone(),
        persisted_cfg,
        cfg_path.clone(),
        hooks,
    ));

    // Spawn the async event coordinator on the 2-worker Tokio runtime
    let coord_backend = win_backend.clone();
    let coord_engine = engine.clone();
    let coord_cfg_path = cfg_path.clone();
    let open_app_on_start = cli.open_app;
    runtime.spawn(async move {
        run_event_coordinator(
            coord_backend,
            coord_engine,
            control_state,
            voice_state,
            dict_rev,
            keyterms_sync_lock,
            coord_cfg_path,
            shell_rx,
            open_app_on_start,
        )
        .await;
    });

    // Run the native Win32 message loop on the main thread (blocks until Tray -> Quit)
    win_backend.run_shell_loop()?;
    info!("Skysurf exited cleanly");
    Ok(())
}

async fn ensure_control_server(
    slot: &Arc<AsyncMutex<Option<ControlServerHandle>>>,
    control_state: &Arc<ControlState>,
    cfg: &Config,
    started_on_demand: bool,
) -> Result<String> {
    let mut guard = slot.lock().await;
    if let Some(handle) = guard.as_ref() {
        return Ok(handle.app_url());
    }
    let handle = start_control_server(
        control_state.clone(),
        cfg.remote.enabled && cfg.remote.bind_lan,
        cfg.remote.port,
        started_on_demand,
    )
    .await?;
    let url = handle.app_url();
    *guard = Some(handle);
    Ok(url)
}

#[allow(clippy::too_many_arguments)]
async fn spawn_voice_startup(
    backend: WinPlatformBackend,
    engine: Arc<AgentEngine>,
    control_state: Arc<ControlState>,
    voice_state: Arc<AsyncMutex<VoiceState>>,
    dict_rev: Arc<AtomicU64>,
    keyterms_sync_lock: Arc<AsyncMutex<()>>,
    voice_err_tx: mpsc::UnboundedSender<VoiceStartupFailure>,
) {
    // Capture dictionary revision BEFORE snapshotting config so any save occurring during
    // startup is detected and reconciled once the session becomes active.
    let start_dict_rev = dict_rev.load(Ordering::SeqCst);
    let cfg = engine.config_snapshot();

    // Cancel any previous in-flight voice connection attempt under the unified lock.
    let gen_id = NEXT_VOICE_CONNECT_GEN.fetch_add(1, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    {
        let mut vs = voice_state.lock().await;
        if let Some(old) = vs.connecting.take() {
            old.cancel.cancel();
        }
        vs.connecting = Some(PendingVoiceConnect {
            gen_id,
            cancel: cancel.clone(),
        });
    }

    engine.begin_listening();

    tokio::spawn(async move {
        let res = start_voice_session(
            &backend,
            engine,
            control_state,
            voice_state.clone(),
            dict_rev,
            keyterms_sync_lock,
            &cfg,
            gen_id,
            start_dict_rev,
            cancel.clone(),
        )
        .await;

        if let Err(err) = res {
            // Do NOT release `voice_state.connecting` here; send the failure with its generation
            // to the coordinator so ownership is verified before displaying any error on the HUD.
            let _ = voice_err_tx.send(VoiceStartupFailure {
                gen_id,
                error: err.to_string(),
            });
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn run_event_coordinator(
    backend: WinPlatformBackend,
    engine: Arc<AgentEngine>,
    control_state: Arc<ControlState>,
    voice_state: Arc<AsyncMutex<VoiceState>>,
    dict_rev: Arc<AtomicU64>,
    keyterms_sync_lock: Arc<AsyncMutex<()>>,
    cfg_path: PathBuf,
    mut shell_rx: mpsc::UnboundedReceiver<ShellEvent>,
    open_app_on_start: bool,
) {
    let server_slot: Arc<AsyncMutex<Option<ControlServerHandle>>> = Arc::new(AsyncMutex::new(None));
    let (voice_err_tx, mut voice_err_rx) = mpsc::unbounded_channel::<VoiceStartupFailure>();

    // If Remote Control is enabled in config (or user passed --open-app), start server immediately
    let boot_cfg = engine.config_snapshot();
    if boot_cfg.remote.enabled || open_app_on_start {
        let started_on_demand = !boot_cfg.remote.enabled;
        match ensure_control_server(&server_slot, &control_state, &boot_cfg, started_on_demand)
            .await
        {
            Ok(url) => {
                if open_app_on_start {
                    if let Err(err) = backend.open_app_window(&url) {
                        warn!(error = %err, "Failed opening Skysurf App window on startup");
                    }
                }
            }
            Err(err) => warn!(error = %err, "Failed starting Skysurf control server on boot"),
        }
    }

    loop {
        let event = tokio::select! {
            maybe_fail = voice_err_rx.recv() => {
                if let Some(fail) = maybe_fail {
                    let mut vs = voice_state.lock().await;
                    if vs.connecting.as_ref().map(|p| p.gen_id) == Some(fail.gen_id) {
                        let pending = vs.connecting.take();
                        if pending.is_some_and(|p| !p.cancel.is_cancelled()) {
                            error!(error = %fail.error, "Failed starting voice session");
                            engine.show_error(format!("Mic / Voice error: {}", fail.error));
                        }
                    }
                }
                continue;
            }
            maybe_event = shell_rx.recv() => match maybe_event {
                Some(ev) => ev,
                None => break,
            }
        };

        match event {
            // Hotkey toggles the entire Skysurf session cleanly ON or OFF.
            // Once open, Skysurf stays active until the user clicks × or presses the hotkey again.
            ShellEvent::ToggleVoiceHotkey => {
                let is_open = engine.is_hud_visible() || {
                    let vs = voice_state.lock().await;
                    vs.active.is_some() || vs.connecting.is_some()
                };
                if is_open {
                    if let Some(session) = cancel_and_take_voice(&voice_state).await {
                        stop_voice_session(session).await;
                    }
                    engine.interrupt_task(false);
                    engine.hide_hud();
                    continue;
                }

                let cfg = engine.config_snapshot();
                if !cfg.has_voice_key() {
                    // No AssemblyAI key yet: open the bar in ready composer mode (stays open until × or hotkey)
                    engine.open_text_input();
                    continue;
                }

                spawn_voice_startup(
                    backend.clone(),
                    engine.clone(),
                    control_state.clone(),
                    voice_state.clone(),
                    dict_rev.clone(),
                    keyterms_sync_lock.clone(),
                    voice_err_tx.clone(),
                )
                .await;
            }

            ShellEvent::TextInputHotkey => {
                if engine.is_hud_visible() && engine.is_text_input_open() {
                    if let Some(session) = cancel_and_take_voice(&voice_state).await {
                        stop_voice_session(session).await;
                    }
                    engine.interrupt_task(false);
                    engine.hide_hud();
                } else {
                    engine.open_text_input();
                }
            }

            // Double-Esc: if a task is running, interrupt it and keep the bar open with ×;
            // if already idle (or still connecting voice), cancel voice startup and close cleanly.
            ShellEvent::EmergencyStop => {
                if engine.is_busy() || engine.is_confirming() {
                    let has_voice = {
                        let vs = voice_state.lock().await;
                        vs.active.is_some() || vs.connecting.is_some()
                    };
                    engine.interrupt_task(has_voice);
                } else {
                    if let Some(session) = cancel_and_take_voice(&voice_state).await {
                        stop_voice_session(session).await;
                    }
                    engine.hide_hud();
                }
            }

            ShellEvent::HudHit(hit) => match hit {
                HudHitAction::SubmitTextInput => {
                    if let Some(cmd) = engine.take_text_input() {
                        spawn_command_execution(
                            engine.clone(),
                            control_state.clone(),
                            cmd,
                            "bar".to_string(),
                        );
                    }
                }
                HudHitAction::ToggleMicMute => {
                    let should_start_voice = {
                        let mut vs = voice_state.lock().await;
                        if let Some(session) = vs.active.as_ref() {
                            let next_muted = engine.toggle_mic_muted();
                            session.muted.store(next_muted, Ordering::SeqCst);
                            false
                        } else if let Some(pending) = vs.connecting.take() {
                            // Atomically cancel connecting startup under the same lock used by
                            // session publication so unmuted audio can never stream after mute.
                            pending.cancel.cancel();
                            let _ = engine.toggle_mic_muted();
                            false
                        } else {
                            true
                        }
                    };
                    if should_start_voice {
                        let cfg = engine.config_snapshot();
                        if cfg.has_voice_key() {
                            spawn_voice_startup(
                                backend.clone(),
                                engine.clone(),
                                control_state.clone(),
                                voice_state.clone(),
                                dict_rev.clone(),
                                keyterms_sync_lock.clone(),
                                voice_err_tx.clone(),
                            )
                            .await;
                        } else {
                            let _ = engine.toggle_mic_muted();
                        }
                    }
                }
                // Clicking Stop (■) next to mic while working interrupts ONLY the current task
                // and leaves the bar open in idle state (showing × to close).
                HudHitAction::Stop => {
                    let has_voice = {
                        let vs = voice_state.lock().await;
                        vs.active.is_some() || vs.connecting.is_some()
                    };
                    engine.interrupt_task(has_voice);
                }
                // Clicking Close (×) next to mic when idle ends the session and hides the bar.
                HudHitAction::Dismiss => {
                    if let Some(session) = cancel_and_take_voice(&voice_state).await {
                        stop_voice_session(session).await;
                    }
                    engine.interrupt_task(false);
                    engine.hide_hud();
                }
                other => {
                    engine.handle_hud_hit(other);
                }
            },

            ShellEvent::TextInputKey(key) => match key {
                TextKeyEvent::Char(ch) => engine.push_text_char(ch),
                TextKeyEvent::Backspace => engine.pop_text_char(),
                TextKeyEvent::Escape => {
                    if engine.is_confirming() {
                        engine.resolve_confirmation(false);
                    } else {
                        // Blur inline typing without closing an active voice session
                        engine.cancel_text_input();
                        if !engine.is_hud_visible() {
                            if let Some(session) = cancel_and_take_voice(&voice_state).await {
                                stop_voice_session(session).await;
                            }
                        }
                    }
                }
                TextKeyEvent::Submit => {
                    // Never approve a safety confirmation via generic composer Enter so a queued
                    // submission can never authorize a newly shown prompt; only explicit click on
                    // the visible Allow button (bound to prompt_id + input timestamp) approves.
                    if !engine.is_confirming() {
                        if let Some(cmd) = engine.take_text_input() {
                            spawn_command_execution(
                                engine.clone(),
                                control_state.clone(),
                                cmd,
                                "bar".to_string(),
                            );
                        }
                    }
                }
            },

            ShellEvent::TraySetMode(mode) => {
                let _commit_guard = control_state.config_commit_lock.lock().await;
                let mut persisted = control_state.persisted_config_snapshot();
                persisted.general.mode = mode;
                engine.set_mode(mode);
                let save_res = persisted.save(&cfg_path);
                report_save_warning(&engine, &save_res);
                if let Err(err) = save_res {
                    warn!(error = %err, "Failed saving mode change to config");
                    engine.show_error(format!(
                        "Mode changed live, but config could not be saved and may revert on restart: {err}"
                    ));
                } else {
                    control_state.clear_pending_disk_revocations();
                    control_state.set_persisted_config(persisted);
                }
            }

            ShellEvent::TraySetBarPosition(pos) => {
                let _commit_guard = control_state.config_commit_lock.lock().await;
                let mut persisted = control_state.persisted_config_snapshot();
                persisted.hud.bar_position = pos;
                engine.set_bar_position(pos);
                let runtime_cfg = engine.config_snapshot();
                backend.apply_config(&runtime_cfg);
                let save_res = persisted.save(&cfg_path);
                report_save_warning(&engine, &save_res);
                if let Err(err) = save_res {
                    warn!(error = %err, "Failed saving bar position change to config");
                    engine.show_error(format!(
                        "Bar position changed live, but config could not be saved and may revert on restart: {err}"
                    ));
                } else {
                    control_state.clear_pending_disk_revocations();
                    control_state.set_persisted_config(persisted);
                }
            }

            ShellEvent::TrayClearAnnotations => {
                backend.clear_annotations();
            }

            ShellEvent::TrayOpenApp => {
                let runtime_cfg = engine.config_snapshot();
                let started_on_demand = !runtime_cfg.remote.enabled;
                match ensure_control_server(
                    &server_slot,
                    &control_state,
                    &runtime_cfg,
                    started_on_demand,
                )
                .await
                {
                    Ok(url) => {
                        if let Err(err) = backend.open_app_window(&url) {
                            warn!(error = %err, "Failed opening Skysurf App window; falling back to native settings");
                            backend.open_settings_dialog(
                                control_state.persisted_config_snapshot(),
                                cfg_path.clone(),
                            );
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "Failed starting control server; falling back to native settings");
                        backend.open_settings_dialog(
                            control_state.persisted_config_snapshot(),
                            cfg_path.clone(),
                        );
                    }
                }
            }

            ShellEvent::TrayOpenSettings => {
                backend.open_settings_dialog(
                    control_state.persisted_config_snapshot(),
                    cfg_path.clone(),
                );
            }

            ShellEvent::TrayOpenLogs => {
                let logs = Config::logs_dir();
                let _ = std::fs::create_dir_all(&logs);
                let path_str = logs.to_string_lossy().to_string();
                let _ = backend.open_app(&path_str, &[]).await;
            }

            ShellEvent::TrayToggleStartup(enabled) => {
                let _commit_guard = control_state.config_commit_lock.lock().await;
                let prev_enabled = backend.is_startup_enabled();
                if let Err(err) = backend.set_startup_enabled(enabled) {
                    warn!(error = %err, "Failed toggling Windows startup entry");
                    engine.show_error(format!("Startup toggle failed: {err}"));
                } else {
                    let mut persisted = control_state.persisted_config_snapshot();
                    persisted.general.start_on_login = enabled;
                    let save_res = persisted.save(&cfg_path);
                    report_save_warning(&engine, &save_res);
                    if let Err(err) = save_res {
                        warn!(error = %err, "Failed saving startup preference to config");
                        match backend.set_startup_enabled(prev_enabled) {
                            Ok(()) => {
                                engine.show_error(format!(
                                    "Could not save startup preference ({err}); Windows startup entry was restored."
                                ));
                            }
                            Err(rb_err) => {
                                engine.show_error(format!(
                                    "Windows startup entry was changed, but saving config failed ({err}) and rollback failed ({rb_err})."
                                ));
                            }
                        }
                    } else {
                        control_state.clear_pending_disk_revocations();
                        control_state.set_persisted_config(persisted.clone());
                        // Preserve the live mode atomically inside the engine's revision swap.
                        engine.update_config_preserving_mode(persisted.with_env_overrides());
                    }
                }
            }

            ShellEvent::QuickSettingsSubmitted(patch) => {
                let _commit_guard = control_state.config_commit_lock.lock().await;
                let mut persisted = control_state.persisted_config_snapshot();
                let live_mode = engine.config_snapshot().general.mode;
                match apply_quick_settings_patch(&mut persisted, &patch, &cfg_path, live_mode) {
                    Ok(runtime_cfg) => {
                        let save_res = persisted.save(&cfg_path);
                        report_save_warning(&engine, &save_res);
                        if let Err(err) = save_res {
                            warn!(error = %err, "Failed saving updated Quick Settings config");
                            let msg =
                                format!("Quick Settings could not be saved to config.toml: {err}");
                            engine.show_error(msg.clone());
                            patch.respond(Err(msg));
                        } else {
                            info!(
                                model = %runtime_cfg.llm.model,
                                "Saved and applied Quick Settings configuration"
                            );
                            control_state.clear_pending_disk_revocations();
                            control_state.set_persisted_config(persisted);
                            if patch.mode.is_some() {
                                engine.update_config(runtime_cfg);
                            } else {
                                engine.update_config_preserving_mode(runtime_cfg);
                            }
                            backend.apply_config(&engine.config_snapshot());
                            patch.respond(Ok(()));
                        }
                    }
                    Err(msg) => {
                        warn!(error = %msg, "Rejected Quick Settings patch");
                        engine.show_error(msg.clone());
                        patch.respond(Err(msg));
                    }
                }
            }

            ShellEvent::TrayQuit => {
                if let Some(session) = cancel_and_take_voice(&voice_state).await {
                    stop_voice_session(session).await;
                }
                if let Some(srv) = server_slot.lock().await.take() {
                    srv.shutdown();
                }
                engine.interrupt_task(false);
                engine.hide_hud();
                backend.request_quit();
                break;
            }
        }
    }
}

/// Applies ONLY explicitly modified Quick Settings fields onto the authoritative persisted
/// configuration under `config_commit_lock`, checking every edited field's baseline against the
/// current persisted snapshot to reject concurrent conflicts while merging unrelated changes.
/// Preserves `live_mode` on the returned runtime copy whenever `patch.mode` is `None`.
fn apply_quick_settings_patch(
    persisted: &mut Config,
    patch: &QuickSettingsPatch,
    cfg_path: &Path,
    live_mode: AgentMode,
) -> std::result::Result<Config, String> {
    persisted.ensure_provider_profiles();
    let base = &patch.baseline;

    let mut conflicts: Vec<&'static str> = Vec::new();
    let llm_profile_changed = persisted.providers.active_llm_id != base.active_llm_id;
    let dec_profile_changed = persisted.providers.active_decision_id != base.active_decision_id;

    if patch.llm_api_key.is_some()
        && (llm_profile_changed || persisted.llm.api_key != base.llm_api_key)
    {
        conflicts.push("LLM API key / active LLM provider");
    }
    if patch.llm_model.is_some() && (llm_profile_changed || persisted.llm.model != base.llm_model) {
        conflicts.push("LLM model");
    }
    if patch.llm_reasoning_effort.is_some()
        && (llm_profile_changed
            || !persisted
                .llm
                .reasoning_effort
                .trim()
                .eq_ignore_ascii_case(base.llm_reasoning_effort.trim()))
    {
        conflicts.push("Reasoning effort");
    }
    if patch.voice_api_key.is_some() && persisted.voice.api_key != base.voice_api_key {
        conflicts.push("AssemblyAI API key");
    }
    if patch.decision_api_key.is_some()
        && (dec_profile_changed || persisted.decision.api_key != base.decision_api_key)
    {
        conflicts.push("SubQ API key / active decision provider");
    }
    if patch.decision_enabled.is_some() && persisted.decision.enabled != base.decision_enabled {
        conflicts.push("SubQ enabled toggle");
    }
    if patch.voice_hotkey.is_some() && persisted.hotkeys.voice_toggle != base.voice_hotkey {
        conflicts.push("Voice hotkey");
    }
    if patch.text_hotkey.is_some() && persisted.hotkeys.text_input != base.text_hotkey {
        conflicts.push("Text hotkey");
    }
    if patch.bar_position.is_some() && persisted.hud.bar_position != base.bar_position {
        conflicts.push("HUD bar position");
    }
    if patch.mode.is_some() && persisted.general.mode != base.mode {
        conflicts.push("Default mode");
    }
    if !conflicts.is_empty() {
        return Err(format!(
            "Settings were updated elsewhere while Quick Settings was open ({}). Close and reopen Quick Settings to apply changes cleanly.",
            conflicts.join(", ")
        ));
    }

    let editing_llm = patch.llm_api_key.is_some()
        || patch.llm_model.is_some()
        || patch.llm_reasoning_effort.is_some();

    if let Some(ref key) = patch.llm_api_key {
        persisted.llm.api_key = key.clone();
    }
    if let Some(ref model) = patch.llm_model {
        persisted.llm.model = model.clone();
    }
    if let Some(ref effort) = patch.llm_reasoning_effort {
        persisted.llm.reasoning_effort = effort.clone();
    }
    if editing_llm {
        if let Some(p) = persisted
            .providers
            .llm_providers
            .iter_mut()
            .find(|p| p.id == persisted.providers.active_llm_id)
        {
            if let Some(ref key) = patch.llm_api_key {
                p.api_key = key.clone();
            }
            if let Some(ref model) = patch.llm_model {
                p.model = model.clone();
            }
            if let Some(ref effort) = patch.llm_reasoning_effort {
                p.reasoning_effort = effort.clone();
            }
        }
    }

    if let Some(ref key) = patch.voice_api_key {
        persisted.voice.api_key = key.clone();
    }

    if let Some(enabled) = patch.decision_enabled {
        persisted.decision.enabled = enabled;
        persisted.ensure_decision_profile_selectable_when_enabled();
    }
    if let Some(ref key) = patch.decision_api_key {
        persisted.decision.api_key = key.clone();
        if let Some(p) = persisted
            .providers
            .decision_providers
            .iter_mut()
            .find(|p| p.id == persisted.providers.active_decision_id && p.kind != "local_only")
        {
            p.api_key = key.clone();
        }
    }

    if let Some(ref hk) = patch.voice_hotkey {
        persisted.hotkeys.voice_toggle = hk.clone();
    }
    if let Some(ref hk) = patch.text_hotkey {
        persisted.hotkeys.text_input = hk.clone();
    }
    if let Some(bar) = patch.bar_position {
        persisted.hud.bar_position = bar;
    }
    if let Some(mode) = patch.mode {
        persisted.general.mode = mode;
    }

    persisted.apply_active_providers();

    // Validate the merged hotkey pair against itself so partial edits never collide.
    let voice_spec = HotkeySpec::parse(&persisted.hotkeys.voice_toggle)
        .map_err(|e| format!("Invalid voice hotkey: {e}"))?;
    let text_spec = HotkeySpec::parse(&persisted.hotkeys.text_input)
        .map_err(|e| format!("Invalid text hotkey: {e}"))?;
    if voice_spec.ctrl == text_spec.ctrl
        && voice_spec.alt == text_spec.alt
        && voice_spec.shift == text_spec.shift
        && voice_spec.win == text_spec.win
        && voice_spec.vk_code == text_spec.vk_code
    {
        return Err("Voice and text hotkeys must be different.".to_string());
    }

    let persisted_report = persisted.validate(cfg_path.to_path_buf());
    if !persisted_report.errors.is_empty() {
        return Err(persisted_report.errors.join("; "));
    }
    let mut runtime_cfg = persisted.with_env_overrides();
    if patch.mode.is_none() {
        runtime_cfg.general.mode = live_mode;
    }
    let runtime_report = runtime_cfg.validate(cfg_path.to_path_buf());
    if !runtime_report.errors.is_empty() {
        return Err(runtime_report.errors.join("; "));
    }
    Ok(runtime_cfg)
}

#[allow(clippy::too_many_arguments)]
async fn start_voice_session(
    backend: &WinPlatformBackend,
    engine: Arc<AgentEngine>,
    control_state: Arc<ControlState>,
    voice_state: Arc<AsyncMutex<VoiceState>>,
    dict_rev: Arc<AtomicU64>,
    keyterms_sync_lock: Arc<AsyncMutex<()>>,
    cfg: &Config,
    gen_id: u64,
    start_dict_rev: u64,
    cancel: CancellationToken,
) -> Result<()> {
    let clear_if_owner = |vs: &mut VoiceState| {
        if vs.connecting.as_ref().map(|p| p.gen_id) == Some(gen_id) {
            vs.connecting = None;
        }
    };

    if cancel.is_cancelled() {
        clear_if_owner(&mut *voice_state.lock().await);
        return Ok(());
    }

    let session_id = NEXT_VOICE_SESSION_ID.fetch_add(1, Ordering::SeqCst);
    let session_format_turns = cfg.voice.format_turns;

    let (raw_pcm_tx, mut raw_pcm_rx) = mpsc::channel::<Vec<u8>>(32);
    let (ws_pcm_tx, ws_pcm_rx) = mpsc::channel::<Vec<u8>>(32);
    let (level_tx, mut level_rx) = mpsc::unbounded_channel::<f32>();
    let muted = Arc::new(AtomicBool::new(false));
    let dispatch_enabled = Arc::new(AtomicBool::new(true));

    let mic_guard = backend.start_mic_capture(cfg.voice.sample_rate, raw_pcm_tx, level_tx)?;
    if cancel.is_cancelled() {
        drop(mic_guard);
        clear_if_owner(&mut *voice_state.lock().await);
        return Ok(());
    }

    let aai_client = AssemblyAiClient::new(cfg)?;
    let (handle, mut event_rx) = tokio::select! {
        _ = cancel.cancelled() => {
            drop(mic_guard);
            clear_if_owner(&mut *voice_state.lock().await);
            return Ok(());
        }
        res = aai_client.connect(ws_pcm_rx) => res?,
    };

    if cancel.is_cancelled() {
        drop(mic_guard);
        handle.shutdown(Duration::from_millis(300)).await;
        clear_if_owner(&mut *voice_state.lock().await);
        return Ok(());
    }

    // Gate PCM forwarding, audio-level forwarding, AND event reading on the SAME publication
    // decision under `voice_state` so a cancelled/muted startup can NEVER forward microphone
    // audio to AssemblyAI before publication succeeds.
    let (fwd_ready_tx, fwd_ready_rx) = oneshot::channel::<()>();
    let (lvl_ready_tx, lvl_ready_rx) = oneshot::channel::<()>();
    let (ready_tx, ready_rx) = oneshot::channel::<()>();

    // Gate raw PCM audio with instant mic mute toggle (sends digital silence while muted
    // so AssemblyAI WebSocket stays alive without hearing background noise)
    let fwd_muted = muted.clone();
    let forward_task = tokio::spawn(async move {
        if fwd_ready_rx.await.is_err() {
            return;
        }
        while let Some(chunk) = raw_pcm_rx.recv().await {
            let payload = if fwd_muted.load(Ordering::Relaxed) {
                vec![0u8; chunk.len()]
            } else {
                chunk
            };
            if ws_pcm_tx.send(payload).await.is_err() {
                break;
            }
        }
    });

    // Forward live mic RMS energy levels into HUD (zeroed while muted)
    let level_engine = engine.clone();
    let lvl_muted = muted.clone();
    let level_task = tokio::spawn(async move {
        if lvl_ready_rx.await.is_err() {
            return;
        }
        while let Some(rms) = level_rx.recv().await {
            if !lvl_muted.load(Ordering::Relaxed) {
                level_engine.push_audio_level(rms);
            }
        }
    });

    let reader_engine = engine.clone();
    let reader_state = control_state;
    let reader_voice_state = voice_state.clone();
    let reader_dispatch = dispatch_enabled.clone();
    let reader_task = tokio::spawn(async move {
        if ready_rx.await.is_err() {
            return;
        }
        let mut saw_terminated = false;
        while let Some(evt) = event_rx.recv().await {
            if !reader_dispatch.load(Ordering::Acquire) {
                break;
            }
            if matches!(evt, VoiceEvent::Terminated) {
                saw_terminated = true;
            }
            if let Some(command) = reader_engine.handle_voice_event(evt, session_format_turns) {
                if reader_dispatch.load(Ordering::Acquire) {
                    spawn_command_execution(
                        reader_engine.clone(),
                        reader_state.clone(),
                        command,
                        "voice".to_string(),
                    );
                }
            }
        }
        // Apply synthetic EOF `Terminated` transition WHILE this dead session still owns
        // `voice_state` (before releasing the lock) so a replacement session started right after
        // can never have its Listening HUD hidden by the old reader.
        {
            let mut vs = reader_voice_state.lock().await;
            if vs.active.as_ref().map(|s| s.id) == Some(session_id) {
                if !saw_terminated {
                    let _ = reader_engine
                        .handle_voice_event(VoiceEvent::Terminated, session_format_turns);
                }
                if let Some(dead) = vs.active.take() {
                    dead.dispatch_enabled.store(false, Ordering::Release);
                    dead.forward_task.abort();
                    dead.level_task.abort();
                }
            }
        }
    });

    let session = ActiveVoiceSession {
        id: session_id,
        handle,
        _mic_guard: mic_guard,
        muted,
        dispatch_enabled,
        forward_task,
        reader_task,
        level_task,
    };

    let (prev, needs_dict_sync) = {
        let mut vs = voice_state.lock().await;
        let still_owner = vs.connecting.as_ref().map(|p| p.gen_id) == Some(gen_id);
        if cancel.is_cancelled() || !still_owner {
            if still_owner {
                vs.connecting = None;
            }
            drop(vs);
            drop(fwd_ready_tx);
            drop(lvl_ready_tx);
            drop(ready_tx);
            stop_voice_session(session).await;
            return Ok(());
        }
        vs.connecting = None;
        let old = take_active_and_disable(&mut vs);
        vs.active = Some(session);
        let needs_sync = dict_rev.load(Ordering::SeqCst) != start_dict_rev;
        (old, needs_sync)
    };
    let _ = fwd_ready_tx.send(());
    let _ = lvl_ready_tx.send(());
    let _ = ready_tx.send(());

    if let Some(old) = prev {
        stop_voice_session(old).await;
    }

    if needs_dict_sync {
        spawn_keyterms_sync(
            &tokio::runtime::Handle::current(),
            voice_state,
            keyterms_sync_lock,
            engine,
        );
    }

    Ok(())
}

async fn stop_voice_session(session: ActiveVoiceSession) {
    let ActiveVoiceSession {
        handle,
        _mic_guard,
        dispatch_enabled,
        forward_task,
        reader_task,
        level_task,
        ..
    } = session;
    // Invalidate command dispatch and stop the reader BEFORE awaiting graceful socket
    // teardown so late in-transit transcripts cannot start new tasks during shutdown.
    dispatch_enabled.store(false, Ordering::Release);
    reader_task.abort();
    // Always stop local audio capture and forwarding first so a stalled WebSocket can never
    // keep the microphone open.
    forward_task.abort();
    level_task.abort();
    drop(_mic_guard);
    handle.shutdown(Duration::from_millis(500)).await;
}

/// Executes a command while keeping the Skysurf bar and voice session continuously alive
/// until the user explicitly clicks the × close button or presses the hotkey again.
fn spawn_command_execution(
    engine: Arc<AgentEngine>,
    control_state: Arc<ControlState>,
    command: String,
    source: String,
) {
    tokio::spawn(async move {
        let res = engine.execute_command(command.clone()).await;
        match res {
            Ok(task) => {
                control_state.record_history(HistoryEntry {
                    id: uuid::Uuid::new_v4().to_string(),
                    timestamp_ms: now_epoch_ms(),
                    source,
                    command,
                    summary: task.summary,
                    tier_used: task.tier_used,
                    elapsed_ms: task.elapsed_ms,
                    ok: task.completed && !task.cancelled,
                });
            }
            Err(err) => {
                control_state.record_history(HistoryEntry {
                    id: uuid::Uuid::new_v4().to_string(),
                    timestamp_ms: now_epoch_ms(),
                    source,
                    command,
                    summary: err.to_string(),
                    tier_used: "error".to_string(),
                    elapsed_ms: 0,
                    ok: false,
                });
            }
        }
    });
}

async fn run_check_config(cfg: &Config, path: &Path) -> Result<()> {
    let report = cfg.validate(path.to_path_buf());
    println!("Skysurf Config Check");
    println!("  Config path : {}", report.path.display());
    println!("  Mode        : {}", cfg.general.mode);
    println!("  Bar position: {:?}", cfg.hud.bar_position);
    println!("  Voice hotkey: {}", cfg.hotkeys.voice_toggle);
    println!("  Text hotkey : {}", cfg.hotkeys.text_input);
    println!("  LLM model   : {} ({})", cfg.llm.model, cfg.llm.base_url);
    println!(
        "  SubQ model  : {} (enabled={}, key={})",
        cfg.decision.model,
        cfg.decision.enabled,
        if cfg.has_subq_key() { "set" } else { "unset" }
    );
    println!(
        "  AssemblyAI  : {} (region={}, key={}, dictionary={} terms)",
        cfg.voice.speech_model,
        cfg.voice.region,
        if cfg.has_voice_key() { "set" } else { "unset" },
        cfg.voice.sanitized_dictionary().len()
    );

    for w in &report.warnings {
        println!("  [WARN] {w}");
    }
    for e in &report.errors {
        println!("  [ERR]  {e}");
    }

    if cfg.has_llm_key() {
        match ExperientialClient::new(cfg.llm.clone()) {
            Ok(client) => match client.health_check().await {
                Ok(info) => println!("  [OK]   LLM gateway reachable ({info})"),
                Err(e) => println!("  [FAIL] LLM gateway check failed: {e}"),
            },
            Err(e) => println!("  [FAIL] LLM client error: {e}"),
        }
    }

    if cfg.has_subq_key() {
        match SubqClient::new(cfg.decision.clone()) {
            Ok(client) => match client.triage_command("turn volume up", None, &[]).await {
                Ok(t) => println!(
                    "  [OK]   SubQ Snap 1.3 reachable (route={:?}, {}ms)",
                    t.route, t.elapsed_ms
                ),
                Err(e) => println!("  [FAIL] SubQ Snap 1.3 check failed: {e}"),
            },
            Err(e) => println!("  [FAIL] SubQ client error: {e}"),
        }
    }

    if cfg.has_voice_key() {
        match AssemblyAiClient::new(cfg) {
            Ok(client) => match client.verify_connection().await {
                Ok(info) => println!("  [OK]   {info}"),
                Err(e) => println!("  [FAIL] AssemblyAI check failed: {e}"),
            },
            Err(e) => println!("  [FAIL] AssemblyAI client error: {e}"),
        }
    }

    if !report.errors.is_empty() {
        anyhow::bail!("Configuration has {} error(s)", report.errors.len());
    }
    Ok(())
}

/// Renders crisp visual preview PNGs of all Skysurf HUD pill states, full-screen cursor &
/// annotation overlays, and tray icons for QA inspection.
fn render_visual_demo(out_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(out_dir)?;
    let renderer = SkysurfRenderer::new();
    let now = now_epoch_ms();

    let hud_cases: Vec<(&str, HudState)> = vec![
        (
            "hud_listening.png",
            HudState {
                phase: HudPhase::Listening,
                mode: AgentMode::Drive,
                position: BarPosition::Top,
                headline: "Open Settings and show me where dark mode is".into(),
                audio_levels: vec![
                    0.18, 0.35, 0.62, 0.88, 0.74, 0.95, 0.82, 0.58, 0.42, 0.66, 0.48, 0.22,
                ],
                tick_ms: 1200,
                ..HudState::default()
            },
        ),
        (
            "hud_acting.png",
            HudState {
                phase: HudPhase::Acting,
                mode: AgentMode::Drive,
                position: BarPosition::Top,
                headline: "Clicking \"Personalization\"".into(),
                step: 2,
                max_steps: 16,
                active_tool: Some(ToolCallBadge {
                    icon: "cursor".into(),
                    label: "Clicking \"Personalization\"".into(),
                    tier: "DeepSeek V4.1 Flash".into(),
                    elapsed_ms: Some(142),
                    ok: None,
                }),
                tick_ms: 850,
                task_elapsed_ms: 680,
                ..HudState::default()
            },
        ),
        (
            "hud_confirming.png",
            HudState {
                phase: HudPhase::Confirming,
                mode: AgentMode::Drive,
                position: BarPosition::Top,
                headline: "Delete 12 temp files in Downloads".into(),
                confirm: Some(ConfirmPrompt {
                    id: "c1".into(),
                    prompt_id: 1,
                    summary: "Delete 12 temp files in Downloads".into(),
                    reason: "SubQ Snap safety gate: High risk".into(),
                    risk: RiskLevel::High,
                }),
                tick_ms: 3600,
                ..HudState::default()
            },
        ),
        (
            "hud_text_input.png",
            HudState {
                phase: HudPhase::TextInput,
                mode: AgentMode::Guide,
                position: BarPosition::Bottom,
                text_input: "Where do I enable Night Light?".into(),
                text_focused: true,
                tick_ms: 400,
                ..HudState::default()
            },
        ),
        (
            "hud_done.png",
            HudState {
                phase: HudPhase::Done,
                mode: AgentMode::Drive,
                position: BarPosition::Top,
                headline: "Enabled Windows Dark Mode in Personalization".into(),
                tick_ms: 5000,
                ..HudState::default()
            },
        ),
    ];

    for (name, state) in hud_cases {
        let out = renderer.render_hud_pill(&state, 1.5);
        out.surface
            .save_png(&out_dir.join(name))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }

    let overlay = OverlayState {
        cursor: CursorVisualState {
            visible: true,
            x: 560.0,
            y: 430.0,
            from_x: 340.0,
            from_y: 280.0,
            target_x: 560.0,
            target_y: 430.0,
            move_started_ms: now.saturating_sub(170),
            move_duration_ms: 170,
            action_tag: Some("Clicking \"Choose your color\"".into()),
        },
        ripples: vec![ClickRipple {
            x: 560.0,
            y: 430.0,
            button: MouseButton::Left,
            double_click: false,
            created_at_ms: now.saturating_sub(140),
            duration_ms: 480,
        }],
        drag_trails: vec![DragTrail {
            from_x: 180.0,
            from_y: 620.0,
            to_x: 360.0,
            to_y: 620.0,
            created_at_ms: now.saturating_sub(200),
            duration_ms: 900,
        }],
        annotations: vec![
            Annotation {
                id: "a1".into(),
                kind: AnnotationKind::Spotlight,
                x: 470.0,
                y: 365.0,
                width: 240.0,
                height: 115.0,
                to_x: None,
                to_y: None,
                label: Some("1. Switch app mode to Dark".into()),
                color: AnnotationColor::White,
                duration_ms: 0,
                created_at_ms: now.saturating_sub(600),
            },
            Annotation {
                id: "a2".into(),
                kind: AnnotationKind::Arrow,
                x: 330.0,
                y: 260.0,
                width: 0.0,
                height: 0.0,
                to_x: Some(468.0),
                to_y: Some(390.0),
                label: Some("Look here".into()),
                color: AnnotationColor::Amber,
                duration_ms: 0,
                created_at_ms: now.saturating_sub(600),
            },
            Annotation {
                id: "a3".into(),
                kind: AnnotationKind::Circle,
                x: 840.0,
                y: 190.0,
                width: 48.0,
                height: 48.0,
                to_x: None,
                to_y: None,
                label: Some("Quick Settings".into()),
                color: AnnotationColor::Emerald,
                duration_ms: 0,
                created_at_ms: now.saturating_sub(600),
            },
            Annotation {
                id: "a4".into(),
                kind: AnnotationKind::Callout,
                x: 160.0,
                y: 180.0,
                width: 220.0,
                height: 54.0,
                to_x: None,
                to_y: None,
                label: Some("Skysurf Guide Mode active".into()),
                color: AnnotationColor::Violet,
                duration_ms: 0,
                created_at_ms: now.saturating_sub(600),
            },
        ],
        tick_ms: now,
    };

    let canvas = renderer.render_overlay_canvas(&overlay, 1280, 720, 1.0);
    canvas
        .save_png(&out_dir.join("overlay_annotations_demo.png"))
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    for (name, st) in [
        ("tray_idle.png", TrayState::Idle),
        ("tray_listening.png", TrayState::Listening),
        ("tray_acting.png", TrayState::Acting),
        ("tray_confirming.png", TrayState::Confirming),
        ("tray_error.png", TrayState::Error),
    ] {
        renderer
            .render_tray_icon(st, 64)
            .save_png(&out_dir.join(name))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }

    println!("Rendered Skysurf visual previews to {}", out_dir.display());
    Ok(())
}

/// Acquires an exclusive non-blocking OS lock file next to `cfg_path` for the lifetime of the
/// process so a second Skysurf instance cannot load stale paired-device grants or overwrite
/// revocations performed by the active instance.
fn acquire_instance_lock(cfg_path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = cfg_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create config directory {}", parent.display())
            })?;
        }
    }
    let file_name = cfg_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.toml");
    let lock_path = cfg_path.with_file_name(format!(".{file_name}.lock"));
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .with_context(|| format!("Failed opening instance lock {}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!(
                "Another Skysurf instance is already running for {} (lock held at {}). Close the existing instance first.",
                cfg_path.display(),
                lock_path.display()
            );
        }
        Err(std::fs::TryLockError::Error(e)) => Err(anyhow::Error::new(e).context(format!(
            "Failed locking instance file {}",
            lock_path.display()
        ))),
    }
}

/// Surfaces a successful save that still needs revocation journal recovery. The HUD warning is
/// shown only once no task or confirmation prompt is active, so it never replaces (and strands)
/// a pending Allow/Cancel prompt or the running task's status.
fn report_save_warning(engine: &Arc<AgentEngine>, res: &Result<SaveOutcome>) {
    let Some(msg) = res.as_ref().ok().and_then(SaveOutcome::warning) else {
        return;
    };
    warn!(warning = %msg, "Config saved but revocation journal needs recovery");
    let msg = msg.to_string();
    let engine = engine.clone();
    tokio::spawn(async move {
        while engine.is_busy() || engine.is_confirming() {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        engine.show_error(msg);
    });
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,reqwest=warn,hyper=warn"));

    let logs_dir = Config::logs_dir();
    if std::fs::create_dir_all(&logs_dir).is_ok() {
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs_dir.join("skysurf.log"))
        {
            let _ = fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .try_init();
            return;
        }
    }

    let _ = fmt().with_env_filter(filter).try_init();
}
