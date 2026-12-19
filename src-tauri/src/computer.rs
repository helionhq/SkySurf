//! Screen capture and mouse/keyboard control for one monitor.
//!
//! Every coordinate the model sees or sends is in *screenshot pixels*: the screenshot is the
//! monitor scaled down (never up) to fit a box, preserving aspect ratio. `to_screen` maps back to
//! physical desktop pixels. Keeping a single, explicit mapping is what makes clicks land.

use anyhow::{anyhow, bail, Context, Result};
use enigo::{Axis, Button, Direction, Enigo, Keyboard, Mouse, Settings};
use image::{imageops::FilterType, DynamicImage, RgbaImage};
use parking_lot::Mutex;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct Shot {
    pub jpeg: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
}

impl std::fmt::Debug for Shot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Shot({}x{}, {} bytes)",
            self.width,
            self.height,
            self.jpeg.len()
        )
    }
}

impl Shot {
    pub fn base64(&self) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(self.jpeg.as_slice())
    }
    pub fn data_url(&self) -> String {
        format!("data:image/jpeg;base64,{}", self.base64())
    }
}

/// Called around synthetic mouse input so the floating bar can become click-through while the
/// agent clicks (the bar is invisible to screenshots, so the model may click "under" it).
pub trait InputHooks: Send + Sync {
    fn before_mouse(&self) {}
    fn after_mouse(&self) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseBtn {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollDir {
    Up,
    Down,
    Left,
    Right,
}

pub struct Computer {
    /// Monitor origin and size in physical virtual-desktop pixels.
    origin: (i32, i32),
    phys: (u32, u32),
    /// Screenshot size the model sees.
    shot: (u32, u32),
    monitor_point: (i32, i32),
    enigo: Mutex<Enigo>,
    hooks: Arc<dyn InputHooks>,
    /// Cancellation for the task currently driving this computer; input loops stop when it fires.
    cancel: Mutex<CancellationToken>,
}

fn fit_within(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let scale = (max_w as f64 / w as f64)
        .min(max_h as f64 / h as f64)
        .min(1.0);
    (
        ((w as f64 * scale).round() as u32).max(1),
        ((h as f64 * scale).round() as u32).max(1),
    )
}

fn find_monitor(x: i32, y: i32) -> Result<xcap::Monitor> {
    let monitors = xcap::Monitor::all().context("could not list monitors")?;
    let mut fallback = None;
    for m in monitors {
        let (mx, my) = (m.x().unwrap_or(0), m.y().unwrap_or(0));
        let (mw, mh) = (
            m.width().unwrap_or(0) as i32,
            m.height().unwrap_or(0) as i32,
        );
        if x >= mx && x < mx + mw && y >= my && y < my + mh {
            return Ok(m);
        }
        if m.is_primary().unwrap_or(false) || fallback.is_none() {
            fallback = Some(m);
        }
    }
    fallback.ok_or_else(|| anyhow!("no monitor found"))
}

impl Computer {
    /// Creates a controller for the monitor containing `point` (physical pixels), with screenshots
    /// fitting inside `max_w` x `max_h`.
    pub fn for_point(
        point: (i32, i32),
        max_w: u32,
        max_h: u32,
        hooks: Arc<dyn InputHooks>,
    ) -> Result<Self> {
        let monitor = find_monitor(point.0, point.1)?;
        let origin = (monitor.x().unwrap_or(0), monitor.y().unwrap_or(0));
        let phys = (
            monitor.width().unwrap_or(1920),
            monitor.height().unwrap_or(1080),
        );
        let enigo =
            Enigo::new(&Settings::default()).map_err(|e| anyhow!("input init failed: {e}"))?;
        let mut c = Computer {
            origin,
            phys,
            shot: fit_within(phys.0, phys.1, max_w, max_h),
            monitor_point: point,
            enigo: Mutex::new(enigo),
            hooks,
            cancel: Mutex::new(CancellationToken::new()),
        };
        // Some platforms report logical sizes; trust the real capture size when it differs.
        if let Ok(img) = monitor.capture_image() {
            if img.width() != phys.0 || img.height() != phys.1 {
                c.phys = (img.width(), img.height());
                c.shot = fit_within(img.width(), img.height(), max_w, max_h);
            }
        }
        Ok(c)
    }

    pub fn screen_size(&self) -> (u32, u32) {
        self.shot
    }

    fn capture_raw(&self) -> Result<RgbaImage> {
        let monitor = find_monitor(self.monitor_point.0, self.monitor_point.1)?;
        monitor
            .capture_image()
            .map_err(|e| anyhow!("screen capture failed: {e}"))
    }

    fn encode(img: DynamicImage) -> Result<Shot> {
        let rgb = img.to_rgb8();
        let (width, height) = rgb.dimensions();
        let mut buf = Cursor::new(Vec::with_capacity(256 * 1024));
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 82);
        enc.encode_image(&rgb).context("jpeg encode failed")?;
        Ok(Shot {
            jpeg: Arc::new(buf.into_inner()),
            width,
            height,
        })
    }

    pub fn screenshot(&self) -> Result<Shot> {
        let raw = self.capture_raw()?;
        let img = DynamicImage::ImageRgba8(raw);
        let img = if img.width() != self.shot.0 || img.height() != self.shot.1 {
            img.resize_exact(self.shot.0, self.shot.1, FilterType::Triangle)
        } else {
            img
        };
        Self::encode(img)
    }

    /// Full-resolution crop of a region given in screenshot pixels, scaled to fit the normal
    /// screenshot box.
    pub fn zoom(&self, region: [f64; 4]) -> Result<Shot> {
        let raw = self.capture_raw()?;
        let (x0, y0) = self.to_monitor_px(region[0].min(region[2]), region[1].min(region[3]));
        let (x1, y1) = self.to_monitor_px(region[0].max(region[2]), region[1].max(region[3]));
        let w = (x1 - x0).max(8) as u32;
        let h = (y1 - y0).max(8) as u32;
        let x0 = x0.clamp(0, raw.width() as i32 - 1) as u32;
        let y0 = y0.clamp(0, raw.height() as i32 - 1) as u32;
        let w = w.min(raw.width() - x0);
        let h = h.min(raw.height() - y0);
        let crop = image::imageops::crop_imm(&raw, x0, y0, w, h).to_image();
        let (tw, th) = fit_within(w, h, self.shot.0, self.shot.1);
        let img = DynamicImage::ImageRgba8(crop).resize_exact(tw, th, FilterType::Lanczos3);
        Self::encode(img)
    }

    fn to_monitor_px(&self, x: f64, y: f64) -> (i32, i32) {
        let sx = self.phys.0 as f64 / self.shot.0 as f64;
        let sy = self.phys.1 as f64 / self.shot.1 as f64;
        let x = x.clamp(0.0, self.shot.0 as f64 - 1.0);
        let y = y.clamp(0.0, self.shot.1 as f64 - 1.0);
        ((x * sx).round() as i32, (y * sy).round() as i32)
    }

    /// Maps screenshot pixels to physical desktop pixels.
    pub fn to_screen(&self, x: f64, y: f64) -> (i32, i32) {
        let (mx, my) = self.to_monitor_px(x, y);
        (self.origin.0 + mx, self.origin.1 + my)
    }

    /// Maps physical desktop pixels to screenshot pixels (None if off this monitor).
    pub fn screen_to_shot(&self, x: i32, y: i32) -> Option<(i32, i32)> {
        let (mx, my) = (x - self.origin.0, y - self.origin.1);
        if mx < 0 || my < 0 || mx >= self.phys.0 as i32 || my >= self.phys.1 as i32 {
            return None;
        }
        let sx = self.shot.0 as f64 / self.phys.0 as f64;
        let sy = self.shot.1 as f64 / self.phys.1 as f64;
        Some((
            (mx as f64 * sx).round() as i32,
            (my as f64 * sy).round() as i32,
        ))
    }

    /// Binds input to a task: once `token` is cancelled, in-progress input stops at the next step.
    pub fn set_cancel(&self, token: CancellationToken) {
        *self.cancel.lock() = token;
    }

    fn check(&self) -> Result<()> {
        if self.cancel.lock().is_cancelled() {
            bail!("stopped by the user");
        }
        Ok(())
    }

    fn glide_to(&self, x: i32, y: i32) -> Result<()> {
        let mut enigo = self.enigo.lock();
        let start = cursor_pos(&enigo).unwrap_or((x, y));
        let dist = (((x - start.0).pow(2) + (y - start.1).pow(2)) as f64).sqrt();
        // A short visible glide so the user can follow the cursor, capped to stay fast.
        let steps = ((dist / 40.0).ceil() as i32).clamp(1, 14);
        for i in 1..=steps {
            self.check()?;
            let t = i as f64 / steps as f64;
            let ease = 1.0 - (1.0 - t).powi(3);
            let px = start.0 as f64 + (x - start.0) as f64 * ease;
            let py = start.1 as f64 + (y - start.1) as f64 * ease;
            set_cursor(&mut enigo, px.round() as i32, py.round() as i32)?;
            if i < steps {
                std::thread::sleep(Duration::from_millis(12));
            }
        }
        set_cursor(&mut enigo, x, y)
    }

    fn with_mouse<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.hooks.before_mouse();
        let res = f();
        self.hooks.after_mouse();
        res
    }

