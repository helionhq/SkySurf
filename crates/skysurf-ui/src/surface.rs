//! Final CPU-side raster output handed to the Win32 layered-window host.

use tiny_skia::Pixmap;

/// A rendered premultiplied-BGRA bitmap.
pub struct RenderedSurface {
    pub width: u32,
    pub height: u32,
    /// Premultiplied BGRA bytes (4 bytes/pixel) ready directly for Win32 `UpdateLayeredWindow`.
    pub bgra: Vec<u8>,
}

impl std::fmt::Debug for RenderedSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderedSurface")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes", &self.bgra.len())
            .finish()
    }
}

impl RenderedSurface {
    /// Fully transparent surface. Returns `None` if `width * height * 4` overflows `usize`.
    pub fn try_empty(width: u32, height: u32) -> Option<Self> {
        let bytes = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        Some(Self {
            width,
            height,
            bgra: vec![0u8; bytes],
        })
    }

    /// Fully transparent surface. Zero-sized dimensions are allowed (empty buffer).
    /// Returns a 0×0 empty surface if the requested dimensions overflow a BGRA byte count.
    pub fn empty(width: u32, height: u32) -> Self {
        Self::try_empty(width, height).unwrap_or_else(|| Self {
            width: 0,
            height: 0,
            bgra: Vec::new(),
        })
    }

    /// Wraps a pixmap rendered in BGRA memory order (all Skysurf drawing swaps R/B at color
    /// construction, see [`crate::theme::Rgba::to_color`]). Zero-copy: the buffer is moved.
    pub(crate) fn from_bgra_pixmap(pixmap: Pixmap) -> Self {
        let width = pixmap.width();
        let height = pixmap.height();
        Self {
            width,
            height,
            bgra: pixmap.take(),
        }
    }

    /// Number of pixels with non-zero alpha.
    pub fn count_visible_pixels(&self) -> usize {
        self.bgra.chunks_exact(4).filter(|p| p[3] != 0).count()
    }

    /// Straight (non-premultiplied) RGBA bytes, suitable for PNG export or image libraries.
    pub fn to_rgba_straight(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bgra.len());
        for px in self.bgra.chunks_exact(4) {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            match a {
                0 => out.extend_from_slice(&[0, 0, 0, 0]),
                255 => out.extend_from_slice(&[r, g, b, 255]),
                _ => {
                    let un = |c: u8| -> u8 {
                        let v = (c as u32 * 255 + a as u32 / 2) / a as u32;
                        v.min(255) as u8
                    };
                    out.extend_from_slice(&[un(r), un(g), un(b), a]);
                }
            }
        }
        out
    }

    /// Writes the surface as a straight-alpha RGBA PNG (parent directories are created).
    pub fn save_png(&self, path: &std::path::Path) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err("cannot save an empty (zero-sized) surface".to_string());
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
            }
        }
        let img = image::RgbaImage::from_raw(self.width, self.height, self.to_rgba_straight())
            .ok_or_else(|| "surface buffer size does not match dimensions".to_string())?;
        img.save_with_format(path, image::ImageFormat::Png)
            .map_err(|e| format!("failed to write PNG {}: {e}", path.display()))
    }
}
