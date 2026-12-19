//! OS-level actions: app/URL launching, window enumeration & focus, media keys, window
//! management, clipboard and bounded shell commands.

use crate::input;
use crate::util::{from_wide, hwnd_from, hwnd_to_isize, wide};
use anyhow::{anyhow, bail, Context, Result};
use skysurf_core::{CommandOutput, MediaCommand, Rect, WindowCommand, WindowInfo};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GlobalFree, BOOL, HANDLE, HGLOBAL, HWND, LPARAM, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GetForegroundWindow, GetWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, PostMessageW, SetForegroundWindow, ShowWindow, GWL_EXSTYLE, GW_OWNER,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOWNORMAL, WM_CLOSE, WS_EX_TOOLWINDOW,
};

const CF_UNICODETEXT: u32 = 13;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_OUTPUT: usize = 8 * 1024;

// =============================================================================================
// Launching
// =============================================================================================

/// Balanced COM init for the current (blocking-pool) thread; ShellExecute needs an STA for
/// `.lnk` and protocol handlers.
struct ComScope(bool);

impl ComScope {
    fn sta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Self(hr.is_ok())
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn shell_execute(file: &str, params: Option<&str>) -> Result<()> {
    let _com = ComScope::sta();
    let f = wide(file);
    let p = params.filter(|s| !s.is_empty()).map(wide);
    let res = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            f.pcwstr(),
            p.as_ref()
                .map(|p| p.pcwstr())
                .unwrap_or(windows::core::PCWSTR::null()),
            None,
            SW_SHOWNORMAL,
        )
    };
    let code = res.0 as isize;
    if code <= 32 {
        bail!("ShellExecute failed for '{file}' (code {code})");
    }
    Ok(())
}

/// Opens a local control-center URL in a clean standalone app window (Edge/Chrome `--app=...`)
/// with zero browser tabs or address bar, falling back to the default system browser.
pub fn open_app_window(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://127.0.0.1:") || trimmed.starts_with("http://localhost:")) {
        bail!("Refusing to open non-local app URL in app mode");
    }
    let candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    ];
    for bin in candidates {
        if Path::new(bin).exists() {
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("--new-window")
                .arg(format!("--app={trimmed}"))
                .arg("--window-size=980,680");
            if cmd.spawn().is_ok() {
                return Ok(());
            }
        }
    }
    // Fallback to default browser via ShellExecuteW
    shell_execute(trimmed, None)
}

/// Escapes a single argument following Windows `CommandLineToArgvW` quoting rules:
/// backslash runs before embedded quotes and before the closing quote are doubled so
/// trailing backslashes in quoted paths never escape the closing delimiter.
fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\r', '"']) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| quote_windows_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

struct Alias {
    names: &'static [&'static str],
    /// Start-menu shortcut names tried first (third-party apps with per-user installs).
    shortcuts: &'static [&'static str],
    /// Executables / URIs tried in order via ShellExecute (App Paths, PATH, protocols).
    targets: &'static [&'static str],
}

