//! Native Win32 settings window (plain `CreateWindowExW` controls, no WebView).

use crate::events::ShellEvent;
use crate::shell::Ui;
use crate::util::{from_wide, wide};
use skysurf_core::{AgentMode, BarPosition, Config, HotkeySpec, MODEL_PRESETS};
use std::cell::RefCell;
use std::path::PathBuf;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetSysColorBrush, MonitorFromPoint, SetBkMode, COLOR_WINDOW, HBRUSH,
    HDC, HFONT, MONITOR_DEFAULTTOPRIMARY, TRANSPARENT,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos,
    GetWindowTextLengthW, GetWindowTextW, LoadCursorW, MessageBoxW, RegisterClassExW, SendMessageW,
    SetForegroundWindow, ShowWindow, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON,
    BS_PUSHBUTTON, CBS_DROPDOWN, CBS_DROPDOWNLIST, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL,
    CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL, ES_PASSWORD, HMENU, IDC_ARROW, MB_ICONERROR,
    MB_ICONWARNING, MB_OK, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DESTROY, WM_SETFONT, WNDCLASSEXW, WS_CAPTION, WS_CHILD,
    WS_EX_CLIENTEDGE, WS_EX_CONTROLPARENT, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE, WS_VSCROLL,
};

pub const CLASS_NAME: PCWSTR = w!("SkysurfSettingsWindow");

const ID_SAVE: u16 = 1; // IDOK: Enter triggers Save
const ID_CANCEL: u16 = 2; // IDCANCEL: Esc closes
const ID_SHOW_KEYS: u16 = 2101;
const EM_SETPASSWORDCHAR: u32 = 0x00CC;
const BST_CHECKED: usize = 1;
const MASK_CHAR: usize = 0x25CF; // ●

const EFFORTS: [&str; 3] = ["none", "low", "high"];
const MODES: [(&str, AgentMode); 3] = [
    ("Drive (autonomous)", AgentMode::Drive),
    ("Guide (show me)", AgentMode::Guide),
    ("Dry Run (narrate only)", AgentMode::DryRun),
];

#[derive(Clone, Copy)]
struct Controls {
    llm_key: HWND,
    model: HWND,
    effort: HWND,
    voice_key: HWND,
    subq_key: HWND,
    subq_enabled: HWND,
    voice_hotkey: HWND,
    text_hotkey: HWND,
    bar: HWND,
    mode: HWND,
    show_keys: HWND,
}

struct SettingsState {
    hwnd: HWND,
    font: HFONT,
    config: Config,
    path: PathBuf,
    ctrls: Controls,
    events: tokio::sync::mpsc::UnboundedSender<ShellEvent>,
}

thread_local! {
    static SETTINGS: RefCell<Option<SettingsState>> = const { RefCell::new(None) };
}

/// Window handle of the open settings window (for `IsDialogMessageW` keyboard navigation).
pub fn current_hwnd() -> Option<HWND> {
    SETTINGS.with(|s| s.borrow().as_ref().map(|st| st.hwnd))
}

pub fn register_class(hinst: HINSTANCE) {
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(settings_wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as _),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }
}

fn get_text(h: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(h);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(h, &mut buf);
        from_wide(&buf[..n.max(0) as usize])
    }
}

fn send(h: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe { SendMessageW(h, msg, WPARAM(wp), LPARAM(lp)).0 }
}

fn combo_add(h: HWND, text: &str) {
    let t = wide(text);
    send(h, CB_ADDSTRING, 0, t.pcwstr().0 as isize);
}

