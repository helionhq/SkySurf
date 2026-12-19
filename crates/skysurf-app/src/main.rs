#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod server;

use anyhow::{Context, Result};
use clap::Parser;
use server::{start_control_server, ControlHooks, ControlServerHandle, ControlState, HistoryEntry};
use skysurf_agent::AgentEngine;
use skysurf_ai::{AssemblyAiClient, ExperientialClient, SubqClient, VoiceSessionHandle};
use skysurf_core::{
    now_epoch_ms, AgentMode, Annotation, AnnotationColor, AnnotationKind, BarPosition, ClickRipple,
    Config, ConfirmPrompt, CursorVisualState, DragTrail, HudHitAction, HudPhase, HudState,
    MouseButton, OverlayState, PlatformBackend, RiskLevel, ToolCallBadge, TrayState,
};
use skysurf_ui::SkysurfRenderer;
use skysurf_win::{MicCaptureGuard, ShellEvent, TextKeyEvent, WinPlatformBackend};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
            "-h" | "--help" | "-V" | "--version" | "--check-config" | "--run" | "--render-demo"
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

    /// Override mode to Guide (on-screen annotations only)
    #[arg(long)]
    guide: bool,

    /// Override mode to Dry-Run (plan without clicking or typing)
    #[arg(long)]
    dry_run: bool,

    /// Render PNG previews of all HUD pill states, overlay annotations, and tray icons into DIR
    #[arg(long, value_name = "DIR")]
    render_demo: Option<PathBuf>,
}

struct ActiveVoiceSession {
    id: u64,
    handle: VoiceSessionHandle,
    _mic_guard: MicCaptureGuard,
    muted: Arc<std::sync::atomic::AtomicBool>,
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

struct ShellControlHooks {
    backend: WinPlatformBackend,
    voice_slot: Arc<AsyncMutex<Option<ActiveVoiceSession>>>,
    runtime_handle: tokio::runtime::Handle,
}

impl ControlHooks for ShellControlHooks {
    fn on_config_saved(&self, cfg: &Config) {
        self.backend.apply_config(cfg);
        // Push updated custom dictionary terms live to an active AssemblyAI session if running,
        // releasing `voice_slot` BEFORE awaiting the bounded control channel so Stop/Quit never block.
        let terms = cfg.voice.sanitized_dictionary();
        let slot = self.voice_slot.clone();
        self.runtime_handle.spawn(async move {
            let ctrl = slot
                .lock()
                .await
                .as_ref()
                .map(|s| s.handle.control_handle());
            if let Some(ctrl) = ctrl {
                let _ =
                    tokio::time::timeout(Duration::from_secs(2), ctrl.update_keyterms(terms)).await;
            }
        });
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

    let (mut cfg, cfg_path) = Config::load_or_default(cli.config.as_deref())?;
    if cli.guide {
        cfg.general.mode = AgentMode::Guide;
    } else if cli.dry_run {
        cfg.general.mode = AgentMode::DryRun;
    }

    // Build a lean 2-worker Tokio runtime tailored for dual-core laptops (e.g. i7-6600U / 8GB RAM)
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("skysurf-rt")
        .enable_all()
        .build()
        .context("Failed to initialize Tokio runtime")?;

    if cli.check_config {
        return runtime.block_on(run_check_config(&cfg, &cfg_path));
    }

    let (win_backend, shell_rx) = WinPlatformBackend::new(cfg.clone())?;
    let backend_arc = Arc::new(win_backend.clone());
    let engine = Arc::new(AgentEngine::new(backend_arc.clone(), cfg.clone()));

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
        base_url = %cfg.llm.base_url,
        model = %cfg.llm.model,
        subq = cfg.has_subq_key(),
        voice = cfg.has_voice_key(),
        dictionary_terms = cfg.voice.sanitized_dictionary().len(),
        "Starting Skysurf native tray agent"
    );

    // Ensure config file exists so users can also edit it directly if desired
    if !cfg_path.exists() {
        if let Err(err) = cfg.save(&cfg_path) {
            warn!(
                path = %cfg_path.display(),
                error = %err,
                "Failed creating initial config file"
            );
        }
    }

