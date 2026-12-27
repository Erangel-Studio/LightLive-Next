//! macOS screen & window capture backend using direct CoreGraphics / CoreFoundation FFI
//! (zero extra heavy crates) with ScreenCaptureKit-compatible `MacGlobalPt` geometry.

use std::ffi::{c_char, c_void, CStr};
use std::sync::Mutex;

use async_trait::async_trait;
use ll_proto::ports::CaptureSourceInfo;
use ll_proto::{
    DisplayBounds, DisplayCoordSpace, ErrorCode, LlError, QualityPresetId, ShareSourceKind,
};

use crate::backend::{
    fit_source_dimensions_to_preset, CaptureEvent, CaptureEventCallback, CaptureOsBackend,
    CapturedRawFrame, FrameCallback, RawFrameFormat,
};

const MAX_ACTIVE_DISPLAYS: usize = 32;
const K_CG_ERROR_SUCCESS: i32 = 0;
const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const K_CG_NULL_WINDOW_ID: u32 = 0;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayPixelsWide(display: u32) -> usize;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
    fn CGDisplayModeRelease(mode: *mut c_void);
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *mut c_void;
    fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> bool;

    static kCGWindowNumber: *const c_void;
    static kCGWindowLayer: *const c_void;
    static kCGWindowOwnerName: *const c_void;
    static kCGWindowName: *const c_void;
    static kCGWindowBounds: *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayGetCount(the_array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
    fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> bool;
    fn CFStringGetCString(
        the_string: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;
    fn CFRelease(cf: *const c_void);
}

/// Computes `scale_factor_pct` (e.g. `200` for Retina 2x) from physical pixel width
/// and `CGDisplayBounds` logical point width.
pub fn compute_scale_factor_pct(pixel_width: usize, logical_width_pt: f64) -> u16 {
    if pixel_width == 0 || !logical_width_pt.is_finite() || logical_width_pt <= 0.0 {
        return 100;
    }
    let pct = ((pixel_width as f64 / logical_width_pt) * 100.0).round();
    if !pct.is_finite() || pct < 50.0 {
        100
    } else {
        (pct as u16).clamp(50, 400)
    }
}

fn cg_rect_to_display_bounds(rect: CGRect) -> DisplayBounds {
    DisplayBounds {
        x: rect.origin.x.round() as i32,
        y: rect.origin.y.round() as i32,
        width: rect.size.width.round().max(0.0) as i32,
        height: rect.size.height.round().max(0.0) as i32,
        coord_space: DisplayCoordSpace::MacGlobalPt,
    }
}

/// A window's CoreGraphics bounds are logical points, just like display bounds.
/// Use the display with the greatest visible intersection as its backing-scale
/// estimate; ties prefer the primary display. Keep the point-space geometry for
/// input mapping and only apply the scale when sizing the captured frame.
fn window_scale_factor_pct(window: DisplayBounds, displays: &[CaptureSourceInfo]) -> u16 {
    let overlap = |display: DisplayBounds| {
        let x1 = i64::from(window.x).max(i64::from(display.x));
        let y1 = i64::from(window.y).max(i64::from(display.y));
        let x2 = (i64::from(window.x) + i64::from(window.width))
            .min(i64::from(display.x) + i64::from(display.width));
        let y2 = (i64::from(window.y) + i64::from(window.height))
            .min(i64::from(display.y) + i64::from(display.height));
        (x2 - x1).max(0) * (y2 - y1).max(0)
    };
    displays
        .iter()
        .filter(|display| {
            display.kind == ShareSourceKind::Display
                && display.bounds.coord_space == DisplayCoordSpace::MacGlobalPt
                && (50..=400).contains(&display.scale_factor_pct)
        })
        .map(|display| (overlap(display.bounds), display))
        .filter(|(area, _)| *area > 0)
        .max_by_key(|(area, display)| (*area, display.is_primary))
        .map_or(100, |(_, display)| display.scale_factor_pct)
}

fn read_cf_string(cf_str: *const c_void) -> Option<String> {
    if cf_str.is_null() {
        return None;
    }
    let mut buf = [0u8; 512];
    // SAFETY: `cf_str` is a valid CFStringRef from CoreGraphics window dictionary,
    // and `buf` is a writable stack buffer of length 512.
    let ok = unsafe {
        CFStringGetCString(
            cf_str,
            buf.as_mut_ptr().cast::<c_char>(),
            buf.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if !ok {
        return None;
    }
    // SAFETY: CFStringGetCString null-terminates `buf` when returning true.
    let cstr = unsafe { CStr::from_ptr(buf.as_ptr().cast::<c_char>()) };
    Some(cstr.to_string_lossy().into_owned())
}

fn read_cf_i64(cf_num: *const c_void) -> Option<i64> {
    if cf_num.is_null() {
        return None;
    }
    let mut val: i64 = 0;
    // SAFETY: `cf_num` is a valid CFNumberRef and `val` matches kCFNumberSInt64Type.
    let ok = unsafe {
        CFNumberGetValue(
            cf_num,
            K_CF_NUMBER_SINT64_TYPE,
            std::ptr::addr_of_mut!(val).cast::<c_void>(),
        )
    };
    ok.then_some(val)
}

struct SckContext {
    source_id: String,
    on_frame: FrameCallback,
    on_event: CaptureEventCallback,
}

extern "C" {
    fn ll_sck_start(
        source_id: u32,
        window: bool,
        width: u32,
        height: u32,
        fps: u32,
        ctx: *mut c_void,
        frame: extern "C" fn(*mut c_void, *const u8, u32, u32, usize, u64),
        closed: extern "C" fn(*mut c_void),
    ) -> *mut c_void;
    fn ll_sck_stop(handle: *mut c_void);
}

// Copy tightly packed ScreenCaptureKit buffers in one bulk operation. Keep
// the existing row-wise path for padded IOSurfaces so no padding escapes.
fn copy_bgra_rows(src: &[u8], row: usize, height: usize, stride: usize) -> Vec<u8> {
    if row == stride {
        return src[..row * height].to_vec();
    }
    let mut tight = Vec::with_capacity(row * height);
    for y in 0..height {
        tight.extend_from_slice(&src[y * stride..y * stride + row]);
    }
    tight
}

extern "C" fn sck_frame(
    ctx: *mut c_void,
    data: *const u8,
    width: u32,
    height: u32,
    stride: usize,
    timestamp_us: u64,
) {
    // Native callback pointer is valid only while SCStream owns its locked CVPixelBuffer.
    // Copy to tight rows before returning; never unwind into ObjC.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if ctx.is_null()
            || data.is_null()
            || width < 2
            || height < 2
            || width > 8192
            || height > 8192
        {
            return;
        }
        let row = width as usize * 4;
        if stride < row || stride > 32768 {
            return;
        }
        let src = unsafe { std::slice::from_raw_parts(data, stride * height as usize) };
        let tight = copy_bgra_rows(src, row, height as usize, stride);
        let context = unsafe { &*ctx.cast::<SckContext>() };
        (context.on_frame)(CapturedRawFrame {
            width,
            height,
            timestamp_us,
            format: RawFrameFormat::Bgra,
            i420_or_bgra: tight,
        });
    }));
}

