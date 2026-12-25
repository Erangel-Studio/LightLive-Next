//! Windows screen & window capture backend exposing `WinVirtualPx` display enumeration
//! and a Windows Graphics Capture (WGC) session hook with zero heavy crate overhead.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ll_proto::ports::CaptureSourceInfo;
use ll_proto::{
    DisplayBounds, DisplayCoordSpace, ErrorCode, LlError, QualityPresetId, ShareSourceKind,
};
use tokio::task::JoinHandle;
use tracing::warn;

use crate::backend::{
    fit_dimensions_to_preset, CaptureEvent, CaptureEventCallback, CaptureOsBackend,
    CapturedRawFrame, FrameCallback, RawFrameFormat,
};

const MONITORINFOF_PRIMARY: u32 = 1;
const SM_XVIRTUALSCREEN: i32 = 76;
const SM_YVIRTUALSCREEN: i32 = 77;
const SM_CXVIRTUALSCREEN: i32 = 78;
const SM_CYVIRTUALSCREEN: i32 = 79;
const SRCCOPY: u32 = 0x00CC_0020;
const CAPTUREBLT: u32 = 0x4000_0000;
const HALFTONE: i32 = 4;
const DIB_RGB_COLORS: u32 = 0;
const BI_RGB: u32 = 0;
const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;

