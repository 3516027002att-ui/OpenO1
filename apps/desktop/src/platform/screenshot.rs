//! Local screen capture for the Rune-independent `platform` layer.
//!
//! Captures the desktop through Win32 GDI (`BitBlt` + `GetDIBits`) and encodes
//! the frame as an RGBA8 PNG. This module contains no Rune types, UI, HTTP, or
//! artifact upload logic: it returns plain Rust data, and the caller is
//! responsible for presenting an explicit user action before capturing and for
//! uploading the resulting PNG through the artifact API.
//!
//! # DPI
//!
//! All sizes and coordinates are **physical pixels**. The process is expected
//! to be per-monitor DPI aware (for example `PerMonitorV2` in the application
//! manifest). If it is not, Windows DPI-virtualizes `GetSystemMetrics` and
//! `BitBlt` for the process, so captures on scaled displays come back at the
//! logical size (scaled/blurry) rather than native resolution.
//!
//! # What is captured
//!
//! The capture includes every visible window on the target display(s),
//! **including the OpenO1 window itself**, as well as layered windows
//! (`CAPTUREBLT`). The mouse cursor is not included, and hardware-protected
//! content may appear black.
//!
//! # Performance
//!
//! Capture and PNG encoding are synchronous and CPU-bound: a 4K frame is a
//! ~33 MiB BGRA buffer that is converted to RGBA in place and then encoded
//! with `png`'s fast fdeflate compressor. Call these functions from a
//! background thread rather than the UI thread.

use std::fmt;

/// A captured screen frame encoded as PNG.
#[derive(Debug, Clone)]
pub struct ScreenCapture {
    /// Complete PNG file bytes: 8-bit RGBA (`ColorType::Rgba`), opaque alpha.
    pub png: Vec<u8>,
    /// Width of the captured region in physical pixels.
    pub width: u32,
    /// Height of the captured region in physical pixels.
    pub height: u32,
    /// Unix epoch timestamp in milliseconds, taken when the framebuffer was read.
    pub captured_at_ms: u64,
}