const ALIASES: &[Alias] = &[
    Alias {
        names: &["chrome", "google chrome", "google"],
        shortcuts: &["Google Chrome"],
        targets: &["chrome.exe"],
    },
    Alias {
        names: &["edge", "microsoft edge", "msedge"],
        shortcuts: &[],
        targets: &["msedge.exe", "microsoft-edge:"],
    },
    Alias {
        names: &["firefox", "mozilla firefox"],
        shortcuts: &["Firefox", "Mozilla Firefox"],
        targets: &["firefox.exe"],
    },
    Alias {
        names: &["notepad"],
        shortcuts: &[],
        targets: &["notepad.exe"],
    },
    Alias {
        names: &["calculator", "calc"],
        shortcuts: &[],
        targets: &["calc.exe", "calculator:"],
    },
    Alias {
        names: &["settings", "windows settings", "pc settings"],
        shortcuts: &[],
        targets: &["ms-settings:"],
    },
    Alias {
        names: &[
            "explorer",
            "files",
            "file explorer",
            "windows explorer",
            "file manager",
        ],
        shortcuts: &[],
        targets: &["explorer.exe"],
    },
    Alias {
        names: &["terminal", "wt", "windows terminal"],
        shortcuts: &[],
        targets: &["wt.exe", "powershell.exe"],
    },
    Alias {
        names: &["cmd", "command prompt", "cmd.exe"],
        shortcuts: &[],
        targets: &["cmd.exe"],
    },
    Alias {
        names: &["powershell", "windows powershell", "pwsh"],
        shortcuts: &[],
        targets: &["powershell.exe"],
    },
    Alias {
        names: &["vscode", "vs code", "code", "visual studio code"],
        shortcuts: &["Visual Studio Code"],
        targets: &["code"],
    },
    Alias {
        names: &["spotify"],
        shortcuts: &["Spotify"],
        targets: &["spotify:"],
    },
    Alias {
        names: &["discord"],
        shortcuts: &["Discord"],
        targets: &["discord:"],
    },
    Alias {
        names: &["slack"],
        shortcuts: &["Slack"],
        targets: &["slack:"],
    },
    Alias {
        names: &["paint", "mspaint", "ms paint"],
        shortcuts: &[],
        targets: &["mspaint.exe"],
    },
    Alias {
        names: &["word", "microsoft word", "winword"],
        shortcuts: &["Word"],
        targets: &["winword.exe"],
    },
    Alias {
        names: &["excel", "microsoft excel"],
        shortcuts: &["Excel"],
        targets: &["excel.exe"],
    },
    Alias {
        names: &["outlook", "microsoft outlook"],
        shortcuts: &["Outlook"],
        targets: &["outlook.exe", "mailto:"],
    },
    Alias {
        names: &["powerpoint", "microsoft powerpoint"],
        shortcuts: &["PowerPoint"],
        targets: &["powerpnt.exe"],
    },
    Alias {
        names: &[
            "snipping tool",
            "snip",
            "snipping",
            "snip & sketch",
            "screenshot tool",
        ],
        shortcuts: &["Snipping Tool"],
        targets: &["SnippingTool.exe", "ms-screenclip:"],
    },
    Alias {
        names: &["task manager", "taskmgr"],
        shortcuts: &[],
        targets: &["taskmgr.exe"],
    },
    Alias {
        names: &["control panel", "control"],
        shortcuts: &[],
        targets: &["control.exe"],
    },
    Alias {
        names: &["registry editor", "regedit"],
        shortcuts: &[],
        targets: &["regedit.exe"],
    },
    Alias {
        names: &["store", "microsoft store"],
        shortcuts: &[],
        targets: &["ms-windows-store:"],
    },
];

struct ShortcutIndex {
    built: Instant,
    entries: Vec<(String, PathBuf)>,
}

static SHORTCUTS: parking_lot::Mutex<Option<ShortcutIndex>> = parking_lot::const_mutex(None);

fn start_menu_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for (var, sub) in [
        ("ProgramData", r"Microsoft\Windows\Start Menu\Programs"),
        ("APPDATA", r"Microsoft\Windows\Start Menu\Programs"),
    ] {
        if let Some(base) = std::env::var_os(var) {
            dirs.push(Path::new(&base).join(sub));
        }
    }
    dirs
}

fn scan_dir(dir: &Path, depth: u32, out: &mut Vec<(String, PathBuf)>) {
    if depth > 5 || out.len() > 4000 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            scan_dir(&path, depth + 1, out);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if matches!(
                ext.to_ascii_lowercase().as_str(),
                "lnk" | "url" | "appref-ms"
            ) {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    out.push((stem.to_lowercase(), path.clone()));
                }
            }
        }
    }
}

