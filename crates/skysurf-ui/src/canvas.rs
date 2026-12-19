//! Full-screen transparent overlay: agent cursor, click ripples, drag trails, annotations.
//!
//! All positions use the normalized `0..1000` grid (`(0,0)` top-left, `(1000,1000)` bottom-right)
//! mapped onto the `width × height` physical surface. For `HighlightBox` and `Spotlight`, `(x, y)`
//! is the **center** of the target region (matching the UI Automation element centers the agent is
//! given) and `width`/`height` are its full extents in grid units. `Circle` uses `width` as the
//! radius (horizontal grid units). Every time value is compared against `OverlayState::tick_ms`,
//! which must therefore share a clock with `created_at_ms` / `move_started_ms`.

use crate::draw;
use crate::surface::RenderedSurface;
use crate::text::{FontKind, TextEngine};
use crate::theme::{self, Rgba};
use skysurf_core::{
    Annotation, AnnotationKind, ClickRipple, CursorVisualState, DragTrail, MouseButton,
    OverlayState,
};
use std::f32::consts::TAU;
use tiny_skia::{PathBuilder, Pixmap};

/// Annotation fade-in duration.
pub const ANNOTATION_FADE_IN_MS: u64 = 180;
/// Annotation fade-out duration (ends exactly at `duration_ms`).
pub const ANNOTATION_FADE_OUT_MS: u64 = 350;

/// Smooth cubic ease-out (`1 - (1 - t)^3`) interpolation of the agent cursor, in `0..1000` space.
pub fn interpolate_cursor(cursor: &CursorVisualState, now_ms: u64) -> (f32, f32) {
    let (fx, fy, tx, ty) = (
        cursor.from_x,
        cursor.from_y,
        cursor.target_x,
        cursor.target_y,
    );
    if cursor.move_duration_ms == 0
        || now_ms
            >= cursor
                .move_started_ms
                .saturating_add(cursor.move_duration_ms)
    {
        return (tx, ty);
    }
    if now_ms <= cursor.move_started_ms {
        return (fx, fy);
    }
    let t =
        ((now_ms - cursor.move_started_ms) as f32 / cursor.move_duration_ms as f32).clamp(0.0, 1.0);
    let e = 1.0 - (1.0 - t).powi(3);
    (fx + (tx - fx) * e, fy + (ty - fy) * e)
}

/// Opacity multiplier for an annotation at `now_ms`, or `None` once it has expired.
pub fn annotation_opacity(a: &Annotation, now_ms: u64) -> Option<f32> {
    let age = now_ms.saturating_sub(a.created_at_ms);
    let fade_in = (age as f32 / ANNOTATION_FADE_IN_MS as f32).clamp(0.0, 1.0);
    if a.duration_ms == 0 {
        return Some(fade_in);
    }
    if age >= a.duration_ms {
        return None;
    }
    let remaining = a.duration_ms - age;
    let fade_out = (remaining as f32 / ANNOTATION_FADE_OUT_MS.min(a.duration_ms).max(1) as f32)
        .clamp(0.0, 1.0);
    Some(fade_in.min(fade_out))
}

fn ripple_active(r: &ClickRipple, now: u64) -> bool {
    now < r.created_at_ms.saturating_add(r.duration_ms)
}

fn trail_active(d: &DragTrail, now: u64) -> bool {
    now < d.created_at_ms.saturating_add(d.duration_ms)
}

pub(crate) fn has_active_visuals(overlay: &OverlayState, now_ms: u64) -> bool {
    overlay.cursor.visible
        || overlay.ripples.iter().any(|r| ripple_active(r, now_ms))
        || overlay.drag_trails.iter().any(|d| trail_active(d, now_ms))
        || overlay
            .annotations
            .iter()
            .any(|a| a.duration_ms == 0 || now_ms < a.created_at_ms.saturating_add(a.duration_ms))
}

/// Physical canvas context.
struct Canvas<'a> {
    pm: Pixmap,
    w: f32,
    h: f32,
    s: f32,
    text: &'a TextEngine,
    now: u64,
}