/// Opens the settings window, or brings the existing one to the front.
pub fn open(ui: &Ui, config: Config, path: PathBuf) {
    if let Some(h) = current_hwnd() {
        unsafe {
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
        }
        return;
    }
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let s = dx.max(96) as f32 / 96.0;
        let px = |v: i32| (v as f32 * s).round() as i32;

        let client_w = px(540);
        let row_h = px(26);
        let gap = px(10);
        let rows = 12;
        let client_h = px(20) + rows * (row_h + gap) + px(60);
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let ex = WS_EX_CONTROLPARENT;
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: client_w,
            bottom: client_h,
        };
        let _ = AdjustWindowRectEx(&mut rc, style, false, ex);
        let (ww, wh) = (rc.right - rc.left, rc.bottom - rc.top);
        let mon = crate::capture::monitor_info(crate::util::hmonitor_to_isize(hmon));
        let x = mon.work_area.x + (mon.work_area.width - ww) / 2;
        let y = mon.work_area.y + (mon.work_area.height - wh) / 2;

        let hinst = ui.hinstance;
        let Ok(hwnd) = CreateWindowExW(
            ex,
            CLASS_NAME,
            w!("Skysurf Settings"),
            style,
            x,
            y,
            ww,
            wh,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        ) else {
            tracing::warn!("failed to create settings window");
            return;
        };

        let font = CreateFontW(
            -px(15),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            w!("Segoe UI"),
        );

        let child = |class: PCWSTR,
                     text: &str,
                     style: u32,
                     exs: WINDOW_EX_STYLE,
                     x: i32,
                     y: i32,
                     w: i32,
                     h: i32,
                     id: u16|
         -> HWND {
            let t = wide(text);
            let hw = CreateWindowExW(
                exs,
                class,
                t.pcwstr(),
                WINDOW_STYLE(style) | WS_CHILD | WS_VISIBLE,
                x,
                y,
                w,
                h,
                hwnd,
                HMENU(id as usize as _),
                hinst,
                None,
            )
            .unwrap_or_default();
            send(hw, WM_SETFONT, font.0 as usize, 1);
            hw
        };

        let label_x = px(18);
        let label_w = px(170);
        let field_x = px(196);
        let field_w = client_w - field_x - px(18);
        let mut y = px(18);
        let mut next_row = || {
            let cur = y;
            y += row_h + gap;
            cur
        };
        let edit_style = (ES_AUTOHSCROLL as u32) | WS_TABSTOP.0;
        let pass_style = edit_style | ES_PASSWORD as u32;
        let list_style = (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0 | WS_VSCROLL.0;
        let label = |text: &str, ry: i32| {
            child(
                w!("STATIC"),
                text,
                0,
                WINDOW_EX_STYLE(0),
                label_x,
                ry + px(4),
                label_w,
                row_h,
                0,
            );
        };

        let r = next_row();
        label("Vercel AI Gateway / LLM key", r);
        let llm_key = child(
            w!("EDIT"),
            &config.llm.api_key,
            pass_style,
            WS_EX_CLIENTEDGE,
            field_x,
            r,
            field_w,
            row_h,
            2001,
        );

        let r = next_row();
        label("LLM model", r);
        let model = child(
            w!("COMBOBOX"),
            "",
            (CBS_DROPDOWN as u32) | (ES_AUTOHSCROLL as u32) | WS_TABSTOP.0 | WS_VSCROLL.0,
            WINDOW_EX_STYLE(0),
            field_x,
            r,
            field_w,
            px(200),
            2002,
        );
        for p in MODEL_PRESETS {
            combo_add(model, p.id);
        }
        match MODEL_PRESETS.iter().position(|p| p.id == config.llm.model) {
            Some(i) => {
                send(model, CB_SETCURSEL, i, 0);
            }
            None => {
                let t = wide(&config.llm.model);
                let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(model, t.pcwstr());
            }
        }

        let r = next_row();
        label("Reasoning effort", r);
        let effort = child(
            w!("COMBOBOX"),
            "",
            list_style,
            WINDOW_EX_STYLE(0),
            field_x,
            r,
            px(160),
            px(140),
            2003,
        );
        for e in EFFORTS {
            combo_add(effort, e);
        }
        let ei = EFFORTS
            .iter()
            .position(|e| e.eq_ignore_ascii_case(config.llm.reasoning_effort.trim()))
            .unwrap_or(1);
        send(effort, CB_SETCURSEL, ei, 0);

        let r = next_row();
        label("AssemblyAI API key", r);
        let voice_key = child(
            w!("EDIT"),
            &config.voice.api_key,
            pass_style,
            WS_EX_CLIENTEDGE,
            field_x,
            r,
            field_w,
            row_h,
            2004,
        );

        let r = next_row();
        label("SubQ API key", r);
        let subq_key = child(
            w!("EDIT"),
            &config.decision.api_key,
            pass_style,
            WS_EX_CLIENTEDGE,
            field_x,
            r,
            field_w,
            row_h,
            2005,
        );

        let r = next_row();
        let subq_enabled = child(
            w!("BUTTON"),
            "Enable SubQ Snap router && safety gate",
            (BS_AUTOCHECKBOX as u32) | WS_TABSTOP.0,
            WINDOW_EX_STYLE(0),
            field_x,
            r,
            field_w,
            row_h,
            2006,
        );
        send(
            subq_enabled,
            BM_SETCHECK,
            usize::from(config.decision.enabled),
            0,
        );

        let r = next_row();
        label("Voice hotkey", r);
        let voice_hotkey = child(
            w!("EDIT"),
            &config.hotkeys.voice_toggle,
            edit_style,
            WS_EX_CLIENTEDGE,
            field_x,
            r,
            px(220),
            row_h,
            2007,
        );

        let r = next_row();
        label("Text command hotkey", r);
        let text_hotkey = child(
            w!("EDIT"),
            &config.hotkeys.text_input,
            edit_style,
            WS_EX_CLIENTEDGE,
            field_x,
            r,
            px(220),
            row_h,
            2008,
        );

        let r = next_row();
        label("Bar position", r);
        let bar = child(
            w!("COMBOBOX"),
            "",
            list_style,
            WINDOW_EX_STYLE(0),
            field_x,
            r,
            px(160),
            px(120),
            2009,
        );
        combo_add(bar, "Top");
        combo_add(bar, "Bottom");
        send(
            bar,
            CB_SETCURSEL,
            usize::from(config.hud.bar_position == BarPosition::Bottom),
            0,
        );

        let r = next_row();
        label("Default mode", r);
        let mode = child(
            w!("COMBOBOX"),
            "",
            list_style,
            WINDOW_EX_STYLE(0),
            field_x,
            r,
            px(220),
            px(140),
            2010,
        );
        for (name, _) in MODES {
            combo_add(mode, name);
        }
        let mi = MODES
            .iter()
            .position(|(_, m)| *m == config.general.mode)
            .unwrap_or(0);
        send(mode, CB_SETCURSEL, mi, 0);

        let r = next_row();
        let show_keys = child(
            w!("BUTTON"),
            "Show API keys",
            (BS_AUTOCHECKBOX as u32) | WS_TABSTOP.0,
            WINDOW_EX_STYLE(0),
            field_x,
            r,
            field_w,
            row_h,
            ID_SHOW_KEYS,
        );

        let r = next_row();
        let note = format!("Saved to {}", path.display());
        child(
            w!("STATIC"),
            &note,
            0,
            WINDOW_EX_STYLE(0),
            label_x,
            r,
            client_w - 2 * label_x,
            row_h,
            0,
        );

        let by = client_h - px(48);
        let bw = px(110);
        child(
            w!("BUTTON"),
            "Save",
            (BS_DEFPUSHBUTTON as u32) | WS_TABSTOP.0,
            WINDOW_EX_STYLE(0),
            client_w - px(18) - 2 * bw - px(10),
            by,
            bw,
            px(32),
            ID_SAVE,
        );
        child(
            w!("BUTTON"),
            "Cancel",
            (BS_PUSHBUTTON as u32) | WS_TABSTOP.0,
            WINDOW_EX_STYLE(0),
            client_w - px(18) - bw,
            by,
            bw,
            px(32),
            ID_CANCEL,
        );

        let ctrls = Controls {
            llm_key,
            model,
            effort,
            voice_key,
            subq_key,
            subq_enabled,
            voice_hotkey,
            text_hotkey,
            bar,
            mode,
            show_keys,
        };
        SETTINGS.with(|s| {
            *s.borrow_mut() = Some(SettingsState {
                hwnd,
                font,
                config,
                path,
                ctrls,
                events: ui.shared.events.clone(),
            });
        });
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(llm_key);
    }
}