fn shortcut_entries() -> Vec<(String, PathBuf)> {
    let mut guard = SHORTCUTS.lock();
    if let Some(idx) = guard.as_ref() {
        if idx.built.elapsed() < Duration::from_secs(120) {
            return idx.entries.clone();
        }
    }
    let mut entries = Vec::new();
    for d in start_menu_dirs() {
        scan_dir(&d, 0, &mut entries);
    }
    *guard = Some(ShortcutIndex {
        built: Instant::now(),
        entries: entries.clone(),
    });
    entries
}

/// Scores a Start-menu entry name against the query (higher = better, 0 = no match).
fn score_shortcut(stem: &str, query: &str) -> i32 {
    const NOISE: &[&str] = &[
        "uninstall",
        "readme",
        "help",
        "documentation",
        "website",
        "release notes",
        "license",
    ];
    if NOISE.iter().any(|n| stem.contains(n) && !query.contains(n)) {
        return 0;
    }
    if stem == query {
        return 100;
    }
    if stem.starts_with(query) {
        return 80 - (stem.len() as i32 - query.len() as i32).min(30);
    }
    let words: Vec<&str> = query.split_whitespace().collect();
    if !words.is_empty() && words.iter().all(|w| stem.contains(w)) {
        return 60 - (stem.len() as i32 - query.len() as i32).clamp(0, 20);
    }
    if stem.contains(query) {
        return 50;
    }
    0
}

fn find_shortcut(query: &str, min_score: i32) -> Option<(PathBuf, String)> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    shortcut_entries()
        .into_iter()
        .map(|(stem, path)| (score_shortcut(&stem, &q), stem, path))
        .filter(|(s, _, _)| *s >= min_score)
        .max_by_key(|(s, _, _)| *s)
        .map(|(_, stem, path)| (path, stem))
}

/// Launches an application by friendly name, Start-menu shortcut, executable name or path.
pub fn open_app(name_or_path: &str, args: &[String]) -> Result<String> {
    let name = name_or_path.trim().trim_matches('"');
    if name.is_empty() {
        bail!("open_app: empty application name");
    }
    let params = join_args(args);
    let params = Some(params.as_str());

    // 1. Explicit path.
    let as_path = Path::new(name);
    if (name.contains('\\') || name.contains('/')) && as_path.exists() {
        shell_execute(name, params)?;
        return Ok(format!("Launched {name}"));
    }

    let lower = name.to_lowercase();
    let lower = lower.strip_suffix(".exe").unwrap_or(&lower).to_string();

    // 2. Friendly alias table.
    if let Some(alias) = ALIASES.iter().find(|a| a.names.contains(&lower.as_str())) {
        for sc in alias.shortcuts {
            if let Some((path, stem)) = find_shortcut(sc, 80) {
                if shell_execute(&path.to_string_lossy(), params).is_ok() {
                    return Ok(format!("Launched {stem} (Start menu shortcut)"));
                }
            }
        }
        let mut last_err = None;
        for target in alias.targets {
            match shell_execute(target, params) {
                Ok(()) => return Ok(format!("Launched {name} ({target})")),
                Err(e) => last_err = Some(e),
            }
        }
        if let Some(e) = last_err {
            tracing::debug!("alias targets for '{name}' failed: {e}");
        }
    }

    // 3. Start-menu shortcut scan.
    if let Some((path, stem)) = find_shortcut(&lower, 50) {
        shell_execute(&path.to_string_lossy(), params)
            .with_context(|| format!("failed to launch shortcut {}", path.display()))?;
        return Ok(format!("Launched {stem} (Start menu shortcut)"));
    }

    // 4. Raw ShellExecute (App Paths registry, PATH, registered protocols).
    let candidates: Vec<String> = if name.contains('.') || name.contains(':') {
        vec![name.to_string()]
    } else {
        vec![format!("{name}.exe"), name.to_string()]
    };
    for c in &candidates {
        if shell_execute(c, params).is_ok() {
            return Ok(format!("Launched {c}"));
        }
    }
    bail!("Could not find an application named '{name}' (tried aliases, Start menu and PATH)")
}

