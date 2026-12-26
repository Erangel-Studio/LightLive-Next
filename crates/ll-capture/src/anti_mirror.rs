//! Anti-Hall-of-Mirrors geometry helpers.
//!
//! When the user shares an entire display, LightLive hides the local mirror preview
//! if the application's own window is mostly (>50% by area) on that display.

use ll_proto::DisplayBounds;

/// Computes the intersection area between two rectangles in the same coordinate space.
///
/// Returns `0` when coordinate spaces differ, either rectangle is degenerate
/// (`width <= 0 || height <= 0`), or the rectangles do not overlap.
pub fn intersection_area(a: DisplayBounds, b: DisplayBounds) -> u128 {
    if a.coord_space != b.coord_space {
        return 0;
    }
    if a.width <= 0 || a.height <= 0 || b.width <= 0 || b.height <= 0 {
        return 0;
    }

    let ax0 = i64::from(a.x);
    let ay0 = i64::from(a.y);
    let ax1 = ax0 + i64::from(a.width);
    let ay1 = ay0 + i64::from(a.height);

    let bx0 = i64::from(b.x);
    let by0 = i64::from(b.y);
    let bx1 = bx0 + i64::from(b.width);
    let by1 = by0 + i64::from(b.height);

    let ix0 = ax0.max(bx0);
    let iy0 = ay0.max(by0);
    let ix1 = ax1.min(bx1);
    let iy1 = ay1.min(by1);

    if ix1 <= ix0 || iy1 <= iy0 {
        return 0;
    }

    u128::try_from(ix1 - ix0).unwrap_or(0) * u128::try_from(iy1 - iy0).unwrap_or(0)
}

/// Returns `true` when strictly more than 50% of `window_rect`'s area overlaps `display`.
///
/// Correctly handles multi-monitor negative coordinates (e.g., a left 2K monitor at
/// `x = -2560` or top monitor at `y = -1440`) and rejects mismatched coordinate spaces
/// (`WinVirtualPx` vs `MacGlobalPt`) or degenerate rectangles.
pub fn is_window_mostly_on_display(window_rect: DisplayBounds, display: DisplayBounds) -> bool {
    if window_rect.coord_space != display.coord_space {
        return false;
    }
    if window_rect.width <= 0
        || window_rect.height <= 0
        || display.width <= 0
        || display.height <= 0
    {
        return false;
    }

    let overlap = intersection_area(window_rect, display);
    let window_area = u128::try_from(window_rect.width).unwrap_or(0)
        * u128::try_from(window_rect.height).unwrap_or(0);

    // Strictly greater than 50% of the window area: overlap * 2 > window_area.
    overlap.saturating_mul(2) > window_area
}

/// Returns the fraction in `[0.0, 1.0]` of `window_rect`'s area overlapping `display`.
pub fn window_overlap_ratio(window_rect: DisplayBounds, display: DisplayBounds) -> f64 {
    if window_rect.coord_space != display.coord_space
        || window_rect.width <= 0
        || window_rect.height <= 0
        || display.width <= 0
        || display.height <= 0
    {
        return 0.0;
    }
    let overlap = intersection_area(window_rect, display) as f64;
    let window_area = (f64::from(window_rect.width)) * (f64::from(window_rect.height));
    (overlap / window_area).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use ll_proto::DisplayCoordSpace;

    use super::*;

    fn win_rect(x: i32, y: i32, width: i32, height: i32) -> DisplayBounds {
        DisplayBounds {
            x,
            y,
            width,
            height,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        }
    }

    fn mac_rect(x: i32, y: i32, width: i32, height: i32) -> DisplayBounds {
        DisplayBounds {
            x,
            y,
            width,
            height,
            coord_space: DisplayCoordSpace::MacGlobalPt,
        }
    }

    #[test]
    fn fully_inside_primary_and_negative_left_display() {
        let left_2k = win_rect(-2560, 0, 2560, 1440);
        let primary_4k = win_rect(0, 0, 3840, 2160);

        let win_on_left = win_rect(-2000, 200, 1280, 800);
        assert!(is_window_mostly_on_display(win_on_left, left_2k));
        assert!(!is_window_mostly_on_display(win_on_left, primary_4k));

        let win_on_primary = win_rect(100, 100, 1280, 800);
        assert!(is_window_mostly_on_display(win_on_primary, primary_4k));
        assert!(!is_window_mostly_on_display(win_on_primary, left_2k));
    }

    #[test]
    fn straddling_boundary_uses_strict_fifty_percent_threshold() {
        let left_2k = win_rect(-2560, 0, 2560, 1440);
        let primary_4k = win_rect(0, 0, 3840, 2160);

        // Exactly 50% on left (-500..0) and 50% on primary (0..500): neither is strictly > 50%.
        let exact_half = win_rect(-500, 100, 1000, 800);
        assert!(!is_window_mostly_on_display(exact_half, left_2k));
        assert!(!is_window_mostly_on_display(exact_half, primary_4k));
        assert!((window_overlap_ratio(exact_half, left_2k) - 0.5).abs() < f64::EPSILON);

        // 501px on left, 499px on primary -> mostly on left.
        let slightly_left = win_rect(-501, 100, 1000, 800);
        assert!(is_window_mostly_on_display(slightly_left, left_2k));
        assert!(!is_window_mostly_on_display(slightly_left, primary_4k));

        // 499px on left, 501px on primary -> mostly on primary.
        let slightly_right = win_rect(-499, 100, 1000, 800);
        assert!(!is_window_mostly_on_display(slightly_right, left_2k));
        assert!(is_window_mostly_on_display(slightly_right, primary_4k));
    }

    #[test]
    fn rejects_mismatched_coord_space_and_degenerate_rects() {
        let mac_display = mac_rect(0, 0, 1512, 982);
        let win_window = win_rect(100, 100, 800, 600);
        assert!(!is_window_mostly_on_display(win_window, mac_display));

        let zero_window = mac_rect(100, 100, 0, 600);
        assert!(!is_window_mostly_on_display(zero_window, mac_display));

        let neg_display = mac_rect(0, 0, -100, 982);
        assert!(!is_window_mostly_on_display(
            mac_rect(0, 0, 100, 100),
            neg_display
        ));
    }

    #[test]
    fn handles_top_negative_monitor_and_partial_offscreen_window() {
        let top_monitor = mac_rect(0, -1080, 1920, 1080);
        // Window partially above top monitor (-1280..-480 => 600px of 800px height inside = 75%).
        let partially_offscreen = mac_rect(200, -1280, 1000, 800);
        assert!(is_window_mostly_on_display(
            partially_offscreen,
            top_monitor
        ));
    }
}