    pub fn mouse_move(&self, x: f64, y: f64) -> Result<()> {
        let (sx, sy) = self.to_screen(x, y);
        self.with_mouse(|| self.glide_to(sx, sy))
    }

    pub fn click(
        &self,
        at: Option<(f64, f64)>,
        button: MouseBtn,
        count: u32,
        modifiers: &str,
    ) -> Result<()> {
        let mods = parse_modifiers(modifiers)?;
        self.with_mouse(|| {
            if let Some((x, y)) = at {
                let (sx, sy) = self.to_screen(x, y);
                self.glide_to(sx, sy)?;
                std::thread::sleep(Duration::from_millis(40));
            }
            self.check()?;
            let mut enigo = self.enigo.lock();
            press_mods(&mut enigo, &mods)?;
            let btn = match button {
                MouseBtn::Left => Button::Left,
                MouseBtn::Right => Button::Right,
                MouseBtn::Middle => Button::Middle,
            };
            let mut res = Ok(());
            for i in 0..count.clamp(1, 3) {
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(45));
                    if let Err(e) = self.check() {
                        res = Err(e);
                        break;
                    }
                }
                if let Err(e) = enigo.button(btn, Direction::Click) {
                    res = Err(input_err(e));
                    break;
                }
            }
            release_mods(&mut enigo, &mods);
            res
        })
    }

    pub fn drag(&self, from: (f64, f64), to: (f64, f64), modifiers: &str) -> Result<()> {
        let mods = parse_modifiers(modifiers)?;
        let (fx, fy) = self.to_screen(from.0, from.1);
        let (tx, ty) = self.to_screen(to.0, to.1);
        self.with_mouse(|| {
            self.glide_to(fx, fy)?;
            {
                let mut enigo = self.enigo.lock();
                press_mods(&mut enigo, &mods)?;
                if let Err(e) = enigo.button(Button::Left, Direction::Press) {
                    release_mods(&mut enigo, &mods);
                    return Err(input_err(e));
                }
            }
            // Move in small steps so apps register a drag rather than a jump. Whatever happens
            // (input error or Stop), the button and modifiers are always released afterwards.
            let moved = (|| -> Result<()> {
                std::thread::sleep(Duration::from_millis(80));
                let steps = 20;
                for i in 1..=steps {
                    self.check()?;
                    let t = i as f64 / steps as f64;
                    let px = fx as f64 + (tx - fx) as f64 * t;
                    let py = fy as f64 + (ty - fy) as f64 * t;
                    set_cursor(&mut self.enigo.lock(), px.round() as i32, py.round() as i32)?;
                    std::thread::sleep(Duration::from_millis(15));
                }
                std::thread::sleep(Duration::from_millis(80));
                Ok(())
            })();
            let mut enigo = self.enigo.lock();
            let released = enigo
                .button(Button::Left, Direction::Release)
                .map_err(input_err);
            release_mods(&mut enigo, &mods);
            moved.and(released)
        })
    }

    pub fn scroll(
        &self,
        at: Option<(f64, f64)>,
        dir: ScrollDir,
        amount: i32,
        modifiers: &str,
    ) -> Result<()> {
        let mods = parse_modifiers(modifiers)?;
        self.with_mouse(|| {
            if let Some((x, y)) = at {
                let (sx, sy) = self.to_screen(x, y);
                self.glide_to(sx, sy)?;
            }
            self.check()?;
            let mut enigo = self.enigo.lock();
            press_mods(&mut enigo, &mods)?;
            let amount = amount.clamp(1, 50);
            let (len, axis) = match dir {
                ScrollDir::Down => (amount, Axis::Vertical),
                ScrollDir::Up => (-amount, Axis::Vertical),
                ScrollDir::Right => (amount, Axis::Horizontal),
                ScrollDir::Left => (-amount, Axis::Horizontal),
            };
            let res = enigo.scroll(len, axis).map_err(input_err);
            release_mods(&mut enigo, &mods);
            res
        })
    }

    pub fn type_text(&self, text: &str) -> Result<()> {
        let mut enigo = self.enigo.lock();
        let normalized = text.replace("\r\n", "\n");
        for (i, line) in normalized.split('\n').enumerate() {
            self.check()?;
            if i > 0 {
                enigo
                    .key(enigo::Key::Return, Direction::Click)
                    .map_err(input_err)?;
                std::thread::sleep(Duration::from_millis(20));
            }
            // Chunk long text so slow apps keep up.
            let chars: Vec<char> = line.chars().collect();
            for chunk in chars.chunks(16) {
                self.check()?;
                let s: String = chunk.iter().collect();
                if !s.is_empty() {
                    enigo.text(&s).map_err(input_err)?;
                    std::thread::sleep(Duration::from_millis(8));
                }
            }
        }
        Ok(())
    }

    /// Presses a combination such as `ctrl+shift+t`, `Return`, `alt+Tab`, or `win+r`.
    pub fn press_keys(&self, combo: &str, repeat: u32) -> Result<()> {
        let keys = parse_combo(combo)?;
        let mut enigo = self.enigo.lock();
        for i in 0..repeat.clamp(1, 100) {
            self.check()?;
            if i > 0 {
                std::thread::sleep(Duration::from_millis(30));
            }
            press_chord(&mut enigo, &keys)?;
        }
        Ok(())
    }
}

