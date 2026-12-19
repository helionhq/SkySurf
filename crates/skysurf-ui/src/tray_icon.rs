//! Minimal monochrome dual-wave tray/app icon inside a frosted dark-slate rounded badge.
//! State is signalled only by a subtle top-right white indicator (none when idle).

use crate::draw;
use crate::surface::RenderedSurface;
use crate::theme::{self, Rgba};
use skysurf_core::TrayState;
use tiny_skia::{PathBuilder, Pixmap};

fn build_wave(ox: f32, oy: f32, bw: f32, y_shift: f32) -> Option<tiny_skia::Path> {
    let u = |v: f32| v * bw;
    let y = |v: f32| oy + u(v + y_shift);
    let mut pb = PathBuilder::new();
    // Balanced, smooth S-curve sea wave spanning 20%..80% horizontally.
    pb.move_to(ox + u(0.20), y(0.46));
    pb.cubic_to(
        ox + u(0.32),
        y(0.31),
        ox + u(0.42),
        y(0.31),
        ox + u(0.50),
        y(0.42),
    );
    pb.cubic_to(
        ox + u(0.58),
        y(0.53),
        ox + u(0.68),
        y(0.53),
        ox + u(0.80),
        y(0.38),
    );
    pb.finish()
}

pub(crate) fn render_tray(state: TrayState, size: u32) -> RenderedSurface {
    let size = size.clamp(1, 1024);
    let Some(mut pm) = Pixmap::new(size, size) else {
        return RenderedSurface::empty(size, size);
    };
    let n = size as f32;
    let (c0, c1) = theme::tray_colors(state);

    // Rounded squircle badge with subtle inset so anti-aliased edges never clip.
    let inset = (n * 0.035).max(0.5);
    let (bx, by, bw) = (inset, inset, n - inset * 2.0);
    let r = bw * 0.26;

    if let Some(path) = draw::rounded_rect(bx, by, bw, bw, r) {
        match draw::linear(bx, by, bx, by + bw, &[c0, c1]) {
            Some(sh) => draw::fill_paint(&mut pm, &path, &draw::shader_paint(sh)),
            None => draw::fill(&mut pm, &path, c1),
        }
        // Subtle top glass sheen aligned with the exact badge contour.
        if let Some(sh) = draw::linear(
            bx,
            by,
            bx,
            by + bw * 0.48,
            &[
                theme::WHITE.alpha(0.13),
                theme::WHITE.alpha(0.03),
                theme::WHITE.with_a(0),
            ],
        ) {
            draw::fill_paint(&mut pm, &path, &draw::shader_paint(sh));
        }
        // Hairline bevel rim.
        let rim_top = if state == TrayState::Error {
            0.55
        } else {
            0.22
        };
        let hw = (n / 32.0).clamp(0.75, 1.5);
        if let (Some(rim_path), Some(sh)) = (
            draw::rounded_rect(
                bx + hw * 0.5,
                by + hw * 0.5,
                bw - hw,
                bw - hw,
                (r - hw * 0.5).max(0.5),
            ),
            draw::linear(
                bx,
                by,
                bx,
                by + bw,
                &[theme::WHITE.alpha(rim_top), theme::WHITE.alpha(0.08)],
            ),
        ) {
            draw::stroke_paint(&mut pm, &rim_path, &draw::shader_paint(sh), hw);
        }
    }

    // Precision two-line parallel sea wave mark centered cleanly in the badge.
    let stroke_w = (bw * 0.082).max(1.25);
    let shadow_w = stroke_w + (bw * 0.025).max(0.6);

    if let Some(lower) = build_wave(bx, by, bw, 0.175) {
        draw::stroke(&mut pm, &lower, Rgba::new(0, 0, 0, 38), shadow_w);
        draw::stroke(&mut pm, &lower, theme::WHITE.alpha(0.54), stroke_w);
    }
    if let Some(upper) = build_wave(bx, by, bw, 0.0) {
        draw::stroke(&mut pm, &upper, Rgba::new(0, 0, 0, 50), shadow_w);
        draw::stroke(&mut pm, &upper, theme::WHITE, stroke_w);
    }

    // Subtle top-right white status indicator only when active (none when idle).
    if state != TrayState::Idle {
        let u = |v: f32| v * bw;
        let (dx, dy, dr) = (bx + u(0.81), by + u(0.19), (bw * 0.062).max(1.1));
        let ring_w = (bw * 0.035).max(0.75);
        match state {
            TrayState::Listening | TrayState::Error => {
                draw::fill_circle(&mut pm, dx, dy, dr, theme::WHITE);
            }
            TrayState::Acting => {
                draw::fill_circle(&mut pm, dx, dy, dr * 0.8, theme::WHITE);
                draw::stroke_circle(&mut pm, dx, dy, dr * 1.45, theme::WHITE.alpha(0.45), ring_w);
            }
            TrayState::Confirming => {
                draw::stroke_circle(&mut pm, dx, dy, dr * 1.05, theme::WHITE, ring_w * 1.35);
            }
            TrayState::Idle => {}
        }
    }

    RenderedSurface::from_bgra_pixmap(pm)
}
