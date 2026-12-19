use crate::types::Rect;

/// Maps normalized model coordinates (`0.0..=1000.0`) cleanly to physical screen coordinates
/// and Win32 `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` (`0..=65535`) units.
///
/// Using a fixed 0..1000 normalized coordinate space makes vision grounding completely invariant
/// to monitor resolution, downscaled screenshot dimensions, and Windows DPI scaling (100%..250%).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoordMapper {
    pub capture_bounds: Rect,
    pub virtual_desktop: Rect,
}

impl CoordMapper {
    pub const fn new(capture_bounds: Rect, virtual_desktop: Rect) -> Self {
        Self {
            capture_bounds,
            virtual_desktop,
        }
    }

    pub const fn single_monitor(bounds: Rect) -> Self {
        Self {
            capture_bounds: bounds,
            virtual_desktop: bounds,
        }
    }

    /// Converts normalized (0..=1000, 0..=1000) coordinates to physical pixel coordinates.
    pub fn norm_to_physical(&self, nx: f32, ny: f32) -> (i32, i32) {
        let cx = nx.clamp(0.0, 1000.0) / 1000.0;
        let cy = ny.clamp(0.0, 1000.0) / 1000.0;
        let max_x = (self.capture_bounds.width - 1).max(0) as f32;
        let max_y = (self.capture_bounds.height - 1).max(0) as f32;
        let px = self.capture_bounds.x + (cx * max_x).round() as i32;
        let py = self.capture_bounds.y + (cy * max_y).round() as i32;
        (px, py)
    }

    /// Converts physical pixel coordinates to normalized (0..=1000) coordinates.
    pub fn physical_to_norm(&self, px: i32, py: i32) -> (f32, f32) {
        let w = (self.capture_bounds.width - 1).max(1) as f32;
        let h = (self.capture_bounds.height - 1).max(1) as f32;
        let nx = ((px - self.capture_bounds.x) as f32 / w * 1000.0).clamp(0.0, 1000.0);
        let ny = ((py - self.capture_bounds.y) as f32 / h * 1000.0).clamp(0.0, 1000.0);
        (nx, ny)
    }

    /// Converts physical pixel coordinates to Win32 SendInput `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`
    /// coordinates in `0..=65535`.
    pub fn physical_to_win32_abs(&self, px: i32, py: i32) -> (i32, i32) {
        let vw = (self.virtual_desktop.width - 1).max(1) as f64;
        let vh = (self.virtual_desktop.height - 1).max(1) as f64;
        let ax = (((px - self.virtual_desktop.x) as f64 / vw) * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as i32;
        let ay = (((py - self.virtual_desktop.y) as f64 / vh) * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as i32;
        (ax, ay)
    }

    /// Converts a physical rectangle (e.g., from Windows UI Automation) to normalized 0..1000 box.
    pub fn rect_to_norm(&self, r: Rect) -> (u16, u16, u16, u16, u16, u16) {
        let (x1, y1) = self.physical_to_norm(r.x, r.y);
        let (x2, y2) = self.physical_to_norm(r.x + r.width, r.y + r.height);
        let nx = x1.round() as u16;
        let ny = y1.round() as u16;
        let nw = (x2 - x1).max(0.0).round() as u16;
        let nh = (y2 - y1).max(0.0).round() as u16;
        let cx = ((x1 + x2) * 0.5).round() as u16;
        let cy = ((y1 + y2) * 0.5).round() as u16;
        (nx, ny, nw, nh, cx, cy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_single_and_multi_monitor_coordinates() {
        let primary = Rect::new(0, 0, 1920, 1080);
        let mapper = CoordMapper::single_monitor(primary);
        assert_eq!(mapper.norm_to_physical(0.0, 0.0), (0, 0));
        assert_eq!(mapper.norm_to_physical(1000.0, 1000.0), (1919, 1079));
        let (cx, cy) = mapper.norm_to_physical(500.0, 500.0);
        assert!((cx - 960).abs() <= 1 && (cy - 540).abs() <= 1);

        // Multi-monitor where secondary monitor is to the left (-1920..0)
        let left_mon = Rect::new(-1920, 0, 1920, 1080);
        let vdesk = Rect::new(-1920, 0, 3840, 1080);
        let multi = CoordMapper::new(left_mon, vdesk);
        assert_eq!(multi.norm_to_physical(0.0, 0.0), (-1920, 0));
        assert_eq!(multi.physical_to_win32_abs(-1920, 0), (0, 0));
        let (mid_x, _) = multi.physical_to_win32_abs(0, 540);
        assert!((mid_x - 32768).abs() <= 32);
    }
}
