//! Screen capture.
//!
//! The pure-Rust part (crop, downscale, luma signature, JPEG encode) builds and is tested on
//! every platform. The Windows part captures the active monitor with DXGI Desktop Duplication on
//! the adapter that actually owns the monitor's output (so Optimus laptops work: the Intel iGPU
//! drives the panel, not adapter 0), and falls back to GDI `BitBlt` whenever DXGI is unavailable.

use anyhow::{bail, Context, Result};
use skysurf_core::{compute_luma_signature, Rect, ScreenFrame};

/// Crops an optional normalized region, downscales so the longest edge is at most `max_dim`,
/// computes the 16x9 luma signature and JPEG-encodes the result.
///
/// * `bgra` — top-down BGRA pixels, `src_w * src_h * 4` bytes (row stride `src_w * 4`).
/// * `capture_bounds` — physical desktop rectangle the source pixels represent.
/// * `region` — optional `[x, y, w, h]` crop in the normalized `0..=1000` grid of the source.
///
/// The returned frame's `capture_bounds` describes the physical rectangle actually encoded
/// (i.e. the cropped region when `region` is set).
#[allow(clippy::too_many_arguments)]
pub fn encode_bgra_to_frame(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    capture_bounds: Rect,
    virtual_desktop: Rect,
    max_dim: u32,
    jpeg_quality: u8,
    region: Option<[f32; 4]>,
    capture_ms: u64,
) -> Result<ScreenFrame> {
    if src_w == 0 || src_h == 0 {
        bail!("empty capture ({src_w}x{src_h})");
    }
    let stride = (src_w as usize)
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("BGRA row stride overflow for {src_w}x{src_h}"))?;
    let needed = stride
        .checked_mul(src_h as usize)
        .ok_or_else(|| anyhow::anyhow!("BGRA buffer length overflow for {src_w}x{src_h}"))?;
    if bgra.len() < needed {
        bail!(
            "BGRA buffer too small: {} bytes for {src_w}x{src_h} (need {needed})",
            bgra.len()
        );
    }

    // ---- crop -------------------------------------------------------------------------------
    let (cx, cy, cw, ch) = match region {
        Some(r) => crop_rect(r, src_w, src_h)?,
        None => (0, 0, src_w, src_h),
    };
    let scale_x = capture_bounds.width.max(1) as f64 / src_w as f64;
    let scale_y = capture_bounds.height.max(1) as f64 / src_h as f64;
    let out_bounds = if region.is_some() {
        Rect::new(
            capture_bounds.x + (cx as f64 * scale_x).round() as i32,
            capture_bounds.y + (cy as f64 * scale_y).round() as i32,
            (cw as f64 * scale_x).round().max(1.0) as i32,
            (ch as f64 * scale_y).round().max(1.0) as i32,
        )
    } else {
        capture_bounds
    };

    // ---- downscale --------------------------------------------------------------------------
    let max_dim = max_dim.max(64);
    let longest = cw.max(ch);
    let (dw, dh) = if longest > max_dim {
        let s = max_dim as f64 / longest as f64;
        (
            ((cw as f64 * s).round() as u32).clamp(1, max_dim),
            ((ch as f64 * s).round() as u32).clamp(1, max_dim),
        )
    } else {
        (cw, ch)
    };
    if dw > u16::MAX as u32 || dh > u16::MAX as u32 {
        bail!("frame too large for JPEG: {dw}x{dh}");
    }

    let offset = cy as usize * stride + cx as usize * 4;
    let src_view = &bgra[offset..];
    let owned: Option<Vec<u8>> = if (dw, dh) != (cw, ch) {
        Some(downscale_bgra(src_view, cw, ch, stride, dw, dh))
    } else if (cw, ch) != (src_w, src_h) {
        Some(copy_rows(src_view, cw, ch, stride))
    } else {
        None
    };
    let pixels: &[u8] = owned.as_deref().unwrap_or(&bgra[..needed]);

    // ---- signature + JPEG -------------------------------------------------------------------
    let luma_signature = compute_luma_signature(pixels, dw, dh, true);
    let quality = jpeg_quality.clamp(1, 100);
    let mut jpeg_bytes = Vec::with_capacity((dw as usize * dh as usize) / 6 + 1024);
    let encoder = jpeg_encoder::Encoder::new(&mut jpeg_bytes, quality);
    encoder
        .encode(pixels, dw as u16, dh as u16, jpeg_encoder::ColorType::Bgra)
        .context("JPEG encoding failed")?;

    Ok(ScreenFrame {
        jpeg_bytes,
        image_width: dw,
        image_height: dh,
        capture_bounds: out_bounds,
        monitor_bounds: capture_bounds,
        display_epoch: 0,
        virtual_desktop,
        luma_signature,
        capture_ms,
    })
}