extern "C" fn sck_closed(ctx: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if ctx.is_null() {
            return;
        }
        let context = unsafe { &*ctx.cast::<SckContext>() };
        (context.on_event)(CaptureEvent::SourceClosed {
            source_id: context.source_id.clone(),
        });
    }));
}

struct ActiveCaptureLoop {
    // ObjC retained handle. ll_sck_stop synchronizes with callbacks and clears the raw
    // context before returning; the Box must survive until then.
    native: usize,
    _context: Box<SckContext>,
}
impl Drop for ActiveCaptureLoop {
    fn drop(&mut self) {
        unsafe { ll_sck_stop(self.native as *mut c_void) };
    }
}

/// Native macOS capture backend backed by CoreGraphics display/window enumeration
/// and a cancellable frame capture loop.
pub struct MacSckBackend {
    active: Mutex<Option<ActiveCaptureLoop>>,
}

impl MacSckBackend {
    pub fn new() -> Self {
        Self {
            active: Mutex::new(None),
        }
    }

    /// Requests macOS Screen Recording permission from the system (triggers OS prompt once).
    pub fn request_screen_capture_access() -> bool {
        // SAFETY: Pure CoreGraphics C function with no pointer arguments.
        unsafe { CGRequestScreenCaptureAccess() }
    }