impl<'a> Canvas<'a> {
    #[inline]
    fn fx(&self, nx: f32) -> f32 {
        let nx = if nx.is_finite() {
            nx.clamp(-100.0, 1100.0)
        } else {
            500.0
        };
        nx / 1000.0 * self.w
    }
    #[inline]
    fn fy(&self, ny: f32) -> f32 {
        let ny = if ny.is_finite() {
            ny.clamp(-100.0, 1100.0)
        } else {
            500.0
        };
        ny / 1000.0 * self.h
    }
    #[inline]
    fn fw(&self, nw: f32) -> f32 {
        if nw.is_finite() {
            nw.abs().min(1000.0) / 1000.0 * self.w
        } else {
            0.0
        }
    }
    #[inline]
    fn fh(&self, nh: f32) -> f32 {
        if nh.is_finite() {
            nh.abs().min(1000.0) / 1000.0 * self.h
        } else {
            0.0
        }
    }

    /// Target region (center-anchored) in physical pixels: `(x, y, w, h)`.
    fn region(&self, a: &Annotation) -> (f32, f32, f32, f32) {
        let w = self.fw(a.width).max(8.0 * self.s);
        let h = self.fh(a.height).max(8.0 * self.s);
        (self.fx(a.x) - w * 0.5, self.fy(a.y) - h * 0.5, w, h)
    }

    /// Frosted dark-glass pill with a hairline rim and one line of off-white text (no colored
    /// accents). Returns `(x, y, w, h)`.
    fn glass_pill(
        &mut self,
        label: &str,
        x: f32,
        y: f32,
        alpha: f32,
        max_w: f32,
    ) -> (f32, f32, f32, f32) {
        let s = self.s;
        let px = 12.5 * s;
        let fitted = self.text.ellipsize(FontKind::Regular, px, label, max_w);
        let tw = self.text.measure(FontKind::Regular, px, &fitted);
        let (ph, pad) = ((26.0 * s).round(), 12.0 * s);
        let pw = (pad + tw + pad).round();
        let x = x.clamp(4.0, (self.w - pw - 4.0).max(4.0)).round();
        let y = y.clamp(4.0, (self.h - ph - 4.0).max(4.0)).round();
        let r = ph * 0.5;
        self.glass_panel(x, y, pw, ph, r, alpha);
        let baseline = y + ph * 0.5 + self.text.cap_height(FontKind::Regular, px) * 0.5;
        self.text.draw(
            &mut self.pm,
            FontKind::Regular,
            px,
            &fitted,
            x + pad,
            baseline,
            theme::TEXT_PRIMARY.alpha(alpha),
        );
        (x, y, pw, ph)
    }

    /// Shared frosted dark-glass surface: soft neutral shadow, smoke gradient, top sheen, and a
    /// hairline `rgba(255,255,255,0.16)` rim — the same material as the HUD capsule.
    fn glass_panel(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, alpha: f32) {
        let s = self.s;
        draw::soft_halo(
            &mut self.pm,
            x,
            y + 2.0 * s,
            w,
            h,
            r,
            9.0 * s,
            theme::SHADOW,
            0.30 * alpha,
            draw::Falloff::Smooth,
        );
        let Some(body) = draw::rounded_rect(x, y, w, h, r) else {
            return;
        };
        match draw::linear(
            x,
            y,
            x,
            y + h,
            &[theme::GLASS_TOP.alpha(alpha), theme::GLASS.alpha(alpha)],
        ) {
            Some(sh) => draw::fill_paint(&mut self.pm, &body, &draw::shader_paint(sh)),
            None => draw::fill(&mut self.pm, &body, theme::GLASS.alpha(alpha)),
        }
        if let Some(sh) = draw::linear(
            x,
            y,
            x,
            y + h.min(40.0 * s) * 0.45,
            &[theme::WHITE.alpha(0.08 * alpha), theme::WHITE.with_a(0)],
        ) {
            draw::fill_paint(&mut self.pm, &body, &draw::shader_paint(sh));
        }
        let bw = s.max(1.0);
        draw::stroke_rrect(
            &mut self.pm,
            x + bw * 0.5,
            y + bw * 0.5,
            w - bw,
            h - bw,
            (r - bw * 0.5).max(0.0),
            theme::WHITE.alpha(0.16 * alpha),
            bw,
        );
    }