    let voice_slot: Arc<AsyncMutex<Option<ActiveVoiceSession>>> = Arc::new(AsyncMutex::new(None));
    let hooks = Arc::new(ShellControlHooks {
        backend: win_backend.clone(),
        voice_slot: voice_slot.clone(),
        runtime_handle: runtime.handle().clone(),
    });
    let control_state = Arc::new(ControlState::new(engine.clone(), cfg_path.clone(), hooks));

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
            voice_slot,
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
) -> Result<String> {
    let mut guard = slot.lock().await;
    if let Some(handle) = guard.as_ref() {
        return Ok(handle.app_url());
    }
    let handle = start_control_server(
        control_state.clone(),
        cfg.remote.enabled && cfg.remote.bind_lan,
        cfg.remote.port,
    )
    .await?;
    let url = handle.app_url();
    *guard = Some(handle);
    Ok(url)
}

async fn cancel_voice_connecting(connecting: &Arc<AsyncMutex<Option<PendingVoiceConnect>>>) {
    if let Some(pending) = connecting.lock().await.take() {
        pending.cancel.cancel();
    }
}

#[allow(clippy::too_many_arguments)]
async fn spawn_voice_startup(
    backend: WinPlatformBackend,
    engine: Arc<AgentEngine>,
    control_state: Arc<ControlState>,
    voice_slot: Arc<AsyncMutex<Option<ActiveVoiceSession>>>,
    voice_connecting: Arc<AsyncMutex<Option<PendingVoiceConnect>>>,
    cfg: Config,
) {
    // Cancel any previous in-flight voice connection attempt so late handshakes cannot publish.
    cancel_voice_connecting(&voice_connecting).await;
    let gen_id = NEXT_VOICE_CONNECT_GEN.fetch_add(1, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    *voice_connecting.lock().await = Some(PendingVoiceConnect {
        gen_id,
        cancel: cancel.clone(),
    });

    engine.begin_listening();

    tokio::spawn(async move {
        let res = start_voice_session(
            &backend,
            engine.clone(),
            control_state,
            voice_slot,
            &cfg,
            cancel.clone(),
        )
        .await;

        {
            let mut slot = voice_connecting.lock().await;
            if slot.as_ref().map(|p| p.gen_id) == Some(gen_id) {
                *slot = None;
            }
        }

        if let Err(err) = res {
            if !cancel.is_cancelled() {
                error!(error = %err, "Failed starting voice session");
                engine.show_error(format!("Mic / Voice error: {err}"));
            }
        }
    });
}

async fn run_event_coordinator(
    backend: WinPlatformBackend,
    engine: Arc<AgentEngine>,
    control_state: Arc<ControlState>,
    voice_slot: Arc<AsyncMutex<Option<ActiveVoiceSession>>>,
    cfg_path: PathBuf,
    mut shell_rx: mpsc::UnboundedReceiver<ShellEvent>,
    open_app_on_start: bool,
) {
    let server_slot: Arc<AsyncMutex<Option<ControlServerHandle>>> = Arc::new(AsyncMutex::new(None));
    let voice_connecting: Arc<AsyncMutex<Option<PendingVoiceConnect>>> =
        Arc::new(AsyncMutex::new(None));

    // If Remote Control is enabled in config (or user passed --open-app), start server immediately
    let boot_cfg = engine.config_snapshot();
    if boot_cfg.remote.enabled || open_app_on_start {
        match ensure_control_server(&server_slot, &control_state, &boot_cfg).await {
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

    while let Some(event) = shell_rx.recv().await {
        match event {
            // Hotkey toggles the entire Skysurf session cleanly ON or OFF.
            // Once open, Skysurf stays active until the user clicks × or presses the hotkey again.
            ShellEvent::ToggleVoiceHotkey => {
                let is_open = engine.is_hud_visible()
                    || voice_slot.lock().await.is_some()
                    || voice_connecting.lock().await.is_some();
                if is_open {
                    cancel_voice_connecting(&voice_connecting).await;
                    if let Some(session) = voice_slot.lock().await.take() {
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
                    voice_slot.clone(),
                    voice_connecting.clone(),
                    cfg,
                )
                .await;
            }

            ShellEvent::TextInputHotkey => {
                if engine.is_hud_visible() && engine.is_text_input_open() {
                    cancel_voice_connecting(&voice_connecting).await;
                    if let Some(session) = voice_slot.lock().await.take() {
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
                    let has_voice = voice_slot.lock().await.is_some()
                        || voice_connecting.lock().await.is_some();
                    engine.interrupt_task(has_voice);
                } else {
                    cancel_voice_connecting(&voice_connecting).await;
                    if let Some(session) = voice_slot.lock().await.take() {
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
                    let guard = voice_slot.lock().await;
                    if let Some(session) = guard.as_ref() {
                        let next_muted = engine.toggle_mic_muted();
                        session
                            .muted
                            .store(next_muted, std::sync::atomic::Ordering::SeqCst);
                    } else {
                        drop(guard);
                        if voice_connecting.lock().await.is_some() {
                            // Voice connection is already in progress; cancel startup if user mutes.
                            cancel_voice_connecting(&voice_connecting).await;
                            let _ = engine.toggle_mic_muted();
                        } else {
                            let cfg = engine.config_snapshot();
                            if cfg.has_voice_key() {
                                spawn_voice_startup(
                                    backend.clone(),
                                    engine.clone(),
                                    control_state.clone(),
                                    voice_slot.clone(),
                                    voice_connecting.clone(),
                                    cfg,
                                )
                                .await;
                            } else {
                                let _ = engine.toggle_mic_muted();
                            }
                        }
                    }
                }
                // Clicking Stop (■) next to mic while working interrupts ONLY the current task
                // and leaves the bar open in idle state (showing × to close).
                HudHitAction::Stop => {
                    let has_voice = voice_slot.lock().await.is_some()
                        || voice_connecting.lock().await.is_some();
                    engine.interrupt_task(has_voice);
                }
                // Clicking Close (×) next to mic when idle ends the session and hides the bar.
                HudHitAction::Dismiss => {
                    cancel_voice_connecting(&voice_connecting).await;
                    if let Some(session) = voice_slot.lock().await.take() {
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
                            cancel_voice_connecting(&voice_connecting).await;
                            if let Some(session) = voice_slot.lock().await.take() {
                                stop_voice_session(session).await;
                            }
                        }
                    }
                }
                TextKeyEvent::Submit => {
                    if engine.is_confirming() {
                        engine.resolve_confirmation(true);
                    } else if let Some(cmd) = engine.take_text_input() {
                        spawn_command_execution(
                            engine.clone(),
                            control_state.clone(),
                            cmd,
                            "bar".to_string(),
                        );
                    }
                }
            },

            ShellEvent::TraySetMode(mode) => {
                let _commit_guard = control_state.config_commit_lock.lock().await;
                engine.set_mode(mode);
                let cfg = engine.config_snapshot();
                if let Err(err) = cfg.save(&cfg_path) {
                    warn!(error = %err, "Failed saving mode change to config");
                    engine.show_error(format!(
                        "Mode changed live, but config could not be saved and may revert on restart: {err}"
                    ));
                }
            }

            ShellEvent::TraySetBarPosition(pos) => {
                let _commit_guard = control_state.config_commit_lock.lock().await;
                engine.set_bar_position(pos);
                let cfg = engine.config_snapshot();
                backend.apply_config(&cfg);
                if let Err(err) = cfg.save(&cfg_path) {
                    warn!(error = %err, "Failed saving bar position change to config");
                    engine.show_error(format!(
                        "Bar position changed live, but config could not be saved and may revert on restart: {err}"
                    ));
                }
            }

            ShellEvent::TrayClearAnnotations => {
                backend.clear_annotations();
            }

            ShellEvent::TrayOpenApp => {
                let cfg = engine.config_snapshot();
                match ensure_control_server(&server_slot, &control_state, &cfg).await {
                    Ok(url) => {
                        if let Err(err) = backend.open_app_window(&url) {
                            warn!(error = %err, "Failed opening Skysurf App window; falling back to native settings");
                            backend.open_settings_dialog(cfg, cfg_path.clone());
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "Failed starting control server; falling back to native settings");
                        backend.open_settings_dialog(cfg, cfg_path.clone());
                    }
                }
            }

            ShellEvent::TrayOpenSettings => {
                let cfg = engine.config_snapshot();
                backend.open_settings_dialog(cfg, cfg_path.clone());
            }

            ShellEvent::TrayOpenLogs => {
                let logs = Config::logs_dir();
                let _ = std::fs::create_dir_all(&logs);
                let path_str = logs.to_string_lossy().to_string();
                let _ = backend.open_app(&path_str, &[]).await;
            }

            ShellEvent::TrayToggleStartup(enabled) => {
                let _commit_guard = control_state.config_commit_lock.lock().await;
                if let Err(err) = backend.set_startup_enabled(enabled) {
                    warn!(error = %err, "Failed toggling Windows startup entry");
                    engine.show_error(format!("Startup toggle failed: {err}"));
                } else {
                    let mut cfg = engine.config_snapshot();
                    cfg.general.start_on_login = enabled;
                    engine.update_config(cfg.clone());
                    if let Err(err) = cfg.save(&cfg_path) {
                        warn!(error = %err, "Failed saving startup preference to config");
                        engine.show_error(format!(
                            "Windows startup entry updated, but config could not be saved and may revert on restart: {err}"
                        ));
                    }
                }
            }

            ShellEvent::ConfigUpdated(mut new_cfg) => {
                info!(model = %new_cfg.llm.model, "Applying updated Skysurf configuration");
                let _commit_guard = control_state.config_commit_lock.lock().await;
                // Merge latest paired devices under the serialized commit lock so native settings
                // saves never overwrite paired-device records modified by the control server.
                let latest = engine.config_snapshot();
                new_cfg.remote.paired_devices = latest.remote.paired_devices;
                engine.update_config(new_cfg.clone());
                backend.apply_config(&new_cfg);
                // Release voice_slot before awaiting keyterms update so a stalled socket never blocks.
                let ctrl = voice_slot
                    .lock()
                    .await
                    .as_ref()
                    .map(|s| s.handle.control_handle());
                if let Some(ctrl) = ctrl {
                    let terms = new_cfg.voice.sanitized_dictionary();
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            ctrl.update_keyterms(terms),
                        )
                        .await;
                    });
                }
                if let Err(err) = new_cfg.save(&cfg_path) {
                    warn!(error = %err, "Failed saving updated config");
                    engine.show_error(format!(
                        "Settings applied live, but config could not be saved and may revert on restart: {err}"
                    ));
                }
            }

            ShellEvent::TrayQuit => {
                cancel_voice_connecting(&voice_connecting).await;
                if let Some(session) = voice_slot.lock().await.take() {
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

async fn start_voice_session(
    backend: &WinPlatformBackend,
    engine: Arc<AgentEngine>,
    control_state: Arc<ControlState>,
    voice_slot: Arc<AsyncMutex<Option<ActiveVoiceSession>>>,
    cfg: &Config,
    cancel: CancellationToken,
) -> Result<()> {
    if cancel.is_cancelled() {
        return Ok(());
    }

    let session_id = NEXT_VOICE_SESSION_ID.fetch_add(1, Ordering::SeqCst);
    let session_format_turns = cfg.voice.format_turns;

    let (raw_pcm_tx, mut raw_pcm_rx) = mpsc::channel::<Vec<u8>>(32);
    let (ws_pcm_tx, ws_pcm_rx) = mpsc::channel::<Vec<u8>>(32);
    let (level_tx, mut level_rx) = mpsc::unbounded_channel::<f32>();
    let muted = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let mic_guard = backend.start_mic_capture(cfg.voice.sample_rate, raw_pcm_tx, level_tx)?;
    if cancel.is_cancelled() {
        drop(mic_guard);
        return Ok(());
    }

    let aai_client = AssemblyAiClient::new(cfg)?;
    let (handle, mut event_rx) = tokio::select! {
        _ = cancel.cancelled() => {
            drop(mic_guard);
            return Ok(());
        }
        res = aai_client.connect(ws_pcm_rx) => res?,
    };

    if cancel.is_cancelled() {
        drop(mic_guard);
        handle.shutdown(Duration::from_millis(300)).await;
        return Ok(());
    }

    // Gate raw PCM audio with instant mic mute toggle (sends digital silence while muted
    // so AssemblyAI WebSocket stays alive without hearing background noise)
    let fwd_muted = muted.clone();
    let forward_task = tokio::spawn(async move {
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
        while let Some(rms) = level_rx.recv().await {
            if !lvl_muted.load(Ordering::Relaxed) {
                level_engine.push_audio_level(rms);
            }
        }
    });

    // Gate the reader task on `ready_rx` so the session is ALWAYS published into `voice_slot`
    // BEFORE EOF cleanup can inspect `voice_slot`, preventing an immediate disconnect from
    // leaving a dead session and open mic guard behind.
    let (ready_tx, ready_rx) = oneshot::channel::<()>();
    let reader_engine = engine.clone();
    let reader_state = control_state;
    let reader_slot = voice_slot.clone();
    let reader_task = tokio::spawn(async move {
        if ready_rx.await.is_err() {
            return;
        }
        while let Some(evt) = event_rx.recv().await {
            if let Some(command) = reader_engine.handle_voice_event(evt, session_format_turns) {
                spawn_command_execution(
                    reader_engine.clone(),
                    reader_state.clone(),
                    command,
                    "voice".to_string(),
                );
            }
        }
        let mut guard = reader_slot.lock().await;
        if guard.as_ref().map(|s| s.id) == Some(session_id) {
            if let Some(dead) = guard.take() {
                dead.forward_task.abort();
                dead.level_task.abort();
            }
        }
    });

    let session = ActiveVoiceSession {
        id: session_id,
        handle,
        _mic_guard: mic_guard,
        muted,
        forward_task,
        reader_task,
        level_task,
    };

    let prev = {
        let mut guard = voice_slot.lock().await;
        if cancel.is_cancelled() {
            drop(guard);
            drop(ready_tx);
            stop_voice_session(session).await;
            return Ok(());
        }
        guard.replace(session)
    };
    let _ = ready_tx.send(());

    if let Some(old) = prev {
        stop_voice_session(old).await;
    }

    Ok(())
}

async fn stop_voice_session(session: ActiveVoiceSession) {
    let ActiveVoiceSession {
        handle,
        _mic_guard,
        forward_task,
        reader_task,
        level_task,
        ..
    } = session;
    // Always stop local audio capture and forwarding first so a stalled WebSocket can never
    // keep the microphone open.
    forward_task.abort();
    level_task.abort();
    drop(_mic_guard);
    handle.shutdown(Duration::from_millis(500)).await;
    reader_task.abort();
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