    /// Synchronously enumerates active macOS displays using `CGGetActiveDisplayList`,
    /// `CGDisplayBounds` (`MacGlobalPt`), and `CGDisplayPixelsWide` / `CGDisplayModeGetPixelWidth`.
    pub fn enumerate_active_displays() -> Result<Vec<CaptureSourceInfo>, LlError> {
        let mut display_ids = [0u32; MAX_ACTIVE_DISPLAYS];
        let mut count: u32 = 0;

        // SAFETY: `display_ids` has capacity `MAX_ACTIVE_DISPLAYS` and `count` is valid.
        let status = unsafe {
            CGGetActiveDisplayList(
                MAX_ACTIVE_DISPLAYS as u32,
                display_ids.as_mut_ptr(),
                std::ptr::addr_of_mut!(count),
            )
        };

        if status != K_CG_ERROR_SUCCESS {
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                format!("CGGetActiveDisplayList failed with CGError({status})"),
            ));
        }

        // SAFETY: Pure CoreGraphics C function with no pointer arguments.
        let main_id = unsafe { CGMainDisplayID() };
        let valid_count = (count as usize).min(MAX_ACTIVE_DISPLAYS);
        let mut out = Vec::with_capacity(valid_count);

        for (idx, &display_id) in display_ids.iter().take(valid_count).enumerate() {
            // SAFETY: `display_id` was just returned by `CGGetActiveDisplayList`.
            let cg_bounds = unsafe { CGDisplayBounds(display_id) };
            let logical_wide = unsafe { CGDisplayPixelsWide(display_id) };
            let backing_wide = unsafe {
                let mode = CGDisplayCopyDisplayMode(display_id);
                if mode.is_null() {
                    logical_wide
                } else {
                    let pw = CGDisplayModeGetPixelWidth(mode);
                    CGDisplayModeRelease(mode);
                    pw.max(logical_wide)
                }
            };

            let bounds = cg_rect_to_display_bounds(cg_bounds);
            let scale_factor_pct = compute_scale_factor_pct(backing_wide, cg_bounds.size.width);
            let is_primary = display_id == main_id;

            let name = if is_primary {
                format!("显示器 {}（主屏）", idx + 1)
            } else {
                format!("显示器 {}", idx + 1)
            };

            out.push(CaptureSourceInfo {
                id: format!("display:{display_id}"),
                name,
                kind: ShareSourceKind::Display,
                is_primary,
                bounds,
                scale_factor_pct,
                thumb_data_url: None,
            });
        }

        // Sort primary display first for stable UI presentation.
        out.sort_by_key(|d| !d.is_primary);
        Ok(out)
    }

    /// Enumerates visible normal-layer on-screen windows via `CGWindowListCopyWindowInfo`.
    pub fn enumerate_onscreen_windows() -> Vec<CaptureSourceInfo> {
        let displays = Self::enumerate_active_displays().unwrap_or_default();
        Self::enumerate_onscreen_windows_with_displays(&displays)
    }

    fn enumerate_onscreen_windows_with_displays(
        displays: &[CaptureSourceInfo],
    ) -> Vec<CaptureSourceInfo> {
        let options =
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
        // SAFETY: Standard CoreGraphics call returning a retained CFArrayRef (or null).
        let array = unsafe { CGWindowListCopyWindowInfo(options, K_CG_NULL_WINDOW_ID) };
        if array.is_null() {
            return Vec::new();
        }

        let mut windows = Vec::new();
        // SAFETY: `array` is a non-null CFArrayRef retained by CGWindowListCopyWindowInfo.
        let count = unsafe { CFArrayGetCount(array) };
        for i in 0..count {
            // SAFETY: `i` is in `0..count`.
            let dict = unsafe { CFArrayGetValueAtIndex(array, i) };
            if dict.is_null() {
                continue;
            }

            // Keep only standard application windows (layer == 0).
            let layer = unsafe { CFDictionaryGetValue(dict, kCGWindowLayer) };
            if read_cf_i64(layer) != Some(0) {
                continue;
            }

            let window_num_ptr = unsafe { CFDictionaryGetValue(dict, kCGWindowNumber) };
            let Some(window_num) = read_cf_i64(window_num_ptr) else {
                continue;
            };

            let bounds_dict = unsafe { CFDictionaryGetValue(dict, kCGWindowBounds) };
            let mut cg_rect = CGRect::default();
            let has_bounds = !bounds_dict.is_null()
                && unsafe {
                    CGRectMakeWithDictionaryRepresentation(
                        bounds_dict,
                        std::ptr::addr_of_mut!(cg_rect),
                    )
                };
            if !has_bounds || cg_rect.size.width < 64.0 || cg_rect.size.height < 64.0 {
                continue;
            }

            let owner = read_cf_string(unsafe { CFDictionaryGetValue(dict, kCGWindowOwnerName) })
                .unwrap_or_default();
            let title = read_cf_string(unsafe { CFDictionaryGetValue(dict, kCGWindowName) })
                .unwrap_or_default();

            let label = match (owner.is_empty(), title.is_empty()) {
                (false, false) => format!("{owner} — {title}"),
                (false, true) => owner,
                (true, false) => title,
                (true, true) => continue,
            };

            let bounds = cg_rect_to_display_bounds(cg_rect);
            let scale_factor_pct = window_scale_factor_pct(bounds, displays);
            windows.push(CaptureSourceInfo {
                id: format!("window:{window_num}"),
                name: label,
                kind: ShareSourceKind::Window,
                is_primary: false,
                bounds,
                scale_factor_pct,
                thumb_data_url: None,
            });
        }

        // SAFETY: Release the retained CFArrayRef returned by CGWindowListCopyWindowInfo.
        unsafe { CFRelease(array.cast::<c_void>()) };
        windows
    }

    fn stop_active_sync(&self) {
        let taken = self.active.lock().ok().and_then(|mut g| g.take());
        drop(taken);
    }
}