/// Converts a normalized `[x, y, w, h]` (0..=1000) region into a pixel crop `(x, y, w, h)`.
fn crop_rect(r: [f32; 4], src_w: u32, src_h: u32) -> Result<(u32, u32, u32, u32)> {
    if r.iter().any(|v| !v.is_finite()) {
        bail!("region contains non-finite values: {r:?}");
    }
    let x0 = r[0].clamp(0.0, 1000.0);
    let y0 = r[1].clamp(0.0, 1000.0);
    let x1 = (r[0] + r[2]).clamp(0.0, 1000.0);
    let y1 = (r[1] + r[3]).clamp(0.0, 1000.0);
    if x1 <= x0 || y1 <= y0 {
        bail!("region has zero area: {r:?}");
    }
    let px0 = ((x0 / 1000.0) * src_w as f32).floor() as u32;
    let py0 = ((y0 / 1000.0) * src_h as f32).floor() as u32;
    let px1 = (((x1 / 1000.0) * src_w as f32).ceil() as u32).min(src_w);
    let py1 = (((y1 / 1000.0) * src_h as f32).ceil() as u32).min(src_h);
    // Keep at least an 8x8 crop so the encoder and signature have something to work with.
    let w = px1.saturating_sub(px0).max(8).min(src_w);
    let h = py1.saturating_sub(py0).max(8).min(src_h);
    let px0 = px0.min(src_w - w);
    let py0 = py0.min(src_h - h);
    Ok((px0, py0, w, h))
}

fn copy_rows(src: &[u8], w: u32, h: u32, stride: usize) -> Vec<u8> {
    let row = w as usize * 4;
    let mut out = Vec::with_capacity(row * h as usize);
    for y in 0..h as usize {
        out.extend_from_slice(&src[y * stride..y * stride + row]);
    }
    out
}

/// Fast BGRA downscale. Uses fixed-point bilinear filtering for reductions up to 2x (e.g.
/// 1920x1080 -> 1280x720) and an integer box (area-average) filter for larger reductions so
/// small text does not alias. Output is tightly packed BGRA with opaque alpha.
fn downscale_bgra(src: &[u8], sw: u32, sh: u32, stride: usize, dw: u32, dh: u32) -> Vec<u8> {
    let (sw_us, sh_us, dw_us, dh_us) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let mut out = vec![0u8; dw_us * dh_us * 4];
    if sw_us <= dw_us * 2 && sh_us <= dh_us * 2 {
        // Bilinear, 8-bit fractional weights, pixel-centre aligned.
        let axis = |dst: usize, src_len: usize| -> Vec<(usize, usize, u32)> {
            let ratio = src_len as f64 / dst as f64;
            (0..dst)
                .map(|d| {
                    let s = ((d as f64 + 0.5) * ratio - 0.5).max(0.0);
                    let i0 = (s.floor() as usize).min(src_len - 1);
                    let i1 = (i0 + 1).min(src_len - 1);
                    let f = ((s - i0 as f64) * 256.0).round().clamp(0.0, 256.0) as u32;
                    (i0, i1, f)
                })
                .collect()
        };
        let xs = axis(dw_us, sw_us);
        let ys = axis(dh_us, sh_us);
        for (dy, &(y0, y1, fy)) in ys.iter().enumerate() {
            let r0 = &src[y0 * stride..y0 * stride + sw_us * 4];
            let r1 = &src[y1 * stride..y1 * stride + sw_us * 4];
            let out_row = &mut out[dy * dw_us * 4..(dy + 1) * dw_us * 4];
            let wy1 = fy;
            let wy0 = 256 - fy;
            for (dx, &(x0, x1, fx)) in xs.iter().enumerate() {
                let wx1 = fx;
                let wx0 = 256 - fx;
                let (a, b) = (x0 * 4, x1 * 4);
                let o = dx * 4;
                for c in 0..3 {
                    let top = r0[a + c] as u32 * wx0 + r0[b + c] as u32 * wx1;
                    let bot = r1[a + c] as u32 * wx0 + r1[b + c] as u32 * wx1;
                    out_row[o + c] = ((top * wy0 + bot * wy1 + 32768) >> 16) as u8;
                }
                out_row[o + 3] = 255;
            }
        }
    } else {
        // Box filter: average every source pixel whose footprint maps into the destination pixel.
        let spans = |dst: usize, src_len: usize| -> Vec<(usize, usize)> {
            (0..dst)
                .map(|d| {
                    let a = d * src_len / dst;
                    let b = (((d + 1) * src_len) / dst).max(a + 1).min(src_len);
                    (a, b)
                })
                .collect()
        };
        let xs = spans(dw_us, sw_us);
        let ys = spans(dh_us, sh_us);
        let mut acc = vec![0u32; dw_us * 3];
        for (dy, &(ya, yb)) in ys.iter().enumerate() {
            acc.iter_mut().for_each(|v| *v = 0);
            for y in ya..yb {
                let row = &src[y * stride..y * stride + sw_us * 4];
                for (dx, &(xa, xb)) in xs.iter().enumerate() {
                    let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
                    for px in row[xa * 4..xb * 4].as_chunks::<4>().0 {
                        b += px[0] as u32;
                        g += px[1] as u32;
                        r += px[2] as u32;
                    }
                    acc[dx * 3] += b;
                    acc[dx * 3 + 1] += g;
                    acc[dx * 3 + 2] += r;
                }
            }
            let out_row = &mut out[dy * dw_us * 4..(dy + 1) * dw_us * 4];
            for (dx, &(xa, xb)) in xs.iter().enumerate() {
                let n = ((xb - xa) * (yb - ya)) as u32;
                let half = n / 2;
                let o = dx * 4;
                out_row[o] = ((acc[dx * 3] + half) / n) as u8;
                out_row[o + 1] = ((acc[dx * 3 + 1] + half) / n) as u8;
                out_row[o + 2] = ((acc[dx * 3 + 2] + half) / n) as u8;
                out_row[o + 3] = 255;
            }
        }
    }
    out
}

