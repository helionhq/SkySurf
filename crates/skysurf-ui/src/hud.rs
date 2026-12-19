//! Floating HUD composer bar: one minimal frosted-glass capsule (ChatGPT-iOS-composer style).
//!
//! Every phase renders the SAME 46px single-row glass pill: a clickable composer field on the left
//! (typed text + caret, the `Ask Skysurf...` placeholder, or the live status rendered as shimmering
//! placeholder text) and a couple of monochrome circular controls on the right. No state colors.
//!
//! Layout is computed in *logical* pixels and rasterized at `dpi_scale`. The rendered surface
//! includes a transparent margin of [`HUD_SHADOW_MARGIN`] logical pixels on every side to hold the
//! soft drop shadow.

use crate::draw;
use crate::icons::draw_icon_weighted;
use crate::surface::RenderedSurface;
use crate::text::{FontKind, TextEngine};
use crate::theme::{self, Rgba};
use crate::{HitRegion, HudRenderOutput};
use parking_lot::Mutex;
use skysurf_core::{HudHitAction, HudPhase, HudState, RectF};
use std::sync::Arc;
use tiny_skia::Pixmap;

/// Tiny transparent anti-aliasing bleed margin (logical px) around the pill on each side.
pub const HUD_SHADOW_MARGIN: f32 = 2.0;
/// Capsule height (logical px) — identical in every phase.
pub const HUD_HEIGHT: f32 = 46.0;
/// Kept for API compatibility: the confirmation prompt uses the same single-row capsule.
pub const HUD_CONFIRM_HEIGHT: f32 = HUD_HEIGHT;
/// Placeholder shown in the focused, empty composer.
pub const TEXT_INPUT_PLACEHOLDER: &str = "Ask Skysurf...";

/// Standard capsule width (logical px).
const HUD_WIDTH: f32 = 460.0;
/// Maximum width, only reached when `Confirming` needs room for `Cancel` + `Allow` and command targets.
const HUD_MAX_WIDTH: f32 = 680.0;
const PAD_L: f32 = 18.0;
const PAD_R: f32 = 8.0;
const BTN: f32 = 30.0;
const GAP: f32 = 6.0;
/// Space between the composer field and the right-side controls.
const FIELD_GAP: f32 = 12.0;
const TEXT_PX: f32 = 14.0;
const PILL_TEXT_PX: f32 = 13.0;
const PILL_H: f32 = 30.0;
const PILL_PAD: f32 = 15.0;
const CARET_BLINK_MS: u64 = 530;

/// Formats elapsed time compactly: `120ms`, `2.4s`, `1m 05s`.
pub fn format_elapsed(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f32 / 1000.0)
    } else {
        format!("{}m {:02}s", ms / 60_000, (ms / 1000) % 60)
    }
}

fn non_empty(s: &str) -> Option<&str> {
    let t = s.trim();
    (!t.is_empty()).then_some(t)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EllipsizeMode {
    End,
    Start,
    Middle,
}

/// What the composer field shows.
enum Field {
    /// User-typed text + caret at the end.
    Typed,
    /// Focused & empty: caret + muted `Ask Skysurf...`.
    Placeholder,
    /// Live status as shimmering placeholder text.
    Shimmer(String),
    /// Crisp, non-animated single line.
    Static {
        text: String,
        color: Rgba,
        mode: EllipsizeMode,
    },
}

/// Which control cluster sits on the right of the capsule.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Controls {
    /// Mic/mute toggle + primary circle (Send / Stop / Dismiss).
    Normal,
    /// `Resume` pill + stop circle.
    Paused,
    /// `Cancel` + `Allow` pills.
    Confirming,
}

fn controls_for(phase: HudPhase) -> Controls {
    match phase {
        HudPhase::Paused => Controls::Paused,
        HudPhase::Confirming => Controls::Confirming,
        _ => Controls::Normal,
    }
}

fn is_busy(phase: HudPhase) -> bool {
    matches!(
        phase,
        HudPhase::Routing | HudPhase::Thinking | HudPhase::Acting
    )
}

/// Appends `...` unless the status already ends with `.` or `…`.
fn with_dots(s: &str) -> String {
    let t = s.trim();
    if t.ends_with('.') || t.ends_with('…') {
        t.to_string()
    } else {
        format!("{t}...")
    }
}

fn confirm_line(state: &HudState) -> String {
    let summary = state
        .confirm
        .as_ref()
        .and_then(|c| non_empty(&c.summary))
        .or_else(|| non_empty(&state.headline))
        .unwrap_or("Allow this action?");
    format!("Confirm: {summary}")
}

