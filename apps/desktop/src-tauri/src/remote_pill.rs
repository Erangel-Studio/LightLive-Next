//! 34px non-activating topmost remote-control mini pill window & emergency hotkey helpers.
//!
//! Designed for Wave 2-Merge wiring into `apps/desktop/src-tauri/src/lib.rs`:
//! - Window label `"mini-pill"`, fixed height `34` logical px, `always_on_top = true`,
//!   `decorations = false`, `focus = false` (non-activating so showing/updating the pill
//!   never steals focus from the host's active app or game).
//! - Native window `Moved` / `Resized` events convert `outer_position` / `outer_size` directly
//!   into the host's authoritative `DisplayBounds` coordinate space (`WinVirtualPx` on Windows,
//!   `MacGlobalPt` on macOS Retina) and feed `RemoteGuard::update_pill_rect` without round-tripping
//!   through the WebView.

use ll_proto::{DisplayBounds, DisplayCoordSpace, Platform};
use tauri::{
    AppHandle, LogicalPosition, Manager, PhysicalPosition, PhysicalSize, Runtime, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

/// Canonical Tauri window label for the 34px topmost remote-control mini pill.
pub const MINI_PILL_LABEL: &str = "mini-pill";

/// Fixed logical height of the mini pill (per docs/04-DESIGN.md & docs/06-Detailed-Design.md § 7.2).
pub const MINI_PILL_HEIGHT_PX: f64 = 34.0;

/// Default logical width of the mini pill.
pub const MINI_PILL_WIDTH_PX: f64 = 360.0;

/// Global emergency stop hotkey on Windows (revokes L3 -> L2 in <= 20 ms).
pub const EMERGENCY_HOTKEY_WINDOWS: &str = "Ctrl+Alt+Shift+F10";

/// Global emergency stop hotkey on macOS (revokes L3 -> L2 in <= 20 ms).
pub const EMERGENCY_HOTKEY_MACOS: &str = "Control+Option+Shift+F10";

/// Returns the current host OS [`Platform`].
pub const fn current_platform() -> Platform {
    #[cfg(target_os = "macos")]
    {
        Platform::Macos
    }
    #[cfg(not(target_os = "macos"))]
    {
        Platform::Windows
    }
}

/// Returns the platform-appropriate global emergency stop hotkey accelerator string.
pub const fn current_emergency_hotkey() -> &'static str {
    match current_platform() {
        Platform::Windows => EMERGENCY_HOTKEY_WINDOWS,
        Platform::Macos => EMERGENCY_HOTKEY_MACOS,
    }
}

/// Builder specification for the 34px non-activating topmost mini pill window.
#[derive(Debug, Clone, PartialEq)]
pub struct MiniPillSpec {
    pub label: String,
    pub url: String,
    pub width: f64,
    pub height: f64,
    pub always_on_top: bool,
    pub decorations: bool,
    pub focus: bool,
    pub resizable: bool,
    pub skip_taskbar: bool,
}

impl Default for MiniPillSpec {
    fn default() -> Self {
        Self {
            label: MINI_PILL_LABEL.to_owned(),
            url: "index.html?view=mini-pill".to_owned(),
            width: MINI_PILL_WIDTH_PX,
            height: MINI_PILL_HEIGHT_PX,
            always_on_top: true,
            decorations: false,
            focus: false,
            resizable: false,
            skip_taskbar: true,
        }
    }
}

/// Pure coordinate conversion matching `ll_input::pill_geometry::native_window_rect_to_display_bounds`.
///
/// - Windows: preserves `WinVirtualPx` physical virtual-desktop pixels.
/// - macOS: divides physical Retina pixels by `scale_factor` into `MacGlobalPt` logical points.
pub fn window_rect_to_display_bounds(
    phys_x: i32,
    phys_y: i32,
    phys_w: u32,
    phys_h: u32,
    scale_factor: f64,
    platform: Platform,
) -> DisplayBounds {
    match platform {
        Platform::Windows => DisplayBounds {
            x: phys_x,
            y: phys_y,
            width: i32::try_from(phys_w).unwrap_or(i32::MAX),
            height: i32::try_from(phys_h).unwrap_or(i32::MAX),
            coord_space: DisplayCoordSpace::WinVirtualPx,
        },
        Platform::Macos => {
            let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
                scale_factor
            } else {
                1.0
            };
            DisplayBounds {
                x: (phys_x as f64 / scale).round() as i32,
                y: (phys_y as f64 / scale).round() as i32,
                width: (phys_w as f64 / scale).round().max(0.0) as i32,
                height: (phys_h as f64 / scale).round().max(0.0) as i32,
                coord_space: DisplayCoordSpace::MacGlobalPt,
            }
        }
    }
}