impl Default for MacSckBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MacSckBackend {
    fn drop(&mut self) {
        self.stop_active_sync();
    }
}

#[async_trait]
impl CaptureOsBackend for MacSckBackend {
    fn has_screen_capture_permission(&self) -> bool {
        // SAFETY: Pure CoreGraphics C function with no pointer arguments.
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    async fn list_sources(&self) -> Result<Vec<CaptureSourceInfo>, LlError> {
        // Window metadata may be returned by CoreGraphics even without
        // recording permission. Do not present it as a valid share target.
        if !self.has_screen_capture_permission() {
            return Err(LlError::new(ErrorCode::ScreenPermDenied));
        }
        let mut sources = Self::enumerate_active_displays()?;
        let windows = Self::enumerate_onscreen_windows_with_displays(&sources);
        sources.extend(windows);
        Ok(sources)
    }

    async fn start_capture(
        &self,
        source_kind: ShareSourceKind,
        source_id: &str,
        preset: QualityPresetId,
        on_frame: FrameCallback,
        on_event: CaptureEventCallback,
    ) -> Result<CaptureSourceInfo, LlError> {
        if !self.has_screen_capture_permission() {
            return Err(LlError::new(ErrorCode::ScreenPermDenied));
        }

        let sources = self.list_sources().await?;
        let Some(source) = sources
            .into_iter()
            .find(|s| s.kind == source_kind && s.id == source_id)
        else {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!("capture source not found: {source_kind:?}/{source_id}"),
            ));
        };

