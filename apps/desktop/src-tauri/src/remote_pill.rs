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

/// Positions the 34px mini pill centered at the top edge of `locked_display` and shows it
/// without stealing keyboard focus. Returns the active pill rect for `RemoteGuard::update_pill_rect`.
pub fn show_mini_pill_on_display<R: Runtime>(
    app: &AppHandle<R>,
    locked_display: DisplayBounds,
) -> tauri::Result<Option<DisplayBounds>> {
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
    Ok(actual)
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