type Bool = i32;
type Hmonitor = *mut c_void;
type Hdc = *mut c_void;
type Hwnd = *mut c_void;
type Hbitmap = *mut c_void;
type Hgdiobj = *mut c_void;
type Lparam = isize;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct BitmapInfo {
    bmi_header: BitmapInfoHeader,
    bmi_colors: [u32; 1],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct MonitorInfoExW {
    cb_size: u32,
    rc_monitor: Rect,
    rc_work: Rect,
    dw_flags: u32,
    sz_device: [u16; 32],
}

type MonitorEnumProc = unsafe extern "system" fn(Hmonitor, Hdc, *mut Rect, Lparam) -> Bool;
type WndEnumProc = unsafe extern "system" fn(Hwnd, Lparam) -> Bool;

#[link(name = "user32")]
extern "system" {
    fn EnumDisplayMonitors(
        hdc: Hdc,
        lprc_clip: *const Rect,
        lpfn_enum: MonitorEnumProc,
        dw_data: Lparam,
    ) -> Bool;
    fn GetMonitorInfoW(hmonitor: Hmonitor, lpmi: *mut MonitorInfoExW) -> Bool;
    fn MonitorFromWindow(hwnd: Hwnd, flags: u32) -> Hmonitor;
    fn GetSystemMetrics(n_index: i32) -> i32;
    fn EnumWindows(lp_enum_func: WndEnumProc, l_param: Lparam) -> Bool;
    fn IsWindow(h_wnd: Hwnd) -> Bool;
    fn IsWindowVisible(h_wnd: Hwnd) -> Bool;
    fn GetWindowRect(h_wnd: Hwnd, lp_rect: *mut Rect) -> Bool;
    fn GetWindowTextLengthW(h_wnd: Hwnd) -> i32;
    fn GetWindowTextW(h_wnd: Hwnd, lp_string: *mut u16, n_max_count: i32) -> i32;
    fn GetDC(h_wnd: Hwnd) -> Hdc;
    fn ReleaseDC(h_wnd: Hwnd, h_dc: Hdc) -> i32;
    fn PrintWindow(h_wnd: Hwnd, hdc_blt: Hdc, n_flags: u32) -> Bool;
}

#[link(name = "Shcore")]
extern "system" {
    fn GetDpiForMonitor(hmonitor: Hmonitor, dpi_type: i32, dpi_x: *mut u32, dpi_y: *mut u32)
        -> i32;
}

fn monitor_scale(hmonitor: Hmonitor) -> u16 {
    let (mut x, mut y) = (96u32, 96u32);
    let status = unsafe { GetDpiForMonitor(hmonitor, 0, &mut x, &mut y) };
    if status < 0 {
        100
    } else {
        ((x.saturating_mul(100).saturating_add(48) / 96).clamp(50, 400)) as u16
    }
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
    fn DeleteDC(hdc: Hdc) -> Bool;
    fn CreateCompatibleBitmap(hdc: Hdc, cx: i32, cy: i32) -> Hbitmap;
    fn SelectObject(hdc: Hdc, h: Hgdiobj) -> Hgdiobj;
    fn DeleteObject(ho: Hgdiobj) -> Bool;
    fn SetStretchBltMode(hdc: Hdc, mode: i32) -> i32;
    fn SetBrushOrgEx(hdc: Hdc, x: i32, y: i32, lppt: *mut c_void) -> Bool;
    fn StretchBlt(
        hdc_dest: Hdc,
        x_dest: i32,
        y_dest: i32,
        w_dest: i32,
        h_dest: i32,
        hdc_src: Hdc,
        x_src: i32,
        y_src: i32,
        w_src: i32,
        h_src: i32,
        rop: u32,
    ) -> Bool;
    fn GetDIBits(
        hdc: Hdc,
        hbm: Hbitmap,
        start: u32,
        c_lines: u32,
        lpv_bits: *mut c_void,
        lpbmi: *mut BitmapInfo,
        usage: u32,
    ) -> i32;
}

/// Captures a real Windows display or window region into a top-down 32-bit BGRA buffer
/// scaled cleanly to `(dst_w, dst_h)` using Win32 GDI.
fn capture_gdi_bgra(source: &CaptureSourceInfo, dst_w: u32, dst_h: u32) -> Option<Vec<u8>> {
    if dst_w < 2 || dst_h < 2 {
        return None;
    }

    // Refresh live window bounds if capturing a window (it may have moved or resized).
    let (src_x, src_y, src_w, src_h, window_hwnd) = match source.kind {
        ShareSourceKind::Display => (
            source.bounds.x,
            source.bounds.y,
            source.bounds.width.max(2),
            source.bounds.height.max(2),
            None,
        ),
        ShareSourceKind::Window => {
            let hwnd = source
                .id
                .strip_prefix("window:")
                .and_then(|s| s.parse::<usize>().ok())
                .map(|raw| raw as Hwnd)?;
            let mut rect = Rect::default();
            if unsafe { GetWindowRect(hwnd, std::ptr::addr_of_mut!(rect)) } == 0 {
                return None;
            }
            let b = rect_to_win_bounds(rect);
            if b.width < 2 || b.height < 2 {
                return None;
            }
            (b.x, b.y, b.width, b.height, Some(hwnd))
        }
    };

    unsafe {
        let screen_dc = GetDC(std::ptr::null_mut());
        if screen_dc.is_null() {
            return None;
        }
        let dst_dc = CreateCompatibleDC(screen_dc);
        if dst_dc.is_null() {
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            return None;
        }
        let dst_bmp = CreateCompatibleBitmap(screen_dc, dst_w as i32, dst_h as i32);
        if dst_bmp.is_null() {
            DeleteDC(dst_dc);
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            return None;
        }
        let old_dst = SelectObject(dst_dc, dst_bmp);
        SetStretchBltMode(dst_dc, HALFTONE);
        SetBrushOrgEx(dst_dc, 0, 0, std::ptr::null_mut());

        let mut blt_ok = false;
        if let Some(hwnd) = window_hwnd {
            // Try direct PrintWindow (captures occluded/DWM windows cleanly).
            let win_dc = CreateCompatibleDC(screen_dc);
            if !win_dc.is_null() {
                let win_bmp = CreateCompatibleBitmap(screen_dc, src_w, src_h);
                if !win_bmp.is_null() {
                    let old_win = SelectObject(win_dc, win_bmp);
                    if PrintWindow(hwnd, win_dc, PW_RENDERFULLCONTENT) != 0 {
                        blt_ok = StretchBlt(
                            dst_dc,
                            0,
                            0,
                            dst_w as i32,
                            dst_h as i32,
                            win_dc,
                            0,
                            0,
                            src_w,
                            src_h,
                            SRCCOPY,
                        ) != 0;
                    }
                    SelectObject(win_dc, old_win);
                    DeleteObject(win_bmp);
                }
                DeleteDC(win_dc);
            }
        }

        // Never capture the desktop rectangle as a fallback for window capture: it
        // would leak any unrelated window overlaying the chosen application.
        if !blt_ok && window_hwnd.is_none() {
            blt_ok = StretchBlt(
                dst_dc,
                0,
                0,
                dst_w as i32,
                dst_h as i32,
                screen_dc,
                src_x,
                src_y,
                src_w,
                src_h,
                SRCCOPY | CAPTUREBLT,
            ) != 0;
        }

        let mut out = if blt_ok {
            let mut buf = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
            let mut bmi = BitmapInfo {
                bmi_header: BitmapInfoHeader {
                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    bi_width: dst_w as i32,
                    bi_height: -(dst_h as i32), // Negative height = top-down DIB
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: BI_RGB,
                    ..BitmapInfoHeader::default()
                },
                bmi_colors: [0],
            };
            let lines = GetDIBits(
                dst_dc,
                dst_bmp,
                0,
                dst_h,
                buf.as_mut_ptr() as *mut c_void,
                std::ptr::addr_of_mut!(bmi),
                DIB_RGB_COLORS,
            );
            if lines > 0 {
                Some(buf)
            } else {
                None
            }
        } else {
            None
        };

        // Ensure opaque alpha byte (0xFF) for downstream converters.
        if let Some(ref mut pixels) = out {
            for px in pixels.as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
        }

        SelectObject(dst_dc, old_dst);
        DeleteObject(dst_bmp);
        DeleteDC(dst_dc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);
        out
    }
}

fn rect_to_win_bounds(rect: Rect) -> DisplayBounds {
    DisplayBounds {
        x: rect.left,
        y: rect.top,
        width: rect.right.saturating_sub(rect.left).max(0),
        height: rect.bottom.saturating_sub(rect.top).max(0),
        coord_space: DisplayCoordSpace::WinVirtualPx,
    }
}

fn decode_utf16_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

unsafe extern "system" fn enum_monitor_cb(
    hmonitor: Hmonitor,
    _hdc: Hdc,
    _clip: *mut Rect,
    lparam: Lparam,
) -> Bool {
    if lparam == 0 {
        return 0;
    }
    let list = unsafe { &mut *(lparam as *mut Vec<CaptureSourceInfo>) };
    let mut info = MonitorInfoExW {
        cb_size: std::mem::size_of::<MonitorInfoExW>() as u32,
        rc_monitor: Rect::default(),
        rc_work: Rect::default(),
        dw_flags: 0,
        sz_device: [0u16; 32],
    };

    if unsafe { GetMonitorInfoW(hmonitor, std::ptr::addr_of_mut!(info)) } != 0 {
        let device = decode_utf16_nul(&info.sz_device);
        let clean_name = device.trim_start_matches("\\\\.\\").to_owned();
        let is_primary = (info.dw_flags & MONITORINFOF_PRIMARY) != 0;
        let index = list.len() + 1;
        let label = if is_primary {
            format!("显示器 {index}（主屏 · {clean_name}）")
        } else {
            format!("显示器 {index}（{clean_name}）")
        };

        list.push(CaptureSourceInfo {
            id: format!("display:{clean_name}"),
            name: label,
            kind: ShareSourceKind::Display,
            is_primary,
            bounds: rect_to_win_bounds(info.rc_monitor),
            scale_factor_pct: monitor_scale(hmonitor),
            thumb_data_url: None,
        });
    }
    1
}

unsafe extern "system" fn enum_window_cb(hwnd: Hwnd, lparam: Lparam) -> Bool {
    if lparam == 0 {
        return 0;
    }
    if unsafe { IsWindowVisible(hwnd) } == 0 {
        return 1;
    }
    let title_len = unsafe { GetWindowTextLengthW(hwnd) };
    if title_len <= 0 {
        return 1;
    }
    let mut rect = Rect::default();
    if unsafe { GetWindowRect(hwnd, std::ptr::addr_of_mut!(rect)) } == 0 {
        return 1;
    }
    let bounds = rect_to_win_bounds(rect);
    if bounds.width < 64 || bounds.height < 64 {
        return 1;
    }

    let mut title_buf = vec![0u16; (title_len as usize) + 1];
    let copied = unsafe { GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32) };
    if copied <= 0 {
        return 1;
    }
    let title = String::from_utf16_lossy(&title_buf[..(copied as usize)]);
    let list = unsafe { &mut *(lparam as *mut Vec<CaptureSourceInfo>) };
    list.push(CaptureSourceInfo {
        id: format!("window:{}", hwnd as usize),
        name: title,
        kind: ShareSourceKind::Window,
        is_primary: false,
        bounds,
        scale_factor_pct: monitor_scale(unsafe { MonitorFromWindow(hwnd, 2) }),
        thumb_data_url: None,
    });
    1
}