// =============================================================================================
// Windows native capture
// =============================================================================================

#[cfg(windows)]
pub(crate) use native::*;

#[cfg(windows)]
mod native {
    use super::encode_bgra_to_frame;
    use crate::util::{hmonitor_from, hmonitor_to_isize};
    use anyhow::{anyhow, bail, Result};
    use skysurf_core::{MonitorInfo, Rect, ScreenFrame};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};
    use windows::core::Interface;
    use windows::Win32::Foundation::{BOOL, E_ACCESSDENIED, HMODULE, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
        DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
        DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
        DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_UNSUPPORTED,
        DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    };
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors,
        GdiFlush, GetDC, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, ReleaseDC,
        SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC, HMONITOR,
        MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetForegroundWindow, GetSystemMetrics, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    // ---- monitors ---------------------------------------------------------------------------

    /// Bounds of the whole virtual desktop (all monitors), in physical pixels.
    pub fn virtual_desktop() -> Rect {
        unsafe {
            let r = Rect::new(
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            );
            if r.width <= 0 || r.height <= 0 {
                Rect::new(0, 0, 1920, 1080)
            } else {
                r
            }
        }
    }

    pub fn monitor_handle_for_rect(r: Rect) -> isize {
        unsafe {
            let pt = POINT {
                x: r.x + r.width / 2,
                y: r.y + r.height / 2,
            };
            hmonitor_to_isize(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST))
        }
    }

    /// The monitor the user is working on: the foreground window's monitor, else the cursor's.
    pub fn active_monitor_handle() -> isize {
        unsafe {
            let fg = GetForegroundWindow();
            let hmon = if !fg.is_invalid() {
                MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
            } else {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY)
            };
            hmonitor_to_isize(hmon)
        }
    }

    unsafe extern "system" fn collect_monitors(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<isize>);
        list.push(hmonitor_to_isize(hmon));
        BOOL(1)
    }

    fn all_monitor_handles() -> Vec<isize> {
        let mut list: Vec<isize> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                HDC::default(),
                None,
                Some(collect_monitors),
                LPARAM(&mut list as *mut Vec<isize> as isize),
            );
        }
        list
    }

    fn rect_from(r: RECT) -> Rect {
        Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top)
    }

    /// Full monitor description (bounds, work area, DPI scale, primary flag) for `hmon`.
    pub fn monitor_info(hmon: isize) -> MonitorInfo {
        unsafe {
            let handle = hmonitor_from(hmon);
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if !GetMonitorInfoW(handle, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO)
                .as_bool()
            {
                return MonitorInfo::default();
            }
            let (mut dx, mut dy) = (96u32, 96u32);
            let dpi_scale = if GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok()
                && dx > 0
            {
                dx as f32 / 96.0
            } else {
                1.0
            };
            let len = mi
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(mi.szDevice.len());
            let raw = String::from_utf16_lossy(&mi.szDevice[..len]);
            let name = raw.trim_start_matches("\\\\.\\").to_string();
            let index = all_monitor_handles()
                .iter()
                .position(|&h| h == hmon)
                .unwrap_or(0);
            MonitorInfo {
                index,
                name: if name.is_empty() {
                    format!("DISPLAY{}", index + 1)
                } else {
                    name
                },
                bounds: rect_from(mi.monitorInfo.rcMonitor),
                work_area: rect_from(mi.monitorInfo.rcWork),
                dpi_scale,
                is_primary: mi.monitorInfo.dwFlags & 1 != 0, // MONITORINFOF_PRIMARY
            }
        }
    }

    // ---- GDI fallback -----------------------------------------------------------------------

    struct GdiCleanup {
        screen: HDC,
        mem: HDC,
        bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
        old: windows::Win32::Graphics::Gdi::HGDIOBJ,
    }

    impl Drop for GdiCleanup {
        fn drop(&mut self) {
            unsafe {
                if !self.old.is_invalid() {
                    SelectObject(self.mem, self.old);
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap);
                }
                if !self.mem.is_invalid() {
                    let _ = DeleteDC(self.mem);
                }
                if !self.screen.is_invalid() {
                    ReleaseDC(None, self.screen);
                }
            }
        }
    }

    /// Captures `bounds` (virtual-desktop physical pixels) with GDI `BitBlt` into top-down BGRA.
    ///
    /// `CAPTUREBLT` is deliberately not used: it is slower, makes the cursor flicker and would
    /// include layered windows (Skysurf's own HUD/overlay) in the screenshot.
    pub fn gdi_capture(bounds: Rect) -> Result<Vec<u8>> {
        let (w, h) = (bounds.width, bounds.height);
        if w <= 0 || h <= 0 {
            bail!("invalid GDI capture bounds {bounds:?}");
        }
        unsafe {
            let mut guard = GdiCleanup {
                screen: GetDC(None),
                mem: HDC::default(),
                bitmap: Default::default(),
                old: Default::default(),
            };
            if guard.screen.is_invalid() {
                bail!("GetDC(NULL) failed");
            }
            guard.mem = CreateCompatibleDC(guard.screen);
            if guard.mem.is_invalid() {
                bail!("CreateCompatibleDC failed");
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            guard.bitmap =
                CreateDIBSection(guard.screen, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            if bits.is_null() {
                bail!("CreateDIBSection returned no pixel buffer");
            }
            guard.old = SelectObject(guard.mem, guard.bitmap);
            BitBlt(
                guard.mem,
                0,
                0,
                w,
                h,
                guard.screen,
                bounds.x,
                bounds.y,
                SRCCOPY,
            )?;
            let _ = GdiFlush();
            let len = w as usize * h as usize * 4;
            let slice = std::slice::from_raw_parts(bits as *const u8, len);
            Ok(slice.to_vec())
        }
    }

    // ---- DXGI desktop duplication ----------------------------------------------------------

    struct DxgiDup {
        hmon: isize,
        context: ID3D11DeviceContext,
        device: ID3D11Device,
        dup: IDXGIOutputDuplication,
        staging: Option<ID3D11Texture2D>,
        width: u32,
        height: u32,
        last: Option<Vec<u8>>,
    }

    impl DxgiDup {
        /// Finds the adapter whose output drives `hmon` (critical on Optimus: the Intel iGPU owns
        /// the panel, the NVIDIA dGPU has no outputs and `DuplicateOutput` on it fails).
        fn create(hmon: isize) -> windows::core::Result<Self> {
            unsafe {
                let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
                let mut ai = 0u32;
                loop {
                    let adapter = match factory.EnumAdapters1(ai) {
                        Ok(a) => a,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(e) => return Err(e),
                    };
                    ai += 1;
                    let mut oi = 0u32;
                    while let Ok(output) = adapter.EnumOutputs(oi) {
                        oi += 1;
                        let desc = match output.GetDesc() {
                            Ok(d) => d,
                            Err(_) => continue,
                        };
                        if hmonitor_to_isize(desc.Monitor) != hmon
                            || !desc.AttachedToDesktop.as_bool()
                        {
                            continue;
                        }
                        if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                            && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
                        {
                            // Rotated panels need a pixel rotation pass; GDI handles them natively.
                            return Err(DXGI_ERROR_UNSUPPORTED.into());
                        }
                        let mut device: Option<ID3D11Device> = None;
                        let mut context: Option<ID3D11DeviceContext> = None;
                        D3D11CreateDevice(
                            &adapter,
                            D3D_DRIVER_TYPE_UNKNOWN,
                            HMODULE::default(),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            None,
                            D3D11_SDK_VERSION,
                            Some(&mut device),
                            None,
                            Some(&mut context),
                        )?;
                        let device = device
                            .ok_or_else(|| windows::core::Error::from(DXGI_ERROR_UNSUPPORTED))?;
                        let context = context
                            .ok_or_else(|| windows::core::Error::from(DXGI_ERROR_UNSUPPORTED))?;
                        let output1: IDXGIOutput1 = output.cast()?;
                        let dup = output1.DuplicateOutput(&device)?;
                        let r = desc.DesktopCoordinates;
                        tracing::debug!(adapter_index = ai - 1, "DXGI duplication created");
                        return Ok(Self {
                            hmon,
                            context,
                            device,
                            dup,
                            staging: None,
                            width: (r.right - r.left).max(0) as u32,
                            height: (r.bottom - r.top).max(0) as u32,
                            last: None,
                        });
                    }
                }
                Err(DXGI_ERROR_NOT_FOUND.into())
            }
        }

        /// Returns the current desktop image. Re-uses the cached frame when nothing changed.
        fn grab(&mut self) -> windows::core::Result<Vec<u8>> {
            for attempt in 0..3 {
                let timeout = if self.last.is_some() {
                    0
                } else {
                    60 + attempt * 40
                };
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource: Option<IDXGIResource> = None;
                let acquired =
                    unsafe { self.dup.AcquireNextFrame(timeout, &mut info, &mut resource) };
                match acquired {
                    Ok(()) => {}
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        if let Some(last) = &self.last {
                            return Ok(last.clone());
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                let result = self.copy_frame(&info, resource);
                unsafe {
                    let _ = self.dup.ReleaseFrame();
                }
                match result {
                    Ok(true) => return Ok(self.last.clone().unwrap_or_default()),
                    Ok(false) => continue, // pointer-only update and nothing cached yet
                    Err(e) => return Err(e),
                }
            }
            Err(DXGI_ERROR_WAIT_TIMEOUT.into())
        }

        /// Copies the acquired desktop texture into `self.last`. Returns `false` when the frame
        /// carried no desktop image (pointer-only update) and no cached image exists.
        fn copy_frame(
            &mut self,
            info: &DXGI_OUTDUPL_FRAME_INFO,
            resource: Option<IDXGIResource>,
        ) -> windows::core::Result<bool> {
            if info.LastPresentTime == 0 {
                return Ok(self.last.is_some());
            }
            let resource = match resource {
                Some(r) => r,
                None => return Ok(self.last.is_some()),
            };
            unsafe {
                let texture: ID3D11Texture2D = resource.cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                    return Err(DXGI_ERROR_UNSUPPORTED.into());
                }
                let need_new = match &self.staging {
                    Some(_) => desc.Width != self.width || desc.Height != self.height,
                    None => true,
                };
                if need_new {
                    let sdesc = D3D11_TEXTURE2D_DESC {
                        Width: desc.Width,
                        Height: desc.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: desc.Format,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut staging: Option<ID3D11Texture2D> = None;
                    self.device
                        .CreateTexture2D(&sdesc, None, Some(&mut staging))?;
                    self.staging = staging;
                    self.width = desc.Width;
                    self.height = desc.Height;
                }
                let staging = self
                    .staging
                    .as_ref()
                    .ok_or_else(|| windows::core::Error::from(DXGI_ERROR_UNSUPPORTED))?;
                self.context.CopyResource(staging, &texture);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let row = self.width as usize * 4;
                let pitch = mapped.RowPitch as usize;
                let h = self.height as usize;
                let mut buf = self.last.take().unwrap_or_default();
                buf.resize(row * h, 0);
                let base = mapped.pData as *const u8;
                for y in 0..h {
                    let src = std::slice::from_raw_parts(base.add(y * pitch), row);
                    buf[y * row..(y + 1) * row].copy_from_slice(src);
                }
                self.context.Unmap(staging, 0);
                self.last = Some(buf);
                Ok(true)
            }
        }
    }

    /// Stateful capture engine (lives on the dedicated capture thread: D3D/DXGI COM objects are
    /// not `Send`).
    struct CaptureEngine {
        dxgi: Option<DxgiDup>,
        force_gdi_env: bool,
        unsupported_monitors: HashSet<isize>,
        last_display_epoch: u64,
        dxgi_retry_after: Option<Instant>,
    }

    impl CaptureEngine {
        fn new() -> Self {
            Self {
                dxgi: None,
                force_gdi_env: std::env::var_os("SKYSURF_FORCE_GDI").is_some(),
                unsupported_monitors: HashSet::new(),
                last_display_epoch: 0,
                dxgi_retry_after: None,
            }
        }

        fn sync_display_epoch(&mut self, epoch: u64) {
            if epoch != self.last_display_epoch {
                self.last_display_epoch = epoch;
                self.unsupported_monitors.clear();
                self.dxgi = None;
            }
        }

        fn backoff(&mut self, hmon: isize, err: &windows::core::Error, during: &str) {
            let code = err.code();
            self.dxgi = None;
            if code == DXGI_ERROR_UNSUPPORTED {
                tracing::warn!(
                    "DXGI duplication unsupported on monitor {hmon} ({during}); using GDI for this monitor until display mode changes"
                );
                self.unsupported_monitors.insert(hmon);
            } else if code == DXGI_ERROR_ACCESS_LOST || code == DXGI_ERROR_INVALID_CALL {
                // Mode change / desktop switch: reconsider per-monitor rotation fallback too.
                self.unsupported_monitors.clear();
                tracing::debug!("DXGI access lost ({during}); will recreate duplication");
            } else {
                let secs = if code == E_ACCESSDENIED {
                    2 // UAC secure desktop / lock screen
                } else if code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
                    || code == DXGI_ERROR_SESSION_DISCONNECTED
                {
                    5 // too many duplicators / RDP session
                } else {
                    3
                };
                tracing::debug!("DXGI {during} failed: {err}; GDI fallback for {secs}s");
                self.dxgi_retry_after = Some(Instant::now() + Duration::from_secs(secs));
            }
        }

        fn try_dxgi(&mut self, hmon: isize, bounds: Rect) -> Option<(Vec<u8>, u32, u32)> {
            if self.force_gdi_env || self.unsupported_monitors.contains(&hmon) {
                return None;
            }
            if let Some(t) = self.dxgi_retry_after {
                if Instant::now() < t {
                    return None;
                }
                self.dxgi_retry_after = None;
            }
            if self.dxgi.as_ref().map(|d| d.hmon) != Some(hmon) {
                self.dxgi = None;
                match DxgiDup::create(hmon) {
                    Ok(d) => self.dxgi = Some(d),
                    Err(e) => {
                        self.backoff(hmon, &e, "create");
                        return None;
                    }
                }
            }
            let dup = self.dxgi.as_mut()?;
            match dup.grab() {
                Ok(buf) => {
                    let (w, h) = (dup.width, dup.height);
                    if w == 0 || h == 0 || buf.len() < w as usize * h as usize * 4 {
                        return None;
                    }
                    if w as i32 != bounds.width || h as i32 != bounds.height {
                        tracing::trace!("DXGI frame {w}x{h} differs from monitor {bounds:?}");
                    }
                    Some((buf, w, h))
                }
                Err(e) => {
                    self.backoff(hmon, &e, "acquire");
                    None
                }
            }
        }

        fn capture(
            &mut self,
            hmon: isize,
            bounds: Rect,
            force_gdi: bool,
        ) -> Result<(Vec<u8>, u32, u32)> {
            if !force_gdi {
                if let Some(frame) = self.try_dxgi(hmon, bounds) {
                    return Ok(frame);
                }
            }
            let buf = gdi_capture(bounds)?;
            Ok((buf, bounds.width as u32, bounds.height as u32))
        }

        fn release_gpu(&mut self) {
            if self.dxgi.take().is_some() {
                tracing::trace!("released idle DXGI duplication");
            }
        }
    }

    // ---- capture worker thread -------------------------------------------------------------

    #[derive(Debug, Clone, Copy)]
    pub struct CaptureParams {
        pub hmon: isize,
        pub monitor_bounds: Rect,
        pub display_epoch: u64,
        pub max_dim: u32,
        pub jpeg_quality: u8,
        pub region: Option<[f32; 4]>,
    }

    struct CaptureRequest {
        params: CaptureParams,
        reply: tokio::sync::oneshot::Sender<Result<ScreenFrame>>,
    }

    /// Dedicated, lazily-started capture thread. Blocks on its queue when idle (0% CPU) and
    /// releases the DXGI duplication + staging texture after 20 s without requests.
    pub struct CaptureWorker {
        tx: parking_lot::Mutex<Option<mpsc::Sender<CaptureRequest>>>,
        own_ui_excluded: Arc<AtomicBool>,
        own_ui_visible: Arc<AtomicBool>,
        display_epoch: Arc<AtomicU64>,
    }

    impl CaptureWorker {
        pub fn new(own_ui_visible: Arc<AtomicBool>) -> Self {
            Self {
                tx: parking_lot::Mutex::new(None),
                own_ui_excluded: Arc::new(AtomicBool::new(true)),
                own_ui_visible,
                display_epoch: Arc::new(AtomicU64::new(0)),
            }
        }

        fn sender(&self) -> Result<mpsc::Sender<CaptureRequest>> {
            let mut guard = self.tx.lock();
            if let Some(tx) = guard.as_ref() {
                return Ok(tx.clone());
            }
            let (tx, rx) = mpsc::channel::<CaptureRequest>();
            let excluded = self.own_ui_excluded.clone();
            let visible = self.own_ui_visible.clone();
            let display_epoch = self.display_epoch.clone();
            std::thread::Builder::new()
                .name("skysurf-capture".into())
                .spawn(move || capture_thread(rx, excluded, visible, display_epoch))
                .map_err(|e| anyhow!("failed to spawn capture thread: {e}"))?;
            *guard = Some(tx.clone());
            Ok(tx)
        }

        pub async fn capture(&self, params: CaptureParams) -> Result<ScreenFrame> {
            let (reply, reply_rx) = tokio::sync::oneshot::channel();
            let tx = self.sender()?;
            if tx.send(CaptureRequest { params, reply }).is_err() {
                // Thread died (should never happen); reset so the next call respawns it.
                *self.tx.lock() = None;
                bail!("capture thread is not running");
            }
            match tokio::time::timeout(Duration::from_secs(5), reply_rx).await {
                Ok(Ok(res)) => res,
                Ok(Err(_)) => bail!("capture thread dropped the request"),
                Err(_) => bail!("screen capture timed out"),
            }
        }

        /// Whether Skysurf's layered windows are truly excluded from DXGI capture
        /// (`WDA_EXCLUDEFROMCAPTURE`). When not, captures use GDI while our UI is visible
        /// (GDI without `CAPTUREBLT` never sees layered windows).
        pub fn set_own_ui_excluded(&self, excluded: bool) {
            self.own_ui_excluded.store(excluded, Ordering::Release);
        }

        /// Returns the current display layout epoch (incremented on WM_DISPLAYCHANGE /
        /// WM_SETTINGCHANGE / WM_DPICHANGED).
        pub fn current_display_epoch(&self) -> u64 {
            self.display_epoch.load(Ordering::Acquire)
        }

        /// Notifies the worker of a display mode / rotation change so per-monitor DXGI
        /// fallback can be re-evaluated and in-flight captures with stale geometry are rejected.
        pub fn notify_display_change(&self) {
            self.display_epoch.fetch_add(1, Ordering::Release);
        }
    }

    fn capture_thread(
        rx: mpsc::Receiver<CaptureRequest>,
        own_ui_excluded: Arc<AtomicBool>,
        own_ui_visible: Arc<AtomicBool>,
        display_epoch: Arc<AtomicU64>,
    ) {
        let mut engine = CaptureEngine::new();
        loop {
            let CaptureRequest { params: req, reply } =
                match rx.recv_timeout(Duration::from_secs(20)) {
                    Ok(r) => r,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        engine.release_gpu();
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
            if reply.is_closed() {
                continue;
            }
            let live_epoch = display_epoch.load(Ordering::Acquire);
            engine.sync_display_epoch(live_epoch);
            if live_epoch != req.display_epoch {
                let _ = reply.send(Err(anyhow!(
                    "display layout changed before screenshot acquisition"
                )));
                continue;
            }
            let started = Instant::now();
            // Re-read visibility immediately before acquisition so a newly shown HUD
            // switches to GDI when WDA_EXCLUDEFROMCAPTURE is unavailable.
            let force_gdi =
                !own_ui_excluded.load(Ordering::Acquire) && own_ui_visible.load(Ordering::Acquire);
            let captured = engine.capture(req.hmon, req.monitor_bounds, force_gdi);
            if reply.is_closed() {
                continue;
            }
            if display_epoch.load(Ordering::Acquire) != req.display_epoch {
                let _ = reply.send(Err(anyhow!(
                    "display layout changed during screenshot acquisition"
                )));
                continue;
            }
            let result = captured
                .and_then(|(buf, w, h)| {
                    let ms = started.elapsed().as_millis() as u64;
                    encode_bgra_to_frame(
                        &buf,
                        w,
                        h,
                        req.monitor_bounds,
                        virtual_desktop(),
                        req.max_dim,
                        req.jpeg_quality,
                        req.region,
                        ms,
                    )
                })
                .map(|mut frame| {
                    frame.capture_ms = started.elapsed().as_millis() as u64;
                    frame.display_epoch = req.display_epoch;
                    frame
                });
            let _ = reply.send(result);
        }
    }
}

// =============================================================================================
// Tests (pure Rust; run on Linux)
// =============================================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                v.push((x * 255 / w.max(1)) as u8); // B
                v.push((y * 255 / h.max(1)) as u8); // G
                v.push(128); // R
                v.push(255);
            }
        }
        v
    }

    #[test]
    fn downscales_1080p_to_720p_and_encodes_jpeg() {
        let (w, h) = (1920, 1080);
        let px = gradient(w, h);
        let bounds = Rect::new(0, 0, 1920, 1080);
        let frame = encode_bgra_to_frame(&px, w, h, bounds, bounds, 1280, 72, None, 3).unwrap();
        assert_eq!((frame.image_width, frame.image_height), (1280, 720));
        assert_eq!(&frame.jpeg_bytes[..2], &[0xFF, 0xD8]);
        assert_eq!(
            &frame.jpeg_bytes[frame.jpeg_bytes.len() - 2..],
            &[0xFF, 0xD9]
        );
        assert_eq!(frame.luma_signature.len(), skysurf_core::SIGNATURE_LEN);
        assert_eq!(frame.capture_bounds, bounds);
        assert_eq!(frame.capture_ms, 3);
        // Gradient must survive: left column darker (in blue) than right → luma differs.
        assert_ne!(frame.luma_signature[0], frame.luma_signature[15]);
    }

    #[test]
    fn no_scaling_when_within_max_dim() {
        let px = gradient(320, 200);
        let b = Rect::new(100, 50, 320, 200);
        let frame = encode_bgra_to_frame(&px, 320, 200, b, b, 1280, 80, None, 0).unwrap();
        assert_eq!((frame.image_width, frame.image_height), (320, 200));
        assert_eq!(frame.capture_bounds, b);
    }

    #[test]
    fn crops_normalized_region_and_maps_bounds() {
        let px = gradient(2000, 1000);
        let mon = Rect::new(-2000, 0, 2000, 1000);
        let vd = Rect::new(-2000, 0, 4000, 1000);
        let frame = encode_bgra_to_frame(
            &px,
            2000,
            1000,
            mon,
            vd,
            4096,
            70,
            Some([500.0, 250.0, 250.0, 500.0]),
            1,
        )
        .unwrap();
        assert_eq!((frame.image_width, frame.image_height), (500, 500));
        assert_eq!(frame.capture_bounds, Rect::new(-1000, 250, 500, 500));
        assert_eq!(frame.virtual_desktop, vd);
    }

    #[test]
    fn large_reduction_uses_box_filter() {
        // Alternating black/white columns: a box filter must average to mid-grey.
        let (w, h) = (1600u32, 800u32);
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let v = if x % 2 == 0 { 0 } else { 255 };
                let i = ((y * w + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let out = downscale_bgra(&px, w, h, w as usize * 4, 400, 200);
        assert_eq!(out.len(), 400 * 200 * 4);
        for p in out.as_chunks::<4>().0.iter().take(1000) {
            assert!((p[0] as i32 - 128).abs() <= 2, "got {}", p[0]);
            assert_eq!(p[3], 255);
        }
    }

    #[test]
    fn rejects_bad_input() {
        let b = Rect::new(0, 0, 10, 10);
        assert!(encode_bgra_to_frame(&[0u8; 12], 10, 10, b, b, 1280, 70, None, 0).is_err());
        let px = gradient(10, 10);
        assert!(
            encode_bgra_to_frame(&px, 10, 10, b, b, 1280, 70, Some([10.0, 10.0, 0.0, 5.0]), 0)
                .is_err()
        );
    }
}
