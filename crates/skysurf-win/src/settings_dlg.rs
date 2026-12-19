//! Native Win32 settings window (plain `CreateWindowExW` controls, no WebView).

use crate::events::{QuickSettingsBaseline, QuickSettingsPatch, ShellEvent};
use crate::shell::Ui;
use crate::util::{from_wide, hwnd_from, hwnd_to_isize, wide};
use parking_lot::Mutex;
use skysurf_core::{AgentMode, BarPosition, Config, HotkeySpec, MODEL_PRESETS};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetSysColorBrush, InvalidateRect, MonitorFromPoint, ScreenToClient,
    SetBkMode, COLOR_WINDOW, HBRUSH, HDC, HFONT, MONITOR_DEFAULTTOPRIMARY, TRANSPARENT,
};
use windows::Win32::UI::Controls::SetScrollInfo;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, BeginDeferWindowPos, CreateWindowExW, DefWindowProcW, DeferWindowPos,
    DestroyWindow, EndDeferWindowPos, EnumChildWindows, GetClientRect, GetCursorPos, GetParent,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, LoadCursorW, MessageBoxW, PostMessageW,
    RegisterClassExW, SendMessageW, SetForegroundWindow, ShowWindow, BM_GETCHECK, BM_SETCHECK,
    BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CBS_DROPDOWN, CBS_DROPDOWNLIST, CB_ADDSTRING,
    CB_GETCURSEL, CB_SETCURSEL, CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL, ES_PASSWORD, HMENU,
    IDC_ARROW, MB_ICONERROR, MB_ICONWARNING, MB_OK, SB_LINEDOWN, SB_LINEUP, SB_PAGEDOWN, SB_PAGEUP,
    SB_THUMBPOSITION, SB_THUMBTRACK, SB_VERT, SCROLLBAR_COMMAND, SCROLLINFO, SIF_PAGE, SIF_POS,
    SIF_RANGE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_APP, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DESTROY, WM_MOUSEWHEEL,
    WM_SETFONT, WM_VSCROLL, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE,
    WS_EX_CONTROLPARENT, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
    WS_VSCROLL,
};

pub const CLASS_NAME: PCWSTR = w!("SkysurfSettingsWindow");

const ID_SAVE: u16 = 1; // IDOK: Enter triggers Save
const ID_CANCEL: u16 = 2; // IDCANCEL: Esc closes
const ID_SHOW_KEYS: u16 = 2101;
const WM_APP_SETTINGS_RESULT: u32 = WM_APP + 51;
const EM_SETPASSWORDCHAR: u32 = 0x00CC;
const BST_CHECKED: usize = 1;
const MASK_CHAR: usize = 0x25CF; // ●

const EFFORTS: [(&str, &str); 5] = [
    ("(provider default)", ""),
    ("none", "none"),
    ("low", "low"),
    ("high", "high"),
    ("max", "max"),
];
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
    save_btn: HWND,
}

struct SettingsState {
    hwnd: HWND,
    font: HFONT,
    config: Config,
    path: PathBuf,
    ctrls: Controls,
    events: tokio::sync::mpsc::UnboundedSender<ShellEvent>,
    /// Index initially selected in the effort dropdown. If the saved value was unrecognized,
    /// a dedicated custom item is appended at index `EFFORTS.len()` so selecting `(provider default)`
    /// at index `0` explicitly resets the setting to empty.
    initial_effort_idx: usize,
    saving: bool,
    scroll_y: i32,
    scroll_max: i32,
    scroll_step: i32,
    wheel_accum: i32,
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

        // Load the persisted TOML baseline (without runtime env overrides) when opening so
        // saving unrelated settings never writes environment API keys back to config.toml.
        let config = Config::load_persisted_or_default(Some(&path))
            .map(|(c, _)| c)
            .unwrap_or(config);