        let id = source
            .id
            .split_once(':')
            .and_then(|(_, id)| id.parse::<u32>().ok())
            .ok_or_else(|| {
                LlError::with_detail(ErrorCode::InvalidState, "invalid screen capture source")
            })?;
        let (width, height) = fit_source_dimensions_to_preset(&source, preset);
        let window = matches!(source_kind, ShareSourceKind::Window);
        let context = Box::new(SckContext {
            source_id: source.id.clone(),
            on_frame,
            on_event,
        });
        let capture = tokio::task::spawn_blocking(move || {
            let ctx = (&*context as *const SckContext).cast_mut().cast::<c_void>();
            let native = unsafe {
                ll_sck_start(
                    id,
                    window,
                    width,
                    height,
                    preset.spec().fps,
                    ctx,
                    sck_frame,
                    sck_closed,
                )
            };
            if native.is_null() {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "ScreenCaptureKit could not start or provide a complete frame",
                ));
            }
            Ok(ActiveCaptureLoop {
                native: native as usize,
                _context: context,
            })
        })
        .await
        .map_err(|_| {
            LlError::with_detail(ErrorCode::Internal, "ScreenCaptureKit worker stopped")
        })??;
        // Only replace the old stream after the new stream has successfully produced a frame.
        let previous = {
            let mut guard = self.active.lock().map_err(|_| {
                LlError::with_detail(ErrorCode::Internal, "mac capture lock poisoned")
            })?;
            guard.replace(capture)
        };
        tokio::task::spawn_blocking(move || drop(previous))
            .await
            .map_err(|_| {
                LlError::with_detail(ErrorCode::Internal, "ScreenCaptureKit stop worker failed")
            })?;

        Ok(source)
    }

    async fn stop_capture(&self) -> Result<(), LlError> {
        let previous = self
            .active
            .lock()
            .map_err(|_| LlError::with_detail(ErrorCode::Internal, "mac capture lock poisoned"))?
            .take();
        tokio::task::spawn_blocking(move || drop(previous))
            .await
            .map_err(|_| {
                LlError::with_detail(ErrorCode::Internal, "ScreenCaptureKit stop worker failed")
            })?;
        Ok(())
    }

    fn find_display_bounds(&self, display_id: &str) -> Option<DisplayBounds> {
        Self::enumerate_active_displays()
            .ok()?
            .into_iter()
            .find(|d| d.id == display_id)
            .map(|d| d.bounds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sck_tight_and_padded_rows_preserve_exact_pixels() {
        let tight = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let padded = [
            1, 2, 3, 4, 5, 6, 7, 8, 99, 99, 99, 99, 9, 10, 11, 12, 13, 14, 15, 16, 99, 99, 99, 99,
        ];
        assert_eq!(copy_bgra_rows(&tight, 8, 2, 8), tight);
        assert_eq!(copy_bgra_rows(&padded, 8, 2, 12), tight);
    }

    #[test]
    fn scale_factor_calculation_handles_retina_and_standard() {
        assert_eq!(compute_scale_factor_pct(3024, 1512.0), 200);
        assert_eq!(compute_scale_factor_pct(2560, 2560.0), 100);
        assert_eq!(compute_scale_factor_pct(3840, 2560.0), 150);
        assert_eq!(compute_scale_factor_pct(0, 1512.0), 100);
        assert_eq!(compute_scale_factor_pct(1920, 0.0), 100);
    }

    fn bounds(x: i32, y: i32, width: i32, height: i32) -> DisplayBounds {
        DisplayBounds {
            x,
            y,
            width,
            height,
            coord_space: DisplayCoordSpace::MacGlobalPt,
        }
    }

    fn display(id: &str, bounds: DisplayBounds, scale: u16, primary: bool) -> CaptureSourceInfo {
        CaptureSourceInfo {
            id: id.into(),
            name: id.into(),
            kind: ShareSourceKind::Display,
            is_primary: primary,
            bounds,
            scale_factor_pct: scale,
            thumb_data_url: None,
        }
    }

    #[test]
    fn retina_window_uses_backing_pixels_without_changing_point_geometry() {
        let window_bounds = bounds(100, 50, 1500, 960);
        let displays = [display("retina", bounds(0, 0, 1728, 1117), 200, true)];
        let source = CaptureSourceInfo {
            id: "window:42".into(),
            name: "Fixture".into(),
            kind: ShareSourceKind::Window,
            bounds: window_bounds,
            scale_factor_pct: window_scale_factor_pct(window_bounds, &displays),
            is_primary: false,
            thumb_data_url: None,
        };
        assert_eq!(
            fit_source_dimensions_to_preset(&source, QualityPresetId::Ultra4k60),
            (3000, 1920)
        );
        assert_eq!(source.bounds, window_bounds);
    }

    #[test]
    fn mixed_dpi_window_uses_largest_intersection_and_primary_tie_break() {
        let displays = [
            display("external", bounds(-1920, 0, 1920, 1080), 100, false),
            display("retina", bounds(0, 0, 1728, 1117), 200, true),
        ];
        assert_eq!(
            window_scale_factor_pct(bounds(-500, 20, 600, 400), &displays),
            100
        );
        assert_eq!(
            window_scale_factor_pct(bounds(-100, 20, 600, 400), &displays),
            200
        );
        assert_eq!(
            window_scale_factor_pct(bounds(-300, 20, 600, 400), &displays),
            200
        );
        assert_eq!(
            window_scale_factor_pct(bounds(3000, 20, 600, 400), &displays),
            100
        );
        assert_eq!(
            window_scale_factor_pct(bounds(10, 10, 0, 400), &displays),
            100
        );
    }

    #[test]
    fn macos_real_display_enumeration_smoke() {
        let displays = MacSckBackend::enumerate_active_displays()
            .expect("CGGetActiveDisplayList should succeed on macOS");
        for d in &displays {
            assert_eq!(d.kind, ShareSourceKind::Display);
            assert_eq!(d.bounds.coord_space, DisplayCoordSpace::MacGlobalPt);
            assert!(d.bounds.width > 0 && d.bounds.height > 0);
            assert!(d.scale_factor_pct >= 50 && d.scale_factor_pct <= 400);
            assert!(d.id.starts_with("display:"));
        }
    }
}