    /// Label badge centered horizontally on `cx`, placed above `top` (or below `bottom` when there
    /// is no room above, or when `prefer_below`).
    fn label_badge(
        &mut self,
        label: &str,
        cx: f32,
        top: f32,
        bottom: f32,
        alpha: f32,
        prefer_below: bool,
    ) {
        let Some(label) = Some(label.trim()).filter(|l| !l.is_empty()) else {
            return;
        };
        let s = self.s;
        let max_w = (360.0 * s).min(self.w - 16.0);
        let px = 12.5 * s;
        let est_w = self.text.measure(FontKind::Regular, px, label).min(max_w) + 24.0 * s;
        let ph = (26.0 * s).round();
        let gap = 8.0 * s;
        let above_y = top - gap - ph;
        let below_y = bottom + gap;
        let y = if (prefer_below && below_y + ph <= self.h - 4.0) || above_y < 4.0 {
            below_y
        } else {
            above_y
        };
        self.glass_pill(label, cx - est_w * 0.5, y, alpha, max_w);
    }

    // ---- Annotations ---------------------------------------------------------------------------

    fn highlight_box(&mut self, a: &Annotation, alpha: f32) {
        let s = self.s;
        let color = theme::annotation_tint(a.color);
        let (x, y, w, h) = self.region(a);
        let r = (8.0 * s).min(w * 0.5).min(h * 0.5);
        draw::fill_rrect(&mut self.pm, x, y, w, h, r, color.alpha(0.06 * alpha));
        // Faint outside-only halo so the target itself stays perfectly readable.
        draw::glow_ring(&mut self.pm, x, y, w, h, r, 10.0 * s, color, 0.12 * alpha);
        draw::stroke_rrect(
            &mut self.pm,
            x,
            y,
            w,
            h,
            r,
            color.alpha(0.85 * alpha),
            1.75 * s,
        );
        if let Some(label) = a.label.as_deref() {
            let o = 4.0 * s;
            self.label_badge(label, x + w * 0.5, y - o, y + h + o, alpha, false);
        }
    }

    fn circle(&mut self, a: &Annotation, alpha: f32) {
        let s = self.s;
        let color = theme::annotation_tint(a.color);
        let (cx, cy) = (self.fx(a.x), self.fy(a.y));
        let max_r = (self.w.min(self.h) * 0.5).max(1.0);
        let min_r = (10.0 * s).min(max_r);
        let r = self.fw(a.width).clamp(min_r, max_r);
        let age = self.now.saturating_sub(a.created_at_ms) as f32;
        let pr = r + 1.5 * s * (age * TAU / 1800.0).sin();
        // One gentle expanding echo ring.
        let ph = (age % 2000.0) / 2000.0;
        draw::stroke_circle(
            &mut self.pm,
            cx,
            cy,
            pr * (1.0 + 0.22 * ph),
            color.alpha(0.30 * (1.0 - ph) * alpha),
            1.25 * s,
        );
        draw::glow_ring(
            &mut self.pm,
            cx - pr,
            cy - pr,
            pr * 2.0,
            pr * 2.0,
            pr,
            8.0 * s,
            color,
            0.12 * alpha,
        );
        draw::fill_circle(&mut self.pm, cx, cy, pr, color.alpha(0.06 * alpha));
        draw::stroke_circle(
            &mut self.pm,
            cx,
            cy,
            pr,
            color.alpha(0.85 * alpha),
            1.75 * s,
        );
        if let Some(label) = a.label.as_deref() {
            self.label_badge(
                label,
                cx,
                cy - pr - 4.0 * s,
                cy + pr + 4.0 * s,
                alpha,
                false,
            );
        }
    }

