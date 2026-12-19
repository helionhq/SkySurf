/// Fast perceptual screen-change detector using a 16x9 downsampled luminance grid (144 bytes).
/// Runs in microseconds and lets Skysurf skip unchanged frames or wait briefly for UI animations.
pub const GRID_W: usize = 16;
pub const GRID_H: usize = 9;
pub const SIGNATURE_LEN: usize = GRID_W * GRID_H;

/// Computes a 16x9 luma signature directly from an RGBA or BGRA pixel buffer.
pub fn compute_luma_signature(pixels: &[u8], width: u32, height: u32, is_bgra: bool) -> Vec<u8> {
    let mut sig = vec![0u8; SIGNATURE_LEN];
    if width == 0 || height == 0 || pixels.len() < (width as usize * height as usize * 4) {
        return sig;
    }

    let w = width as usize;
    let h = height as usize;
    for gy in 0..GRID_H {
        let py = ((gy * 2 + 1) * h) / (GRID_H * 2);
        let py = py.min(h - 1);
        for gx in 0..GRID_W {
            let px = ((gx * 2 + 1) * w) / (GRID_W * 2);
            let px = px.min(w - 1);
            let idx = (py * w + px) * 4;
            let (r, g, b) = if is_bgra {
                (
                    pixels[idx + 2] as u32,
                    pixels[idx + 1] as u32,
                    pixels[idx] as u32,
                )
            } else {
                (
                    pixels[idx] as u32,
                    pixels[idx + 1] as u32,
                    pixels[idx + 2] as u32,
                )
            };
            // ITU-R BT.601 integer luminance
            let luma = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
            sig[gy * GRID_W + gx] = luma;
        }
    }
    sig
}

/// Returns normalized visual difference between two signatures in `0.0..=1.0`.
/// Values > ~0.015 indicate a noticeable UI transition.
pub fn signature_diff(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 1.0;
    }
    let total_abs: u32 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| x.abs_diff(y) as u32)
        .sum();
    (total_abs as f32) / (a.len() as f32 * 255.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_and_different_frames_score_accurately() {
        let black = vec![0u8; 64 * 36 * 4];
        let white = vec![255u8; 64 * 36 * 4];
        let s1 = compute_luma_signature(&black, 64, 36, false);
        let s2 = compute_luma_signature(&white, 64, 36, false);
        assert_eq!(signature_diff(&s1, &s1), 0.0);
        assert!(signature_diff(&s1, &s2) > 0.99);
    }
}
