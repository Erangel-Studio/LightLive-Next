//! 34px topmost mini-pill coordinate conversion & emergency hotkey constants.
//!
//! Ensures the host's 34px control pill protection rectangle (`RemoteGuard::pill_rect`)
//! is always expressed in the EXACT same coordinate space as `locked_display`:
//! - Windows: `WinVirtualPx` physical virtual-desktop pixels (including negative secondary coords)
//! - macOS: `MacGlobalPt` logical points matching `CGDisplayBounds` (dividing out Retina scale)

use ll_proto::{DisplayBounds, DisplayCoordSpace, Platform, PILL_GUARD_MARGIN_PX};

/// Window label for the auxiliary 34px non-activating remote-control mini pill.
pub const MINI_PILL_WINDOW_LABEL: &str = "mini-pill";

/// Fixed height of the host remote-control mini pill (logical pt / px).
pub const MINI_PILL_HEIGHT_PT: u32 = 34;

/// Default width of the host remote-control mini pill (logical pt / px).
pub const MINI_PILL_DEFAULT_WIDTH_PT: u32 = 360;

/// Global emergency stop hotkey string on Windows.
pub const EMERGENCY_HOTKEY_WINDOWS: &str = "Ctrl+Alt+Shift+F10";

/// Global emergency stop hotkey string on macOS.
pub const EMERGENCY_HOTKEY_MACOS: &str = "Control+Option+Shift+F10";

pub const fn emergency_hotkey_for_platform(platform: Platform) -> &'static str {
    match platform {
        Platform::Windows => EMERGENCY_HOTKEY_WINDOWS,
        Platform::Macos => EMERGENCY_HOTKEY_MACOS,
    }
}

/// Converts a native Tauri window outer rect (`PhysicalPosition` / `PhysicalSize` + `scale_factor`)
/// into a `DisplayBounds` matching the platform's authoritative `RemoteGuard::locked_display`
/// coordinate space.
///
/// - `Platform::Windows`: keeps raw physical virtual-desktop pixels (`DisplayCoordSpace::WinVirtualPx`).
/// - `Platform::Macos`: divides physical Retina backing pixels by `scale_factor` into logical
///   `DisplayCoordSpace::MacGlobalPt` points so hit-testing aligns 1:1 with `CGDisplayBounds`.
pub fn native_window_rect_to_display_bounds(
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

/// Computes the top-centered `(x, y)` origin for placing a mini pill of `pill_width`
/// at the top edge of `display` (in `display`'s coordinate space).
pub fn compute_centered_top_pill_origin(display: DisplayBounds, pill_width: i32) -> (i32, i32) {
    let offset_x = ((display.width - pill_width) / 2).max(0);
    (display.x.saturating_add(offset_x), display.y)
}

/// Returns the expanded `+4px` (`PILL_GUARD_MARGIN_PX`) remote-click rejection zone.
pub fn pill_guard_bounds(pill_rect: DisplayBounds) -> DisplayBounds {
    pill_rect.inflate(PILL_GUARD_MARGIN_PX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_retina_2x_converts_physical_pixels_to_global_logical_points() {
        // 1728x1117 MacBook Pro Retina (2x): pill centered at logical x=684, y=0, 360x34 pt
        // Tauri outer_position/outer_size reports physical pixels: (1368, 0), 720x68
        let bounds =
            native_window_rect_to_display_bounds(1368, 0, 720, 68, 2.0, Platform::Macos);
        assert_eq!(
            bounds,
            DisplayBounds {
                x: 684,
                y: 0,
                width: 360,
                height: 34,
                coord_space: DisplayCoordSpace::MacGlobalPt,
            }
        );

        // Guard zone expands by +4pt on all sides -> [680..1048) x [-4..38)
        let guard = pill_guard_bounds(bounds);
        assert!(guard.contains(684, 34));
        assert!(guard.contains(684, 37));
        assert!(!guard.contains(684, 38));
    }

    #[test]
    fn macos_secondary_negative_display_retina_conversion() {
        // Left secondary display at logical x=-1920, pill at logical (-1140, 0), physical 2x (-2280, 0)
        let bounds =
            native_window_rect_to_display_bounds(-2280, 0, 720, 68, 2.0, Platform::Macos);
        assert_eq!(bounds.x, -1140);
        assert_eq!(bounds.y, 0);
        assert_eq!(bounds.width, 360);
        assert_eq!(bounds.height, 34);
        assert_eq!(bounds.coord_space, DisplayCoordSpace::MacGlobalPt);
    }

    #[test]
    fn windows_preserves_virtual_desktop_physical_pixels_regardless_of_dpi() {
        // Left secondary 150% DPI monitor at x=-2560: Windows locked_display uses WinVirtualPx,
        // so pill_rect MUST remain in physical pixels (not divided by 1.5!).
        let bounds =
            native_window_rect_to_display_bounds(-1550, 0, 540, 51, 1.5, Platform::Windows);
        assert_eq!(
            bounds,
            DisplayBounds {
                x: -1550,
                y: 0,
                width: 540,
                height: 51,
                coord_space: DisplayCoordSpace::WinVirtualPx,
            }
        );
    }

    #[test]
    fn invalid_scale_factor_falls_back_safely() {
        let bounds =
            native_window_rect_to_display_bounds(100, 20, 360, 34, 0.0, Platform::Macos);
        assert_eq!(bounds.x, 100);
        assert_eq!(bounds.width, 360);
        assert_eq!(bounds.height, 34);

        let nan_bounds =
            native_window_rect_to_display_bounds(100, 20, 360, 34, f64::NAN, Platform::Macos);
        assert_eq!(nan_bounds, bounds);
    }

    #[test]
    fn centered_top_origin_and_hotkeys() {
        let display = DisplayBounds {
            x: -2560,
            y: 0,
            width: 2560,
            height: 1440,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        };
        assert_eq!(compute_centered_top_pill_origin(display, 360), (-1460, 0));
        assert_eq!(
            emergency_hotkey_for_platform(Platform::Windows),
            "Ctrl+Alt+Shift+F10"
        );
        assert_eq!(
            emergency_hotkey_for_platform(Platform::Macos),
            "Control+Option+Shift+F10"
        );
    }
}