/// Opens a URL with the default handler. Only safe schemes are accepted.
pub fn open_url(url: &str) -> Result<()> {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    let allowed = ["http://", "https://", "mailto:", "ms-settings:"];
    let url = if allowed.iter().any(|p| lower.starts_with(p)) {
        url.to_string()
    } else if !lower.contains("://") && !lower.contains(' ') && lower.contains('.') {
        format!("https://{url}")
    } else {
        bail!("Refusing to open URL with unsupported scheme: {url}");
    };
    shell_execute(&url, None)
}

// =============================================================================================
// Windows
// =============================================================================================

unsafe extern "system" fn collect_windows(hwnd: HWND, data: LPARAM) -> BOOL {
    let list = &mut *(data.0 as *mut Vec<isize>);
    list.push(hwnd_to_isize(hwnd));
    BOOL(1)
}

fn process_name(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 512];
        let mut size = buf.len() as u32;
        let ok =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size)
                .is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string()
    }
}

fn window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, &mut buf);
        from_wide(&buf[..n.max(0) as usize])
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

/// Builds `WindowInfo` for any window handle.
pub fn window_info(hwnd: HWND) -> WindowInfo {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        WindowInfo {
            hwnd: hwnd_to_isize(hwnd) as u64,
            title: window_title(hwnd),
            process_name: process_name(pid),
            bounds: Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top),
            is_foreground: GetForegroundWindow() == hwnd,
            is_minimized: IsIconic(hwnd).as_bool(),
        }
    }
}

fn is_app_window(hwnd: HWND, own_pid: u32) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || GetWindowTextLengthW(hwnd) <= 0 {
            return false;
        }
        if GetWindow(hwnd, GW_OWNER)
            .map(|o| !o.is_invalid())
            .unwrap_or(false)
        {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == own_pid {
            return false;
        }
        !is_cloaked(hwnd)
    }
}

/// Visible, titled, unowned top-level application windows in Z-order (topmost first),
/// excluding Skysurf's own windows.
pub fn list_windows() -> Vec<WindowInfo> {
    let mut handles: Vec<isize> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(collect_windows),
            LPARAM(&mut handles as *mut Vec<isize> as isize),
        );
    }
    let own_pid = unsafe { GetCurrentProcessId() };
    handles
        .into_iter()
        .map(hwnd_from)
        .filter(|&h| is_app_window(h, own_pid))
        .map(window_info)
        .filter(|w| w.title != "Program Manager")
        .take(60)
        .collect()
}

/// Foreground window, skipping Skysurf's own windows (falls back to the topmost app window).
pub fn active_window() -> Option<WindowInfo> {
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.is_invalid() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut pid));
            if pid != GetCurrentProcessId() {
                return Some(window_info(fg));
            }
        }
    }
    list_windows().into_iter().next()
}

fn target_window() -> Result<HWND> {
    active_window()
        .map(|w| hwnd_from(w.hwnd as isize))
        .ok_or_else(|| anyhow!("no application window is active"))
}

/// Brings `hwnd` to the foreground, working around the foreground-lock timeout.
pub fn force_foreground(hwnd: HWND) -> bool {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            return true;
        }
        let fg = GetForegroundWindow();
        let fg_tid = GetWindowThreadProcessId(fg, None);
        let me = GetCurrentThreadId();
        let attached = fg_tid != 0
            && fg_tid != me
            && windows::Win32::System::Threading::AttachThreadInput(me, fg_tid, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if attached {
            let _ = windows::Win32::System::Threading::AttachThreadInput(me, fg_tid, false);
        }
        if GetForegroundWindow() == hwnd {
            return true;
        }
        // Last resort: a synthetic Alt tap grants this process foreground rights.
        let _ = input::key_tap(input::VK_MENU);
        let _ = SetForegroundWindow(hwnd);
        GetForegroundWindow() == hwnd
    }
}

