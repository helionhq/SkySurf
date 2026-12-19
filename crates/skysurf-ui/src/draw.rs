//! Thin, allocation-light helpers over `tiny_skia` for the Skysurf visual language.

use crate::theme::Rgba;
use tiny_skia::{
    FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, Path, PathBuilder, Pixmap,
    Point, Shader, SpreadMode, Stroke, StrokeDash, Transform,
};

/// Builds a rounded-rectangle path (radius clamped to half the shortest side).
pub fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let mut pb = PathBuilder::new();
    push_rounded_rect(&mut pb, x, y, w, h, r);
    pb.finish()
}

/// Appends a closed rounded rectangle contour to `pb`.
pub fn push_rounded_rect(pb: &mut PathBuilder, x: f32, y: f32, w: f32, h: f32, r: f32) {
    if !(w > 0.0 && h > 0.0) || !x.is_finite() || !y.is_finite() {
        return;
    }
    let r = r.max(0.0).min(w * 0.5).min(h * 0.5);
    // Cubic Bézier circle approximation constant.
    let k = r * (1.0 - 0.552_284_8);
    let (x1, y1) = (x + w, y + h);
    pb.move_to(x + r, y);
    pb.line_to(x1 - r, y);
    pb.cubic_to(x1 - k, y, x1, y + k, x1, y + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - k, x1 - k, y1, x1 - r, y1);
    pb.line_to(x + r, y1);
    pb.cubic_to(x + k, y1, x, y1 - k, x, y1 - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + k, x + k, y, x + r, y);
    pb.close();
}

pub fn circle(cx: f32, cy: f32, r: f32) -> Option<Path> {
    if !(r > 0.0) || !cx.is_finite() || !cy.is_finite() {
        return None;
    }
    PathBuilder::from_circle(cx, cy, r)
}

pub fn solid(color: Rgba) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color.to_color());
    p.anti_alias = true;
    p
}

pub fn shader_paint(shader: Shader<'static>) -> Paint<'static> {
    Paint {
        shader,
        anti_alias: true,
        ..Paint::default()
    }
}

pub fn fill(pm: &mut Pixmap, path: &Path, color: Rgba) {
    if color.a == 0 {
        return;
    }
    pm.fill_path(
        path,
        &solid(color),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

pub fn fill_paint(pm: &mut Pixmap, path: &Path, paint: &Paint) {
    pm.fill_path(path, paint, FillRule::Winding, Transform::identity(), None);
}

pub fn stroke(pm: &mut Pixmap, path: &Path, color: Rgba, width: f32) {
    if color.a == 0 || !(width > 0.0) {
        return;
    }
    let st = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pm.stroke_path(path, &solid(color), &st, Transform::identity(), None);
}

pub fn stroke_paint(pm: &mut Pixmap, path: &Path, paint: &Paint, width: f32) {
    let st = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pm.stroke_path(path, paint, &st, Transform::identity(), None);
}

pub fn stroke_dashed(
    pm: &mut Pixmap,
    path: &Path,
    color: Rgba,
    width: f32,
    dash: f32,
    gap: f32,
    offset: f32,
) {
    if color.a == 0 || !(width > 0.0) {
        return;
    }
    let st = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        dash: StrokeDash::new(vec![dash.max(0.5), gap.max(0.5)], offset),
        ..Stroke::default()
    };
    pm.stroke_path(path, &solid(color), &st, Transform::identity(), None);
}

pub fn fill_rrect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: Rgba) {
    if let Some(p) = rounded_rect(x, y, w, h, r) {
        fill(pm, &p, color);
    }
}

pub fn stroke_rrect(
    pm: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Rgba,
    width: f32,
) {
    if let Some(p) = rounded_rect(x, y, w, h, r) {
        stroke(pm, &p, color, width);
    }
}

pub fn fill_circle(pm: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Rgba) {
    if let Some(p) = circle(cx, cy, r) {
        fill(pm, &p, color);
    }
}

pub fn stroke_circle(pm: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Rgba, width: f32) {
    if let Some(p) = circle(cx, cy, r) {
        stroke(pm, &p, color, width);
    }
}

pub fn line(pm: &mut Pixmap, x0: f32, y0: f32, x1: f32, y1: f32, color: Rgba, width: f32) {
    let mut pb = PathBuilder::new();
    pb.move_to(x0, y0);
    pb.line_to(x1, y1);
    if let Some(p) = pb.finish() {
        stroke(pm, &p, color, width);
    }
}

pub fn polygon(points: &[(f32, f32)]) -> Option<Path> {
    let (first, rest) = points.split_first()?;
    let mut pb = PathBuilder::new();
    pb.move_to(first.0, first.1);
    for &(x, y) in rest {
        pb.line_to(x, y);
    }
    pb.close();
    pb.finish()
}

/// Linear gradient shader between two points with evenly spaced color stops.
pub fn linear(x0: f32, y0: f32, x1: f32, y1: f32, colors: &[Rgba]) -> Option<Shader<'static>> {
    if colors.is_empty() {
        return None;
    }
    if colors.len() == 1 || ((x1 - x0).abs() < 1e-3 && (y1 - y0).abs() < 1e-3) {
        return Some(Shader::SolidColor(colors[0].to_color()));
    }
    let n = (colors.len() - 1) as f32;
    let stops = colors
        .iter()
        .enumerate()
        .map(|(i, c)| GradientStop::new(i as f32 / n, c.to_color()))
        .collect();
    LinearGradient::new(
        Point::from_xy(x0, y0),
        Point::from_xy(x1, y1),
        stops,
        SpreadMode::Pad,
        Transform::identity(),
    )
}

