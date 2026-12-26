//! LightLive-Next native remote input injection, keymap, UIPI throttling,
//! lock/sleep guard, and 34px mini-pill geometry conversion.

pub mod gamepad;
pub mod keymap;
pub mod mock;
pub mod pill_geometry;
pub mod session_monitor;
pub mod uipi;

#[cfg(target_os = "macos")]
pub mod mac_inject;
#[cfg(target_os = "windows")]
pub mod win_inject;

pub use gamepad::{
    apply_deadzone, apply_default_deadzone, apply_watchdog_frames,
    create_platform_gamepad_injector, decode_gamepad_frame, encode_gamepad_frame,
    encode_gamepad_frame_into, gamepad_buttons, grabs_host_keyboard_mouse, is_gamepad_only_scope,
    validate_gamepad_scope_for_source, GamepadDriverStatus, GamepadFrameDecision, GamepadInjector,
    GamepadSlotManager, GamepadSlotState, GamepadStateFrame, GamepadWatchdog, MockGamepadInjector,
    PlatformGamepadInjector, DEFAULT_RADIAL_DEADZONE, GAMEPAD_AXIS_CENTER_MS,
    GAMEPAD_BUTTON_RELEASE_MS, GAMEPAD_MAX_SLOTS, GAMEPAD_WIRE_LEN, GAMEPAD_WIRE_TYPE,
    UNSUPPORTED_HOST_OS_HINT_ZH, VIGEM_MISSING_HINT_ZH,
};
pub use keymap::{
    is_supported_key, map_key_code_cross_os, should_smart_map, web_code_to_mac_keycode,
    web_code_to_win_scancode, WinScanCode,
};
pub use ll_proto::InputInjectorPort;
pub use mock::{execute_guard_action, execute_releases, MockInputInjector, RecordedInputEvent};
pub use pill_geometry::{
    compute_centered_top_pill_origin, emergency_hotkey_for_platform,
    native_window_rect_to_display_bounds, pill_guard_bounds, EMERGENCY_HOTKEY_MACOS,
    EMERGENCY_HOTKEY_WINDOWS, MINI_PILL_DEFAULT_WIDTH_PT, MINI_PILL_HEIGHT_PT,
    MINI_PILL_WINDOW_LABEL,
};
pub use session_monitor::{
    revoke_reason_for_power_event, SessionPowerCallback, SessionPowerEvent, SessionPowerMonitor,
};
pub use uipi::{ElevatedWindowNotifier, UIPI_THROTTLE_MS};

#[cfg(target_os = "macos")]
pub use mac_inject::{is_accessibility_trusted, MacInputInjector};
#[cfg(target_os = "windows")]
pub use win_inject::{query_virtual_desktop_bounds, WinInputInjector};

// Wire wheel deltas have CSS-pixel semantics. Convert to each native axis
// while carrying only the sub-unit remainder; never synthesize a complete
// Windows detent from a fractional movement.
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
#[derive(Clone, Copy, Default)]
struct WheelAccumulator {
    x: f64,
    y: f64,
}

#[cfg(any(test, target_os = "macos", target_os = "windows"))]
impl WheelAccumulator {
    fn accumulate(&mut self, x_units: f64, y_units: f64) -> (i32, i32) {
        fn axis(remainder: &mut f64, units: f64) -> i32 {
            let total = (*remainder + units).clamp(i32::MIN as f64, i32::MAX as f64);
            let whole = total.trunc() as i32;
            *remainder = total - f64::from(whole);
            whole
        }
        (axis(&mut self.x, x_units), axis(&mut self.y, y_units))
    }
}

/// Constructs the platform's native [`InputInjectorPort`] implementation.
pub fn create_native_injector() -> Box<dyn InputInjectorPort> {
    #[cfg(target_os = "windows")]
    {
        Box::new(WinInputInjector::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(MacInputInjector::new())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Box::new(UnsupportedInjector)
    }
}

/// A production OS without a backend must not acknowledge input it discarded.
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
struct UnsupportedInjector;
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
impl UnsupportedInjector {
    fn unsupported() -> Result<(), ll_proto::LlError> {
        Err(ll_proto::LlError::with_detail(
            ll_proto::ErrorCode::InvalidState,
            "remote input unsupported on this host",
        ))
    }
}
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
impl InputInjectorPort for UnsupportedInjector {
    fn move_abs(
        &self,
        _: i32,
        _: i32,
        _: ll_proto::DisplayBounds,
    ) -> Result<(), ll_proto::LlError> {
        Self::unsupported()
    }
    fn move_rel(&self, _: i16, _: i16) -> Result<(), ll_proto::LlError> {
        Self::unsupported()
    }
    fn mouse_button(&self, _: ll_proto::MouseButton, _: bool) -> Result<(), ll_proto::LlError> {
        Self::unsupported()
    }
    fn mouse_wheel(&self, _: f64, _: f64) -> Result<(), ll_proto::LlError> {
        Self::unsupported()
    }
    fn key_event(&self, _: &str, _: bool, _: bool) -> Result<(), ll_proto::LlError> {
        Self::unsupported()
    }
    fn ime_commit(&self, _: &str) -> Result<(), ll_proto::LlError> {
        Self::unsupported()
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::WheelAccumulator;

    #[test]
    fn fractional_wheel_units_accumulate_without_amplification() {
        let mut acc = WheelAccumulator::default();
        for _ in 0..3 {
            assert_eq!(acc.accumulate(0.25, -0.25), (0, 0));
        }
        assert_eq!(acc.accumulate(0.25, -0.25), (1, -1));
        assert_eq!(acc.accumulate(-0.5, 0.5), (0, 0));
        assert_eq!(acc.accumulate(0.5, -0.5), (0, 0));
    }

    #[test]
    fn axes_and_direction_are_independent() {
        let mut acc = WheelAccumulator::default();
        assert_eq!(acc.accumulate(1.75, -0.25), (1, 0));
        assert_eq!(acc.accumulate(0.25, -0.75), (1, -1));
        assert_eq!(acc.accumulate(-200.0, 120.0), (-200, 120));
        assert_eq!(acc.accumulate(0.0, 0.0), (0, 0));
    }

    #[test]
    fn extremes_remain_bounded() {
        let mut acc = WheelAccumulator::default();
        assert_eq!(acc.accumulate(f64::MAX, -f64::MAX), (i32::MAX, i32::MIN));
        assert_eq!(acc.accumulate(0.0, 0.0), (0, 0));
    }
}