/// Focuses the best window whose title or process name matches `query`.
pub fn focus_window(query: &str) -> Result<String> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        bail!("focus_window: empty query");
    }
    let q_proc = q.strip_suffix(".exe").unwrap_or(&q).to_string();
    let best = list_windows()
        .into_iter()
        .filter_map(|w| {
            let title = w.title.to_lowercase();
            let proc_lower = w.process_name.to_lowercase();
            let proc_stem = proc_lower.strip_suffix(".exe").unwrap_or(&proc_lower);
            let score = if title == q {
                100
            } else if proc_stem == q_proc {
                90
            } else if title.contains(&q) {
                70
            } else if proc_stem.contains(&q_proc) {
                60
            } else if q.split_whitespace().all(|word| title.contains(word)) {
                50
            } else {
                0
            };
            (score > 0).then_some((score, w))
        })
        .max_by_key(|(s, _)| *s)
        .map(|(_, w)| w)
        .ok_or_else(|| anyhow!("No open window matches '{query}'"))?;
    let hwnd = hwnd_from(best.hwnd as isize);
    if !force_foreground(hwnd) {
        bail!(
            "Matched \"{}\" [{}] but Windows rejected foreground activation",
            best.title,
            best.process_name
        );
    }
    Ok(format!(
        "Focused \"{}\" [{}]",
        best.title, best.process_name
    ))
}

// =============================================================================================
// Media & window management
// =============================================================================================

pub fn media_control(cmd: MediaCommand, repeat: u8) -> Result<()> {
    let vk = match cmd {
        MediaCommand::VolumeUp => 0xAF,
        MediaCommand::VolumeDown => 0xAE,
        MediaCommand::VolumeMute => 0xAD,
        MediaCommand::PlayPause => 0xB3,
        MediaCommand::NextTrack => 0xB0,
        MediaCommand::PreviousTrack => 0xB1,
    };
    let n = match cmd {
        MediaCommand::VolumeUp | MediaCommand::VolumeDown => repeat.clamp(1, 50),
        _ => 1,
    };
    for _ in 0..n {
        input::key_tap(vk)?;
    }
    Ok(())
}

pub fn window_control(cmd: WindowCommand) -> Result<()> {
    match cmd {
        WindowCommand::Minimize | WindowCommand::Maximize | WindowCommand::Restore => {
            let hwnd = target_window()?;
            let sw = match cmd {
                WindowCommand::Minimize => SW_MINIMIZE,
                WindowCommand::Maximize => SW_MAXIMIZE,
                _ => SW_RESTORE,
            };
            unsafe {
                let _ = ShowWindow(hwnd, sw);
            }
            Ok(())
        }
        WindowCommand::Close => {
            let hwnd = target_window()?;
            unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) }
                .context("failed to post WM_CLOSE")
        }
        WindowCommand::SnapLeft | WindowCommand::SnapRight => {
            let h = target_window()?;
            if !force_foreground(h) {
                bail!("Could not focus target window before snapping");
            }
            let arrow = if cmd == WindowCommand::SnapLeft {
                0x25
            } else {
                0x27
            };
            input::press_chord(&[input::VK_LWIN, arrow])
        }
        WindowCommand::ShowDesktop => input::press_chord(&[input::VK_LWIN, 0x44]),
        WindowCommand::SwitchNext => input::press_chord(&[input::VK_MENU, 0x09]),
        WindowCommand::LockScreen => unsafe { LockWorkStation() }.context("LockWorkStation failed"),
    }
}

// =============================================================================================
// Clipboard
// =============================================================================================

struct ClipboardGuard;