fn field_content(state: &HudState) -> Field {
    let crisp = |text: String, alpha: f32, mode: EllipsizeMode| Field::Static {
        text,
        color: theme::WHITE.alpha(alpha),
        mode,
    };
    // Pending safety confirmations ALWAYS take visual priority over composer focus or draft text
    // so the user never sees a draft/placeholder while Allow/Cancel are active.
    if state.phase == HudPhase::Confirming {
        return crisp(confirm_line(state), 0.94, EllipsizeMode::Middle);
    }
    if !state.text_input.is_empty() {
        return Field::Typed;
    }
    if state.text_focused || state.phase == HudPhase::TextInput {
        return Field::Placeholder;
    }
    match state.phase {
        HudPhase::Listening => {
            if state.mic_muted {
                return crisp("Mic muted · click to type".into(), 0.45, EllipsizeMode::End);
            }
            match non_empty(&state.headline) {
                None | Some("Listening...") | Some("Listening…") => {
                    Field::Shimmer("Listening...".into())
                }
                Some(transcript) => Field::Static {
                    text: transcript.to_string(),
                    color: theme::TEXT_PRIMARY,
                    mode: EllipsizeMode::Start,
                },
            }
        }
        HudPhase::Routing | HudPhase::Thinking | HudPhase::Acting => {
            let status = state
                .active_tool
                .as_ref()
                .and_then(|t| non_empty(&t.label))
                .or_else(|| non_empty(&state.headline))
                .unwrap_or("Thinking");
            Field::Shimmer(with_dots(status))
        }
        HudPhase::Paused => crisp(
            "Paused · click to type or resume".into(),
            0.55,
            EllipsizeMode::End,
        ),
        HudPhase::Done => crisp(
            non_empty(&state.headline).unwrap_or("Done").into(),
            0.85,
            EllipsizeMode::End,
        ),
        HudPhase::Error => crisp(
            non_empty(&state.headline)
                .unwrap_or("Something went wrong")
                .into(),
            0.85,
            EllipsizeMode::End,
        ),
        HudPhase::Confirming => crisp(confirm_line(state), 0.94, EllipsizeMode::Middle),
        HudPhase::TextInput | HudPhase::Hidden => Field::Placeholder,
    }
}

/// Recent voice energy (mean of the newest few finite levels), 0..=1.
fn recent_energy(levels: &[f32]) -> f32 {
    let recent: Vec<f32> = levels
        .iter()
        .rev()
        .copied()
        .filter(|v| v.is_finite())
        .take(4)
        .collect();
    if recent.is_empty() {
        0.0
    } else {
        (recent.iter().sum::<f32>() / recent.len() as f32).clamp(0.0, 1.0)
    }
}

/// Smooth caret blink opacity (short fades instead of a hard on/off toggle).
fn caret_alpha(tick: u64) -> f32 {
    let period = CARET_BLINK_MS * 2;
    let t = (tick % period) as f32;
    let (on, fade) = (CARET_BLINK_MS as f32, 70.0);
    if t < on - fade {
        1.0
    } else if t < on {
        (on - t) / fade
    } else if t < period as f32 - fade {
        0.0
    } else {
        (t - (period as f32 - fade)) / fade
    }
}

/// Logical → physical mapping (kept `Copy` and separate from the pixmap for borrow splitting).
#[derive(Clone, Copy)]
struct Geo {
    s: f32,
    ox: f32,
    oy: f32,
}

impl Geo {
    #[inline]
    fn x(&self, lx: f32) -> f32 {
        self.ox + lx * self.s
    }
    #[inline]
    fn y(&self, ly: f32) -> f32 {
        self.oy + ly * self.s
    }
    #[inline]
    fn p(&self, l: f32) -> f32 {
        l * self.s
    }
}

/// Logical-space drawing context positioned at the pill's top-left corner.
struct Ctx<'a> {
    pm: Pixmap,
    s: f32,
    g: Geo,
    w: f32,
    h: f32,
    text: &'a TextEngine,
    hits: Vec<HitRegion>,
    tick: u64,
}

impl<'a> Ctx<'a> {
    fn hit(&mut self, lx: f32, ly: f32, lw: f32, lh: f32, action: HudHitAction) {
        let x0 = self.g.x(lx).max(0.0);
        let y0 = self.g.y(ly).max(0.0);
        let x1 = self.g.x(lx + lw).min(self.pm.width() as f32);
        let y1 = self.g.y(ly + lh).min(self.pm.height() as f32);
        if x1 > x0 && y1 > y0 {
            self.hits.push(HitRegion {
                rect: RectF::new(x0, y0, x1 - x0, y1 - y0),
                action,
            });
        }
    }

    /// Physical baseline that optically centers a line of `px` text on the capsule's midline.
    fn baseline(&self, kind: FontKind, px: f32) -> f32 {
        self.g.y(self.h * 0.5) + self.text.cap_height(kind, px) * 0.5
    }

    fn caret(&mut self, lx: f32) {
        let a = caret_alpha(self.tick);
        if a <= 0.0 {
            return;
        }
        let ch = 18.0;
        draw::fill_rrect(
            &mut self.pm,
            self.g.x(lx),
            self.g.y(self.h * 0.5 - ch * 0.5),
            self.g.p(1.5).max(1.0),
            self.g.p(ch),
            self.g.p(0.75),
            theme::WHITE.alpha(a),
        );
    }

