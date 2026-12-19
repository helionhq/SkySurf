//! Keyboard / mouse input.
//!
//! `parse_key_chord` is pure Rust (tested on Linux). The Windows section wraps `SendInput` for
//! absolute mouse moves, buttons, wheel, key chords and Unicode text.

use anyhow::{bail, Result};

pub const VK_SHIFT: u32 = 0x10;
pub const VK_CONTROL: u32 = 0x11;
pub const VK_MENU: u32 = 0x12;
pub const VK_LWIN: u32 = 0x5B;
pub const VK_RWIN: u32 = 0x5C;
pub const VK_LSHIFT: u32 = 0xA0;
pub const VK_RSHIFT: u32 = 0xA1;
pub const VK_LCONTROL: u32 = 0xA2;
pub const VK_RCONTROL: u32 = 0xA3;
pub const VK_LMENU: u32 = 0xA4;
pub const VK_RMENU: u32 = 0xA5;
pub const VK_RETURN: u32 = 0x0D;

fn is_modifier(vk: u32) -> bool {
    matches!(
        vk,
        VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN | VK_LSHIFT..=VK_RMENU
    )
}

/// Extra key names not covered by `skysurf_core::key_name_to_vk`.
fn extra_key_name_to_vk(name: &str) -> Option<u32> {
    let n = name.replace([' ', '_', '-'], "");
    let vk = match n.as_str() {
        "windows" | "start" | "cmd" | "command" | "os" | "lwin" | "leftwin" => VK_LWIN,
        "rwin" | "rightwin" => VK_RWIN,
        "option" | "menualt" => VK_MENU,
        "lalt" | "leftalt" | "lmenu" => VK_LMENU,
        "ralt" | "rightalt" | "rmenu" | "altgr" => VK_RMENU,
        "ctl" => VK_CONTROL,
        "lctrl" | "leftctrl" | "lcontrol" => VK_LCONTROL,
        "rctrl" | "rightctrl" | "rcontrol" => VK_RCONTROL,
        "lshift" | "leftshift" => VK_LSHIFT,
        "rshift" | "rightshift" => VK_RSHIFT,
        "pageup" | "prior" => 0x21,
        "pagedown" | "next" => 0x22,
        "escape" => 0x1B,
        "apps" | "contextmenu" | "application" => 0x5D,
        "numlock" => 0x90,
        "scrolllock" => 0x91,
        "printscr" | "print" | "snapshot" => 0x2C,
        "volumeup" | "volup" => 0xAF,
        "volumedown" | "voldown" => 0xAE,
        "volumemute" => 0xAD,
        "playpause" | "mediaplaypause" | "play" => 0xB3,
        "nexttrack" | "medianext" => 0xB0,
        "prevtrack" | "previoustrack" | "mediaprev" | "mediaprevious" => 0xB1,
        "stop" | "mediastop" => 0xB2,
        "browserback" => 0xA6,
        "browserforward" => 0xA7,
        "browserrefresh" => 0xA8,
        "browserhome" => 0xAC,
        "multiply" | "numpadmultiply" => 0x6A,
        "add" | "numpadadd" | "numpadplus" => 0x6B,
        "subtract" | "numpadsubtract" | "numpadminus" => 0x6D,
        "decimal" | "numpaddecimal" => 0x6E,
        "divide" | "numpaddivide" => 0x6F,
        "+" => 0xBB,
        _ => {
            if let Some(d) = n.strip_prefix("numpad").or_else(|| n.strip_prefix("num")) {
                if let Ok(i) = d.parse::<u32>() {
                    if i <= 9 {
                        return Some(0x60 + i);
                    }
                }
            }
            if let Some(d) = n.strip_prefix('f') {
                if let Ok(i) = d.parse::<u32>() {
                    if (1..=24).contains(&i) {
                        return Some(0x6F + i);
                    }
                }
            }
            return None;
        }
    };
    Some(vk)
}

/// Parses a key chord such as `"ctrl+shift+t"`, `"win+r"`, `"alt+f4"`, `"enter"` into Win32
/// virtual-key codes. Modifiers are moved (stably) to the front so they are pressed first.
pub fn parse_key_chord(keys: &str) -> Result<Vec<u32>> {
    let trimmed = keys.trim();
    if trimmed.is_empty() {
        bail!("empty key chord");
    }
    let mut tokens: Vec<String> = Vec::new();
    // A trailing "++" (e.g. "ctrl++") means the plus key itself.
    let (body, plus_key) = match trimmed.strip_suffix("++") {
        Some(b) => (b, true),
        None if trimmed == "+" => ("", true),
        None => (trimmed, false),
    };
    for raw in body.split('+') {
        let t = raw.trim();
        if t.is_empty() {
            if body.is_empty() {
                continue;
            }
            bail!("malformed key chord '{keys}'");
        }
        tokens.push(t.to_ascii_lowercase());
    }
    if plus_key {
        tokens.push("+".to_string());
    }
    if tokens.is_empty() {
        bail!("empty key chord");
    }

    let mut vks = Vec::with_capacity(tokens.len());
    for t in &tokens {
        let vk = skysurf_core::key_name_to_vk(t)
            .or_else(|| extra_key_name_to_vk(t))
            .ok_or_else(|| anyhow::anyhow!("unknown key '{t}' in chord '{keys}'"))?;
        if !vks.contains(&vk) {
            vks.push(vk);
        }
    }
    // Stable sort: modifiers first, everything else keeps its order.
    vks.sort_by_key(|&vk| !is_modifier(vk));
    Ok(vks)
}

