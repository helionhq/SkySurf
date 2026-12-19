//! Crisp vector icons designed on a 24×24 grid and scaled to any physical size.

use crate::draw;
use crate::theme::Rgba;
use tiny_skia::{PathBuilder, Pixmap};

/// Maps the 24-unit icon design grid onto physical pixels around a center point.
#[derive(Clone, Copy)]
struct Pen {
    cx: f32,
    cy: f32,
    k: f32,
}

impl Pen {
    fn new(cx: f32, cy: f32, size: f32) -> Self {
        Self {
            cx,
            cy,
            k: size / 24.0,
        }
    }
    #[inline]
    fn x(&self, v: f32) -> f32 {
        self.cx + (v - 12.0) * self.k
    }
    #[inline]
    fn y(&self, v: f32) -> f32 {
        self.cy + (v - 12.0) * self.k
    }
    #[inline]
    fn s(&self, v: f32) -> f32 {
        v * self.k
    }
    fn mv(&self, pb: &mut PathBuilder, x: f32, y: f32) {
        pb.move_to(self.x(x), self.y(y));
    }
    fn ln(&self, pb: &mut PathBuilder, x: f32, y: f32) {
        pb.line_to(self.x(x), self.y(y));
    }
    fn cu(&self, pb: &mut PathBuilder, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        pb.cubic_to(
            self.x(x1),
            self.y(y1),
            self.x(x2),
            self.y(y2),
            self.x(x),
            self.y(y),
        );
    }
    fn qu(&self, pb: &mut PathBuilder, x1: f32, y1: f32, x: f32, y: f32) {
        pb.quad_to(self.x(x1), self.y(y1), self.x(x), self.y(y));
    }
    fn rrect(&self, pb: &mut PathBuilder, x: f32, y: f32, w: f32, h: f32, r: f32) {
        draw::push_rounded_rect(pb, self.x(x), self.y(y), self.s(w), self.s(h), self.s(r));
    }
    fn circle(&self, pb: &mut PathBuilder, x: f32, y: f32, r: f32) {
        pb.push_circle(self.x(x), self.y(y), self.s(r));
    }
}

/// Every supported icon key (tool categories + HUD chrome).
pub const TOOL_ICONS: &[&str] = &[
    "cursor",
    "keyboard",
    "launch",
    "annotate",
    "eye",
    "terminal",
    "audio",
    "clipboard",
    "scroll",
    "clock",
    "check",
];