    /// The composer text field spanning logical `[x0, x1)`.
    fn field(&mut self, state: &HudState, x0: f32, x1: f32) {
        let px = TEXT_PX * self.s;
        let kind = FontKind::Regular;
        let baseline = self.baseline(kind, px);
        let (fx0, fx1) = (self.g.x(x0), self.g.x(x1));
        let field_w = fx1 - fx0;
        match field_content(state) {
            Field::Typed => {
                let caret_room = self.g.p(7.0);
                let tw = self.text.measure(kind, px, &state.text_input);
                if tw <= field_w - caret_room {
                    let adv = self.text.draw_clipped(
                        &mut self.pm,
                        kind,
                        px,
                        &state.text_input,
                        fx0,
                        baseline,
                        theme::TEXT_PRIMARY,
                        fx0,
                        fx1,
                    );
                    self.caret(x0 + adv / self.s + 2.0);
                } else {
                    // Scroll: right-align so the tail being typed stays visible; the clipped head
                    // fades out softly over the first few pixels of the field.
                    let start = fx1 - caret_room - tw;
                    let fade = self.g.p(26.0);
                    let color_at = |cx: f32| {
                        let t = ((cx - fx0) / fade).clamp(0.0, 1.0);
                        theme::TEXT_PRIMARY.alpha(t * t * (3.0 - 2.0 * t))
                    };
                    self.text.draw_column_colored(
                        &mut self.pm,
                        kind,
                        px,
                        &state.text_input,
                        start,
                        baseline,
                        &color_at,
                        fx0,
                        fx1,
                    );
                    self.caret(x1 - 7.0 + 2.0);
                }
            }
            Field::Placeholder => {
                self.caret(x0);
                let fitted =
                    self.text
                        .ellipsize(kind, px, TEXT_INPUT_PLACEHOLDER, field_w - self.g.p(5.0));
                self.text.draw_clipped(
                    &mut self.pm,
                    kind,
                    px,
                    &fitted,
                    fx0 + self.g.p(5.0),
                    baseline,
                    theme::TEXT_MUTED,
                    fx0,
                    fx1,
                );
            }
            Field::Shimmer(status) => {
                let fitted = self.text.ellipsize(kind, px, &status, field_w);
                self.text.draw_shimmer_text(
                    &mut self.pm,
                    kind,
                    px,
                    &fitted,
                    fx0,
                    baseline,
                    self.tick,
                    self.s,
                    theme::SHIMMER_BASE,
                    theme::SHIMMER_PEAK,
                    fx1,
                );
            }
            Field::Static { text, color, mode } => {
                let fitted = match mode {
                    EllipsizeMode::End => self.text.ellipsize(kind, px, &text, field_w),
                    EllipsizeMode::Start => self.text.ellipsize_start(kind, px, &text, field_w),
                    EllipsizeMode::Middle => self.text.ellipsize_middle(kind, px, &text, field_w),
                };
                self.text.draw_clipped(
                    &mut self.pm,
                    kind,
                    px,
                    &fitted,
                    fx0,
                    baseline,
                    color,
                    fx0,
                    fx1,
                );
            }
        }
    }

    /// Circle geometry for a 30px control whose left edge is at `lx`: physical `(cx, cy, r)`.
    fn circle_at(&self, lx: f32) -> (f32, f32, f32) {
        (
            self.g.x(lx + BTN * 0.5),
            self.g.y(self.h * 0.5),
            self.g.p(BTN * 0.5),
        )
    }

    /// Frosted glass disc: translucent white fill + hairline rim.
    fn glass_disc(&mut self, lx: f32, fill_alpha: f32, hovered: bool) {
        let (cx, cy, r) = self.circle_at(lx);
        let fill = (fill_alpha + if hovered { 0.08 } else { 0.0 }).min(0.32);
        let rim = if hovered { 0.17 } else { 0.07 };
        draw::fill_circle(&mut self.pm, cx, cy, r, theme::WHITE.alpha(fill));
        let bw = self.g.p(1.0).max(1.0);
        draw::stroke_circle(
            &mut self.pm,
            cx,
            cy,
            r - bw * 0.5,
            theme::WHITE.alpha(rim),
            bw,
        );
    }

    /// Hit target for a circular control: full capsule height, button width.
    fn circle_hit(&mut self, lx: f32, action: HudHitAction) {
        self.hit(lx, 0.0, BTN, self.h, action);
    }

    fn mic_button(&mut self, lx: f32, state: &HudState) {
        let (cx, cy, _) = self.circle_at(lx);
        let icon = self.g.p(17.0);
        let hovered = state.hovered == Some(HudHitAction::ToggleMicMute);
        if state.mic_muted {
            self.glass_disc(lx, 0.08, hovered);
            let c = theme::WHITE.alpha(if hovered { 0.65 } else { 0.45 });
            draw_icon_weighted(&mut self.pm, "mic_line", cx, cy, icon, c, 1.7);
            // Diagonal slash with a thin glass-colored gap so it reads cleanly over the glyph.
            let d = self.g.p(6.5);
            draw::line(
                &mut self.pm,
                cx - d,
                cy - d,
                cx + d,
                cy + d,
                Rgba::new(28, 29, 34, 225),
                self.g.p(3.6),
            );
            draw::line(
                &mut self.pm,
                cx - d,
                cy - d,
                cx + d,
                cy + d,
                c,
                self.g.p(1.5),
            );
        } else if state.phase == HudPhase::Listening {
            let energy = recent_energy(&state.audio_levels);
            self.glass_disc(lx, 0.14, hovered);
            // Soft breathing hairline ring kept neatly inside the 46px capsule margin.
            let breathe = 0.5 + 0.5 * (self.tick as f32 / 380.0).sin();
            let r = self.g.p(BTN * 0.5 + 1.0 + 1.6 * energy + 0.4 * breathe);
            draw::stroke_circle(
                &mut self.pm,
                cx,
                cy,
                r,
                theme::WHITE.alpha(0.10 + 0.22 * energy + 0.05 * breathe),
                self.g.p(1.0).max(1.0),
            );
            if energy > 0.15 {
                self.equalizer(cx, cy, &state.audio_levels);
            } else {
                draw_icon_weighted(&mut self.pm, "mic_line", cx, cy, icon, theme::WHITE, 1.8);
            }
        } else {
            self.glass_disc(lx, 0.05, hovered);
            draw_icon_weighted(
                &mut self.pm,
                "mic_line",
                cx,
                cy,
                icon,
                theme::WHITE.alpha(if hovered { 0.92 } else { 0.72 }),
                1.7,
            );
        }
        self.circle_hit(lx, HudHitAction::ToggleMicMute);
    }

