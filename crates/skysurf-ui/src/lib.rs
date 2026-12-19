//! Skysurf pure-Rust zero-WebView HUD pill, agent cursor, screen annotations, and tray icon renderer.
//!
//! Everything is rasterized on the CPU with `tiny_skia` + `fontdue` into premultiplied BGRA buffers
//! that can be handed straight to Win32 `UpdateLayeredWindow`. Fonts are embedded in the binary.

// `!(x > 0.0)` is used deliberately so NaN inputs are rejected along with non-positive values.
#![allow(clippy::neg_cmp_op_on_partial_ord)]
// Raster primitives naturally take geometry + color + style arguments.
#![allow(clippy::too_many_arguments)]
// Keep the crate buildable on older stable toolchains (no `as_chunks` / `is_multiple_of`).
#![allow(clippy::chunks_exact_to_as_chunks, clippy::manual_is_multiple_of)]

mod canvas;
mod draw;
mod hud;
mod icons;
mod surface;
pub mod text;
pub mod theme;
mod tray_icon;

pub use canvas::{
    annotation_opacity, interpolate_cursor, ANNOTATION_FADE_IN_MS, ANNOTATION_FADE_OUT_MS,
};
pub use hud::{
    format_elapsed, HUD_CONFIRM_HEIGHT, HUD_HEIGHT, HUD_SHADOW_MARGIN, TEXT_INPUT_PLACEHOLDER,
};
pub use icons::TOOL_ICONS;
pub use surface::RenderedSurface;

use text::TextEngine;

/// Clickable area inside the rendered HUD surface.
///
/// The composer field reports [`skysurf_core::HudHitAction::OpenTextInput`] (click to type), the
/// microphone button `ToggleMicMute`, and the primary circle `SubmitTextInput` (white `↑`, when
/// text is typed), `Stop` (while busy) or `Dismiss`. `Paused` shows `PauseOrResume` + `Stop`;
/// `Confirming` shows `DenyConfirm` + `AllowConfirm`.
#[derive(Debug, Clone)]
pub struct HitRegion {
    pub rect: skysurf_core::RectF, // in physical pixel coordinates of the rendered HUD surface
    pub action: skysurf_core::HudHitAction,
}

/// Rendered HUD pill plus its interactive hit targets.
pub struct HudRenderOutput {
    pub surface: RenderedSurface,
    pub hit_regions: Vec<HitRegion>,
    /// Logical (DPI-independent) size of the *whole* surface, including the transparent
    /// [`HUD_SHADOW_MARGIN`] on every side.
    pub logical_width: u32,
    pub logical_height: u32,
    /// Maximum vertical line scroll offset when a long confirmation card exceeds the monitor
    /// height bound (`0` when the full prompt fits without scrolling).
    pub max_confirm_scroll: usize,
    /// `false` when a `Confirming` prompt's minimum layout does not fit `max_logical_height`
    /// (only possible with the bounded renderer). The surface then holds the minimum layout as a
    /// fallback that EXCEEDS the bound; callers should choose an alternative confirmation surface.
    pub confirm_fits_height: bool,
}

/// Thread-safe (`Send + Sync`) renderer owning the embedded-font glyph cache.
pub struct SkysurfRenderer {
    text: TextEngine,
    hud_bg: hud::HudBgCache,
}

impl Default for SkysurfRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl SkysurfRenderer {
    pub fn new() -> Self {
        Self {
            text: TextEngine::new(),
            hud_bg: hud::HudBgCache::new(),
        }
    }

    /// Renders the floating HUD pill for `state` at `dpi_scale` (1.0 = 96 DPI).
    /// `HudPhase::Hidden` yields a 1×1 transparent surface with no hit regions.
    pub fn render_hud_pill(
        &self,
        state: &skysurf_core::HudState,
        dpi_scale: f32,
    ) -> HudRenderOutput {
        hud::render_hud(&self.text, &self.hud_bg, state, dpi_scale, None, None, 0)
    }

    /// Renders the floating HUD pill constrained to `max_logical_width` (for example the active
    /// monitor's logical width minus edge margins) so wide confirmation cards wrap cleanly and
    /// never extend off-screen on narrow or high-DPI displays.
    pub fn render_hud_pill_in_bounds(
        &self,
        state: &skysurf_core::HudState,
        dpi_scale: f32,
        max_logical_width: f32,
    ) -> HudRenderOutput {
        hud::render_hud(
            &self.text,
            &self.hud_bg,
            state,
            dpi_scale,
            Some(max_logical_width),
            None,
            0,
        )
    }

    /// Renders the floating HUD pill constrained to both `max_logical_width` and
    /// `max_logical_height`, scrolling long confirmation cards by `confirm_scroll_lines` while
    /// keeping the Cancel and Allow buttons pinned inside the monitor work area. When even the
    /// minimum confirmation layout is taller than `max_logical_height`, the output reports
    /// `confirm_fits_height == false` (see [`HudRenderOutput::confirm_fits_height`]).
    pub fn render_hud_pill_with_bounds(
        &self,
        state: &skysurf_core::HudState,
        dpi_scale: f32,
        max_logical_width: f32,
        max_logical_height: f32,
        confirm_scroll_lines: usize,
    ) -> HudRenderOutput {
        hud::render_hud(
            &self.text,
            &self.hud_bg,
            state,
            dpi_scale,
            Some(max_logical_width),
            Some(max_logical_height),
            confirm_scroll_lines,
        )
    }

    /// Renders the full-screen transparent overlay (`width × height` physical pixels).
    /// Animation time is `overlay.tick_ms` (same clock as the `created_at_ms` timestamps).
    pub fn render_overlay_canvas(
        &self,
        overlay: &skysurf_core::OverlayState,
        width: u32,
        height: u32,
        dpi_scale: f32,
    ) -> RenderedSurface {
        canvas::render_overlay(&self.text, overlay, width, height, dpi_scale)
    }

    /// Renders a square tray icon for `state`.
    /// The requested `size` is clamped to `1..=1024`, so the returned bitmap's `width` and
    /// `height` may differ from `size` when out of range.
    pub fn render_tray_icon(&self, state: skysurf_core::TrayState, size: u32) -> RenderedSurface {
        tray_icon::render_tray(state, size)
    }

    /// True while anything on the overlay still needs to be drawn at `now_ms`
    /// (visible cursor, live ripples / drag trails, unexpired or sticky annotations).
    pub fn overlay_has_active_visuals(overlay: &skysurf_core::OverlayState, now_ms: u64) -> bool {
        canvas::has_active_visuals(overlay, now_ms)
    }

    /// True while the HUD pill has active time-driven motion (shimmer sweep, blinking caret,
    /// or live listening ring/equalizer). When false, the host can stop the animation timer.
    pub fn hud_is_animating(state: &skysurf_core::HudState) -> bool {
        hud::hud_is_animating(state)
    }

    /// Number of glyph bitmaps currently cached (diagnostics).
    pub fn cached_glyph_count(&self) -> usize {
        self.text.cached_glyphs()
    }
}

#[cfg(test)]
mod tests;