/// Errors produced by screen capture.
#[derive(Debug)]
pub enum CaptureError {
    /// No usable display surface (for example, a headless session).
    NoDisplay,
    /// A Win32 GDI call failed; `step` names the call and `code` is `GetLastError`.
    GdiFailed { step: &'static str, code: u32 },
    /// PNG encoding failed.
    Encode(String),
    /// The platform does not implement screen capture.
    Unsupported(&'static str),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDisplay => f.write_str("no display is available for screen capture"),
            Self::GdiFailed { step, code } => {
                write!(
                    f,
                    "GDI screen capture failed at {step} (Win32 error {code})"
                )
            }
            Self::Encode(message) => write!(f, "PNG encoding failed: {message}"),
            Self::Unsupported(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Captures the **primary** monitor at full physical pixel resolution.
///
/// The frame contains every visible window, including this application's own
/// window. See the module docs for DPI, alpha, and threading expectations.
pub fn capture_primary_screen() -> Result<ScreenCapture, CaptureError> {
    imp::capture_primary_screen()
}

/// Captures the entire virtual desktop spanning all monitors.
///
/// Only use this when capturing every monitor is explicitly requested;
/// [`capture_primary_screen`] is the default. See the module docs for DPI,
/// alpha, and threading expectations.
pub fn capture_virtual_desktop() -> Result<ScreenCapture, CaptureError> {
    imp::capture_virtual_desktop()
}

/// Captures a rectangular region of the desktop.
///
/// `x`, `y`, `width`, and `height` are physical pixels in virtual-screen
/// coordinates: the primary monitor's top-left corner is `(0, 0)`, and monitors
/// left of or above the primary use negative coordinates. The rectangle is
/// clamped to the bounds of the virtual desktop, so the returned `width` and
/// `height` may be smaller than requested. An empty rectangle, or one that lies
/// completely outside the desktop, returns
/// `CaptureError::GdiFailed` with `ERROR_INVALID_PARAMETER` instead of capturing
/// garbage.
///
/// The frame contains every visible window, including this application's own
/// window. See the module docs for DPI, alpha, and threading expectations.
pub fn capture_region(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<ScreenCapture, CaptureError> {
    imp::capture_region(x, y, width, height)
}

/// Returns the primary monitor's size in physical pixels.
pub fn primary_screen_size() -> Result<(u32, u32), CaptureError> {
    imp::primary_screen_size()
}

#[cfg(windows)]
mod imp {
    use std::mem::size_of;
    use std::ptr;
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, GetLastError};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
        CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HBITMAP, HDC,
        HGDIOBJ, RGBQUAD, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    use super::{CaptureError, ScreenCapture};

    pub(super) fn capture_primary_screen() -> Result<ScreenCapture, CaptureError> {
        let (width, height) = primary_screen_size()?;
        // The primary monitor's top-left corner is always (0, 0) in screen coordinates.
        let bgra = capture_bgra(0, 0, width, height)?;
        finish_capture(bgra, width, height)
    }

    pub(super) fn capture_virtual_desktop() -> Result<ScreenCapture, CaptureError> {
        let (x, y, width, height) = virtual_screen_bounds()?;
        let bgra = capture_bgra(x, y, width, height)?;
        finish_capture(bgra, width, height)
    }

    pub(super) fn capture_region(
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Result<ScreenCapture, CaptureError> {
        if width == 0 || height == 0 {
            return Err(invalid_region("capture_region"));
        }
        let (screen_x, screen_y, screen_width, screen_height) = virtual_screen_bounds()?;

        // Intersect in i64 so extreme caller coordinates cannot overflow.
        let screen_left = i64::from(screen_x);
        let screen_top = i64::from(screen_y);
        let screen_right = screen_left + i64::from(screen_width);
        let screen_bottom = screen_top + i64::from(screen_height);
        let left = i64::from(x).max(screen_left);
        let top = i64::from(y).max(screen_top);
        let right = (i64::from(x) + i64::from(width)).min(screen_right);
        let bottom = (i64::from(y) + i64::from(height)).min(screen_bottom);
        if right <= left || bottom <= top {
            return Err(invalid_region("capture_region_out_of_bounds"));
        }
        let clamped_x = i32::try_from(left).map_err(|_| invalid_region("capture_region"))?;
        let clamped_y = i32::try_from(top).map_err(|_| invalid_region("capture_region"))?;
        let clamped_width =
            u32::try_from(right - left).map_err(|_| invalid_region("capture_region"))?;
        let clamped_height =
            u32::try_from(bottom - top).map_err(|_| invalid_region("capture_region"))?;

        let bgra = capture_bgra(clamped_x, clamped_y, clamped_width, clamped_height)?;
        finish_capture(bgra, clamped_width, clamped_height)
    }

    pub(super) fn primary_screen_size() -> Result<(u32, u32), CaptureError> {
        // SAFETY: `GetSystemMetrics` is a side-effect-free query and both indices are valid.
        let (width, height) =
            unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        if width <= 0 || height <= 0 {
            return Err(CaptureError::NoDisplay);
        }
        Ok((width as u32, height as u32))
    }

    fn virtual_screen_bounds() -> Result<(i32, i32, u32, u32), CaptureError> {
        // SAFETY: `GetSystemMetrics` is a side-effect-free query and all indices are valid.
        let (x, y, width, height) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        if width <= 0 || height <= 0 {
            return Err(CaptureError::NoDisplay);
        }
        Ok((x, y, width as u32, height as u32))
    }

    /// Copies a rectangle of the screen into a top-down 32-bit BGRA buffer.
    fn capture_bgra(
        src_x: i32,
        src_y: i32,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, CaptureError> {
        if width == 0 || height == 0 {
            return Err(invalid_region("capture_bounds"));
        }
        let w = i32::try_from(width).map_err(|_| invalid_region("capture_width"))?;
        let h = i32::try_from(height).map_err(|_| invalid_region("capture_height"))?;
        let byte_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| invalid_region("capture_size"))?;

        let screen_dc = {
            // SAFETY: `GetDC(NULL)` requests the DC for the entire screen; null means failure.
            let raw = unsafe { GetDC(ptr::null_mut()) };
            if raw.is_null() {
                return Err(gdi_failed("GetDC"));
            }
            ScreenDc(raw)
        };
        let memory_dc = {
            // SAFETY: `screen_dc` holds a live screen DC.
            let raw = unsafe { CreateCompatibleDC(screen_dc.0) };
            if raw.is_null() {
                return Err(gdi_failed("CreateCompatibleDC"));
            }
            MemoryDc(raw)
        };
        let bitmap = {
            // SAFETY: `screen_dc` is live and `w`/`h` are positive and fit in `i32`.
            let raw = unsafe { CreateCompatibleBitmap(screen_dc.0, w, h) };
            if raw.is_null() {
                return Err(gdi_failed("CreateCompatibleBitmap"));
            }
            Bitmap(raw)
        };

        {
            let _selection = Selection::select(memory_dc.0, bitmap.0)?;
            // SAFETY: both DCs are live and the selected bitmap matches `w` x `h`;
            // `SRCCOPY | CAPTUREBLT` copies pixels including layered windows.
            let copied = unsafe {
                BitBlt(
                    memory_dc.0,
                    0,
                    0,
                    w,
                    h,
                    screen_dc.0,
                    src_x,
                    src_y,
                    SRCCOPY | CAPTUREBLT,
                )
            };
            if copied == 0 {
                return Err(gdi_failed("BitBlt"));
            }
            // `_selection` drops here, restoring the memory DC's previous object.
        }

        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // Negative height requests a top-down DIB (row 0 is the top).
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD {
                rgbBlue: 0,
                rgbGreen: 0,
                rgbRed: 0,
                rgbReserved: 0,
            }],
        };

        let mut pixels = vec![0u8; byte_len];
        // SAFETY: the bitmap is no longer selected into any DC, `pixels` holds
        // `w * h * 4` bytes, and `info` describes a 32-bit top-down BI_RGB DIB.
        let lines = unsafe {
            GetDIBits(
                memory_dc.0,
                bitmap.0,
                0,
                height,
                pixels.as_mut_ptr().cast(),
                &mut info,
                DIB_RGB_COLORS,
            )
        };
        if lines != h {
            return Err(gdi_failed("GetDIBits"));
        }

        // Guards drop in reverse declaration order: bitmap, memory DC, screen DC.
        Ok(pixels)
    }

    fn finish_capture(
        bgra: Vec<u8>,
        width: u32,
        height: u32,
    ) -> Result<ScreenCapture, CaptureError> {
        let captured_at_ms = unix_time_ms();
        let mut rgba = bgra;
        // GDI screen DCs leave the high byte undefined (typically zero), so force
        // opaque alpha while swapping BGRA to RGBA in place to avoid a second buffer.
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            pixel[3] = 0xff;
        }
        let png = encode_png(width, height, &rgba)?;
        Ok(ScreenCapture {
            png,
            width,
            height,
            captured_at_ms,
        })
    }

    fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, CaptureError> {
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            // `Fast` selects fdeflate, which keeps 4K capture latency low while
            // still compressing UI content well.
            encoder.set_compression(png::Compression::Fast);
            let mut writer = encoder.write_header().map_err(encode_failed)?;
            writer.write_image_data(rgba).map_err(encode_failed)?;
            writer.finish().map_err(encode_failed)?;
        }
        Ok(png)
    }

    fn encode_failed(error: png::EncodingError) -> CaptureError {
        CaptureError::Encode(error.to_string())
    }

    fn unix_time_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            })
    }

    fn gdi_failed(step: &'static str) -> CaptureError {
        // SAFETY: `GetLastError` reads the calling thread's last-error code and has no preconditions.
        let code = unsafe { GetLastError() };
        CaptureError::GdiFailed { step, code }
    }

    fn invalid_region(step: &'static str) -> CaptureError {
        CaptureError::GdiFailed {
            step,
            code: ERROR_INVALID_PARAMETER,
        }
    }

    /// Owns a screen DC from `GetDC(NULL)` and releases it via `ReleaseDC`.
    struct ScreenDc(HDC);

    impl Drop for ScreenDc {
        fn drop(&mut self) {
            // SAFETY: the handle came from `GetDC(NULL)` and is released exactly once.
            unsafe {
                ReleaseDC(ptr::null_mut(), self.0);
            }
        }
    }

    /// Owns a memory DC from `CreateCompatibleDC`.
    struct MemoryDc(HDC);

    impl Drop for MemoryDc {
        fn drop(&mut self) {
            // SAFETY: the handle came from `CreateCompatibleDC` and is deleted exactly once.
            unsafe {
                DeleteDC(self.0);
            }
        }
    }

    /// Owns a bitmap from `CreateCompatibleBitmap`.
    struct Bitmap(HBITMAP);

    impl Drop for Bitmap {
        fn drop(&mut self) {
            // SAFETY: the handle came from `CreateCompatibleBitmap` and is deleted exactly once,
            // after any `Selection` guard for it has restored the DC's previous object.
            unsafe {
                DeleteObject(self.0);
            }
        }
    }

    /// Restores the GDI object that was selected into a DC before this guard existed.
    struct Selection {
        dc: HDC,
        previous: HGDIOBJ,
    }

    impl Selection {
        fn select(dc: HDC, object: HGDIOBJ) -> Result<Self, CaptureError> {
            // SAFETY: `dc` and `object` are live GDI handles owned by the caller.
            let previous = unsafe { SelectObject(dc, object) };
            if previous.is_null() {
                return Err(gdi_failed("SelectObject"));
            }
            Ok(Self { dc, previous })
        }
    }

    impl Drop for Selection {
        fn drop(&mut self) {
            // SAFETY: reinstates the object returned by the original `SelectObject` call.
            unsafe {
                SelectObject(self.dc, self.previous);
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{CaptureError, ScreenCapture};

    const UNSUPPORTED: &str = "screen capture is only implemented on Windows";

    pub(super) fn capture_primary_screen() -> Result<ScreenCapture, CaptureError> {
        Err(CaptureError::Unsupported(UNSUPPORTED))
    }

    pub(super) fn capture_virtual_desktop() -> Result<ScreenCapture, CaptureError> {
        Err(CaptureError::Unsupported(UNSUPPORTED))
    }

    pub(super) fn capture_region(
        _x: i32,
        _y: i32,
        _width: u32,
        _height: u32,
    ) -> Result<ScreenCapture, CaptureError> {
        Err(CaptureError::Unsupported(UNSUPPORTED))
    }

    pub(super) fn primary_screen_size() -> Result<(u32, u32), CaptureError> {
        Err(CaptureError::Unsupported(UNSUPPORTED))
    }
}