    /// Tiny three-bar white equalizer driven by the newest audio levels.
    fn equalizer(&mut self, cx: f32, cy: f32, levels: &[f32]) {
        let mut v = [0.0f32; 3];
        let finite: Vec<f32> = levels
            .iter()
            .rev()
            .copied()
            .filter(|x| x.is_finite())
            .take(3)
            .collect();
        for (i, slot) in v.iter_mut().enumerate() {
            *slot = finite.get(i).copied().unwrap_or(0.0).clamp(0.0, 1.0);
        }
        // Tallest bar in the middle.
        let order = [v[1], v[0], v[2]];
        let t = self.tick as f32;
        let bw = self.g.p(2.4);
        for (i, lv) in order.iter().enumerate() {
            let wobble = 0.08 * (t / 140.0 + i as f32 * 1.7).sin();
            let env = if i == 1 { 1.0 } else { 0.72 };
            let bh = self.g.p(4.0 + 9.0 * ((lv * env) + wobble).clamp(0.0, 1.0));
            let x = cx + self.g.p((i as f32 - 1.0) * 4.6) - bw * 0.5;
            draw::fill_rrect(
                &mut self.pm,
                x,
                cy - bh * 0.5,
                bw,
                bh,
                bw * 0.5,
                theme::WHITE,
            );
        }
    }

    fn send_button(&mut self, lx: f32, hovered: bool) {
        let (cx, cy, r) = self.circle_at(lx);
        let fill = if hovered {
            Rgba::hex(0xE8E9EE)
        } else {
            theme::WHITE
        };
        draw::fill_circle(&mut self.pm, cx, cy, r, fill);
        draw_icon_weighted(
            &mut self.pm,
            "arrow_up",
            cx,
            cy,
            self.g.p(18.0),
            theme::INK,
            2.5,
        );
        self.circle_hit(lx, HudHitAction::SubmitTextInput);
    }

    fn stop_button(&mut self, lx: f32, hovered: bool) {
        let (cx, cy, _) = self.circle_at(lx);
        self.glass_disc(lx, 0.14, hovered);
        let sq = self.g.p(10.0);
        draw::fill_rrect(
            &mut self.pm,
            cx - sq * 0.5,
            cy - sq * 0.5,
            sq,
            sq,
            self.g.p(2.5),
            theme::WHITE,
        );
        self.circle_hit(lx, HudHitAction::Stop);
    }

    fn dismiss_button(&mut self, lx: f32, hovered: bool) {
        let (cx, cy, _) = self.circle_at(lx);
        self.glass_disc(lx, 0.07, hovered);
        draw_icon_weighted(
            &mut self.pm,
            "close",
            cx,
            cy,
            self.g.p(17.0),
            theme::WHITE.alpha(if hovered { 0.94 } else { 0.72 }),
            1.8,
        );
        self.circle_hit(lx, HudHitAction::Dismiss);
    }

    /// Text pill button centered vertically on `row_center_y`: `white` = solid white with dark
    /// label, else frosted glass.
    fn pill_button_at(
        &mut self,
        lx: f32,
        row_center_y: f32,
        hit_top: f32,
        hit_h: f32,
        label: &str,
        white: bool,
        hovered: bool,
        action: HudHitAction,
    ) {
        let w = pill_width(self.text, self.s, label);
        let (x, y, pw, ph) = (
            self.g.x(lx),
            self.g.y(row_center_y - PILL_H * 0.5),
            self.g.p(w),
            self.g.p(PILL_H),
        );
        let r = ph * 0.5;
        let fg = if white {
            let fill = if hovered {
                Rgba::hex(0xE8E9EE)
            } else {
                theme::WHITE
            };
            draw::fill_rrect(&mut self.pm, x, y, pw, ph, r, fill);
            theme::INK
        } else {
            let fill_a = if hovered { 0.17 } else { 0.09 };
            let rim_a = if hovered { 0.18 } else { 0.08 };
            draw::fill_rrect(&mut self.pm, x, y, pw, ph, r, theme::WHITE.alpha(fill_a));
            let bw = self.g.p(1.0).max(1.0);
            draw::stroke_rrect(
                &mut self.pm,
                x + bw * 0.5,
                y + bw * 0.5,
                pw - bw,
                ph - bw,
                r,
                theme::WHITE.alpha(rim_a),
                bw,
            );
            theme::TEXT_PRIMARY
        };
        let px = PILL_TEXT_PX * self.s;
        let tw = self.text.measure(FontKind::Bold, px, label);
        let baseline = self.g.y(row_center_y) + self.text.cap_height(FontKind::Bold, px) * 0.5;
        self.text.draw(
            &mut self.pm,
            FontKind::Bold,
            px,
            label,
            x + (pw - tw) * 0.5,
            baseline,
            fg,
        );
        self.hit(lx, hit_top, w, hit_h, action);
    }