// =============================================================================================
// Windows SendInput helpers
// =============================================================================================

#[cfg(windows)]
pub(crate) use native::*;

#[cfg(windows)]
mod native {
    use anyhow::{bail, Result};
    use skysurf_core::{CoordMapper, MouseButton};
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
        KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
        MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
        MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    pub const WHEEL_DELTA: i32 = 120;

    pub fn send_inputs(inputs: &[INPUT]) -> Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            // Blocked by UIPI (target runs elevated) or the secure desktop is active.
            bail!(
                "SendInput injected {sent}/{} events (target window may be elevated or input is blocked)",
                inputs.len()
            );
        }
        Ok(())
    }

    fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn is_extended(vk: u32) -> bool {
        matches!(
            vk,
            0x21..=0x28 | 0x2C | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90 | 0xA3 | 0xA5 | 0xA6..=0xB7
        )
    }

    fn key(vk: u32, up: bool) -> INPUT {
        let scan = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) } as u16;
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if is_extended(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if up {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk as u16),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn unicode(unit: u16, up: bool) -> INPUT {
        let mut flags = KEYEVENTF_UNICODE;
        if up {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    /// Current physical cursor position.
    pub fn cursor_pos() -> (i32, i32) {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        (pt.x, pt.y)
    }

    /// Moves the OS pointer to physical `(px, py)` via absolute virtual-desktop `SendInput`.
    pub fn move_abs(mapper: &CoordMapper, px: i32, py: i32) -> Result<()> {
        let (ax, ay) = mapper.physical_to_win32_abs(px, py);
        send_inputs(&[mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            ax,
            ay,
            0,
        )])
    }

    pub fn button(button: MouseButton, down: bool) -> Result<()> {
        let flags = match (button, down) {
            (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
            (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
            (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
            (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
            (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
            (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
        };
        send_inputs(&[mouse(flags, 0, 0, 0)])
    }

    /// One wheel event; `delta` in raw wheel units (120 per notch). Positive = up / right.
    pub fn wheel(delta: i32, horizontal: bool) -> Result<()> {
        let flags = if horizontal {
            MOUSEEVENTF_HWHEEL
        } else {
            MOUSEEVENTF_WHEEL
        };
        send_inputs(&[mouse(flags, 0, 0, delta)])
    }

    /// Presses all keys in order and releases them in reverse order, atomically.
    pub fn press_chord(vks: &[u32]) -> Result<()> {
        let mut inputs = Vec::with_capacity(vks.len() * 2);
        inputs.extend(vks.iter().map(|&vk| key(vk, false)));
        inputs.extend(vks.iter().rev().map(|&vk| key(vk, true)));
        send_inputs(&inputs)
    }

    pub fn key_tap(vk: u32) -> Result<()> {
        press_chord(&[vk])
    }

    /// Builds the `SendInput` batch for one character. Surrogate pairs are sent as a single
    /// atomic batch (high down, low down, low up, high up) so the target receives both halves.
    pub fn char_inputs(ch: char) -> Vec<INPUT> {
        match ch {
            '\n' => vec![key(super::VK_RETURN, false), key(super::VK_RETURN, true)],
            '\t' => vec![key(0x09, false), key(0x09, true)],
            '\r' => Vec::new(),
            _ => {
                let mut buf = [0u16; 2];
                let units = ch.encode_utf16(&mut buf);
                match units.len() {
                    1 => vec![unicode(units[0], false), unicode(units[0], true)],
                    _ => vec![
                        unicode(units[0], false),
                        unicode(units[1], false),
                        unicode(units[1], true),
                        unicode(units[0], true),
                    ],
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_chords() {
        assert_eq!(
            parse_key_chord("ctrl+shift+t").unwrap(),
            vec![VK_CONTROL, VK_SHIFT, 0x54]
        );
        assert_eq!(parse_key_chord("Alt+F4").unwrap(), vec![VK_MENU, 0x73]);
        assert_eq!(parse_key_chord("win+r").unwrap(), vec![VK_LWIN, 0x52]);
        assert_eq!(parse_key_chord("enter").unwrap(), vec![VK_RETURN]);
        assert_eq!(
            parse_key_chord(" Ctrl + C ").unwrap(),
            vec![VK_CONTROL, 0x43]
        );
        assert_eq!(parse_key_chord("alt+tab").unwrap(), vec![VK_MENU, 0x09]);
    }

    #[test]
    fn moves_modifiers_first_and_handles_aliases() {
        assert_eq!(parse_key_chord("t+ctrl").unwrap(), vec![VK_CONTROL, 0x54]);
        assert_eq!(
            parse_key_chord("cmd+shift+s").unwrap(),
            vec![VK_LWIN, VK_SHIFT, 0x53]
        );
        assert_eq!(parse_key_chord("page_down").unwrap(), vec![0x22]);
        assert_eq!(parse_key_chord("f13").unwrap(), vec![0x7C]);
        assert_eq!(parse_key_chord("numpad5").unwrap(), vec![0x65]);
        assert_eq!(parse_key_chord("ctrl++").unwrap(), vec![VK_CONTROL, 0xBB]);
        assert_eq!(
            parse_key_chord("ctrl+plus").unwrap(),
            vec![VK_CONTROL, 0xBB]
        );
    }

    #[test]
    fn rejects_invalid_chords() {
        assert!(parse_key_chord("").is_err());
        assert!(parse_key_chord("ctrl+").is_err());
        assert!(parse_key_chord("ctrl+nonsensekey").is_err());
    }
}