/// Optional WGC frame-grabbing hook so a future Direct3D11/WGC surface tap can be plugged in
/// without altering [`WinWgcBackend`]'s public API.
pub type WgcFrameTap =
    Arc<dyn Fn(&CaptureSourceInfo, QualityPresetId, u64) -> Option<CapturedRawFrame> + Send + Sync>;

struct ActiveWinCapture {
    stop_flag: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

/// Native Windows capture backend with `WinVirtualPx` monitor/window enumeration
/// and a pluggable WGC capture loop.
pub struct WinWgcBackend {
    active: Mutex<Option<ActiveWinCapture>>,
    frame_tap: Mutex<Option<WgcFrameTap>>,
}

impl WinWgcBackend {
    pub fn new() -> Self {
        Self {
            active: Mutex::new(None),
            frame_tap: Mutex::new(None),
        }
    }

    /// Installs a custom WGC/DXGI frame grabber hook.
    pub fn set_frame_tap(&self, tap: Option<WgcFrameTap>) {
        if let Ok(mut guard) = self.frame_tap.lock() {
            *guard = tap;
        }
    }

    /// Queries the full Windows virtual desktop bounding rectangle (`WinVirtualPx`).
    pub fn virtual_desktop_bounds() -> DisplayBounds {
        // SAFETY: Pure Win32 GetSystemMetrics calls.
        unsafe {
            DisplayBounds {
                x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(0),
                height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(0),
                coord_space: DisplayCoordSpace::WinVirtualPx,
            }
        }
    }