fn input_err(e: enigo::InputError) -> anyhow::Error {
    anyhow!("input failed: {e}")
}

fn press_chord(enigo: &mut Enigo, keys: &[enigo::Key]) -> Result<()> {
    let (last, mods) = keys
        .split_last()
        .ok_or_else(|| anyhow!("empty key combination"))?;
    press_mods(enigo, mods)?;
    let res = enigo.key(*last, Direction::Click).map_err(input_err);
    release_mods(enigo, mods);
    res
}

/// Presses modifiers in order. If one fails, releases the ones already down before returning.
fn press_mods(enigo: &mut Enigo, mods: &[enigo::Key]) -> Result<()> {
    for (i, m) in mods.iter().enumerate() {
        if let Err(e) = enigo.key(*m, Direction::Press) {
            release_mods(enigo, &mods[..i]);
            return Err(input_err(e));
        }
    }
    Ok(())
}

fn release_mods(enigo: &mut Enigo, mods: &[enigo::Key]) {
    for m in mods.iter().rev() {
        let _ = enigo.key(*m, Direction::Release);
    }
}

#[cfg(windows)]
fn cursor_pos(_enigo: &Enigo) -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p).ok()? };
    Some((p.x, p.y))
}

#[cfg(not(windows))]
fn cursor_pos(enigo: &Enigo) -> Option<(i32, i32)> {
    enigo.location().ok()
}