impl ClipboardGuard {
    fn open(owner: Option<HWND>) -> Result<Self> {
        let hwnd = owner.unwrap_or_default();
        for _ in 0..20 {
            if unsafe { OpenClipboard(hwnd) }.is_ok() {
                return Ok(Self);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        bail!("clipboard is busy (held by another application)")
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Reads Unicode text from the clipboard (empty string when it holds no text).
pub fn get_clipboard() -> Result<String> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return Ok(String::new());
        }
        let _guard = ClipboardGuard::open(None)?;
        let Ok(handle) = GetClipboardData(CF_UNICODETEXT) else {
            return Ok(String::new());
        };
        let hg = HGLOBAL(handle.0);
        let ptr = GlobalLock(hg) as *const u16;
        if ptr.is_null() {
            return Ok(String::new());
        }
        let max_units = GlobalSize(hg) / 2;
        let slice = std::slice::from_raw_parts(ptr, max_units);
        let text = from_wide(slice);
        let _ = GlobalUnlock(hg);
        Ok(text)
    }
}

/// Replaces the clipboard contents with Unicode text.
/// Uses an application-owned HWND (required by Win32 when calling `EmptyClipboard` before
/// `SetClipboardData`) and prepares the replacement buffer before emptying the clipboard so
/// allocation failures leave existing clipboard contents intact.
pub fn set_clipboard(owner: HWND, text: &str) -> Result<()> {
    if owner.is_invalid() {
        bail!("set_clipboard requires a valid owner window");
    }
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = units.len() * 2;
    unsafe {
        let hg = GlobalAlloc(GMEM_MOVEABLE, bytes).context("GlobalAlloc failed")?;
        let ptr = GlobalLock(hg) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(hg);
            bail!("GlobalLock failed");
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
        let _ = GlobalUnlock(hg);

        let _guard = match ClipboardGuard::open(Some(owner)) {
            Ok(g) => g,
            Err(e) => {
                let _ = GlobalFree(hg);
                return Err(e);
            }
        };
        if let Err(e) = EmptyClipboard() {
            let _ = GlobalFree(hg);
            return Err(anyhow!("EmptyClipboard failed: {e}"));
        }
        if let Err(e) = SetClipboardData(CF_UNICODETEXT, HANDLE(hg.0)) {
            let _ = GlobalFree(hg);
            return Err(anyhow!("SetClipboardData failed: {e}"));
        }
        // Ownership of `hg` passed to the system.
    }
    Ok(())
}

// =============================================================================================
// Shell commands
// =============================================================================================

/// Drains a child pipe concurrently while retaining at most `MAX_OUTPUT` bytes in memory,
/// discarding excess bytes so verbose commands neither exhaust RAM nor deadlock on full pipes.
async fn read_pipe_capped<R: tokio::io::AsyncRead + Unpin>(mut reader: R) -> (Vec<u8>, usize) {
    let mut kept = Vec::new();
    let mut dropped = 0usize;
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if kept.len() < MAX_OUTPUT {
                    let take = (MAX_OUTPUT - kept.len()).min(n);
                    kept.extend_from_slice(&chunk[..take]);
                    dropped = dropped.saturating_add(n - take);
                } else {
                    dropped = dropped.saturating_add(n);
                }
            }
            Err(_) => break,
        }
    }
    (kept, dropped)
}

fn format_capped_output(raw: &[u8], dropped: usize) -> String {
    let s = String::from_utf8_lossy(raw);
    let s = s.trim_end();
    if dropped == 0 {
        s.to_string()
    } else {
        format!("{s}\n…[truncated {dropped} bytes]")
    }
}

struct JobGuard(HANDLE);

// Win32 job handles are kernel handles safe to send across threads.
unsafe impl Send for JobGuard {}