    /// Enumerates active Windows displays in `WinVirtualPx` virtual desktop coordinates
    /// (preserving negative `x`/`y` for secondary displays positioned left/above primary).
    pub fn enumerate_displays() -> Vec<CaptureSourceInfo> {
        let mut displays: Vec<CaptureSourceInfo> = Vec::new();
        // SAFETY: `displays` remains alive and exclusively referenced for the duration of the synchronous callback.
        unsafe {
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                enum_monitor_cb,
                std::ptr::addr_of_mut!(displays) as Lparam,
            );
        }
        displays.sort_by_key(|d| !d.is_primary);
        displays
    }

    /// Enumerates visible top-level Windows application windows in `WinVirtualPx` coordinates.
    pub fn enumerate_windows() -> Vec<CaptureSourceInfo> {
        let mut windows: Vec<CaptureSourceInfo> = Vec::new();
        // SAFETY: `windows` remains alive for the synchronous `EnumWindows` traversal.
        unsafe {
            EnumWindows(enum_window_cb, std::ptr::addr_of_mut!(windows) as Lparam);
        }
        windows
    }

    fn is_source_alive(source: &CaptureSourceInfo) -> bool {
        match source.kind {
            ShareSourceKind::Display => {
                Self::enumerate_displays().iter().any(|d| d.id == source.id)
            }
            ShareSourceKind::Window => {
                let Some(raw) = source
                    .id
                    .strip_prefix("window:")
                    .and_then(|s| s.parse::<usize>().ok())
                else {
                    return false;
                };
                // SAFETY: `IsWindow` safely validates whether an HWND handle still refers to an existing window.
                unsafe { IsWindow(raw as Hwnd) != 0 }
            }
        }
    }

    fn stop_active_sync(&self) {
        let taken = self.active.lock().ok().and_then(|mut g| g.take());
        if let Some(loop_state) = taken {
            loop_state.stop_flag.store(true, Ordering::SeqCst);
            loop_state.handle.abort();
        }
    }
}