/// Positions the cursor in physical virtual-desktop coordinates. On Windows we use SetCursorPos
/// because enigo's absolute moves only map onto the primary display.
#[cfg(windows)]
fn set_cursor(_enigo: &mut Enigo, x: i32, y: i32) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;
    unsafe { SetCursorPos(x, y) }.map_err(|e| anyhow!("SetCursorPos failed: {e}"))
}

#[cfg(not(windows))]
fn set_cursor(enigo: &mut Enigo, x: i32, y: i32) -> Result<()> {
    enigo
        .move_mouse(x, y, enigo::Coordinate::Abs)
        .map_err(input_err)
}

fn parse_modifiers(s: &str) -> Result<Vec<enigo::Key>> {
    if s.trim().is_empty() {
        return Ok(Vec::new());
    }
    parse_combo(s)
}

/// Parses xdotool-style or plain key names (`ctrl+s`, `Return`, `alt+F4`, `win`, `Page_Down`).
pub fn parse_combo(combo: &str) -> Result<Vec<enigo::Key>> {
    let combo = combo.trim();
    if combo.is_empty() {
        bail!("empty key combination");
    }
    // A lone "+" (or a combo ending in "++") means the plus key itself.
    let mut parts: Vec<String> = Vec::new();
    if combo == "+" {
        parts.push("+".into());
    } else {
        let trimmed = combo
            .strip_suffix("++")
            .map(|s| format!("{s}+plus"))
            .unwrap_or_else(|| combo.to_string());
        parts.extend(
            trimmed
                .split(['+', ' '])
                .filter(|p| !p.is_empty())
                .map(|p| p.to_string()),
        );
    }
    let has_modifier = parts.len() > 1;
    parts
        .iter()
        .map(|p| key_from_name(p, has_modifier))
        .collect()
}