    fn arrow(&mut self, a: &Annotation, alpha: f32) {
        let s = self.s;
        let color = theme::annotation_tint(a.color);
        let (x0, y0) = (self.fx(a.x), self.fy(a.y));
        let (x1, y1) = (
            self.fx(a.to_x.unwrap_or(a.x + a.width)),
            self.fy(a.to_y.unwrap_or(a.y + a.height)),
        );
        let (dx, dy) = (x1 - x0, y1 - y0);
        let len = (dx * dx + dy * dy).sqrt();
        if len < 2.0 {
            draw::fill_circle(&mut self.pm, x0, y0, 4.0 * s, color.alpha(alpha));
            if let Some(label) = a.label.as_deref() {
                self.label_badge(label, x0, y0 - 8.0 * s, y0 + 8.0 * s, alpha, false);
            }
            return;
        }
        let (ux, uy) = (dx / len, dy / len);
        let (nx, ny) = (-uy, ux);
        let hl = (15.0 * s).min(len * 0.6);
        let hw = 12.0 * s;
        let notch = 0.78;
        let (bx, by) = (x1 - ux * hl * notch, y1 - uy * hl * notch);
        // Soft neutral shadow + crisp slim shaft.
        draw::line(
            &mut self.pm,
            x0 + 0.8 * s,
            y0 + 1.4 * s,
            bx + 0.8 * s,
            by + 1.4 * s,
            theme::SHADOW.alpha(0.22 * alpha),
            3.5 * s,
        );
        draw::line(
            &mut self.pm,
            x0,
            y0,
            bx,
            by,
            color.alpha(0.92 * alpha),
            2.25 * s,
        );
        let head = [
            (x1, y1),
            (x1 - ux * hl + nx * hw * 0.5, y1 - uy * hl + ny * hw * 0.5),
            (bx, by),
            (x1 - ux * hl - nx * hw * 0.5, y1 - uy * hl - ny * hw * 0.5),
        ];
        if let Some(p) = draw::polygon(&head) {
            draw::fill(&mut self.pm, &p, color.alpha(0.95 * alpha));
            draw::stroke(&mut self.pm, &p, theme::SHADOW.alpha(0.25 * alpha), 0.8 * s);
        }
        // Origin dot.
        draw::fill_circle(&mut self.pm, x0, y0, 4.0 * s, color.alpha(alpha));
        draw::stroke_circle(
            &mut self.pm,
            x0,
            y0,
            4.0 * s,
            theme::SHADOW.alpha(0.25 * alpha),
            0.8 * s,
        );
        if let Some(label) = a.label.as_deref() {
            // Place the label on the far side of the origin (away from the shaft).
            let below = uy < -0.3;
            self.label_badge(
                label,
                x0 - ux * 12.0 * s,
                y0 - 10.0 * s,
                y0 + 10.0 * s,
                alpha,
                below,
            );
        }
    }