    fn pill_button(
        &mut self,
        lx: f32,
        label: &str,
        white: bool,
        hovered: bool,
        action: HudHitAction,
    ) {
        self.pill_button_at(lx, self.h * 0.5, 0.0, self.h, label, white, hovered, action);
    }
}

fn pill_width(text: &TextEngine, s: f32, label: &str) -> f32 {
    (text.measure(FontKind::Bold, PILL_TEXT_PX * s, label) / s + PILL_PAD * 2.0).round()
}

fn controls_width(text: &TextEngine, s: f32, controls: Controls) -> f32 {
    match controls {
        Controls::Normal => BTN * 2.0 + GAP,
        Controls::Paused => pill_width(text, s, "Resume") + GAP + BTN,
        Controls::Confirming => pill_width(text, s, "Cancel") + GAP + pill_width(text, s, "Allow"),
    }
}

struct ConfirmWrappedLayout {
    lines: Vec<String>,
    total_lines: usize,
    scroll_offset: usize,
    visible_lines: usize,
    max_scroll: usize,
}

struct LayoutPlan {
    w: f32,
    h: f32,
    corner_r: f32,
    /// When `Confirming` text does not fit on a single row beside Cancel/Allow within the monitor
    /// width, holds the complete untruncated wrapped lines (with optional vertical scrolling when
    /// the card would otherwise exceed the monitor height) rendered above a dedicated button row.
    confirm_wrapped: Option<ConfirmWrappedLayout>,
    /// `false` when a `Confirming` prompt's MINIMUM layout (one text row plus the button row, or
    /// the single-row capsule) is taller than `max_logical_height`. The minimum layout is still
    /// planned as a fallback, but callers should pick an alternative confirmation surface.
    confirm_fits_height: bool,
}

const CONFIRM_LINE_H: f32 = 19.0;
const CONFIRM_TOP_PAD: f32 = 13.0;
const CONFIRM_BTN_GAP: f32 = 10.0;
const CONFIRM_BOTTOM_PAD: f32 = 10.0;
const CONFIRM_SCROLLBAR_W: f32 = 10.0;

/// Plans capsule dimensions bounded by `max_logical_width` and `max_logical_height` (when supplied
/// by the monitor layout). Normal phases keep the fixed 46px single-row capsule. Confirming prompts
/// stay single-row when the entire confirmation summary fits cleanly alongside Cancel/Allow, and
/// expand into a full-text wrapped (and scrollable when taller than the screen) glass card when
/// longer so command targets, paths, and arguments are never hidden and buttons stay on-screen.
fn plan_layout(
    state: &HudState,
    text: &TextEngine,
    s: f32,
    max_logical_width: Option<f32>,
    max_logical_height: Option<f32>,
    confirm_scroll_lines: usize,
) -> LayoutPlan {
    let controls = controls_for(state.phase);
    let ctrl_w = controls_width(text, s, controls);
    let min_w = (PAD_L + ctrl_w + PAD_R + 40.0).max(220.0);
    let monitor_cap = max_logical_width
        .filter(|mw| mw.is_finite() && *mw > 0.0)
        .map(|mw| (mw - HUD_SHADOW_MARGIN * 2.0).max(min_w));

    if controls != Controls::Confirming {
        let w = match monitor_cap {
            Some(cap) => HUD_WIDTH.min(cap).round(),
            None => HUD_WIDTH,
        };
        return LayoutPlan {
            w,
            h: HUD_HEIGHT,
            corner_r: HUD_HEIGHT * 0.5,
            confirm_wrapped: None,
            confirm_fits_height: true,
        };
    }

    // `None` only means unconstrained; any finite bound (including 0, clamped from negatives) is
    // honored so a zero-height area reports no fit. Non-finite bounds are ignored.
    let max_h_limit = max_logical_height
        .filter(|mh| mh.is_finite())
        .map(|mh| mh.max(0.0));
    let max_w = match monitor_cap {
        Some(cap) => HUD_MAX_WIDTH.min(cap).max(min_w).round(),
        None => HUD_MAX_WIDTH,
    };
    let line_text = confirm_line(state);
    let tw = text.measure(FontKind::Regular, TEXT_PX * s, &line_text) / s;
    let needed_single_row = (PAD_L + tw + FIELD_GAP + ctrl_w + PAD_R).ceil();

    if needed_single_row <= max_w {
        let base_w = HUD_WIDTH.min(max_w);
        return LayoutPlan {
            w: needed_single_row.clamp(base_w, max_w).round(),
            h: HUD_HEIGHT,
            corner_r: HUD_HEIGHT * 0.5,
            confirm_wrapped: None,
            confirm_fits_height: max_h_limit
                .is_none_or(|mh| HUD_HEIGHT + HUD_SHADOW_MARGIN * 2.0 <= mh),
        };
    }

    // Expanded wrapped glass card: full width up to monitor cap, zero truncated arguments.
    let w = max_w;
    let chrome_h = CONFIRM_TOP_PAD + CONFIRM_BTN_GAP + PILL_H + CONFIRM_BOTTOM_PAD;
    // Lines that genuinely fit inside the height limit: `Some(None)` means even the minimum
    // layout (one text row + button row) exceeds the limit, which is NEVER counted as one
    // available row. The minimum layout is then planned only as a flagged fallback.
    let fitting_lines: Option<Option<usize>> = max_h_limit.map(|mh| {
        let avail = mh - HUD_SHADOW_MARGIN * 2.0 - chrome_h;
        (avail >= CONFIRM_LINE_H).then(|| (avail / CONFIRM_LINE_H).floor() as usize)
    });
    let confirm_fits_height = !matches!(fitting_lines, Some(None));
    let max_visible_lines = fitting_lines.map(|lines| lines.unwrap_or(1));

    let full_text_w_px = ((w - PAD_L * 2.0).max(120.0)) * s;
    let mut wrapped =
        text.wrap_untruncated(FontKind::Regular, TEXT_PX * s, &line_text, full_text_w_px);
    if max_visible_lines.is_some_and(|cap| wrapped.len() > cap) {
        // Re-wrap slightly narrower to reserve space for the subtle vertical scrollbar track.
        let scroll_text_w_px = ((w - PAD_L * 2.0 - CONFIRM_SCROLLBAR_W).max(110.0)) * s;
        wrapped =
            text.wrap_untruncated(FontKind::Regular, TEXT_PX * s, &line_text, scroll_text_w_px);
    }
    let total_lines = wrapped.len().max(1);
    let visible_lines = match max_visible_lines {
        Some(cap) => total_lines.min(cap).max(1),
        None => total_lines,
    };
    let max_scroll = total_lines.saturating_sub(visible_lines);
    let scroll_offset = confirm_scroll_lines.min(max_scroll);
    let h = (chrome_h + visible_lines as f32 * CONFIRM_LINE_H)
        .ceil()
        .max(HUD_HEIGHT);
    LayoutPlan {
        w,
        h,
        corner_r: 20.0f32.min(h * 0.5),
        confirm_wrapped: Some(ConfirmWrappedLayout {
            lines: wrapped,
            total_lines,
            scroll_offset,
            visible_lines,
            max_scroll,
        }),
        confirm_fits_height,
    }
}

