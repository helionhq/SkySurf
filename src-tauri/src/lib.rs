//! Skysurf: a desktop app that lets an AI operate your computer.

mod agent;
mod codex_auth;
mod computer;
mod history;
mod platform;
mod settings;
mod uia;
mod voice;

use agent::engine::{AgentEvent, Engine, EventSink, Submitted};
use computer::InputHooks;
use history::History;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::json;
use settings::{Provider, Settings, SettingsStore};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, WebviewWindow, WindowEvent};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
use tokio_util::sync::CancellationToken;
use voice::{Voice, VoiceSink};

pub struct AppState {
    store: Arc<SettingsStore>,
    history: Arc<History>,
    engine: Arc<Engine>,
    voice: Voice,
    session_open: AtomicBool,
    session_point: Mutex<(i32, i32)>,
    voice_state: Mutex<String>,
    hotkey_error: Mutex<Option<String>>,
    login_cancel: Mutex<Option<CancellationToken>>,
}

fn state(app: &AppHandle) -> tauri::State<'_, AppState> {
    app.state::<AppState>()
}

fn bar(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("bar")
}

fn raw_hwnd(_w: &WebviewWindow) -> Option<isize> {
    #[cfg(windows)]
    {
        _w.hwnd().ok().map(|h| h.0 as isize)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Event plumbing
// ---------------------------------------------------------------------------------------------

struct Sink {
    app: AppHandle,
}

impl EventSink for Sink {
    fn agent(&self, ev: AgentEvent) {
        let _ = self.app.emit("agent", &ev);
    }

    fn history_changed(&self) {
        let _ = self.app.emit("history", ());
    }

    fn running_changed(&self, running: bool) {
        platform::arm_escape(running);
        if running {
            // If the task came from the main window, hand focus back to the app the user was in.
            platform::focus_last_external_window();
        }
    }
}

impl VoiceSink for Sink {
    fn state(&self, st: &str, message: Option<String>) {
        *state(&self.app).voice_state.lock() = st.to_string();
        let _ = self.app.emit(
            "voice",
            json!({"type": "state", "state": st, "message": message}),
        );
    }

    fn partial(&self, text: &str) {
        let _ = self
            .app
            .emit("voice", json!({"type": "partial", "text": text}));
    }

    fn level(&self, rms: f32) {
        let _ = self.app.emit("voice", json!({"type": "level", "rms": rms}));
    }

    fn final_text(&self, text: String) {
        let st = state(&self.app);
        if !st.session_open.load(Ordering::Relaxed) || st.voice.is_muted() {
            return;
        }
        let point = *st.session_point.lock();
        let outcome = st.engine.submit(text.clone(), "voice", point);
        let _ = self.app.emit(
            "voice",
            json!({"type": "final", "text": text, "outcome": format!("{outcome:?}")}),
        );
    }
}

/// Makes the bar click-through while the agent uses the mouse.
struct BarHooks {
    app: AppHandle,
}

impl InputHooks for BarHooks {
    fn before_mouse(&self) {
        if let Some(b) = bar(&self.app) {
            if b.is_visible().unwrap_or(false) {
                let _ = b.set_ignore_cursor_events(true);
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }

    fn after_mouse(&self) {
        if let Some(b) = bar(&self.app) {
            let _ = b.set_ignore_cursor_events(false);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Session (the floating bar + continuous voice)
// ---------------------------------------------------------------------------------------------

fn cursor_point(app: &AppHandle) -> (i32, i32) {
    app.cursor_position()
        .map(|p| (p.x as i32, p.y as i32))
        .unwrap_or((0, 0))
}

/// Logical width of the bar window (matches `tauri.conf.json` and `src/bar/Bar.tsx`).
const BAR_WIDTH: f64 = 464.0;

fn position_bar(app: &AppHandle, b: &WebviewWindow, point: (i32, i32)) {
    let monitor = app
        .monitor_from_point(point.0 as f64, point.1 as f64)
        .ok()
        .flatten()
        .or_else(|| app.primary_monitor().ok().flatten());
    if let Some(m) = monitor {
        let area = m.work_area();
        // A hidden window can report a zero size, so centre using the bar's fixed logical width.
        let width = (BAR_WIDTH * m.scale_factor()).round() as i32;
        let x = area.position.x + (area.size.width as i32 - width) / 2;
        // Pill sits 14px below the top of the work area (the window has a 2px bleed margin).
        let y = area.position.y + (12.0 * m.scale_factor()).round() as i32;
        let _ = b.set_position(PhysicalPosition::new(x, y));
    }
}

fn start_voice(app: &AppHandle) {
    let st = state(app);
    let s = st.store.get();
    if s.voice.enabled && s.has_voice() {
        st.voice.start(
            s.voice.assemblyai_key.clone(),
            s.voice.keyterms.clone(),
            Arc::new(Sink { app: app.clone() }),
        );
    } else {
        *st.voice_state.lock() = "off".into();
        let _ = app.emit("voice", json!({"type": "state", "state": "off"}));
    }
}

/// Shows the status bar and starts listening. The bar never takes keyboard focus.
fn open_session(app: &AppHandle) {
    let st = state(app);
    let Some(b) = bar(app) else { return };
    if st.session_open.swap(true, Ordering::SeqCst) {
        return;
    }
    let point = cursor_point(app);
    *st.session_point.lock() = point;
    st.engine.reset_conversation();
    position_bar(app, &b, point);
    let _ = b.show();
    let _ = app.emit("session", json!({"open": true}));
    start_voice(app);
}

fn close_session(app: &AppHandle) {
    let st = state(app);
    st.voice.stop();
    st.engine.stop();
    st.engine.reset_conversation();
    st.session_open.store(false, Ordering::SeqCst);
    if let Some(b) = bar(app) {
        let _ = b.hide();
    }
    let _ = app.emit("session", json!({"open": false}));
    platform::focus_last_external_window();
}

fn toggle_session(app: &AppHandle) {
    if state(app).session_open.load(Ordering::SeqCst) {
        close_session(app);
    } else {
        open_session(app);
    }
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn register_hotkey(app: &AppHandle, hotkey: &str) -> Result<(), String> {
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    let result = gs.register(hotkey).map_err(|e| {
        tracing::warn!("hotkey {hotkey} failed: {e}");
        let msg = e.to_string();
        if msg.contains("already registered") || msg.contains("AlreadyRegistered") {
            format!("{hotkey} is already used by another app. Pick a different shortcut.")
        } else {
            format!("{hotkey} couldn't be set up. Try a different shortcut.")
        }
    });
    *state(app).hotkey_error.lock() = result.as_ref().err().cloned();
    result
}

fn apply_autostart(app: &AppHandle, enabled: bool) {
    let al = app.autolaunch();
    let res = if enabled { al.enable() } else { al.disable() };
    if let Err(e) = res {
        tracing::warn!("autostart update failed: {e}");
    }
}

// ---------------------------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------------------------

#[derive(Serialize)]
struct Bootstrap {
    settings: Settings,
    history: Vec<history::HistoryEntry>,
    session_open: bool,
    running: bool,
    muted: bool,
    voice_state: String,
    hotkey_error: Option<String>,
    version: String,
    os: String,
}

#[tauri::command]
fn get_bootstrap(app: AppHandle) -> Bootstrap {
    let st = state(&app);
    let voice_state = st.voice_state.lock().clone();
    let hotkey_error = st.hotkey_error.lock().clone();
    Bootstrap {
        settings: st.store.get(),
        history: st.history.list(),
        session_open: st.session_open.load(Ordering::SeqCst),
        running: st.engine.is_running(),
        muted: st.voice.is_muted(),
        voice_state,
        hotkey_error,
        version: app.package_info().version.to_string(),
        os: std::env::consts::OS.to_string(),
    }
}

#[tauri::command]
fn save_settings(app: AppHandle, settings: Settings) -> Result<Settings, String> {
    let st = state(&app);
    let before = st.store.get();
    let saved = st
        .store
        .update(|s| {
            // The ChatGPT token is managed by sign-in/out, never overwritten from the UI copy.
            let auth = s.chatgpt.auth.clone();
            *s = settings;
            s.chatgpt.auth = auth;
        })
        .map_err(|e| e.to_string())?;
    if saved.hotkey != before.hotkey || st.hotkey_error.lock().is_some() {
        let _ = register_hotkey(&app, &saved.hotkey);
    }
    if saved.launch_at_login != before.launch_at_login {
        apply_autostart(&app, saved.launch_at_login);
    }
    let voice_changed = saved.voice.assemblyai_key != before.voice.assemblyai_key
        || saved.voice.enabled != before.voice.enabled
        || saved.voice.keyterms != before.voice.keyterms;
    if voice_changed && st.session_open.load(Ordering::SeqCst) {
        st.voice.stop();
        start_voice(&app);
    }
    st.engine.reset_conversation();
    let _ = app.emit("settings", &saved);
    Ok(saved)
}

#[tauri::command]
fn run_command(app: AppHandle, text: String, source: String) -> String {
    let st = state(&app);
    if source == "app" {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.hide();
        }
        open_session(&app);
        std::thread::sleep(Duration::from_millis(150));
    }
    let point = *st.session_point.lock();
    let outcome = st.engine.submit(text, &source, point);
    match outcome {
        Submitted::Started(_) => "started",
        Submitted::Interjected => "interjected",
        Submitted::Stopped => "stopped",
        Submitted::Ignored => "ignored",
    }
    .to_string()
}

#[tauri::command]
fn stop_task(app: AppHandle) -> bool {
    state(&app).engine.stop()
}

#[tauri::command]
fn open_session_cmd(app: AppHandle) {
    open_session(&app);
}

#[tauri::command]
fn close_session_cmd(app: AppHandle) {
    close_session(&app);
}

#[tauri::command]
fn set_muted(app: AppHandle, muted: bool) {
    let st = state(&app);
    if !st.voice.is_active() && !muted {
        st.voice.set_muted(false, &Sink { app: app.clone() });
        start_voice(&app);
        return;
    }
    st.voice.set_muted(muted, &Sink { app: app.clone() });
}

#[tauri::command]
fn open_main_window(app: AppHandle, section: Option<String>) {
    show_main(&app);
    if let Some(s) = section {
        let _ = app.emit_to("main", "navigate", s);
    }
}

#[tauri::command]
fn clear_history(app: AppHandle) {
    state(&app).history.clear();
    let _ = app.emit("history", ());
}

#[tauri::command]
async fn list_gateway_models(base_url: String, api_key: String) -> Result<Vec<String>, String> {
    agent::chat::list_models(&base_url, &api_key)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn test_gateway(base_url: String, api_key: String, model: String) -> Result<String, String> {
    agent::chat::test_connection(&base_url, &api_key, &model)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn test_voice(api_key: String) -> Result<String, String> {
    voice::test_key(&api_key).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_chatgpt_models(app: AppHandle) -> Result<Vec<String>, String> {
    let store = state(&app).store.clone();
    agent::codex::list_models(&store)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn chatgpt_sign_in(app: AppHandle) -> Result<Settings, String> {
    let cancel = CancellationToken::new();
    if let Some(old) = state(&app).login_cancel.lock().replace(cancel.clone()) {
        old.cancel();
    }
    let auth = codex_auth::login(
        |url| tauri_plugin_opener::open_url(url, None::<&str>).map_err(|e| anyhow::anyhow!("{e}")),
        cancel,
    )
    .await
    .map_err(|e| e.to_string())?;
    let st = state(&app);
    let saved = st
        .store
        .update(|s| {
            s.chatgpt.auth = Some(auth);
            s.provider = Provider::Chatgpt;
        })
        .map_err(|e| e.to_string())?;
    st.engine.reset_conversation();
    let _ = app.emit("settings", &saved);
    show_main(&app);
    Ok(saved)
}

#[tauri::command]
fn chatgpt_cancel_sign_in(app: AppHandle) {
    if let Some(c) = state(&app).login_cancel.lock().take() {
        c.cancel();
    }
}

#[tauri::command]
fn chatgpt_sign_out(app: AppHandle) -> Result<Settings, String> {
    let st = state(&app);
    let saved = st
        .store
        .update(|s| {
            s.chatgpt.auth = None;
            if s.provider == Provider::Chatgpt {
                s.provider = Provider::Gateway;
            }
        })
        .map_err(|e| e.to_string())?;
    st.engine.reset_conversation();
    let _ = app.emit("settings", &saved);
    Ok(saved)
}

#[tauri::command]
fn open_logs(app: AppHandle) {
    if let Ok(dir) = app.path().app_log_dir() {
        let _ = tauri_plugin_opener::open_path(dir.to_string_lossy().to_string(), None::<&str>);
    }
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    close_session(&app);
    app.exit(0);
}

// ---------------------------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------------------------

fn init_logging(app: &AppHandle) {
    let Ok(dir) = app.path().app_log_dir() else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("skysurf.log");
    if std::fs::metadata(&path)
        .map(|m| m.len() > 5_000_000)
        .unwrap_or(false)
    {
        let _ = std::fs::rename(&path, dir.join("skysurf.old.log"));
    }
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info,reqwest=warn,hyper=warn,tungstenite=warn".into()),
            )
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .try_init();
    }
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let hotkey = state(app).store.get().hotkey;
    let open = MenuItem::with_id(app, "open", "Open Skysurf", true, None::<&str>)?;
    let session = MenuItem::with_id(
        app,
        "session",
        format!("Start session\t{hotkey}"),
        true,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(app, "quit", "Quit Skysurf", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&open, &session, &PredefinedMenuItem::separator(app)?, &quit],
    )?;
    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("Skysurf")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main(app),
            "session" => open_session(app),
            "quit" => {
                close_session(app);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    agent::chat::ensure_crypto();
    let background = std::env::args().any(|a| a == "--background");

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app)
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--background"]),
        ))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        toggle_session(app);
                    }
                })
                .build(),
        )
        .setup(move |app| {
            let handle = app.handle().clone();
            init_logging(&handle);
            let config_dir = app.path().app_config_dir()?;
            let store = Arc::new(SettingsStore::open(config_dir.clone()));
            let history = Arc::new(History::open(config_dir));
            let sink: Arc<dyn EventSink> = Arc::new(Sink {
                app: handle.clone(),
            });
            let hooks: Arc<dyn InputHooks> = Arc::new(BarHooks {
                app: handle.clone(),
            });
            let engine = Engine::new(store.clone(), history.clone(), sink, hooks);
            app.manage(AppState {
                store: store.clone(),
                history,
                engine: engine.clone(),
                voice: Voice::default(),
                session_open: AtomicBool::new(false),
                session_point: Mutex::new((0, 0)),
                voice_state: Mutex::new("off".into()),
                hotkey_error: Mutex::new(None),
                login_cancel: Mutex::new(None),
            });

            let settings = store.get();
            let _ = register_hotkey(&handle, &settings.hotkey);
            apply_autostart(&handle, settings.launch_at_login);
            build_tray(&handle)?;

            let esc_engine = engine.clone();
            platform::start_hooks(move || {
                esc_engine.stop();
            });

            if let Some(b) = bar(&handle) {
                if let Some(h) = raw_hwnd(&b) {
                    platform::exclude_from_capture(h);
                    platform::set_no_activate(h, true);
                }
            }
            if !background || !settings.onboarded {
                show_main(&handle);
            }
            tracing::info!(version = %handle.package_info().version, "Skysurf started");
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_bootstrap,
            save_settings,
            run_command,
            stop_task,
            open_session_cmd,
            close_session_cmd,
            set_muted,
            open_main_window,
            clear_history,
            list_gateway_models,
            test_gateway,
            test_voice,
            list_chatgpt_models,
            chatgpt_sign_in,
            chatgpt_cancel_sign_in,
            chatgpt_sign_out,
            open_logs,
            quit_app,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Skysurf");
}