    fn callout(&mut self, a: &Annotation, alpha: f32) {
        let s = self.s;
        let color = theme::annotation_tint(a.color);
        let (px, py) = (self.fx(a.x), self.fy(a.y));
        // Pin: small platinum dot with a hairline halo ring.
        draw::stroke_circle(
            &mut self.pm,
            px,
            py,
            7.5 * s,
            color.alpha(0.35 * alpha),
            1.0 * s,
        );
        draw::fill_circle(&mut self.pm, px, py, 4.0 * s, color.alpha(alpha));

        let Some(label) = a.label.as_deref().map(str::trim).filter(|l| !l.is_empty()) else {
            return;
        };
        let fpx = 13.0 * s;
        let max_text_w = (360.0 * s).min(self.w * 0.52);
        let lines = self.text.wrap(FontKind::Regular, fpx, label, max_text_w, 8);
        if lines.is_empty() {
            return;
        }
        let text_w = lines
            .iter()
            .map(|l| self.text.measure(FontKind::Regular, fpx, l))
            .fold(0.0f32, f32::max);
        let (pad, lh) = (14.0 * s, 18.0 * s);
        let cap = self.text.cap_height(FontKind::Regular, fpx);
        let card_w = (pad + text_w + pad).round();
        let card_h = (pad * 2.0 + cap + lh * (lines.len() as f32 - 1.0) + 2.0 * s).round();
        let off = 20.0 * s;
        let mut cx = px + off;
        if cx + card_w > self.w - 8.0 {
            cx = px - off - card_w;
        }
        let cx = cx.clamp(8.0, (self.w - card_w - 8.0).max(8.0)).round();
        let cy = (py - card_h * 0.5)
            .clamp(8.0, (self.h - card_h - 8.0).max(8.0))
            .round();
        // Hairline connector from pin to the near card edge.
        let edge_x = if cx > px { cx } else { cx + card_w };
        let edge_y = py.clamp(cy + 10.0 * s, cy + card_h - 10.0 * s);
        draw::line(
            &mut self.pm,
            px,
            py,
            edge_x,
            edge_y,
            color.alpha(0.45 * alpha),
            1.0 * s,
        );
        self.glass_panel(cx, cy, card_w, card_h, 12.0 * s, alpha);
        let tx = cx + pad;
        let mut baseline = cy + pad + cap + 1.0 * s;
        for line in &lines {
            self.text.draw(
                &mut self.pm,
                FontKind::Regular,
                fpx,
                line,
                tx,
                baseline,
                theme::TEXT_PRIMARY.alpha(alpha),
            );
            baseline += lh;
        }
    }

    /// Spotlight cut-out rect (padded around the target) in physical pixels: `(x, y, w, h, r)`.
    fn spotlight_rect(&self, a: &Annotation) -> (f32, f32, f32, f32, f32) {
        let (x, y, w, h) = self.region(a);
        let pad = 6.0 * self.s;
        let (x, y, w, h) = (x - pad, y - pad, w + pad * 2.0, h + pad * 2.0);
        (x, y, w, h, (12.0 * self.s).min(w * 0.5).min(h * 0.5))
    }