/// Draws the clean shadow-free frosted obsidian glass capsule: smoke gradient, aligned top
/// specular sheen, subtle bottom bounce, and hairline directional bevel rim.
fn draw_glass(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, s: f32) {
    let Some(body) = draw::rounded_rect(x, y, w, h, r) else {
        return;
    };
    match draw::linear(x, y, x, y + h, &[theme::GLASS_TOP, theme::GLASS]) {
        Some(sh) => draw::fill_paint(pm, &body, &draw::shader_paint(sh)),
        None => draw::fill(pm, &body, theme::GLASS),
    }
    let bw = s.max(1.0);
    // Specular glass sheen: uses the exact full-height inset capsule path so the curved ends
    // align identically with the pill silhouette (zero corner poke-out).
    if let Some(inner) = draw::rounded_rect(
        x + bw,
        y + bw,
        w - bw * 2.0,
        h - bw * 2.0,
        (r - bw).max(0.0),
    ) {
        if let Some(sh) = draw::linear(
            x,
            y,
            x,
            y + h * 0.46,
            &[
                theme::WHITE.alpha(0.13),
                theme::WHITE.alpha(0.03),
                theme::WHITE.with_a(0),
            ],
        ) {
            draw::fill_paint(pm, &inner, &draw::shader_paint(sh));
        }
        // Subtle inner-bottom glass bounce refraction.
        if let Some(sh) = draw::linear(
            x,
            y + h * 0.72,
            x,
            y + h,
            &[theme::WHITE.with_a(0), theme::WHITE.alpha(0.045)],
        ) {
            draw::fill_paint(pm, &inner, &draw::shader_paint(sh));
        }
    }
    // Hairline directional glass bevel rim (bright top catch-light, subtle bottom bounce).
    if let (Some(path), Some(sh)) = (
        draw::rounded_rect(
            x + bw * 0.5,
            y + bw * 0.5,
            w - bw,
            h - bw,
            (r - bw * 0.5).max(0.0),
        ),
        draw::linear(
            x,
            y,
            x,
            y + h,
            &[
                theme::WHITE.alpha(0.24),
                theme::WHITE.alpha(0.09),
                theme::WHITE.alpha(0.12),
            ],
        ),
    ) {
        draw::stroke_paint(pm, &path, &draw::shader_paint(sh), bw);
    }
}

/// Cache key for a rendered glass background.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BgKey {
    pw: u32,
    ph: u32,
    w: u32,
    h: u32,
    s: u32,
}

/// Tiny most-recently-used cache of glass backgrounds (a handful of entries, ~0.3 MB each at 1.5×).
pub(crate) struct HudBgCache {
    entries: Mutex<Vec<(BgKey, Arc<Vec<u8>>)>>,
}

impl HudBgCache {
    const CAPACITY: usize = 4;

    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::with_capacity(Self::CAPACITY)),
        }
    }

    fn get(&self, key: &BgKey) -> Option<Arc<Vec<u8>>> {
        let mut e = self.entries.lock();
        let i = e.iter().position(|(k, _)| k == key)?;
        let entry = e.remove(i);
        let data = Arc::clone(&entry.1);
        e.insert(0, entry);
        Some(data)
    }

    fn put(&self, key: BgKey, data: Vec<u8>) {
        let mut e = self.entries.lock();
        e.retain(|(k, _)| k != &key);
        e.insert(0, (key, Arc::new(data)));
        e.truncate(Self::CAPACITY);
    }
}