        let desired_client_w = px(540);
        let row_h = px(26);
        let gap = px(10);
        let rows = 12;
        let client_h = px(20) + rows * (row_h + gap) + px(60);
        let mut style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let ex = WS_EX_CONTROLPARENT;
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: desired_client_w,
            bottom: client_h,
        };
        let _ = AdjustWindowRectEx(&mut rc, style, false, ex);
        let desired_w = rc.right - rc.left;
        let desired_h = rc.bottom - rc.top;
        let mon = crate::capture::monitor_info(crate::util::hmonitor_to_isize(hmon));
        let max_w = (mon.work_area.width - px(16)).max(px(280));
        let max_h = (mon.work_area.height - px(16)).max(px(260));
        let needs_scroll = desired_h > max_h;
        if needs_scroll {
            style |= WS_VSCROLL;
        }
        let ww = desired_w.min(max_w);
        let wh = desired_h.min(max_h);
        let x = (mon.work_area.x + (mon.work_area.width - ww) / 2).max(mon.work_area.x);
        let y = (mon.work_area.y + (mon.work_area.height - wh) / 2).max(mon.work_area.y);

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

        // Measure the ACTUAL client rectangle after OS/work-area clamping so labels, inputs,
        // and Save/Cancel buttons always fit inside the visible width even at high DPI.
        let mut crc = RECT::default();
        let _ = GetClientRect(hwnd, &mut crc);
        let client_w = (crc.right - crc.left).max(px(260));
        let page_h = (crc.bottom - crc.top).max(1);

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

        let pad_x = px(14);
        let label_x = pad_x;
        let label_w = px(170).min((client_w * 34) / 100).max(px(90));
        let field_x = label_x + label_w + px(8);
        let field_w = (client_w - field_x - pad_x).max(px(110));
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
            px(160).min(field_w),
            px(160),
            2003,
        );
        for (label_text, _) in EFFORTS {
            combo_add(effort, label_text);
        }
        let stored_effort = config.llm.reasoning_effort.trim();
        let ei = match EFFORTS
            .iter()
            .position(|(_, val)| val.eq_ignore_ascii_case(stored_effort))
        {
            Some(idx) => idx,
            None => {
                // Keep unrecognized stored values as a distinct dropdown item so users can
                // preserve them on unrelated saves OR explicitly choose "(provider default)" to clear.
                combo_add(effort, &format!("{stored_effort} (custom)"));
                EFFORTS.len()
            }
        };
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
            px(220).min(field_w),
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
            px(220).min(field_w),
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
            px(160).min(field_w),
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
            px(220).min(field_w),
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
            (client_w - 2 * label_x).max(px(120)),
            row_h,
            0,
        );

        let by = client_h - px(48);
        let btn_gap = px(10);
        let bw = px(110).min(((client_w - 2 * pad_x - btn_gap) / 2).max(px(72)));
        let save_btn = child(
            w!("BUTTON"),
            "Save",
            (BS_DEFPUSHBUTTON as u32) | WS_TABSTOP.0,
            WINDOW_EX_STYLE(0),
            (client_w - pad_x - 2 * bw - btn_gap).max(pad_x),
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
            (client_w - pad_x - bw).max(pad_x + bw + btn_gap),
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
            save_btn,
        };
        let mut scroll_max = 0;
        if needs_scroll {
            scroll_max = (client_h - page_h).max(0);
            let si = SCROLLINFO {
                cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
                fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                nMin: 0,
                nMax: client_h,
                nPage: page_h as u32,
                nPos: 0,
                nTrackPos: 0,
            };
            SetScrollInfo(hwnd, SB_VERT, &si, true);
        }

        SETTINGS.with(|s| {
            *s.borrow_mut() = Some(SettingsState {
                hwnd,
                font,
                config,
                path,
                ctrls,
                events: ui.shared.events.clone(),
                initial_effort_idx: ei,
                saving: false,
                scroll_y: 0,
                scroll_max,
                scroll_step: row_h + gap,
                wheel_accum: 0,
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
    let Some((c, initial, initial_effort_idx, path, events, already_saving)) = SETTINGS.with(|s| {
        s.borrow().as_ref().map(|st| {
            (
                st.ctrls,
                st.config.clone(),
                st.initial_effort_idx,
                st.path.clone(),
                st.events.clone(),
                st.saving,
            )
        })
    }) else {
        return;
    };
    if already_saving {
        return;
    }

    let voice_hk = get_text(c.voice_hotkey).trim().to_string();
    let text_hk = get_text(c.text_hotkey).trim().to_string();
    let voice_spec = match HotkeySpec::parse(&voice_hk) {
        Ok(s) => s,
        Err(e) => {
            error_box(
                hwnd,
                &format!(
                    "Voice hotkey is invalid: {e}\n\nExamples: Alt+Space, Ctrl+Alt+Space, Win+Shift+S"
                ),
                true,
            );
            return;
        }
    };
    let text_spec = match HotkeySpec::parse(&text_hk) {
        Ok(s) => s,
        Err(e) => {
            error_box(
                hwnd,
                &format!(
                    "Text command hotkey is invalid: {e}\n\nExamples: Alt+Space, Ctrl+Alt+Space, Win+Shift+S"
                ),
                true,
            );
            return;
        }
    };
    if voice_spec.ctrl == text_spec.ctrl
        && voice_spec.alt == text_spec.alt
        && voice_spec.shift == text_spec.shift
        && voice_spec.win == text_spec.win
        && voice_spec.vk_code == text_spec.vk_code
    {
        error_box(hwnd, "Voice and text hotkeys must be different.", true);
        return;
    }

    // Read the latest PERSISTED on-disk configuration (without runtime env overrides) to validate
    // conflicts and merged hotkeys before submitting the patch to the single serialized config writer.
    let mut cfg = match Config::load_persisted_or_default(Some(&path)) {
        Ok((latest, _)) => latest,
        Err(e) => {
            error_box(
                hwnd,
                &format!("Could not reload current settings before saving:\n{e:#}"),
                false,
            );
            return;
        }
    };

    let new_llm_key = get_text(c.llm_key).trim().to_string();
    let model_text = get_text(c.model).trim().to_string();
    let new_model = if model_text.is_empty() {
        initial.llm.model.clone()
    } else {
        model_text
    };
    let ei = send(c.effort, CB_GETCURSEL, 0, 0).max(0) as usize;
    let effort_changed = ei != initial_effort_idx;
    let new_effort = if effort_changed {
        EFFORTS
            .get(ei)
            .map(|(_, val)| (*val).to_string())
            .unwrap_or_else(|| initial.llm.reasoning_effort.clone())
    } else {
        initial.llm.reasoning_effort.clone()
    };
    let new_voice_key = get_text(c.voice_key).trim().to_string();
    let new_subq_key = get_text(c.subq_key).trim().to_string();
    let new_subq_enabled = send(c.subq_enabled, BM_GETCHECK, 0, 0) as usize == BST_CHECKED;
    let new_bar = if send(c.bar, CB_GETCURSEL, 0, 0) == 1 {
        BarPosition::Bottom
    } else {
        BarPosition::Top
    };
    let mi = send(c.mode, CB_GETCURSEL, 0, 0);
    let new_mode = MODES
        .get(mi.max(0) as usize)
        .map(|(_, m)| *m)
        .unwrap_or(initial.general.mode);

    let mut conflicts: Vec<&'static str> = Vec::new();
    let llm_profile_changed = cfg.providers.active_llm_id != initial.providers.active_llm_id;
    let dec_profile_changed =
        cfg.providers.active_decision_id != initial.providers.active_decision_id;

    let mut patch = QuickSettingsPatch {
        baseline: QuickSettingsBaseline::from_config(&initial),
        ..QuickSettingsPatch::default()
    };

    if new_llm_key != initial.llm.api_key {
        if llm_profile_changed || cfg.llm.api_key != initial.llm.api_key {
            conflicts.push("LLM API key / active LLM provider");
        } else {
            cfg.llm.api_key = new_llm_key.clone();
            patch.llm_api_key = Some(new_llm_key);
        }
    }
    if new_model != initial.llm.model {
        if llm_profile_changed || cfg.llm.model != initial.llm.model {
            conflicts.push("LLM model");
        } else {
            cfg.llm.model = new_model.clone();
            patch.llm_model = Some(new_model);
        }
    }
    if effort_changed && !new_effort.eq_ignore_ascii_case(initial.llm.reasoning_effort.trim()) {
        if llm_profile_changed
            || !cfg
                .llm
                .reasoning_effort
                .eq_ignore_ascii_case(initial.llm.reasoning_effort.trim())
        {
            conflicts.push("Reasoning effort");
        } else {
            cfg.llm.reasoning_effort = new_effort.clone();
            patch.llm_reasoning_effort = Some(new_effort);
        }
    }
    if new_voice_key != initial.voice.api_key {
        if cfg.voice.api_key != initial.voice.api_key {
            conflicts.push("AssemblyAI API key");
        } else {
            cfg.voice.api_key = new_voice_key.clone();
            patch.voice_api_key = Some(new_voice_key);
        }
    }
    if new_subq_key != initial.decision.api_key {
        if dec_profile_changed || cfg.decision.api_key != initial.decision.api_key {
            conflicts.push("SubQ API key / active decision provider");
        } else {
            cfg.decision.api_key = new_subq_key.clone();
            patch.decision_api_key = Some(new_subq_key);
        }
    }
    if new_subq_enabled != initial.decision.enabled {
        if cfg.decision.enabled != initial.decision.enabled {
            conflicts.push("SubQ enabled toggle");
        } else {
            cfg.decision.enabled = new_subq_enabled;
            patch.decision_enabled = Some(new_subq_enabled);
        }
    }
    if voice_hk != initial.hotkeys.voice_toggle {
        if cfg.hotkeys.voice_toggle != initial.hotkeys.voice_toggle {
            conflicts.push("Voice hotkey");
        } else {
            cfg.hotkeys.voice_toggle = voice_hk.clone();
            patch.voice_hotkey = Some(voice_hk);
        }
    }
    if text_hk != initial.hotkeys.text_input {
        if cfg.hotkeys.text_input != initial.hotkeys.text_input {
            conflicts.push("Text hotkey");
        } else {
            cfg.hotkeys.text_input = text_hk.clone();
            patch.text_hotkey = Some(text_hk);
        }
    }
    if new_bar != initial.hud.bar_position {
        if cfg.hud.bar_position != initial.hud.bar_position {
            conflicts.push("HUD bar position");
        } else {
            cfg.hud.bar_position = new_bar;
            patch.bar_position = Some(new_bar);
        }
    }
    if new_mode != initial.general.mode {
        if cfg.general.mode != initial.general.mode {
            conflicts.push("Default mode");
        } else {
            cfg.general.mode = new_mode;
            patch.mode = Some(new_mode);
        }
    }

    if !conflicts.is_empty() {
        error_box(
            hwnd,
            &format!(
                "Settings were updated elsewhere while this dialog was open ({}).\n\nClose and reopen Settings to apply changes cleanly.",
                conflicts.join(", ")
            ),
            true,
        );
        return;
    }

    // Validate the MERGED hotkey pair so disjoint concurrent edits (e.g. Control Center changed
    // text hotkey to match our new voice hotkey) cannot save a colliding pair.
    if let (Ok(mv), Ok(mt)) = (
        HotkeySpec::parse(&cfg.hotkeys.voice_toggle),
        HotkeySpec::parse(&cfg.hotkeys.text_input),
    ) {
        if mv.ctrl == mt.ctrl
            && mv.alt == mt.alt
            && mv.shift == mt.shift
            && mv.win == mt.win
            && mv.vk_code == mt.vk_code
        {
            error_box(
                hwnd,
                "Merged voice and text hotkeys collide with a binding changed in the Control Center.\n\nChoose distinct hotkeys before saving.",
                true,
            );
            return;
        }
    }

    cfg.ensure_decision_profile_selectable_when_enabled();
    let report = cfg.validate(path.clone());
    if !report.errors.is_empty() {
        error_box(hwnd, &report.errors.join("\n"), true);
        return;
    }

    // Submit the explicit patch (with full field baselines and a commit reply channel) to the
    // coordinator so ALL config.toml writes serialize under one commit lock. Keep the dialog open
    // with the user's draft intact until the coordinator confirms the write succeeded or returns
    // an error to show here.
    //
    // Start the reply receiver FIRST: if it cannot be created, nothing is submitted and the draft
    // stays editable, so a save can never be committed without the dialog learning its outcome.
    let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    patch.reply = Some(Arc::new(Mutex::new(Some(reply_tx))));
    let hwnd_raw = hwnd_to_isize(hwnd);
    let spawned = std::thread::Builder::new()
        .name("skysurf-settings-reply".into())
        .spawn(move || {
            let res = reply_rx.recv().unwrap_or_else(|_| {
                Err("Settings save was interrupted before confirmation.".to_string())
            });
            let boxed = Box::into_raw(Box::new(res));
            let posted = unsafe {
                PostMessageW(
                    hwnd_from(hwnd_raw),
                    WM_APP_SETTINGS_RESULT,
                    WPARAM(0),
                    LPARAM(boxed as isize),
                )
            };
            if posted.is_err() {
                // Dialog was closed before the reply arrived: reclaim the boxed result cleanly.
                unsafe {
                    let _ = Box::from_raw(boxed);
                }
            }
        });
    if let Err(e) = spawned {
        // `patch` (and its reply sender) is dropped unsubmitted; the draft remains editable.
        error_box(
            hwnd,
            &format!("Could not start the settings save worker; nothing was saved:\n{e}"),
            false,
        );
        return;
    }

    // Freeze the whole draft while the save is pending so edits made after submission can never
    // be silently discarded when the dialog closes on success; failure re-enables everything.
    SETTINGS.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.saving = true;
        }
    });
    set_draft_controls_enabled(&c, false);
    if let Err(tokio::sync::mpsc::error::SendError(ShellEvent::QuickSettingsSubmitted(patch))) =
        events.send(ShellEvent::QuickSettingsSubmitted(Box::new(patch)))
    {
        // Route the failure through the reply worker so the result handler re-enables the draft
        // and reports it exactly once.
        patch.respond(Err(
            "Skysurf coordinator is no longer running; settings could not be saved.".to_string(),
        ));
    }
}

