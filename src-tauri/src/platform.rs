//! OS integration: launching apps, shell commands, foreground window tracking, the physical-Esc
//! stop key, and window styles for the floating bar.

use anyhow::{bail, Result};
use std::time::Duration;

/// Runs a shell command (PowerShell on Windows) with a timeout; returns combined output.
pub async fn run_shell(command: &str, timeout: Duration) -> Result<String> {
    let mut cmd = shell_command(command);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn()?;
    let out = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(r) => r?,
        Err(_) => bail!("command timed out after {}s", timeout.as_secs()),
    };
    let mut text = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    let err = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
    if !err.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[stderr] ");
        text.push_str(&err);
    }
    let code = out.status.code().unwrap_or(-1);
    if text.is_empty() {
        text = "(no output)".into();
    }
    Ok(format!(
        "exit code {code}\n{}",
        crate::agent::truncate(&text, 6000)
    ))
}

#[cfg(windows)]
fn shell_command(command: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("powershell.exe");
    let script = format!(
        "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $ProgressPreference='SilentlyContinue'; {command}"
    );
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &script,
    ]);
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

#[cfg(not(windows))]
fn shell_command(command: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("bash");
    cmd.args(["-lc", command]);
    cmd
}

/// Launches an installed app by its Start-menu name (or brings a running one forward).
pub async fn open_app(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!("app name is empty");
    }
    #[cfg(windows)]
    {
        let n = name.replace('\'', "''");
        let script = format!(
            r#"$n = '{n}'
$apps = Get-StartApps
$app = $apps | Where-Object {{ $_.Name -eq $n }} | Select-Object -First 1
if (-not $app) {{ $app = $apps | Where-Object {{ $_.Name -like "$n*" }} | Sort-Object {{ $_.Name.Length }} | Select-Object -First 1 }}
if (-not $app) {{ $app = $apps | Where-Object {{ $_.Name -like "*$n*" }} | Sort-Object {{ $_.Name.Length }} | Select-Object -First 1 }}
if ($app) {{ Start-Process ("shell:AppsFolder\" + $app.AppID); "Opened " + $app.Name }}
else {{ try {{ Start-Process $n -ErrorAction Stop; "Opened " + $n }} catch {{ "NOT_FOUND" }} }}"#
        );
        let out = run_shell(&script, Duration::from_secs(20)).await?;
        if out.contains("NOT_FOUND") {
            bail!("No installed app matches \"{name}\". Try the Start menu (press win, type the name) or a different name.");
        }
        Ok(out
            .lines()
            .filter(|l| !l.starts_with("exit code"))
            .collect::<Vec<_>>()
            .join(" "))
    }
    #[cfg(not(windows))]
    {
        let bin = name.to_lowercase().replace(' ', "-");
        let cmd = format!("(gtk-launch {bin} || {bin}) >/dev/null 2>&1 &");
        run_shell(&cmd, Duration::from_secs(10)).await?;
        Ok(format!("Launched {name}"))
    }
}

/// Opens a URL, file, folder or URI with its default handler.
pub fn open_url(target: &str) -> Result<String> {
    let t = target.trim();
    if t.is_empty() {
        bail!("nothing to open");
    }
    let looks_like_path = std::path::Path::new(t).exists();
    let looks_like_uri = t.contains(':') && !looks_like_path;
    let target = if !looks_like_path && !looks_like_uri && t.contains('.') && !t.contains(' ') {
        format!("https://{t}")
    } else {
        t.to_string()
    };
    if looks_like_path {
        tauri_plugin_opener::open_path(&target, None::<&str>)?;
    } else {
        tauri_plugin_opener::open_url(&target, None::<&str>)?;
    }
    Ok(format!("Opened {target}"))
}

// ---------------------------------------------------------------------------------------------
// Windows specifics
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::OnceLock;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
    use windows::Win32::UI::WindowsAndMessaging::*;

    pub static ESC_ARMED: AtomicBool = AtomicBool::new(false);
    pub static LAST_EXTERNAL_FG: AtomicIsize = AtomicIsize::new(0);
    static ON_ESC: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

    pub fn hwnd(raw: isize) -> HWND {
        HWND(raw as *mut c_void)
    }

    unsafe extern "system" fn kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 && ESC_ARMED.load(Ordering::Relaxed) {
            let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let down = wparam.0 == WM_KEYDOWN as usize || wparam.0 == WM_SYSKEYDOWN as usize;
            let injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
            if kb.vkCode == VK_ESCAPE.0 as u32 && !injected {
                if down {
                    if let Some(cb) = ON_ESC.get() {
                        cb();
                    }
                }
                return LRESULT(1);
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    unsafe extern "system" fn fg_proc(
        _hook: HWINEVENTHOOK,
        _event: u32,
        hwnd: HWND,
        _id_object: i32,
        _id_child: i32,
        _thread: u32,
        _time: u32,
    ) {
        if !hwnd.0.is_null() {
            LAST_EXTERNAL_FG.store(hwnd.0 as isize, Ordering::Relaxed);
        }
    }

    pub fn start_hooks(on_esc: Box<dyn Fn() + Send + Sync>) {
        let _ = ON_ESC.set(on_esc);
        unsafe {
            let fg = GetForegroundWindow();
            if !fg.0.is_null() {
                LAST_EXTERNAL_FG.store(fg.0 as isize, Ordering::Relaxed);
            }
        }
        std::thread::Builder::new()
            .name("skysurf-hooks".into())
            .spawn(|| unsafe {
                let module = GetModuleHandleW(None).ok();
                let _kb =
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), module.map(|m| m.into()), 0);
                let _ev = SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(fg_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .ok();
    }
}

/// Installs the global hooks (Windows): physical Esc stops a running task; foreground changes are
/// tracked so focus can be returned to the user's app when a task starts.
pub fn start_hooks(on_esc: impl Fn() + Send + Sync + 'static) {
    #[cfg(windows)]
    win::start_hooks(Box::new(on_esc));
    #[cfg(not(windows))]
    let _ = on_esc;
}

/// While armed, a physical Esc press stops the agent (and is swallowed).
pub fn arm_escape(armed: bool) {
    #[cfg(windows)]
    win::ESC_ARMED.store(armed, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(windows))]
    let _ = armed;
}

/// Gives keyboard focus back to the last app the user was using (not Skysurf).
pub fn focus_last_external_window() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let raw = win::LAST_EXTERNAL_FG.load(std::sync::atomic::Ordering::Relaxed);
        let target = if raw != 0 && IsWindow(Some(win::hwnd(raw))).as_bool() {
            win::hwnd(raw)
        } else {
            GetShellWindow()
        };
        if !target.0.is_null() {
            if IsIconic(target).as_bool() {
                let _ = ShowWindow(target, SW_RESTORE);
            }
            let _ = SetForegroundWindow(target);
        }
    }
}

/// Makes a window invisible to screenshots so the agent never sees (or clicks) Skysurf's UI.
pub fn exclude_from_capture(raw_hwnd: isize) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
        };
        let _ = SetWindowDisplayAffinity(win::hwnd(raw_hwnd), WDA_EXCLUDEFROMCAPTURE);
    }
    #[cfg(not(windows))]
    let _ = raw_hwnd;
}

/// A no-activate window can be clicked without stealing keyboard focus from the user's app.
pub fn set_no_activate(raw_hwnd: isize, no_activate: bool) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let h = win::hwnd(raw_hwnd);
        let style = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let flag = WS_EX_NOACTIVATE.0 as isize;
        let next = if no_activate {
            style | flag
        } else {
            style & !flag
        };
        if next != style {
            SetWindowLongPtrW(h, GWL_EXSTYLE, next);
        }
    }
    #[cfg(not(windows))]
    let _ = (raw_hwnd, no_activate);
}

/// Title of the focused window, for context.
pub fn active_window_title() -> Option<String> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};
        let h = GetForegroundWindow();
        if h.0.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(h, &mut buf);
        let s = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if s.trim().is_empty() {
            None
        } else {
            Some(s)
        }
    }
    #[cfg(not(windows))]
    {
        let out = std::process::Command::new("xdotool")
            .args(["getactivewindow", "getwindowname"])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}
