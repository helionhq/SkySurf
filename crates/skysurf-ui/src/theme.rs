//! Skysurf monochrome frosted-glass color system.

use skysurf_core::{AnnotationColor, TrayState};
use tiny_skia::Color;

/// Simple straight-alpha RGBA color (0..=255 channels) that converts cheaply to `tiny_skia::Color`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn hex(rgb: u32) -> Self {
        Self::new((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, 255)
    }

    /// Returns the same color with alpha multiplied by `f` (0..=1).
    pub fn alpha(self, f: f32) -> Self {
        let a = (self.a as f32 * f.clamp(0.0, 1.0)).round() as u8;
        Self { a, ..self }
    }

    /// Returns the color with absolute alpha `a`.
    pub const fn with_a(self, a: u8) -> Self {
        Self {
            r: self.r,
            g: self.g,
            b: self.b,
            a,
        }
    }

    /// Linear mix towards `other` by `t` (0 = self, 1 = other), including alpha.
    pub fn mix(self, other: Rgba, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let l = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
        Self::new(
            l(self.r, other.r),
            l(self.g, other.g),
            l(self.b, other.b),
            l(self.a, other.a),
        )
    }

    /// Converts to a `tiny_skia::Color` **with red and blue swapped**.
    ///
    /// Skysurf renders straight into BGRA order: tiny-skia's blending, anti-aliasing and gradient
    /// math are channel-symmetric, so feeding it B-G-R colors makes the pixmap's premultiplied
    /// buffer *already* the premultiplied BGRA layout `UpdateLayeredWindow` wants — no per-pixel
    /// conversion pass is needed when building a `RenderedSurface`.
    pub fn to_color(self) -> Color {
        Color::from_rgba8(self.b, self.g, self.r, self.a)
    }

    /// Straight-alpha color channels in pixmap memory order (B, G, R).
    pub const fn pixel_channels(self) -> [u8; 3] {
        [self.b, self.g, self.r]
    }
}

impl From<AnnotationColor> for Rgba {
    fn from(c: AnnotationColor) -> Self {
        let [r, g, b, a] = c.rgba();
        Rgba::new(r, g, b, a)
    }
}

// ---- Monochrome glass palette --------------------------------------------------------------
//
// Skysurf uses ONE restrained visual language everywhere: translucent obsidian-smoke glass, hairline
// white rims, off-white text. No state-dependent accent colors.

/// Top of the frosted glass body gradient `rgba(30, 32, 38, 0.78)`.
pub const GLASS_TOP: Rgba = Rgba::new(30, 32, 38, 199);
/// Bottom of the frosted glass body gradient `rgba(14, 15, 19, 0.84)`.
pub const GLASS: Rgba = Rgba::new(14, 15, 19, 214);
/// Neutral ambient shadow color (black; opacity is applied per use).
pub const SHADOW: Rgba = Rgba::new(0, 0, 0, 255);
/// Obsidian ink used on white surfaces (Send arrow, Allow label).
pub const INK: Rgba = Rgba::hex(0x0D0E12);

/// Crisp off-white `#F5F5F7` for typed text and primary labels.
pub const TEXT_PRIMARY: Rgba = Rgba::hex(0xF5F5F7);
/// Soft secondary white.
pub const TEXT_SECONDARY: Rgba = Rgba::new(255, 255, 255, 184);
/// Muted placeholder white `rgba(255, 255, 255, 0.34)`.
pub const TEXT_MUTED: Rgba = Rgba::new(255, 255, 255, 87);
pub const WHITE: Rgba = Rgba::hex(0xFFFFFF);

/// Shimmer base: muted silver `#7D828C` at ~0.68 opacity.
pub const SHIMMER_BASE: Rgba = Rgba::new(0x7D, 0x82, 0x8C, 173);
/// Shimmer highlight: pearlescent white.
pub const SHIMMER_PEAK: Rgba = Rgba::hex(0xFFFFFF);

/// Clean platinum white used for overlay strokes (cursor, ripples, trails).
pub const PLATINUM: Rgba = Rgba::hex(0xF5F5F7);

/// Neutral overlay spotlight scrim `rgba(0, 0, 0, 0.38)`.
pub const SCRIM: Rgba = Rgba::new(0, 0, 0, 97);

/// Softened, desaturated annotation tint: the requested hue gently mixed toward platinum so overlay
/// marks read as refined translucent accents rather than neon strokes. `White` stays platinum.
pub fn annotation_tint(c: AnnotationColor) -> Rgba {
    match c {
        AnnotationColor::White => PLATINUM,
        other => Rgba::from(other).mix(PLATINUM, 0.55),
    }
}

/// Tray badge gradient (top-left, bottom-right): one monochrome dark-slate look for every state.
pub fn tray_colors(_state: TrayState) -> (Rgba, Rgba) {
    (Rgba::hex(0x30333B), Rgba::hex(0x121419))
}