/// Enables or disables every editable control plus Save while a save is pending.
fn set_draft_controls_enabled(c: &Controls, enabled: bool) {
    for h in [
        c.llm_key,
        c.model,
        c.effort,
        c.voice_key,
        c.subq_key,
        c.subq_enabled,
        c.voice_hotkey,
        c.text_hotkey,
        c.bar,
        c.mode,
        c.save_btn,
    ] {
        unsafe {
            let _ = EnableWindow(h, enabled);
        }
    }
}

/// Moves EVERY direct child window of `parent` vertically by `delta` pixels (including controls
/// like Save/Cancel that start below the client viewport, which `ScrollWindowEx(SW_SCROLLCHILDREN)`
/// leaves behind).
unsafe fn move_children_by(parent: HWND, delta: i32) {
    struct CollectCtx {
        parent: HWND,
        children: Vec<HWND>,
    }
    let mut ctx = CollectCtx {
        parent,
        children: Vec::new(),
    };
    unsafe extern "system" fn collect_child(child: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut CollectCtx);
        if GetParent(child).ok() == Some(ctx.parent) {
            ctx.children.push(child);
        }
        BOOL(1)
    }
    let _ = EnumChildWindows(
        parent,
        Some(collect_child),
        LPARAM(&mut ctx as *mut CollectCtx as isize),
    );
    if ctx.children.is_empty() {
        return;
    }
    let Ok(mut hdwp) = BeginDeferWindowPos(ctx.children.len() as i32) else {
        return;
    };
    for child in ctx.children {
        // Only reposition direct children of the dialog (skip internal combo-box edit controls).
        let mut r = RECT::default();
        if GetWindowRect(child, &mut r).is_err() {
            continue;
        }
        let mut pt = POINT {
            x: r.left,
            y: r.top,
        };
        if !ScreenToClient(parent, &mut pt).as_bool() {
            continue;
        }
        if let Ok(next) = DeferWindowPos(
            hdwp,
            child,
            HWND::default(),
            pt.x,
            pt.y + delta,
            0,
            0,
            SWP_NOZORDER | SWP_NOSIZE | SWP_NOACTIVATE,
        ) {
            hdwp = next;
        }
    }
    let _ = EndDeferWindowPos(hdwp);
    let _ = InvalidateRect(parent, None, true);
}

