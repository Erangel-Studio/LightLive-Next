//! Windows Graphics Capture (WinRT + D3D11) display/window source backend.
//! Geometry is in WinVirtualPx; captures only the exact selected source.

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
#[path = "win_graphics.rs"]
mod graphics;
use tracing::warn;

use crate::backend::{
    CaptureEvent, CaptureEventCallback, CaptureOsBackend, CapturedRawFrame, EncodeFeedbackCallback,
    EncodedFrameCallback, FrameCallback, NativeCaptureDiagnostics,
};

// WGC sends a native Closed event for the exact GraphicsCaptureItem, checked
// on every capture attempt. Win32 enumeration is only a supplementary check.
const SOURCE_LIVENESS_INTERVAL: Duration = Duration::from_millis(250);
const MONITORINFOF_PRIMARY: u32 = 1;
const SM_XVIRTUALSCREEN: i32 = 76;
const SM_YVIRTUALSCREEN: i32 = 77;
const SM_CXVIRTUALSCREEN: i32 = 78;
const SM_CYVIRTUALSCREEN: i32 = 79;
type Bool = i32;
type Hmonitor = *mut c_void;
type Hdc = *mut c_void;
type Hwnd = *mut c_void;
type Lparam = isize;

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

fn monitor_for_id(id: &str) -> Option<usize> {
    struct Search<'a> {
        id: &'a str,
        found: Option<usize>,
    }
    unsafe extern "system" fn find(mon: Hmonitor, _: Hdc, _: *mut Rect, lparam: Lparam) -> Bool {
        let search = &mut *(lparam as *mut Search<'_>);
        let mut info = MonitorInfoExW {
            cb_size: std::mem::size_of::<MonitorInfoExW>() as u32,
            rc_monitor: Rect::default(),
            rc_work: Rect::default(),
            dw_flags: 0,
            sz_device: [0; 32],
        };
        if GetMonitorInfoW(mon, &mut info) != 0 {
            let name = decode_utf16_nul(&info.sz_device);
            if format!("display:{}", name.trim_start_matches("\\\\.\\")) == search.id {
                search.found = Some(mon as usize);
                return 0;
            }
        }
        1
    }
    let mut search = Search { id, found: None };
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            find,
            &mut search as *mut _ as Lparam,
        );
    }
    search.found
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
    done: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

struct CaptureDoneGuard(Arc<AtomicBool>);

impl Drop for CaptureDoneGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Drop for ActiveWinCapture {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.handle.abort(); // if blocking loop is already running, it observes stop_flag.
    }
}

impl ActiveWinCapture {
    fn request_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.handle.abort();
    }

    async fn stop_and_wait(self) {
        self.request_stop();
        // `spawn_blocking` cannot be force-killed while it is inside a WGC/D3D
        // call. Wait briefly for the cooperative loop to observe stop_flag, but
        // never let a source switch or stop operation hang behind a driver call.
        let deadline = Instant::now() + Duration::from_millis(250);
        while !self.done.load(Ordering::Acquire) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !self.done.load(Ordering::Acquire) {
            warn!("Windows capture worker did not exit within teardown grace period");
        }
        // Drop also requests cancellation. The JoinHandle is intentionally not
        // awaited here because a blocking worker may be stuck in the OS driver.
    }
}

/// Native Windows capture backend with `WinVirtualPx` monitor/window enumeration
/// and a pluggable WGC capture loop.
pub struct WinWgcBackend {
    active: Mutex<Option<ActiveWinCapture>>,
    frame_tap: Mutex<Option<WgcFrameTap>>,
    encoded_callback: Mutex<Option<EncodedFrameCallback>>,
    feedback_callback: Mutex<Option<EncodeFeedbackCallback>>,
    native_diagnostics: Arc<Mutex<NativeCaptureDiagnostics>>,
}

impl WinWgcBackend {
    pub fn new() -> Self {
        Self {
            active: Mutex::new(None),
            frame_tap: Mutex::new(None),
            encoded_callback: Mutex::new(None),
            feedback_callback: Mutex::new(None),
            native_diagnostics: Arc::new(Mutex::new(NativeCaptureDiagnostics::default())),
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
            loop_state.request_stop();
        }
        if let Ok(mut d) = self.native_diagnostics.lock() {
            d.active = false;
            d.input_path = None;
            d.encoder_backend = None;
            d.pending_frames = 0;
            d.cpu_fallback_active = false;
        }
    }