/// Soft circular glow: `color` at the center fading quadratically to transparent at radius `r`.
pub fn glow_circle(pm: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Rgba) {
    soft_halo(
        pm,
        cx - 0.25,
        cy - 0.25,
        0.5,
        0.5,
        0.25,
        r,
        color,
        1.0,
        Falloff::Quadratic,
    );
}

/// Opacity curve for SDF-based halos (`t` = normalized distance, 0 at the edge, 1 at `spread`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Falloff {
    /// `1 − smoothstep(t)`: plateau then gentle fade — Gaussian-looking drop shadows.
    Smooth,
    /// `(1 − t)²`: bright core, quick fade — light glows.
    Quadratic,
}

impl Falloff {
    #[inline]
    fn eval(self, t: f32) -> f32 {
        match self {
            Falloff::Smooth => 1.0 - t * t * (3.0 - 2.0 * t),
            Falloff::Quadratic => (1.0 - t) * (1.0 - t),
        }
    }

    fn lut(self, peak_a: f32) -> [u16; 65] {
        let mut lut = [0u16; 65];
        for (i, v) in lut.iter_mut().enumerate() {
            *v = (peak_a * self.eval(i as f32 / 64.0))
                .round()
                .clamp(0.0, 255.0) as u16;
        }
        lut
    }
}

/// Source-over blend of a straight color (pixmap channel order) at 8-bit alpha `a`.
#[inline(always)]
fn blend_px(p: &mut [u8], c: [u32; 3], a: u32) {
    let inv = 255 - a;
    p[0] = ((c[0] * a + p[0] as u32 * inv + 127) / 255) as u8;
    p[1] = ((c[1] * a + p[1] as u32 * inv + 127) / 255) as u8;
    p[2] = ((c[2] * a + p[2] as u32 * inv + 127) / 255) as u8;
    p[3] = ((255 * a + p[3] as u32 * inv + 127) / 255) as u8;
}