fn key_from_name(name: &str, in_chord: bool) -> Result<enigo::Key> {
    use enigo::Key as K;
    let lower = name.to_ascii_lowercase();
    let key = match lower.as_str() {
        "ctrl" | "control" | "control_l" | "control_r" | "lctrl" | "rctrl" => K::Control,
        "shift" | "shift_l" | "shift_r" => K::Shift,
        "alt" | "alt_l" | "alt_r" | "option" | "menu_alt" => K::Alt,
        "win" | "windows" | "super" | "super_l" | "super_r" | "meta" | "cmd" | "command"
        | "start" => K::Meta,
        "return" | "enter" | "kp_enter" => K::Return,
        "tab" => K::Tab,
        "esc" | "escape" => K::Escape,
        "backspace" | "back_space" => K::Backspace,
        "delete" | "del" => K::Delete,
        "space" | " " => K::Space,
        "up" | "arrowup" | "up_arrow" => K::UpArrow,
        "down" | "arrowdown" | "down_arrow" => K::DownArrow,
        "left" | "arrowleft" | "left_arrow" => K::LeftArrow,
        "right" | "arrowright" | "right_arrow" => K::RightArrow,
        "home" => K::Home,
        "end" => K::End,
        "pageup" | "page_up" | "prior" | "pgup" => K::PageUp,
        "pagedown" | "page_down" | "next" | "pgdn" => K::PageDown,
        "insert" | "ins" => K::Insert,
        "capslock" | "caps_lock" => K::CapsLock,
        "printscreen" | "print" | "prtsc" | "print_screen" => K::PrintScr,
        "plus" => K::Unicode('+'),
        "minus" => K::Unicode('-'),
        "equal" | "equals" => K::Unicode('='),
        "comma" => K::Unicode(','),
        "period" | "dot" => K::Unicode('.'),
        "slash" => K::Unicode('/'),
        "backslash" => K::Unicode('\\'),
        "semicolon" => K::Unicode(';'),
        "apostrophe" | "quote" => K::Unicode('\''),
        "grave" | "backtick" => K::Unicode('`'),
        "bracketleft" => K::Unicode('['),
        "bracketright" => K::Unicode(']'),
        "volumeup" | "volume_up" | "xf86audioraisevolume" => media_key(MediaKey::VolumeUp),
        "volumedown" | "volume_down" | "xf86audiolowervolume" => media_key(MediaKey::VolumeDown),
        "volumemute" | "mute" | "volume_mute" | "xf86audiomute" => media_key(MediaKey::Mute),
        "playpause" | "play_pause" | "mediaplaypause" | "xf86audioplay" => {
            media_key(MediaKey::PlayPause)
        }
        "nexttrack" | "next_track" | "medianext" | "xf86audionext" => media_key(MediaKey::Next),
        "prevtrack" | "previoustrack" | "prev_track" | "mediaprev" | "xf86audioprev" => {
            media_key(MediaKey::Prev)
        }
        _ => {
            if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
                return function_key(n);
            }
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => {
                    // Inside a chord, use the lowercase letter so ctrl+S doesn't add shift.
                    if in_chord {
                        K::Unicode(c.to_ascii_lowercase())
                    } else {
                        K::Unicode(c)
                    }
                }
                _ => bail!("unknown key name: {name}"),
            }
        }
    };
    Ok(key)
}