fn scroll_to(hwnd: HWND, new_pos: i32) {
    let delta = SETTINGS.with(|s| {
        let mut borrow = s.borrow_mut();
        let Some(st) = borrow.as_mut() else {
            return 0;
        };
        let clamped = new_pos.clamp(0, st.scroll_max);
        let d = st.scroll_y - clamped;
        st.scroll_y = clamped;
        let si = SCROLLINFO {
            cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
            fMask: SIF_POS,
            nPos: clamped,
            ..Default::default()
        };
        unsafe {
            SetScrollInfo(hwnd, SB_VERT, &si, true);
        }
        d
    });
    if delta != 0 {
        unsafe {
            move_children_by(hwnd, delta);
        }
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
        WM_VSCROLL => {
            let cmd = SCROLLBAR_COMMAND((wparam.0 & 0xFFFF) as i32);
            let target = SETTINGS.with(|s| {
                let borrow = s.borrow();
                let st = borrow.as_ref()?;
                if st.scroll_max <= 0 {
                    return None;
                }
                let next = match cmd {
                    SB_LINEUP => st.scroll_y - st.scroll_step,
                    SB_LINEDOWN => st.scroll_y + st.scroll_step,
                    SB_PAGEUP => st.scroll_y - st.scroll_step * 4,
                    SB_PAGEDOWN => st.scroll_y + st.scroll_step * 4,
                    SB_THUMBTRACK | SB_THUMBPOSITION => ((wparam.0 >> 16) & 0xFFFF) as i32,
                    _ => st.scroll_y,
                };
                Some(next)
            });
            if let Some(pos) = target {
                scroll_to(hwnd, pos);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as u16) as i16;
            let target = SETTINGS.with(|s| {
                let mut borrow = s.borrow_mut();
                let st = borrow.as_mut()?;
                if st.scroll_max <= 0 {
                    return None;
                }
                // Accumulate partial high-resolution wheel/trackpad deltas across messages.
                st.wheel_accum = st.wheel_accum.saturating_add(delta as i32);
                let steps = -st.wheel_accum / 120;
                st.wheel_accum %= 120;
                if steps == 0 {
                    return None;
                }
                Some(st.scroll_y + steps * st.scroll_step)
            });
            if let Some(pos) = target {
                scroll_to(hwnd, pos);
            }
            LRESULT(0)
        }
        WM_APP_SETTINGS_RESULT => {
            let res = if lparam.0 != 0 {
                *Box::from_raw(lparam.0 as *mut Result<(), String>)
            } else {
                Err("Unknown settings commit result.".to_string())
            };
            let ctrls = SETTINGS.with(|s| {
                let mut borrow = s.borrow_mut();
                if let Some(st) = borrow.as_mut() {
                    st.saving = false;
                    Some(st.ctrls)
                } else {
                    None
                }
            });
            if let Some(c) = ctrls {
                set_draft_controls_enabled(&c, true);
            }
            match res {
                Ok(()) => {
                    let _ = DestroyWindow(hwnd);
                }
                Err(msg) => {
                    error_box(hwnd, &msg, false);
                }
            }
            LRESULT(0)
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