/// Draws icon `name` centered at `(cx, cy)` with a square physical `size` and stroke `weight` in
/// 24-unit grid units (2.0 = regular). Unknown names fall back to a sparkle glyph.
pub fn draw_icon_weighted(
    pm: &mut Pixmap,
    name: &str,
    cx: f32,
    cy: f32,
    size: f32,
    color: Rgba,
    weight: f32,
) {
    let p = Pen::new(cx, cy, size);
    let sw = p.s(weight).max(1.0);
    let mut stroke = PathBuilder::new();
    let mut fill = PathBuilder::new();

    match name {
        "cursor" => {
            p.mv(&mut fill, 6.0, 4.0);
            p.ln(&mut fill, 6.0, 19.0);
            p.ln(&mut fill, 10.0, 15.2);
            p.ln(&mut fill, 12.8, 21.0);
            p.ln(&mut fill, 15.4, 19.9);
            p.ln(&mut fill, 12.7, 14.2);
            p.ln(&mut fill, 18.2, 14.2);
            fill.close();
        }
        "keyboard" => {
            p.rrect(&mut stroke, 2.5, 6.0, 19.0, 12.0, 2.5);
            for x in [6.5f32, 10.0, 13.5, 17.0] {
                p.circle(&mut fill, x, 10.0, 0.95);
            }
            for x in [6.5f32, 17.0] {
                p.circle(&mut fill, x, 13.6, 0.95);
            }
            p.mv(&mut stroke, 9.3, 14.2);
            p.ln(&mut stroke, 14.7, 14.2);
        }
        "launch" => {
            // Window with an outbound arrow.
            p.mv(&mut stroke, 11.0, 4.5);
            p.ln(&mut stroke, 6.5, 4.5);
            p.qu(&mut stroke, 4.5, 4.5, 4.5, 6.5);
            p.ln(&mut stroke, 4.5, 17.5);
            p.qu(&mut stroke, 4.5, 19.5, 6.5, 19.5);
            p.ln(&mut stroke, 17.5, 19.5);
            p.qu(&mut stroke, 19.5, 19.5, 19.5, 17.5);
            p.ln(&mut stroke, 19.5, 13.0);
            p.mv(&mut stroke, 11.0, 13.0);
            p.ln(&mut stroke, 19.5, 4.5);
            p.mv(&mut stroke, 14.0, 4.5);
            p.ln(&mut stroke, 19.5, 4.5);
            p.ln(&mut stroke, 19.5, 10.0);
        }
        "annotate" => {
            // Pen nib.
            p.mv(&mut stroke, 15.5, 4.5);
            p.ln(&mut stroke, 19.5, 8.5);
            p.ln(&mut stroke, 9.0, 19.0);
            p.ln(&mut stroke, 4.5, 19.5);
            p.ln(&mut stroke, 5.0, 15.0);
            stroke.close();
            p.mv(&mut stroke, 13.0, 7.0);
            p.ln(&mut stroke, 17.0, 11.0);
        }
        "eye" => {
            p.mv(&mut stroke, 2.5, 12.0);
            p.cu(&mut stroke, 5.5, 6.5, 18.5, 6.5, 21.5, 12.0);
            p.cu(&mut stroke, 18.5, 17.5, 5.5, 17.5, 2.5, 12.0);
            stroke.close();
            p.circle(&mut fill, 12.0, 12.0, 3.0);
        }
        "terminal" => {
            p.rrect(&mut stroke, 2.5, 4.5, 19.0, 15.0, 2.5);
            p.mv(&mut stroke, 7.0, 9.5);
            p.ln(&mut stroke, 10.0, 12.0);
            p.ln(&mut stroke, 7.0, 14.5);
            p.mv(&mut stroke, 12.5, 15.0);
            p.ln(&mut stroke, 17.0, 15.0);
        }
        "audio" => {
            p.mv(&mut fill, 3.5, 9.5);
            p.ln(&mut fill, 7.0, 9.5);
            p.ln(&mut fill, 11.5, 5.5);
            p.ln(&mut fill, 11.5, 18.5);
            p.ln(&mut fill, 7.0, 14.5);
            p.ln(&mut fill, 3.5, 14.5);
            fill.close();
            p.mv(&mut stroke, 15.0, 9.0);
            p.qu(&mut stroke, 16.8, 12.0, 15.0, 15.0);
            p.mv(&mut stroke, 17.8, 6.5);
            p.qu(&mut stroke, 21.4, 12.0, 17.8, 17.5);
        }
        "clipboard" => {
            p.rrect(&mut stroke, 5.0, 5.0, 14.0, 16.0, 2.5);
            p.rrect(&mut fill, 8.5, 3.0, 7.0, 4.0, 1.4);
            p.mv(&mut stroke, 8.5, 12.0);
            p.ln(&mut stroke, 15.5, 12.0);
            p.mv(&mut stroke, 8.5, 16.0);
            p.ln(&mut stroke, 13.0, 16.0);
        }
        "scroll" => {
            p.rrect(&mut stroke, 7.0, 3.0, 10.0, 18.0, 5.0);
            p.mv(&mut stroke, 12.0, 7.0);
            p.ln(&mut stroke, 12.0, 10.0);
            p.mv(&mut stroke, 9.8, 14.2);
            p.ln(&mut stroke, 12.0, 16.4);
            p.ln(&mut stroke, 14.2, 14.2);
        }
        "clock" => {
            p.circle(&mut stroke, 12.0, 12.0, 8.5);
            p.mv(&mut stroke, 12.0, 7.5);
            p.ln(&mut stroke, 12.0, 12.0);
            p.ln(&mut stroke, 15.2, 14.0);
        }
        "check" => {
            p.mv(&mut stroke, 5.0, 12.5);
            p.ln(&mut stroke, 9.8, 17.0);
            p.ln(&mut stroke, 19.0, 7.0);
        }
        // ---- HUD chrome ----
        "stop" => {
            p.rrect(&mut fill, 7.0, 7.0, 10.0, 10.0, 2.2);
        }
        "pause" => {
            p.rrect(&mut fill, 7.0, 6.0, 3.6, 12.0, 1.3);
            p.rrect(&mut fill, 13.4, 6.0, 3.6, 12.0, 1.3);
        }
        "play" => {
            p.mv(&mut fill, 8.5, 6.0);
            p.ln(&mut fill, 18.0, 12.0);
            p.ln(&mut fill, 8.5, 18.0);
            fill.close();
        }
        "close" => {
            p.mv(&mut stroke, 7.0, 7.0);
            p.ln(&mut stroke, 17.0, 17.0);
            p.mv(&mut stroke, 17.0, 7.0);
            p.ln(&mut stroke, 7.0, 17.0);
        }
        "send" => {
            p.mv(&mut stroke, 12.0, 18.5);
            p.ln(&mut stroke, 12.0, 6.0);
            p.mv(&mut stroke, 6.8, 11.0);
            p.ln(&mut stroke, 12.0, 5.8);
            p.ln(&mut stroke, 17.2, 11.0);
        }
        "prompt" => {
            p.mv(&mut stroke, 6.0, 7.0);
            p.ln(&mut stroke, 11.0, 12.0);
            p.ln(&mut stroke, 6.0, 17.0);
            p.mv(&mut stroke, 13.0, 17.0);
            p.ln(&mut stroke, 18.0, 17.0);
        }
        "shield" => {
            p.mv(&mut stroke, 12.0, 2.8);
            p.ln(&mut stroke, 19.5, 5.8);
            p.cu(&mut stroke, 19.5, 13.0, 16.8, 18.2, 12.0, 21.2);
            p.cu(&mut stroke, 7.2, 18.2, 4.5, 13.0, 4.5, 5.8);
            stroke.close();
            p.rrect(&mut fill, 11.0, 7.4, 2.0, 6.6, 1.0);
            p.circle(&mut fill, 12.0, 16.6, 1.25);
        }
        "mic" => {
            p.rrect(&mut fill, 9.0, 3.5, 6.0, 11.0, 3.0);
            p.mv(&mut stroke, 6.0, 11.5);
            p.cu(&mut stroke, 6.0, 19.0, 18.0, 19.0, 18.0, 11.5);
            p.mv(&mut stroke, 12.0, 17.2);
            p.ln(&mut stroke, 12.0, 20.5);
        }
        "mic_line" => {
            // Minimal outline microphone (ChatGPT-style composer glyph).
            p.rrect(&mut stroke, 9.0, 3.0, 6.0, 11.5, 3.0);
            p.mv(&mut stroke, 5.5, 11.0);
            p.cu(&mut stroke, 5.5, 19.2, 18.5, 19.2, 18.5, 11.0);
            p.mv(&mut stroke, 12.0, 17.6);
            p.ln(&mut stroke, 12.0, 21.0);
        }
        "arrow_up" => {
            p.mv(&mut stroke, 12.0, 19.0);
            p.ln(&mut stroke, 12.0, 5.5);
            p.mv(&mut stroke, 6.5, 11.0);
            p.ln(&mut stroke, 12.0, 5.5);
            p.ln(&mut stroke, 17.5, 11.0);
        }
        "alert" => {
            p.rrect(&mut fill, 10.8, 5.5, 2.4, 8.5, 1.2);
            p.circle(&mut fill, 12.0, 17.8, 1.5);
        }
        _ => {
            // Four-point sparkle.
            p.mv(&mut fill, 12.0, 3.0);
            p.qu(&mut fill, 13.2, 10.8, 21.0, 12.0);
            p.qu(&mut fill, 13.2, 13.2, 12.0, 21.0);
            p.qu(&mut fill, 10.8, 13.2, 3.0, 12.0);
            p.qu(&mut fill, 10.8, 10.8, 12.0, 3.0);
            fill.close();
        }
    }

    if let Some(path) = fill.finish() {
        draw::fill(pm, &path, color);
    }
    if let Some(path) = stroke.finish() {
        draw::stroke(pm, &path, color, sw);
    }
}