impl Default for WinWgcBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WinWgcBackend {
    fn drop(&mut self) {
        self.stop_active_sync();
    }
}

#[async_trait]
impl CaptureOsBackend for WinWgcBackend {
    fn has_screen_capture_permission(&self) -> bool {
        // Windows WGC does not require an OS privacy consent gate like macOS Screen Recording.
        true
    }

    async fn list_sources(&self) -> Result<Vec<CaptureSourceInfo>, LlError> {
        let mut sources = Self::enumerate_displays();
        sources.extend(Self::enumerate_windows());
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

        let tap = self.frame_tap.lock().ok().and_then(|g| g.clone());
        let first_source = source.clone();
        let first_tap = tap.clone();
        let first = tokio::task::spawn_blocking(move || {
            if let Some(frame) = first_tap.as_ref().and_then(|t| t(&first_source, preset, 0)) {
                return Some(frame);
            }
            let (w, h) = fit_dimensions_to_preset(
                first_source.bounds.width.max(2) as u32,
                first_source.bounds.height.max(2) as u32,
                preset,
            );
            capture_gdi_bgra(&first_source, w, h).map(|buf| CapturedRawFrame {
                width: w,
                height: h,
                timestamp_us: 0,
                format: RawFrameFormat::Bgra,
                i420_or_bgra: buf,
            })
        })
        .await
        .map_err(|_| LlError::with_detail(ErrorCode::Internal, "Windows capture worker stopped"))?;
        if first.is_none() {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "Windows capture source did not provide a frame",
            ));
        }
        self.stop_active_sync();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let loop_stop = Arc::clone(&stop_flag);
        let target_source = source.clone();
        let fps = u64::from(preset.spec().fps.max(1));
        let frame_interval = Duration::from_micros(1_000_000 / fps);

        let handle = tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let mut failed = 0u32;
            let mut next = Instant::now();
            while !loop_stop.load(Ordering::SeqCst) {
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                next = Instant::now() + frame_interval;
                if loop_stop.load(Ordering::SeqCst) {
                    break;
                }
                if !Self::is_source_alive(&target_source) {
                    warn!(source_id = %target_source.id, "Windows capture source closed");
                    on_event(CaptureEvent::SourceClosed {
                        source_id: target_source.id.clone(),
                    });
                    break;
                }

                let timestamp_us = started.elapsed().as_micros() as u64;
                if let Some(frame) = tap
                    .as_ref()
                    .and_then(|frame_tap| frame_tap(&target_source, preset, timestamp_us))
                {
                    failed = 0;
                    on_frame(frame);
                    continue;
                }

                let src_w = u32::try_from(target_source.bounds.width.max(2)).unwrap_or(2);
                let src_h = u32::try_from(target_source.bounds.height.max(2)).unwrap_or(2);
                let (w, h) = fit_dimensions_to_preset(src_w, src_h, preset);
                let Some(bgra) = capture_gdi_bgra(&target_source, w, h) else {
                    failed += 1;
                    if failed >= 3 {
                        on_event(CaptureEvent::SourceClosed {
                            source_id: target_source.id.clone(),
                        });
                        break;
                    }
                    continue;
                };
                failed = 0;
                if loop_stop.load(Ordering::Acquire) {
                    break;
                }
                on_frame(CapturedRawFrame {
                    width: w,
                    height: h,
                    timestamp_us,
                    format: RawFrameFormat::Bgra,
                    i420_or_bgra: bgra,
                });
            }
        });

        let mut guard = self
            .active
            .lock()
            .map_err(|_| LlError::with_detail(ErrorCode::Internal, "win capture lock poisoned"))?;
        *guard = Some(ActiveWinCapture { stop_flag, handle });

        Ok(source)
    }

    async fn stop_capture(&self) -> Result<(), LlError> {
        self.stop_active_sync();
        Ok(())
    }

    fn find_display_bounds(&self, display_id: &str) -> Option<DisplayBounds> {
        Self::enumerate_displays()
            .into_iter()
            .find(|d| d.id == display_id)
            .map(|d| d.bounds)
    }
}