    async fn stop_active_and_wait(&self) {
        let taken = self.active.lock().ok().and_then(|mut g| g.take());
        if let Some(loop_state) = taken {
            loop_state.stop_and_wait().await;
        }
        if let Ok(mut d) = self.native_diagnostics.lock() {
            *d = NativeCaptureDiagnostics::default();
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

    fn set_encoded_frame_callback(&self, callback: Option<EncodedFrameCallback>) {
        if let Ok(mut guard) = self.encoded_callback.lock() {
            *guard = callback;
        }
    }

    fn set_encode_feedback_callback(&self, callback: Option<EncodeFeedbackCallback>) {
        if let Ok(mut guard) = self.feedback_callback.lock() {
            *guard = callback;
        }
    }

    fn native_capture_diagnostics(&self) -> Option<NativeCaptureDiagnostics> {
        self.native_diagnostics.lock().ok().map(|g| g.clone())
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

        let target_source = source.clone();
        let handle_id = match source.kind {
            ShareSourceKind::Display => monitor_for_id(source_id),
            ShareSourceKind::Window => source_id
                .strip_prefix("window:")
                .and_then(|s| s.parse::<usize>().ok()),
        }
        .ok_or_else(|| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                "Windows capture source disappeared",
            )
        })?;
        let is_window = matches!(source.kind, ShareSourceKind::Window);
        let tap = self.frame_tap.lock().ok().and_then(|g| g.clone());
        let encoded_callback = self.encoded_callback.lock().ok().and_then(|g| g.clone());
        let feedback_callback = self.feedback_callback.lock().ok().and_then(|g| g.clone());
        let native_diagnostics = Arc::clone(&self.native_diagnostics);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let loop_stop = Arc::clone(&stop_flag);
        let done = Arc::new(AtomicBool::new(false));
        let loop_done = Arc::clone(&done);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), LlError>>();
        let mut ready = Some(ready_tx);
        let fps = u64::from(preset.spec().fps.max(1));
        let frame_interval = Duration::from_micros(1_000_000 / fps);
        let handle = tokio::task::spawn_blocking(move || {
            let _done_guard = CaptureDoneGuard(loop_done);
            // All WinRT/COM/D3D state lives on this dedicated MTA thread. A frame tap
            // may only be explicitly supplied by a caller (e.g. synthetic tests).
            let mut capture = if tap.is_some() {
                None
            } else {
                match graphics::WgcCapture::start(
                    is_window,
                    handle_id as *mut c_void,
                    preset,
                    encoded_callback.clone(),
                    feedback_callback.clone(),
                    native_diagnostics.clone(),
                ) {
                    Ok(capture) => Some(capture),
                    Err(err) => {
                        if let Ok(mut d) = native_diagnostics.lock() {
                            d.active = false;
                            d.input_path = None;
                            d.encoder_backend = None;
                            d.cpu_fallback_active = true;
                        }
                        if let Some(tx) = ready.take() {
                            let _ = tx.send(Err(err));
                        }
                        return;
                    }
                }
            };
            let started = Instant::now();
            let mut next = Instant::now();
            let mut next_liveness_check = next;
            while !loop_stop.load(Ordering::Acquire) {
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                // Keep an absolute frame cadence instead of adding a fresh
                // interval after every capture/encode pass. The old
                // now+interval form double-counted encoder time: a 29 ms
                // native encode incurred another 16.7 ms sleep, collapsing a
                // 60 fps stream toward 20-30 fps. If a pass overruns, the
                // next deadline stays in the past and the loop catches up
                // without manufacturing extra idle time.
                next += frame_interval;
                if loop_stop.load(Ordering::Acquire) {
                    break;
                }
                // Do not enumerate displays or query HWND on every video frame.
                // WGC itself still checks its native Closed event on every attempt.
                // An injected frame tap has no native closure callback, so it
                // retains the per-frame Win32 liveness check.
                if tap.is_some() || Instant::now() >= next_liveness_check {
                    next_liveness_check = Instant::now() + SOURCE_LIVENESS_INTERVAL;
                    if !Self::is_source_alive(&target_source) {
                        if let Some(tx) = ready.take() {
                            let _ = tx.send(Err(LlError::new(ErrorCode::InvalidState)));
                        } else {
                            on_event(CaptureEvent::SourceClosed {
                                source_id: target_source.id.clone(),
                            });
                        }
                        break;
                    }
                }
                let timestamp_us = started.elapsed().as_micros() as u64 + 1;
                let result = if let Some(tap) = tap.as_ref() {
                    Ok(tap(&target_source, preset, timestamp_us))
                } else {
                    capture
                        .as_mut()
                        .expect("WGC native stream")
                        .next_frame(preset)
                };
                if let Some(capture) = capture.as_mut() {
                    capture.poll_encoder();
                }
                let result = if capture.as_ref().is_some_and(|c| c.is_closed()) {
                    Err(LlError::with_detail(
                        ErrorCode::InvalidState,
                        "capture source closed",
                    ))
                } else {
                    result
                };
                match result {
                    Ok(Some(frame)) => {
                        if let Some(tx) = ready.take() {
                            if tx.send(Ok(())).is_err() {
                                break;
                            }
                        }
                        if !loop_stop.load(Ordering::Acquire) {
                            on_frame(frame);
                        }
                    }
                    Ok(None) => {
                        if capture.as_mut().is_some_and(|c| c.take_encoded_ready()) {
                            if let Some(tx) = ready.take() {
                                if tx.send(Ok(())).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(error=%err,"Windows Graphics Capture stopped");
                        if let Some(tx) = ready.take() {
                            let _ = tx.send(Err(err));
                        } else {
                            on_event(CaptureEvent::SourceClosed {
                                source_id: target_source.id.clone(),
                            });
                        }
                        break;
                    }
                }
            }
        });
        // Do not tear down the old stream until the selected new source delivered an actual
        // frame. Dropping the provisional handle cancels the thread even if the caller cancels.
        let provisional = ActiveWinCapture {
            stop_flag,
            done,
            handle,
        };
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .map_err(|_| LlError::with_detail(ErrorCode::InvalidState, "WGC first frame timeout"))?
            .map_err(|_| {
                LlError::with_detail(ErrorCode::InvalidState, "WGC initialization cancelled")
            })??;
        let previous = self
            .active
            .lock()
            .map_err(|_| LlError::new(ErrorCode::Internal))?
            .replace(provisional);
        if let Some(previous) = previous {
            previous.stop_and_wait().await;
        }

        Ok(source)
    }

    async fn stop_capture(&self) -> Result<(), LlError> {
        self.stop_active_and_wait().await;
        Ok(())
    }

    fn find_display_bounds(&self, display_id: &str) -> Option<DisplayBounds> {
        Self::enumerate_displays()
            .into_iter()
            .find(|d| d.id == display_id)
            .map(|d| d.bounds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    #[ignore = "requires interactive Windows desktop with active display"]
    async fn live_wgc_primary_display_capture_delivers_frames_and_survives_idle() {
        let backend = WinWgcBackend::new();
        let displays = WinWgcBackend::enumerate_displays();
        let primary = displays.first().expect("at least one Windows display");
        let frames = Arc::new(AtomicUsize::new(0));
        let frames_cb = Arc::clone(&frames);
        let closed = Arc::new(AtomicBool::new(false));
        let closed_cb = Arc::clone(&closed);

        let started = backend
            .start_capture(
                ShareSourceKind::Display,
                &primary.id,
                QualityPresetId::Office1080p30,
                Arc::new(move |frame| {
                    assert!(frame.width >= 2 && frame.height >= 2);
                    frames_cb.fetch_add(1, Ordering::Relaxed);
                }),
                Arc::new(move |_| {
                    closed_cb.store(true, Ordering::Release);
                }),
            )
            .await
            .expect("WGC primary display capture should start");

        assert_eq!(started.id, primary.id);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            frames.load(Ordering::Relaxed) >= 1,
            "expected at least one captured BGRA frame"
        );
        assert!(
            !closed.load(Ordering::Acquire),
            "WGC capture must not emit SourceClosed on idle ticks"
        );
        backend.stop_capture().await.expect("stop_capture");
    }
}