/// Ensures the hidden, non-activating 34px `"mini-pill"` window exists.
pub fn ensure_mini_pill_window<R: Runtime>(
    app: &AppHandle<R>,
    spec: &MiniPillSpec,
) -> tauri::Result<WebviewWindow<R>> {
    if let Some(existing) = app.get_webview_window(&spec.label) {
        return Ok(existing);
    }

    WebviewWindowBuilder::new(
        app,
        &spec.label,
        WebviewUrl::App(std::path::PathBuf::from(&spec.url)),
    )
    .title("轻播远程控制条")
    .inner_size(spec.width, spec.height)
    .always_on_top(spec.always_on_top)
    .decorations(spec.decorations)
    .focused(spec.focus)
    .focusable(false)
    .visible_on_all_workspaces(true)
    .resizable(spec.resizable)
    .skip_taskbar(spec.skip_taskbar)
    .visible(false)
    .build()
}

/// Reads the live outer bounds of `window` in the platform's authoritative `DisplayBounds`
/// coordinate space for `RemoteGuard::update_pill_rect`.
pub fn extract_pill_display_bounds<R: Runtime>(window: &WebviewWindow<R>) -> Option<DisplayBounds> {
    if !window.is_visible().unwrap_or(false) {
        return None;
    }
    let pos = window.outer_position().ok()?;
    let size = window.outer_size().ok()?;
    let scale = window.scale_factor().ok()?;
    if !(scale.is_finite() && scale > 0.0) {
        return None;
    }
    Some(window_rect_to_display_bounds(
        pos.x,
        pos.y,
        size.width,
        size.height,
        scale,
        current_platform(),
    ))
}

/// A grant may use this exact shown window, not a later replacement with the same label.
pub struct PreparedMiniPill {
    pub bounds: DisplayBounds,
    #[cfg(target_os = "windows")]
    pub native_identity: WindowsMiniPillIdentity,
}

/// The identity, never visibility, is captured off the per-input hot path.
/// A window property ties this opaque HWND to its lifetime and this grant;
/// Windows discards properties when the window is destroyed. A recycled HWND
/// cannot authenticate a later window, even within this process.
#[cfg(target_os = "windows")]
#[derive(Debug)]
pub struct WindowsMiniPillIdentity {
    hwnd: usize,
    cookie: usize,
}

#[cfg(target_os = "windows")]
mod win_visibility {
    use std::{
        ffi::c_void,
        sync::{Mutex, OnceLock},
    };

    pub static PROPERTY_WRITE_GATE: Mutex<()> = Mutex::new(());

    pub type Hwnd = *mut c_void;
    pub type Handle = *mut c_void;

    #[link(name = "user32")]
    extern "system" {
        pub fn GetWindowThreadProcessId(hwnd: Hwnd, process_id: *mut u32) -> u32;
        pub fn IsWindowVisible(hwnd: Hwnd) -> i32;
        pub fn IsIconic(hwnd: Hwnd) -> i32;
        pub fn SetPropW(hwnd: Hwnd, key: *const u16, value: Handle) -> i32;
        pub fn GetPropW(hwnd: Hwnd, key: *const u16) -> Handle;
        pub fn RemovePropW(hwnd: Hwnd, key: *const u16) -> Handle;
    }

    pub fn property_key() -> &'static [u16] {
        static KEY: OnceLock<Vec<u16>> = OnceLock::new();
        KEY.get_or_init(|| {
            "LightLive.RemoteControl.MiniPillGrant.v1"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect()
        })
    }

    pub fn own_window(hwnd: Hwnd) -> bool {
        let mut pid = 0;
        // SAFETY: HWND is an opaque OS handle (never dereferenced); pid points
        // to a writable u32 and the API returns zero for invalid windows.
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) != 0 && pid == std::process::id() }
    }
}