    /// Paints ONE shared dark scrim for all live spotlights, with an anti-aliased rounded cut-out
    /// per spotlight. Direct row writes (the canvas is still empty at this layer), so the cost is
    /// close to a memset even at 4K.
    fn spotlight_scrim(&mut self, spots: &[(&Annotation, f32)]) {
        let scrim_alpha = spots.iter().map(|(_, a)| *a).fold(0.0f32, f32::max);
        if scrim_alpha <= 0.003 {
            return;
        }
        struct Cut {
            cx: f32,
            cy: f32,
            hx: f32,
            hy: f32,
            r: f32,
            reveal: f32,
            x0: usize,
            x1: usize,
            y0: usize,
            y1: usize,
        }
        let (wi, hi) = (self.pm.width() as usize, self.pm.height() as usize);
        let cuts: Vec<Cut> = spots
            .iter()
            .map(|(a, alpha)| {
                let (x, y, w, h, r) = self.spotlight_rect(a);
                let clampx = |v: f32| (v.max(0.0) as usize).min(wi);
                let clampy = |v: f32| (v.max(0.0) as usize).min(hi);
                Cut {
                    cx: x + w * 0.5,
                    cy: y + h * 0.5,
                    hx: w * 0.5,
                    hy: h * 0.5,
                    r,
                    reveal: (alpha / scrim_alpha).clamp(0.0, 1.0),
                    x0: clampx((x - 1.0).floor()),
                    x1: clampx((x + w + 1.0).ceil()),
                    y0: clampy((y - 1.0).floor()),
                    y1: clampy((y + h + 1.0).ceil()),
                }
            })
            .collect();
        let base = theme::SCRIM.alpha(scrim_alpha);
        // Premultiplied scrim pixel for each of 256 "remaining opacity" levels (no per-pixel math).
        let lut: Vec<[u8; 4]> = (0..=255u32)
            .map(|k| {
                let a8 = (base.a as u32 * k + 127) / 255;
                let [c0, c1, c2] = base.pixel_channels();
                let m = |c: u8| ((c as u32 * a8 + 127) / 255) as u8;
                [m(c0), m(c1), m(c2), a8 as u8]
            })
            .collect();
        let full = lut[255];
        let stride = wi * 4;
        // One pre-filled scanline, memcpy'd per row (memset-class speed even in size-optimized builds).
        let mut template = vec![0u8; stride];
        for px in template.chunks_exact_mut(4) {
            px.copy_from_slice(&full);
        }
        let data = self.pm.data_mut();
        let mut row_keep = vec![1.0f32; wi];
        for y in 0..hi {
            let row = &mut data[y * stride..(y + 1) * stride];
            row.copy_from_slice(&template);
            let fy = y as f32 + 0.5;
            let mut min_x = wi;
            let mut max_x = 0usize;
            for cut in cuts.iter().filter(|c| y >= c.y0 && y < c.y1) {
                min_x = min_x.min(cut.x0);
                max_x = max_x.max(cut.x1);
            }
            if min_x >= max_x {
                continue;
            }
            row_keep[min_x..max_x].fill(1.0);
            for cut in cuts.iter().filter(|c| y >= c.y0 && y < c.y1) {
                for (dx, slot) in row_keep[cut.x0..cut.x1].iter_mut().enumerate() {
                    let fx = (cut.x0 + dx) as f32 + 0.5;
                    let d = draw::rrect_sdf(fx, fy, cut.cx, cut.cy, cut.hx, cut.hy, cut.r);
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        let rem = 1.0 - cov * cut.reveal;
                        if rem < *slot {
                            *slot = rem;
                        }
                    }
                }
            }
            for (dx, &keep) in row_keep[min_x..max_x].iter().enumerate() {
                if keep < 1.0 {
                    let x = min_x + dx;
                    let k = (keep * 255.0 + 0.5) as usize;
                    row[x * 4..x * 4 + 4].copy_from_slice(&lut[k.min(255)]);
                }
            }
        }
    }

    /// Hairline border + label around one spotlight cut-out (drawn after the shared scrim).
    fn spotlight_border(&mut self, a: &Annotation, alpha: f32) {
        let s = self.s;
        let color = theme::annotation_tint(a.color);
        let (x, y, w, h, r) = self.spotlight_rect(a);
        draw::stroke_rrect(
            &mut self.pm,
            x,
            y,
            w,
            h,
            r,
            color.alpha(0.75 * alpha),
            1.5 * s,
        );
        if let Some(label) = a.label.as_deref() {
            self.label_badge(
                label,
                x + w * 0.5,
                y - 4.0 * s,
                y + h + 4.0 * s,
                alpha,
                false,
            );
        }
    }

    // ---- Motion feedback -----------------------------------------------------------------------

    fn ripple(&mut self, rp: &ClickRipple) {
        if !ripple_active(rp, self.now) || rp.duration_ms == 0 {
            return;
        }
        let s = self.s;
        let p = (self.now.saturating_sub(rp.created_at_ms) as f32 / rp.duration_ms as f32)
            .clamp(0.0, 1.0);
        let (cx, cy) = (self.fx(rp.x), self.fy(rp.y));
        // Right / middle clicks get a slightly tighter ring; everything stays monochrome.
        let reach = match rp.button {
            MouseButton::Left => 26.0,
            MouseButton::Right | MouseButton::Middle => 20.0,
        };
        let mut ring = |p: f32, scale: f32| {
            if !(0.0..1.0).contains(&p) {
                return;
            }
            let e = 1.0 - (1.0 - p).powi(3);
            let r = (5.0 + reach * e) * s * scale;
            let a = (1.0 - p).powf(1.5);
            draw::stroke_circle(
                &mut self.pm,
                cx,
                cy,
                r,
                theme::WHITE.alpha(0.55 * a),
                (1.8 - 0.8 * p) * s,
            );
        };
        ring(p, 1.0);
        if rp.double_click {
            ring((p - 0.22) / 0.78, 0.75);
        }
        if p < 0.4 {
            let a = 1.0 - p / 0.4;
            draw::fill_circle(&mut self.pm, cx, cy, 6.0 * s, theme::WHITE.alpha(0.14 * a));
            draw::fill_circle(&mut self.pm, cx, cy, 2.5 * s, theme::WHITE.alpha(0.85 * a));
        }
    }

    fn drag_trail(&mut self, d: &DragTrail) {
        if !trail_active(d, self.now) || d.duration_ms == 0 {
            return;
        }
        let s = self.s;
        let p = (self.now.saturating_sub(d.created_at_ms) as f32 / d.duration_ms as f32)
            .clamp(0.0, 1.0);
        let alpha = if p < 0.65 { 1.0 } else { (1.0 - p) / 0.35 };
        let color = theme::PLATINUM;
        let (x0, y0, x1, y1) = (
            self.fx(d.from_x),
            self.fy(d.from_y),
            self.fx(d.to_x),
            self.fy(d.to_y),
        );
        let (dx, dy) = (x1 - x0, y1 - y0);
        let len = (dx * dx + dy * dy).sqrt();
        if len < 2.0 {
            return;
        }
        // Gentle upward arc.
        let (mut nx, mut ny) = (-dy / len, dx / len);
        if ny > 0.0 {
            nx = -nx;
            ny = -ny;
        }
        let bend = len * 0.12;
        let (qx, qy) = ((x0 + x1) * 0.5 + nx * bend, (y0 + y1) * 0.5 + ny * bend);
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.quad_to(qx, qy, x1, y1);
        if let Some(path) = pb.finish() {
            let period = 13.0 * s;
            let elapsed = self.now.saturating_sub(d.created_at_ms) as f32;
            let offset = -((elapsed * 0.04 * s) % period);
            draw::stroke_dashed(
                &mut self.pm,
                &path,
                color.alpha(0.65 * alpha),
                1.75 * s,
                7.0 * s,
                6.0 * s,
                offset,
            );
        }
        // Origin dot.
        draw::stroke_circle(
            &mut self.pm,
            x0,
            y0,
            4.5 * s,
            color.alpha(0.55 * alpha),
            1.25 * s,
        );
        draw::fill_circle(&mut self.pm, x0, y0, 2.0 * s, color.alpha(0.9 * alpha));
        // Arrow tip along the end tangent.
        let (tx, ty) = (x1 - qx, y1 - qy);
        let tl = (tx * tx + ty * ty).sqrt().max(1e-3);
        let (ux, uy) = (tx / tl, ty / tl);
        let (hl, hw) = (10.0 * s, 8.5 * s);
        let head = [
            (x1, y1),
            (x1 - ux * hl - uy * hw * 0.5, y1 - uy * hl + ux * hw * 0.5),
            (x1 - ux * hl * 0.72, y1 - uy * hl * 0.72),
            (x1 - ux * hl + uy * hw * 0.5, y1 - uy * hl - ux * hw * 0.5),
        ];
        if let Some(path) = draw::polygon(&head) {
            draw::fill(&mut self.pm, &path, color.alpha(0.85 * alpha));
        }
    }

    fn cursor(&mut self, c: &CursorVisualState) {
        if !c.visible {
            return;
        }
        let s = self.s;
        let (nx, ny) = interpolate_cursor(c, self.now);
        let px = self.fx(nx).clamp(0.0, (self.w - 1.0).max(0.0));
        let py = self.fy(ny).clamp(0.0, (self.h - 1.0).max(0.0));
        let k = 1.25 * s;
        const ARROW: [(f32, f32); 7] = [
            (0.0, 0.0),
            (0.0, 17.2),
            (4.3, 13.3),
            (7.1, 19.6),
            (9.8, 18.4),
            (7.0, 12.3),
            (12.6, 12.3),
        ];
        let pts = |dx: f32, dy: f32| -> Vec<(f32, f32)> {
            ARROW
                .iter()
                .map(|&(x, y)| (px + dx + x * k, py + dy + y * k))
                .collect()
        };
        // Delicate neutral drop shadow: a soft diffuse layer plus a tighter offset silhouette.
        draw::glow_circle(
            &mut self.pm,
            px + 5.0 * k,
            py + 10.0 * k,
            16.0 * s,
            theme::SHADOW.alpha(0.16),
        );
        if let Some(shadow) = draw::polygon(&pts(0.8 * s, 1.8 * s)) {
            draw::stroke(&mut self.pm, &shadow, theme::SHADOW.alpha(0.12), 3.0 * s);
            draw::fill(&mut self.pm, &shadow, theme::SHADOW.alpha(0.22));
        }
        if let Some(arrow) = draw::polygon(&pts(0.0, 0.0)) {
            match draw::linear(
                px,
                py,
                px + 6.0 * k,
                py + 19.0 * k,
                &[theme::WHITE, Rgba::hex(0xF1F2F5), Rgba::hex(0xDDE0E6)],
            ) {
                Some(sh) => draw::fill_paint(&mut self.pm, &arrow, &draw::shader_paint(sh)),
                None => draw::fill(&mut self.pm, &arrow, theme::PLATINUM),
            }
            draw::stroke(&mut self.pm, &arrow, Rgba::hex(0x111216), 1.5 * s);
        }

        if let Some(tag) = c
            .action_tag
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            let max_w = (320.0 * s).min(self.w - 16.0);
            let fpx = 12.5 * s;
            let est_w = self.text.measure(FontKind::Regular, fpx, tag).min(max_w) + 24.0 * s;
            let ph = 26.0 * s;
            let mut tx = px + 18.0 * s;
            let mut ty = py + 24.0 * s;
            if tx + est_w > self.w - 4.0 {
                tx = px - 10.0 * s - est_w;
            }
            if ty + ph > self.h - 4.0 {
                ty = py - 10.0 * s - ph;
            }
            self.glass_pill(tag, tx, ty, 1.0, max_w);
        }
    }
}