impl JobGuard {
    fn create_kill_on_close() -> Result<Self> {
        unsafe {
            let job = CreateJobObjectW(None, None).context("CreateJobObjectW failed")?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if let Err(e) = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) {
                let _ = CloseHandle(job);
                return Err(anyhow!("SetInformationJobObject failed: {e}"));
            }
            Ok(Self(job))
        }
    }

    fn assign_raw_process(&self, raw_handle: *mut core::ffi::c_void) -> bool {
        unsafe { AssignProcessToJobObject(self.0, HANDLE(raw_handle)).is_ok() }
    }

    fn terminate_all(&self) -> bool {
        unsafe { TerminateJobObject(self.0, 1).is_ok() }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn utf16le_base64(s: &str) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Runs a PowerShell (default) or CMD command hidden, with a 20 s timeout, streaming 8 KB
/// output cap per pipe, Windows Job Object containment for all descendants, and immediate
/// cancellation support.
pub async fn run_command(
    command: &str,
    shell: &str,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<CommandOutput> {
    if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
        bail!("Command cancelled before launch");
    }
    let mut cmd = if shell.trim().eq_ignore_ascii_case("cmd") {
        let mut c = tokio::process::Command::new("cmd.exe");
        c.args(["/D", "/S", "/C"]).raw_arg(format!("\"{command}\""));
        c
    } else {
        // -EncodedCommand sidesteps every quoting pitfall; force UTF-8 output.
        let script = format!(
            "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $ProgressPreference='SilentlyContinue'; {command}"
        );
        let mut c = tokio::process::Command::new("powershell.exe");
        c.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
        ])
        .arg(utf16le_base64(&script));
        c
    };
    cmd.creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let mut child = cmd.spawn().context("failed to start shell")?;
    let job = JobGuard::create_kill_on_close().ok();
    let in_job = match (&job, child.raw_handle()) {
        (Some(j), Some(h)) => j.assign_raw_process(h),
        _ => false,
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(r) => read_pipe_capped(r).await,
            None => (Vec::new(), 0),
        }
    });
    let err_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(r) => read_pipe_capped(r).await,
            None => (Vec::new(), 0),
        }
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut poll = tokio::time::interval(Duration::from_millis(25));
    enum WaitOutcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        Cancelled,
        TimedOut,
    }
    let outcome = loop {
        tokio::select! {
            status = child.wait() => break WaitOutcome::Exited(status),
            _ = tokio::time::sleep_until(deadline) => break WaitOutcome::TimedOut,
            _ = poll.tick() => {
                if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
                    break WaitOutcome::Cancelled;
                }
            }
        }
    };

    match outcome {
        WaitOutcome::Exited(Ok(status)) => {
            let (out_bytes, out_drop) = out_task.await.unwrap_or_default();
            let (err_bytes, err_drop) = err_task.await.unwrap_or_default();
            Ok(CommandOutput {
                exit_code: status.code().unwrap_or(-1),
                stdout: format_capped_output(&out_bytes, out_drop),
                stderr: format_capped_output(&err_bytes, err_drop),
            })
        }
        WaitOutcome::Exited(Err(e)) => {
            out_task.abort();
            err_task.abort();
            Err(anyhow!("shell command failed: {e}"))
        }
        WaitOutcome::Cancelled => {
            let terminated_tree = in_job && job.as_ref().is_some_and(JobGuard::terminate_all);
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            out_task.abort();
            err_task.abort();
            if terminated_tree {
                bail!("Command cancelled by user and process tree terminated")
            } else {
                bail!("Command cancelled by user (shell stopped; child processes may still be exiting)")
            }
        }
        WaitOutcome::TimedOut => {
            let terminated_tree = in_job && job.as_ref().is_some_and(JobGuard::terminate_all);
            let _ = child.kill().await;
            let waited = tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_ok();
            out_task.abort();
            err_task.abort();
            let stderr = if terminated_tree && waited {
                "Command timed out after 20 s and all processes were terminated.".to_string()
            } else {
                "Command wait timed out after 20 s; shell termination was requested, though child processes may still be running.".to_string()
            };
            Ok(CommandOutput {
                exit_code: -1,
                stdout: String::new(),
                stderr,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_windows_arguments_preserving_trailing_backslashes() {
        assert_eq!(join_args(&["plain".into()]), "plain");
        assert_eq!(join_args(&["".into()]), "\"\"");
        assert_eq!(
            join_args(&[r"C:\Program Files\App\".into(), "next".into()]),
            r#""C:\Program Files\App\\" next"#
        );
        assert_eq!(join_args(&[r#"a\"b"#.into()]), r#""a\\\"b""#);
    }
}