fn empty_output() -> HudRenderOutput {
    HudRenderOutput {
        surface: RenderedSurface::empty(1, 1),
        hit_regions: Vec::new(),
        logical_width: 1,
        logical_height: 1,
        max_confirm_scroll: 0,
        confirm_fits_height: true,
    }
}

pub(crate) fn render_hud(
    text: &TextEngine,
    bg_cache: &HudBgCache,
    state: &HudState,
    dpi_scale: f32,
    max_logical_width: Option<f32>,
    max_logical_height: Option<f32>,
    confirm_scroll_lines: usize,
) -> HudRenderOutput {
    if state.phase == HudPhase::Hidden {
        return empty_output();
    }
    let s = if dpi_scale.is_finite() {
        dpi_scale.clamp(0.5, 4.0)
    } else {
        1.0
    };
    let plan = plan_layout(
        state,
        text,
        s,
        max_logical_width,
        max_logical_height,
        confirm_scroll_lines,
    );
    let w = plan.w;
    let h = plan.h;
    let total_w = w + HUD_SHADOW_MARGIN * 2.0;
    let total_h = h + HUD_SHADOW_MARGIN * 2.0;
    let pw = (total_w * s).ceil().max(1.0) as u32;
    let ph = (total_h * s).ceil().max(1.0) as u32;
    let Some(pm) = Pixmap::new(pw, ph) else {
        tracing::warn!(pw, ph, "skysurf-ui: failed to allocate HUD pixmap");
        return empty_output();
    };
    let margin = (HUD_SHADOW_MARGIN * s).round();
    let mut c = Ctx {
        pm,
        s,
        g: Geo {
            s,
            ox: margin,
            oy: margin,
        },
        w,
        h,
        text,
        hits: Vec::with_capacity(3),
        tick: state.tick_ms,
    };
    // The glass body is identical for matching dimensions: reuse a cached raster so animation
    // frames only pay for the dynamic content on top.
    let key = BgKey {
        pw,
        ph,
        w: w.to_bits(),
        h: h.to_bits(),
        s: s.to_bits(),
    };
    match bg_cache.get(&key) {
        Some(bg) => c.pm.data_mut().copy_from_slice(&bg),
        None => {
            draw_glass(
                &mut c.pm,
                c.g.ox,
                c.g.oy,
                c.g.p(w),
                c.g.p(h),
                c.g.p(plan.corner_r),
                s,
            );
            bg_cache.put(key, c.pm.data().to_vec());
        }
    }

    let controls = controls_for(state.phase);
    let cx0 = c.w - PAD_R - controls_width(text, s, controls);
    let mut max_confirm_scroll = 0usize;
    let confirm_fits_height = plan.confirm_fits_height;

    if let Some(wrapped) = plan.confirm_wrapped {
        // Multi-line full-text confirmation card: render wrapped lines (scrollable when taller
        // than the monitor height) with Cancel and Allow buttons pinned cleanly along bottom right.
        max_confirm_scroll = wrapped.max_scroll;
        let px = TEXT_PX * s;
        let cap_h = text.cap_height(FontKind::Regular, px);
        let color = theme::WHITE.alpha(0.94);
        let right_pad = if wrapped.max_scroll > 0 {
            PAD_L + CONFIRM_SCROLLBAR_W
        } else {
            PAD_L
        };
        let fx0 = c.g.x(PAD_L);
        let fx1 = c.g.x(c.w - right_pad);
        let end_idx = (wrapped.scroll_offset + wrapped.visible_lines).min(wrapped.lines.len());
        for (vis_idx, line) in wrapped.lines[wrapped.scroll_offset..end_idx]
            .iter()
            .enumerate()
        {
            let row_mid = CONFIRM_TOP_PAD + vis_idx as f32 * CONFIRM_LINE_H + CONFIRM_LINE_H * 0.5;
            let baseline = c.g.y(row_mid) + cap_h * 0.5;
            text.draw_clipped(
                &mut c.pm,
                FontKind::Regular,
                px,
                line,
                fx0,
                baseline,
                color,
                fx0,
                fx1,
            );
        }
        // Subtle vertical scrollbar + scroll range label when confirmation overflows vertically.
        if wrapped.max_scroll > 0 {
            let track_x = c.w - PAD_R - 3.0;
            let track_y = CONFIRM_TOP_PAD + 2.0;
            let track_h = (wrapped.visible_lines as f32 * CONFIRM_LINE_H - 4.0).max(16.0);
            draw::fill_rrect(
                &mut c.pm,
                c.g.x(track_x),
                c.g.y(track_y),
                c.g.p(3.0).max(2.0),
                c.g.p(track_h),
                c.g.p(1.5),
                theme::WHITE.alpha(0.12),
            );
            let frac = (wrapped.visible_lines as f32 / wrapped.total_lines as f32).clamp(0.15, 1.0);
            let thumb_h = (track_h * frac).max(12.0).min(track_h);
            let scroll_ratio = wrapped.scroll_offset as f32 / wrapped.max_scroll as f32;
            let thumb_y = track_y + (track_h - thumb_h) * scroll_ratio;
            draw::fill_rrect(
                &mut c.pm,
                c.g.x(track_x),
                c.g.y(thumb_y),
                c.g.p(3.0).max(2.0),
                c.g.p(thumb_h),
                c.g.p(1.5),
                theme::WHITE.alpha(0.45),
            );
        }

        let prompt_id = state.confirm.as_ref().map(|p| p.prompt_id).unwrap_or(0);
        let btn_center_y = c.h - CONFIRM_BOTTOM_PAD - PILL_H * 0.5;
        if wrapped.max_scroll > 0 {
            let hint_px = (PILL_TEXT_PX - 1.0) * s;
            let hint = format!(
                "Scroll · lines {}-{} of {}",
                wrapped.scroll_offset + 1,
                end_idx,
                wrapped.total_lines
            );
            let hint_baseline =
                c.g.y(btn_center_y) + text.cap_height(FontKind::Regular, hint_px) * 0.5;
            text.draw_clipped(
                &mut c.pm,
                FontKind::Regular,
                hint_px,
                &hint,
                c.g.x(PAD_L),
                hint_baseline,
                theme::WHITE.alpha(0.48),
                c.g.x(PAD_L),
                c.g.x((cx0 - FIELD_GAP).max(PAD_L)),
            );
        }
        let btn_hit_top = (btn_center_y - PILL_H * 0.5 - 4.0).max(0.0);
        let btn_hit_h = (c.h - btn_hit_top).max(PILL_H);
        c.pill_button_at(
            cx0,
            btn_center_y,
            btn_hit_top,
            btn_hit_h,
            "Cancel",
            false,
            state.hovered == Some(HudHitAction::DenyConfirm(prompt_id)),
            HudHitAction::DenyConfirm(prompt_id),
        );
        let allow_x = c.w - PAD_R - pill_width(text, s, "Allow");
        c.pill_button_at(
            allow_x,
            btn_center_y,
            btn_hit_top,
            btn_hit_h,
            "Allow",
            true,
            state.hovered == Some(HudHitAction::AllowConfirm(prompt_id)),
            HudHitAction::AllowConfirm(prompt_id),
        );
    } else {
        // Composer field: clicking anywhere on it starts typing (not during a safety confirmation).
        if controls != Controls::Confirming {
            c.hit(0.0, 0.0, cx0 - GAP * 0.5, c.h, HudHitAction::OpenTextInput);
        }
        c.field(state, PAD_L, cx0 - FIELD_GAP);

        match controls {
            Controls::Normal => {
                c.mic_button(cx0, state);
                let primary = cx0 + BTN + GAP;
                if !state.text_input.is_empty() {
                    c.send_button(
                        primary,
                        state.hovered == Some(HudHitAction::SubmitTextInput),
                    );
                } else if is_busy(state.phase) {
                    c.stop_button(primary, state.hovered == Some(HudHitAction::Stop));
                } else {
                    c.dismiss_button(primary, state.hovered == Some(HudHitAction::Dismiss));
                }
            }
            Controls::Paused => {
                c.pill_button(
                    cx0,
                    "Resume",
                    true,
                    state.hovered == Some(HudHitAction::PauseOrResume),
                    HudHitAction::PauseOrResume,
                );
                c.stop_button(c.w - PAD_R - BTN, state.hovered == Some(HudHitAction::Stop));
            }
            Controls::Confirming => {
                let prompt_id = state.confirm.as_ref().map(|c| c.prompt_id).unwrap_or(0);
                c.pill_button(
                    cx0,
                    "Cancel",
                    false,
                    state.hovered == Some(HudHitAction::DenyConfirm(prompt_id)),
                    HudHitAction::DenyConfirm(prompt_id),
                );
                let allow_x = c.w - PAD_R - pill_width(text, s, "Allow");
                c.pill_button(
                    allow_x,
                    "Allow",
                    true,
                    state.hovered == Some(HudHitAction::AllowConfirm(prompt_id)),
                    HudHitAction::AllowConfirm(prompt_id),
                );
            }
        }
    }

    let hit_regions = std::mem::take(&mut c.hits);
    HudRenderOutput {
        surface: RenderedSurface::from_bgra_pixmap(c.pm),
        hit_regions,
        logical_width: total_w.ceil() as u32,
        logical_height: total_h.ceil() as u32,
        max_confirm_scroll,
        confirm_fits_height,
    }
}

/// Returns true if the HUD currently has active time-driven motion (shimmer sweep, blinking
/// caret, or live listening pulse/equalizer). When false, the Windows host can stop the 60 FPS
/// timer for 0.0% CPU while keeping the capsule crisp on screen.
pub(crate) fn hud_is_animating(state: &HudState) -> bool {
    if state.phase == HudPhase::Hidden || state.phase == HudPhase::Confirming {
        return false;
    }
    if !state.text_input.is_empty() || state.text_focused || state.phase == HudPhase::TextInput {
        return true; // smooth blinking caret
    }
    if state.phase == HudPhase::Listening && !state.mic_muted {
        return true; // breathing mic ring / equalizer / shimmer
    }
    matches!(
        state.phase,
        HudPhase::Routing | HudPhase::Thinking | HudPhase::Acting
    )
}