#[cfg(target_os = "windows")]
impl WindowsMiniPillIdentity {
    fn bind(hwnd: usize) -> Option<Self> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COOKIE: AtomicUsize = AtomicUsize::new(1);
        let mut cookie = COOKIE.load(Ordering::Relaxed);
        loop {
            match COOKIE.compare_exchange_weak(
                cookie,
                cookie.checked_add(1)?,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cookie = actual,
            }
        }
        let identity = Self { hwnd, cookie };
        let hwnd = hwnd as win_visibility::Hwnd;
        // Serialize the property writers, never the hot-path visibility reads:
        // an old grant's Drop must not remove a new grant's cookie between its
        // comparison and RemovePropW. The guard drops before identity on error.
        {
            let _gate = win_visibility::PROPERTY_WRITE_GATE.lock().ok()?;
            if !win_visibility::own_window(hwnd) {
                return None;
            }
            // SAFETY: The key is stable, NUL-terminated UTF-16. SetProp stores the
            // integer cookie as an opaque HANDLE value and does not dereference it.
            if unsafe {
                win_visibility::SetPropW(
                    hwnd,
                    win_visibility::property_key().as_ptr(),
                    cookie as win_visibility::Handle,
                ) == 0
            } {
                return None;
            }
        }
        identity.is_live_visible().then_some(identity)
    }

    /// Live, kernel/window-manager backed checks. These user32 queries do not
    /// synchronously dispatch a Tauri event to the WebView's busy UI thread.
    /// A missing, hidden, minimized, destroyed or rebound window fails closed.
    pub fn is_live_visible(&self) -> bool {
        let hwnd = self.hwnd as win_visibility::Hwnd;
        if !win_visibility::own_window(hwnd) {
            return false;
        }
        let key = win_visibility::property_key().as_ptr();
        // SAFETY: All HWNDs and HANDLEs are opaque values; the API accepts
        // stale handles and fails, and the UTF-16 key has static storage.
        unsafe {
            win_visibility::GetPropW(hwnd, key) as usize == self.cookie
                && win_visibility::IsWindowVisible(hwnd) != 0
                && win_visibility::IsIconic(hwnd) == 0
                && win_visibility::GetPropW(hwnd, key) as usize == self.cookie
        }
    }

    /// Retire the identity before hiding/revoking; do not remove a replacement's cookie.
    fn invalidate(&self) {
        let Ok(_gate) = win_visibility::PROPERTY_WRITE_GATE.lock() else {
            return;
        };
        let hwnd = self.hwnd as win_visibility::Hwnd;
        if !win_visibility::own_window(hwnd) {
            return;
        }
        let key = win_visibility::property_key().as_ptr();
        // SAFETY: As above. No property value is dereferenced or freed.
        unsafe {
            if win_visibility::GetPropW(hwnd, key) as usize == self.cookie {
                win_visibility::RemovePropW(hwnd, key);
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsMiniPillIdentity {
    fn drop(&mut self) {
        self.invalidate();
    }
}

/// Positions the 34px mini pill centered at the top edge of `locked_display` and shows it
/// without stealing keyboard focus. Returns the active pill rect for `RemoteGuard::update_pill_rect`.
pub async fn show_mini_pill_on_display<R: Runtime>(
    app: &AppHandle<R>,
    locked_display: DisplayBounds,
) -> tauri::Result<Option<PreparedMiniPill>> {
    let spec = MiniPillSpec::default();
    let window = ensure_mini_pill_window(app, &spec)?;

    if locked_display.width <= 0 || locked_display.height <= 0 {
        window.hide()?;
        return Ok(None);
    }
    let monitors = window.available_monitors()?;
    // The global physical point to CG logical point conversion is not affine
    // across mixed-scale macOS monitors. Fail closed rather than shield a wrong
    // rect. This restriction can be removed after native NSScreen validation.
    if locked_display.coord_space == DisplayCoordSpace::MacGlobalPt
        && monitors.iter().any(|m| {
            (m.scale_factor() - monitors.first().map_or(1.0, |f| f.scale_factor())).abs() > 0.001
        })
    {
        window.hide()?;
        return Ok(None);
    }
    let target = monitors.iter().find(|monitor| {
        let p = monitor.position();
        let size = monitor.size();
        let rect = window_rect_to_display_bounds(
            p.x,
            p.y,
            size.width,
            size.height,
            monitor.scale_factor(),
            current_platform(),
        );
        rect.coord_space == locked_display.coord_space
            && rect.contains(locked_display.x, locked_display.y)
            && rect.contains(
                locked_display.x.saturating_add(locked_display.width - 1),
                locked_display.y.saturating_add(locked_display.height - 1),
            )
    });
    let Some(target) = target else {
        window.hide()?;
        return Ok(None);
    };
    let scale = target.scale_factor();
    if !(scale.is_finite() && scale > 0.0) {
        window.hide()?;
        return Ok(None);
    }
    let origin = pill_origin_for_display(locked_display, scale);
    let Some((origin_x, origin_y, pill_w, pill_h)) = origin else {
        window.hide()?;
        return Ok(None);
    };
    match locked_display.coord_space {
        DisplayCoordSpace::WinVirtualPx => {
            window.set_position(PhysicalPosition::new(origin_x, origin_y))?;
            window.set_size(PhysicalSize::new(pill_w as u32, pill_h as u32))?;
        }
        DisplayCoordSpace::MacGlobalPt => {
            window.set_position(LogicalPosition::new(origin_x as f64, origin_y as f64))?;
            window.set_size(tauri::LogicalSize::new(pill_w as f64, pill_h as f64))?;
        }
    }

    window.set_always_on_top(true)?;
    window.show()?;
    let actual = extract_pill_display_bounds(&window);
    let valid = actual.is_some_and(|r| {
        r.coord_space == locked_display.coord_space
            && r.width > 0
            && r.height > 0
            && locked_display.contains(r.x, r.y)
            && locked_display.contains(
                r.x.saturating_add(r.width - 1),
                r.y.saturating_add(r.height - 1),
            )
    });
    if !valid {
        window.hide()?;
        return Ok(None);
    }
    let Some(bounds) = actual else {
        window.hide()?;
        return Ok(None);
    };
    #[cfg(target_os = "windows")]
    let native_identity = {
        // Only at grant setup, never per native input. Resolve and tag the
        // authoritative Tauri window on its owning UI thread so a concurrently
        // destroyed/recreated same-label window cannot be bound in its place.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let target = window.clone();
        window.run_on_main_thread(move || {
            let identity = target
                .hwnd()
                .ok()
                .and_then(|hwnd| WindowsMiniPillIdentity::bind(hwnd.0 as usize));
            let _ = tx.send(identity);
        })?;
        let Some(identity) = rx.await.ok().flatten() else {
            window.hide()?;
            return Ok(None);
        };
        identity
    };
    Ok(Some(PreparedMiniPill {
        bounds,
        #[cfg(target_os = "windows")]
        native_identity,
    }))
}

/// Pure sizing in the target monitor's coordinate space. Never use the
/// previously occupied monitor's DPI for Windows placement.
fn pill_origin_for_display(display: DisplayBounds, scale: f64) -> Option<(i32, i32, i32, i32)> {
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let factor = if display.coord_space == DisplayCoordSpace::WinVirtualPx {
        scale
    } else {
        1.0
    };
    let w = (MINI_PILL_WIDTH_PX * factor).round() as i32;
    let h = (MINI_PILL_HEIGHT_PX * factor).round() as i32;
    if w <= 0 || h <= 0 || display.width < w || display.height < h {
        return None;
    }
    Some((
        display.x.checked_add((display.width - w) / 2)?,
        display.y,
        w,
        h,
    ))
}

/// Hides the 34px mini pill window (caller should also clear `RemoteGuard::update_pill_rect(None)`).
pub fn hide_mini_pill<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window(MINI_PILL_LABEL) {
        let _ = window.hide();
    }
}

/// Window-event adapter for `lib.rs::on_window_event`:
/// whenever `"mini-pill"` moves, resizes, or closes, converts its native outer rect into
/// `DisplayBounds` and delivers it to `on_pill_rect` (wired directly into `RemoteGuard`).
pub fn handle_mini_pill_window_event<R: Runtime>(
    window: &WebviewWindow<R>,
    event: &WindowEvent,
    on_pill_rect: impl FnOnce(Option<DisplayBounds>),
) {
    if window.label() != MINI_PILL_LABEL {
        return;
    }
    match event {
        WindowEvent::Moved(_)
        | WindowEvent::Resized(_)
        | WindowEvent::ScaleFactorChanged { .. } => {
            on_pill_rect(extract_pill_display_bounds(window));
        }
        WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed => {
            on_pill_rect(None);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real user32 lifetime semantics, without Tauri/WebView or a visible test
    /// surface near the user's workspace. Verifies the hot-path gate against
    /// hidden, destroyed, and same-HWND re-bound windows.
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_visibility_checks_live_window_and_exact_binding() {
        use std::{ffi::c_void, ptr};
        use win_visibility::Hwnd;

        #[link(name = "user32")]
        extern "system" {
            fn CreateWindowExW(
                ex_style: u32,
                class_name: *const u16,
                window_name: *const u16,
                style: u32,
                x: i32,
                y: i32,
                width: i32,
                height: i32,
                parent: Hwnd,
                menu: *mut c_void,
                instance: *mut c_void,
                param: *mut c_void,
            ) -> Hwnd;
            fn ShowWindow(hwnd: Hwnd, command: i32) -> i32;
            fn DestroyWindow(hwnd: Hwnd) -> i32;
        }

        struct TestWindow(Hwnd);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                // SAFETY: this test owns the window and remains on its creator
                // thread; null is used after a successful explicit destruction.
                if !self.0.is_null() {
                    unsafe { DestroyWindow(self.0) };
                }
            }
        }

        let class: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: predefined Win32 STATIC class, valid NUL-terminated strings,
        // nullable optional handles; off-screen nonactivating tool window.
        let mut window = TestWindow(unsafe {
            CreateWindowExW(
                0x0800_0080, // WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW
                class.as_ptr(),
                [0_u16].as_ptr(),
                0x8000_0000, // WS_POPUP, initially hidden
                -32000,
                -32000,
                10,
                10,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        });
        assert!(!window.0.is_null());
        assert!(WindowsMiniPillIdentity::bind(window.0 as usize).is_none());
        // SAFETY: The live test-owned HWND accepts ShowWindow on this thread.
        unsafe { ShowWindow(window.0, 4) }; // SW_SHOWNOACTIVATE
        let first = WindowsMiniPillIdentity::bind(window.0 as usize).unwrap();
        assert!(first.is_live_visible());
        let second = WindowsMiniPillIdentity::bind(window.0 as usize).unwrap();
        assert!(!first.is_live_visible());
        drop(first);
        assert!(second.is_live_visible());
        // SAFETY: same test-owned window, SW_HIDE then SW_SHOWNOACTIVATE.
        unsafe { ShowWindow(window.0, 0) };
        assert!(!second.is_live_visible());
        unsafe { ShowWindow(window.0, 4) };
        assert!(second.is_live_visible());
        second.invalidate();
        assert!(!second.is_live_visible());
        drop(second);
        let third = WindowsMiniPillIdentity::bind(window.0 as usize).unwrap();
        // SAFETY: same thread that created this window.
        assert_ne!(unsafe { DestroyWindow(window.0) }, 0);
        window.0 = ptr::null_mut();
        assert!(!third.is_live_visible());
        assert!(WindowsMiniPillIdentity::bind(0).is_none());
    }

    #[test]
    fn mini_pill_spec_defaults_match_security_contract() {
        let spec = MiniPillSpec::default();
        assert_eq!(spec.label, "mini-pill");
        assert_eq!(spec.height, 34.0);
        assert!(spec.always_on_top);
        assert!(!spec.decorations);
        assert!(!spec.focus);
        assert!(!spec.resizable);
        assert!(spec.skip_taskbar);
        assert_eq!(EMERGENCY_HOTKEY_WINDOWS, "Ctrl+Alt+Shift+F10");
        assert_eq!(EMERGENCY_HOTKEY_MACOS, "Control+Option+Shift+F10");
    }

    #[test]
    fn pill_uses_target_monitor_dpi_and_negative_desktop_origin() {
        let display = DisplayBounds {
            x: -2560,
            y: -200,
            width: 2560,
            height: 1440,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        };
        assert_eq!(
            pill_origin_for_display(display, 1.5),
            Some((-1550, -200, 540, 51))
        );
        assert_eq!(pill_origin_for_display(display, f64::NAN), None);
        assert!(pill_origin_for_display(
            DisplayBounds {
                width: 100,
                ..display
            },
            1.5
        )
        .is_none());
    }

    #[test]
    fn pill_rect_conversion_matches_mac_retina_and_win_virtual_px() {
        let mac = window_rect_to_display_bounds(1368, 0, 720, 68, 2.0, Platform::Macos);
        assert_eq!(
            mac,
            DisplayBounds {
                x: 684,
                y: 0,
                width: 360,
                height: 34,
                coord_space: DisplayCoordSpace::MacGlobalPt,
            }
        );

        let win = window_rect_to_display_bounds(-1550, 0, 540, 51, 1.5, Platform::Windows);
        assert_eq!(
            win,
            DisplayBounds {
                x: -1550,
                y: 0,
                width: 540,
                height: 51,
                coord_space: DisplayCoordSpace::WinVirtualPx,
            }
        );
    }
}