fn function_key(n: u8) -> Result<enigo::Key> {
    use enigo::Key as K;
    Ok(match n {
        1 => K::F1,
        2 => K::F2,
        3 => K::F3,
        4 => K::F4,
        5 => K::F5,
        6 => K::F6,
        7 => K::F7,
        8 => K::F8,
        9 => K::F9,
        10 => K::F10,
        11 => K::F11,
        12 => K::F12,
        _ => bail!("unsupported function key F{n}"),
    })
}

enum MediaKey {
    VolumeUp,
    VolumeDown,
    Mute,
    PlayPause,
    Next,
    Prev,
}

#[cfg(windows)]
fn media_key(k: MediaKey) -> enigo::Key {
    enigo::Key::Other(match k {
        MediaKey::VolumeUp => 0xAF,
        MediaKey::VolumeDown => 0xAE,
        MediaKey::Mute => 0xAD,
        MediaKey::PlayPause => 0xB3,
        MediaKey::Next => 0xB0,
        MediaKey::Prev => 0xB1,
    })
}

#[cfg(not(windows))]
fn media_key(k: MediaKey) -> enigo::Key {
    // X11 XF86 keysyms.
    enigo::Key::Other(match k {
        MediaKey::VolumeUp => 0x1008FF13,
        MediaKey::VolumeDown => 0x1008FF11,
        MediaKey::Mute => 0x1008FF12,
        MediaKey::PlayPause => 0x1008FF14,
        MediaKey::Next => 0x1008FF17,
        MediaKey::Prev => 0x1008FF16,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_without_upscaling() {
        assert_eq!(fit_within(1920, 1080, 1280, 800), (1280, 720));
        assert_eq!(fit_within(1024, 768, 1280, 800), (1024, 768));
        assert_eq!(fit_within(3840, 2160, 1280, 800), (1280, 720));
        assert_eq!(fit_within(1440, 900, 1280, 800), (1280, 800));
    }

    #[test]
    fn parses_combos() {
        use enigo::Key as K;
        assert_eq!(
            parse_combo("ctrl+s").unwrap(),
            vec![K::Control, K::Unicode('s')]
        );
        assert_eq!(
            parse_combo("ctrl+S").unwrap(),
            vec![K::Control, K::Unicode('s')]
        );
        assert_eq!(parse_combo("Return").unwrap(), vec![K::Return]);
        assert_eq!(parse_combo("alt+Tab").unwrap(), vec![K::Alt, K::Tab]);
        assert_eq!(parse_combo("super").unwrap(), vec![K::Meta]);
        assert_eq!(parse_combo("Page_Down").unwrap(), vec![K::PageDown]);
        assert_eq!(
            parse_combo("ctrl++").unwrap(),
            vec![K::Control, K::Unicode('+')]
        );
        assert_eq!(parse_combo("F5").unwrap(), vec![K::F5]);
        assert_eq!(parse_combo("A").unwrap(), vec![K::Unicode('A')]);
        assert!(parse_combo("").is_err());
        assert!(parse_combo("hyperdrive").is_err());
    }
}