/// Signed distance from `(px, py)` to a rounded rect given by center, half-extents and radius
/// (negative inside).
#[inline(always)]
pub fn rrect_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// Soft shadow / glow halo around a rounded rect, computed in a **single pass** from the signed
/// distance field: opacity is `peak` inside the shape and eases out (`1 − smoothstep`) to zero at
/// `spread` pixels outside it. Gaussian-looking, band-free, and far cheaper than layered fills.
pub fn soft_halo(
    pm: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    spread: f32,
    color: Rgba,
    peak: f32,
    falloff: Falloff,
) {
    if peak <= 0.0 || color.a == 0 || !(spread > 0.0) || !(w > 0.0 && h > 0.0) {
        return;
    }
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
    let x0 = ((x - spread).floor() as i32).max(0);
    let x1 = ((x + w + spread).ceil() as i32).min(pw);
    let y0 = ((y - spread).floor() as i32).max(0);
    let y1 = ((y + h + spread).ceil() as i32).min(ph);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let r = r.clamp(0.0, w.min(h) * 0.5);
    let (hx, hy) = (w * 0.5, h * 0.5);
    let (cx, cy) = (x + hx, y + hy);
    // Opacity lookup table over normalized distance (0 = edge, 1 = spread).
    let lut = falloff.lut(peak.min(1.0) * color.a as f32);
    let lut_scale = 64.0 / spread;
    let [c0, c1, c2] = color.pixel_channels();
    let c = [c0 as u32, c1 as u32, c2 as u32];
    let stride = pw as usize * 4;
    let data = pm.data_mut();
    let (ix, iy) = (hx - r, hy - r);
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        // Row-constant part of the SDF; only corner rows (qy > 0) need a square root per pixel.
        let qy = (fy - cy).abs() - iy;
        if qy - r >= spread {
            continue;
        }
        let qy_pos = qy.max(0.0);
        let qy2 = qy_pos * qy_pos;
        let row = &mut data[py as usize * stride..(py as usize + 1) * stride];
        for px in x0..x1 {
            let qx = (px as f32 + 0.5 - cx).abs() - ix;
            let d = if qy <= 0.0 {
                qx.max(qy) - r
            } else if qx <= 0.0 {
                qy - r
            } else {
                (qx * qx + qy2).sqrt() - r
            };
            if d >= spread {
                continue;
            }
            let a = lut[((d.max(0.0) * lut_scale) as usize).min(64)] as u32;
            if a != 0 {
                let i = px as usize * 4;
                blend_px(&mut row[i..i + 4], c, a);
            }
        }
    }
}

/// Outside-only luminous glow band around a rounded rect (or a circle when `w == h == 2r`).
/// Interior pixels are never touched — so highlighted targets stay perfectly readable — and the
/// interior span of each row is skipped entirely, keeping large boxes cheap.
pub fn glow_ring(
    pm: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    spread: f32,
    color: Rgba,
    peak: f32,
) {
    if peak <= 0.0 || color.a == 0 || !(spread > 0.0) || !(w > 0.0 && h > 0.0) {
        return;
    }
    let pw = pm.width() as i32;
    let ph = pm.height() as i32;
    let x0 = ((x - spread).floor() as i32).max(0);
    let x1 = ((x + w + spread).ceil() as i32).min(pw);
    let y0 = ((y - spread).floor() as i32).max(0);
    let y1 = ((y + h + spread).ceil() as i32).min(ph);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let r = r.clamp(0.0, w.min(h) * 0.5);
    let (hx, hy) = (w * 0.5, h * 0.5);
    let (cx, cy) = (x + hx, y + hy);
    let (ix, iy) = (hx - r, hy - r);
    let lut = Falloff::Quadratic.lut(peak.min(1.0) * color.a as f32);
    let lut_scale = 64.0 / spread;
    let [c0, c1, c2] = color.pixel_channels();
    let c = [c0 as u32, c1 as u32, c2 as u32];
    let stride = pw as usize * 4;
    // Interior columns (strictly inside the straight vertical band) for rows with qy <= 0.
    let skip0 = ((cx - hx).ceil() as i32).clamp(x0, x1);
    let skip1 = ((cx + hx).floor() as i32).clamp(skip0, x1);
    let data = pm.data_mut();
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let qy = (fy - cy).abs() - iy;
        if qy - r >= spread {
            continue;
        }
        let qy_pos = qy.max(0.0);
        let qy2 = qy_pos * qy_pos;
        let row = &mut data[py as usize * stride..(py as usize + 1) * stride];
        let mut paint = |px: i32| {
            let qx = (px as f32 + 0.5 - cx).abs() - ix;
            let d = if qy <= 0.0 {
                qx.max(qy) - r
            } else if qx <= 0.0 {
                qy - r
            } else {
                (qx * qx + qy2).sqrt() - r
            };
            if d < 0.0 || d >= spread {
                return;
            }
            let a = lut[((d * lut_scale) as usize).min(64)] as u32;
            if a != 0 {
                let i = px as usize * 4;
                blend_px(&mut row[i..i + 4], c, a);
            }
        };
        if qy <= 0.0 {
            (x0..skip0).for_each(&mut paint);
            (skip1..x1).for_each(&mut paint);
        } else {
            (x0..x1).for_each(&mut paint);
        }
    }
}