fn error_box(hwnd: HWND, text: &str, warning: bool) {
    let t = wide(text);
    unsafe {
        MessageBoxW(
            hwnd,
            t.pcwstr(),
            w!("Skysurf Settings"),
            MB_OK
                | if warning {
                    MB_ICONWARNING
                } else {
                    MB_ICONERROR
                },
        );
    }
}

fn save(hwnd: HWND) {
    // Copy what we need out of the RefCell: MessageBoxW below re-enters the window procedure.
    let Some((c, mut cfg, path, events)) = SETTINGS.with(|s| {
        s.borrow().as_ref().map(|st| {
            (
                st.ctrls,
                st.config.clone(),
                st.path.clone(),
                st.events.clone(),
            )
        })
    }) else {
        return;
    };

    let voice_hk = get_text(c.voice_hotkey).trim().to_string();
    let text_hk = get_text(c.text_hotkey).trim().to_string();
    for (name, hk) in [
        ("Voice hotkey", &voice_hk),
        ("Text command hotkey", &text_hk),
    ] {
        if let Err(e) = HotkeySpec::parse(hk) {
            error_box(
                hwnd,
                &format!(
                    "{name} is invalid: {e}\n\nExamples: Alt+Space, Ctrl+Alt+Space, Win+Shift+S"
                ),
                true,
            );
            return;
        }
    }
    if voice_hk.eq_ignore_ascii_case(&text_hk) {
        error_box(hwnd, "Voice and text hotkeys must be different.", true);
        return;
    }

    cfg.llm.api_key = get_text(c.llm_key).trim().to_string();
    let model = get_text(c.model).trim().to_string();
    if !model.is_empty() {
        cfg.llm.model = model;
    }
    let ei = send(c.effort, CB_GETCURSEL, 0, 0);
    cfg.llm.reasoning_effort = EFFORTS
        .get(ei.max(0) as usize)
        .copied()
        .unwrap_or("low")
        .to_string();
    cfg.voice.api_key = get_text(c.voice_key).trim().to_string();
    cfg.decision.api_key = get_text(c.subq_key).trim().to_string();
    cfg.decision.enabled = send(c.subq_enabled, BM_GETCHECK, 0, 0) as usize == BST_CHECKED;
    // Keep the active provider profiles in sync with quick-settings edits
    if let Some(p) = cfg
        .providers
        .llm_providers
        .iter_mut()
        .find(|p| p.id == cfg.providers.active_llm_id)
    {
        p.api_key = cfg.llm.api_key.clone();
        p.model = cfg.llm.model.clone();
        p.reasoning_effort = cfg.llm.reasoning_effort.clone();
    }
    if let Some(p) = cfg
        .providers
        .decision_providers
        .iter_mut()
        .find(|p| p.id == cfg.providers.active_decision_id)
    {
        p.api_key = cfg.decision.api_key.clone();
    }
    cfg.hotkeys.voice_toggle = voice_hk;
    cfg.hotkeys.text_input = text_hk;
    cfg.hud.bar_position = if send(c.bar, CB_GETCURSEL, 0, 0) == 1 {
        BarPosition::Bottom
    } else {
        BarPosition::Top
    };
    let mi = send(c.mode, CB_GETCURSEL, 0, 0);
    cfg.general.mode = MODES
        .get(mi.max(0) as usize)
        .map(|(_, m)| *m)
        .unwrap_or(AgentMode::Drive);

    if let Err(e) = cfg.save(&path) {
        error_box(hwnd, &format!("Could not save settings:\n{e:#}"), false);
        return;
    }
    tracing::info!("settings saved to {}", path.display());
    let _ = events.send(ShellEvent::ConfigUpdated(cfg));
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

fn toggle_key_visibility() {
    let Some(c) = SETTINGS.with(|s| s.borrow().as_ref().map(|st| st.ctrls)) else {
        return;
    };
    let show = send(c.show_keys, BM_GETCHECK, 0, 0) as usize == BST_CHECKED;
    for h in [c.llm_key, c.voice_key, c.subq_key] {
        send(h, EM_SETPASSWORDCHAR, if show { 0 } else { MASK_CHAR }, 0);
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(h, None, true);
        }
    }
}

unsafe extern "system" fn settings_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as u16;
            match id {
                ID_SAVE => save(hwnd),
                ID_CANCEL => {
                    let _ = DestroyWindow(hwnd);
                }
                ID_SHOW_KEYS => toggle_key_visibility(),
                _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            SetBkMode(HDC(wparam.0 as _), TRANSPARENT);
            LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Some(st) = SETTINGS.with(|s| s.borrow_mut().take()) {
                let _ = DeleteObject(st.font);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