pub(crate) fn render_overlay(
    text: &TextEngine,
    overlay: &OverlayState,
    width: u32,
    height: u32,
    dpi_scale: f32,
) -> RenderedSurface {
    let Some(pm) = Pixmap::new(width, height) else {
        return RenderedSurface::try_empty(width, height)
            .unwrap_or_else(|| RenderedSurface::empty(0, 0));
    };
    let s = if dpi_scale.is_finite() {
        dpi_scale.clamp(0.5, 4.0)
    } else {
        1.0
    };
    let now = overlay.tick_ms;
    let mut cv = Canvas {
        pm,
        w: width as f32,
        h: height as f32,
        s,
        text,
        now,
    };

    // Layering: scrim first, then region markers, pointers, notes, motion, and the cursor on top.
    let live: Vec<(&Annotation, f32)> = overlay
        .annotations
        .iter()
        .filter_map(|a| {
            annotation_opacity(a, now)
                .filter(|o| *o > 0.003)
                .map(|o| (a, o))
        })
        .collect();
    let spots: Vec<(&Annotation, f32)> = live
        .iter()
        .copied()
        .filter(|(a, _)| a.kind == AnnotationKind::Spotlight)
        .collect();
    if !spots.is_empty() {
        cv.spotlight_scrim(&spots);
    }
    let order = [
        AnnotationKind::Spotlight,
        AnnotationKind::HighlightBox,
        AnnotationKind::Circle,
        AnnotationKind::Arrow,
        AnnotationKind::Callout,
    ];
    for kind in order {
        for &(a, alpha) in live.iter().filter(|(a, _)| a.kind == kind) {
            match kind {
                AnnotationKind::Spotlight => cv.spotlight_border(a, alpha),
                AnnotationKind::HighlightBox => cv.highlight_box(a, alpha),
                AnnotationKind::Circle => cv.circle(a, alpha),
                AnnotationKind::Arrow => cv.arrow(a, alpha),
                AnnotationKind::Callout => cv.callout(a, alpha),
            }
        }
    }
    for d in &overlay.drag_trails {
        cv.drag_trail(d);
    }
    for r in &overlay.ripples {
        cv.ripple(r);
    }
    cv.cursor(&overlay.cursor);
    RenderedSurface::from_bgra_pixmap(cv.pm)
}
