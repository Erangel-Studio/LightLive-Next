//! macOS screen & window capture backend using direct CoreGraphics / CoreFoundation FFI
//! (zero extra heavy crates) with ScreenCaptureKit-compatible `MacGlobalPt` geometry.

use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ll_proto::ports::CaptureSourceInfo;
use ll_proto::{DisplayBounds, DisplayCoordSpace, ErrorCode, LlError, QualityPresetId, ShareSourceKind};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::backend::{
    fit_dimensions_to_preset, CaptureEvent, CaptureEventCallback, CaptureOsBackend,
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
    fn CGDisplayCreateImage(display_id: u32) -> *mut c_void;
    fn CGImageGetWidth(image: *mut c_void) -> usize;
    fn CGImageGetHeight(image: *mut c_void) -> usize;
    fn CGImageGetBytesPerRow(image: *mut c_void) -> usize;
    fn CGImageGetDataProvider(image: *mut c_void) -> *mut c_void;
    fn CGDataProviderCopyData(provider: *mut c_void) -> *mut c_void;
    fn CGImageRelease(image: *mut c_void);
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *mut c_void;
    fn CGRectMakeWithDictionaryRepresentation(
        dict: *const c_void,
        rect: *mut CGRect,
    ) -> bool;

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
    fn CFNumberGetValue(
        number: *const c_void,
        the_type: isize,
        value_ptr: *mut c_void,
    ) -> bool;
    fn CFStringGetCString(
        the_string: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;
    fn CFDataGetBytePtr(the_data: *const c_void) -> *const u8;
    fn CFDataGetLength(the_data: *const c_void) -> isize;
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

struct ActiveCaptureLoop {
    stop_flag: Arc<AtomicBool>,
    handle: JoinHandle<()>,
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
        let options = K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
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

            windows.push(CaptureSourceInfo {
                id: format!("window:{window_num}"),
                name: label,
                kind: ShareSourceKind::Window,
                is_primary: false,
                bounds: cg_rect_to_display_bounds(cg_rect),
                scale_factor_pct: 100,
                thumb_data_url: None,
            });
        }

        // SAFETY: Release the retained CFArrayRef returned by CGWindowListCopyWindowInfo.
        unsafe { CFRelease(array.cast::<c_void>()) };
        windows
    }

    fn parse_display_id(source_id: &str) -> Option<u32> {
        source_id.strip_prefix("display:")?.parse::<u32>().ok()
    }

    fn is_display_active(display_id: u32) -> bool {
        let mut display_ids = [0u32; MAX_ACTIVE_DISPLAYS];
        let mut count: u32 = 0;
        // SAFETY: Valid stack array and out-parameter.
        let status = unsafe {
            CGGetActiveDisplayList(
                MAX_ACTIVE_DISPLAYS as u32,
                display_ids.as_mut_ptr(),
                std::ptr::addr_of_mut!(count),
            )
        };
        if status != K_CG_ERROR_SUCCESS {
            return false;
        }
        let valid_count = (count as usize).min(MAX_ACTIVE_DISPLAYS);
        display_ids[..valid_count].contains(&display_id)
    }

    /// Captures a single BGRA frame from a macOS display via `CGDisplayCreateImage`.
    /// Returns `None` if CoreGraphics cannot snapshot the display (e.g. headless / permission revoked).
    fn capture_display_bgra(
        display_id: u32,
        timestamp_us: u64,
    ) -> Option<CapturedRawFrame> {
        // SAFETY: `display_id` is checked active; `CGDisplayCreateImage` returns null on failure.
        let image = unsafe { CGDisplayCreateImage(display_id) };
        if image.is_null() {
            return None;
        }

        let result = (|| {
            // SAFETY: `image` is a valid non-null CGImageRef until released below.
            let width = unsafe { CGImageGetWidth(image) };
            let height = unsafe { CGImageGetHeight(image) };
            let bytes_per_row = unsafe { CGImageGetBytesPerRow(image) };
            let provider = unsafe { CGImageGetDataProvider(image) };
            if width == 0 || height == 0 || provider.is_null() {
                return None;
            }

            let row_bytes = width.checked_mul(4)?;
            if bytes_per_row < row_bytes {
                return None;
            }

            // SAFETY: `provider` is owned by `image`; `CGDataProviderCopyData` returns a retained CFDataRef.
            let cf_data = unsafe { CGDataProviderCopyData(provider) };
            if cf_data.is_null() {
                return None;
            }

            let frame = (|| {
                // SAFETY: `cf_data` is a valid non-null CFDataRef.
                let ptr = unsafe { CFDataGetBytePtr(cf_data) };
                let len = unsafe { CFDataGetLength(cf_data) };
                if ptr.is_null() || len <= 0 {
                    return None;
                }
                let total_needed = height.checked_mul(bytes_per_row)?;
                if (len as usize) < total_needed {
                    return None;
                }

                // SAFETY: Verified `ptr` is non-null and `len >= height * bytes_per_row`.
                let src = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
                let mut tight = Vec::with_capacity(height.checked_mul(row_bytes)?);
                for y in 0..height {
                    let start = y * bytes_per_row;
                    tight.extend_from_slice(&src[start..start + row_bytes]);
                }

                Some(CapturedRawFrame {
                    width: u32::try_from(width).ok()?,
                    height: u32::try_from(height).ok()?,
                    timestamp_us,
                    format: RawFrameFormat::Bgra,
                    i420_or_bgra: tight,
                })
            })();

            // SAFETY: Release retained CFDataRef.
            unsafe { CFRelease(cf_data.cast::<c_void>()) };
            frame
        })();

        // SAFETY: Release retained CGImageRef.
        unsafe { CGImageRelease(image) };
        result
    }

    fn stop_active_sync(&self) {
        let taken = self.active.lock().ok().and_then(|mut g| g.take());
        if let Some(loop_state) = taken {
            loop_state.stop_flag.store(true, Ordering::SeqCst);
            loop_state.handle.abort();
        }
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
        let mut sources = Self::enumerate_active_displays()?;
        sources.extend(Self::enumerate_onscreen_windows());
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

        self.stop_active_sync();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let loop_stop = Arc::clone(&stop_flag);
        let target_source = source.clone();
        let fps = u64::from(preset.spec().fps.max(1));
        let frame_interval = Duration::from_micros(1_000_000 / fps);

        let handle = tokio::spawn(async move {
            let started = Instant::now();
            let mut interval = tokio::time::interval(frame_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            while !loop_stop.load(Ordering::SeqCst) {
                interval.tick().await;
                if loop_stop.load(Ordering::SeqCst) {
                    break;
                }

                let timestamp_us = started.elapsed().as_micros() as u64;
                match target_source.kind {
                    ShareSourceKind::Display => {
                        let Some(display_id) = Self::parse_display_id(&target_source.id) else {
                            break;
                        };
                        if !Self::is_display_active(display_id) {
                            warn!(source_id = %target_source.id, "macOS display disconnected");
                            on_event(CaptureEvent::SourceClosed {
                                source_id: target_source.id.clone(),
                            });
                            break;
                        }
                        if let Some(frame) = Self::capture_display_bgra(display_id, timestamp_us) {
                            on_frame(frame);
                        } else {
                            debug!(display_id, "CGDisplayCreateImage returned null; waiting for next tick");
                        }
                    }
                    ShareSourceKind::Window => {
                        let still_exists = Self::enumerate_onscreen_windows()
                            .iter()
                            .any(|w| w.id == target_source.id);
                        if !still_exists {
                            warn!(source_id = %target_source.id, "macOS window closed");
                            on_event(CaptureEvent::SourceClosed {
                                source_id: target_source.id.clone(),
                            });
                            break;
                        }
                        // Fallback blank-sized frame until ScreenCaptureKit SCStream window frame tap is attached.
                        let src_w = u32::try_from(target_source.bounds.width.max(2)).unwrap_or(2);
                        let src_h = u32::try_from(target_source.bounds.height.max(2)).unwrap_or(2);
                        let (w, h) = fit_dimensions_to_preset(src_w, src_h, preset);
                        on_frame(CapturedRawFrame {
                            width: w,
                            height: h,
                            timestamp_us,
                            format: RawFrameFormat::Bgra,
                            i420_or_bgra: vec![0u8; (w as usize) * (h as usize) * 4],
                        });
                    }
                }
            }
        });

        let mut guard = self
            .active
            .lock()
            .map_err(|_| LlError::with_detail(ErrorCode::Internal, "mac capture lock poisoned"))?;
        *guard = Some(ActiveCaptureLoop { stop_flag, handle });

        Ok(source)
    }

    async fn stop_capture(&self) -> Result<(), LlError> {
        self.stop_active_sync();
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
    fn scale_factor_calculation_handles_retina_and_standard() {
        assert_eq!(compute_scale_factor_pct(3024, 1512.0), 200);
        assert_eq!(compute_scale_factor_pct(2560, 2560.0), 100);
        assert_eq!(compute_scale_factor_pct(3840, 2560.0), 150);
        assert_eq!(compute_scale_factor_pct(0, 1512.0), 100);
        assert_eq!(compute_scale_factor_pct(1920, 0.0), 100);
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
