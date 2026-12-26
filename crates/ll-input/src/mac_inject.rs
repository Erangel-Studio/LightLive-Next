//! Thin, transparent macOS CoreGraphics (`CGEventPost`) native injector.
//!
//! Enforces docs/06-Detailed-Design.md § 5.3.2 & § 7.2:
//! - Checks Accessibility trust via `AXIsProcessTrusted()`, returning
//!   `LL_E_CTRL_ACCESSIBILITY_DENIED` when missing.
//! - Strictly uses `DisplayCoordSpace::MacGlobalPt` logical points from `CGDisplayBounds`
//!   (NEVER Retina 2x backing pixels).
//! - Posts mouse move/drag/button, scroll wheel, keyboard (with tracked modifier flags),
//!   and Chinese IME commit (`CGEventKeyboardSetUnicodeString`) to `kCGHIDEventTap`.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;

use ll_proto::{
    DisplayBounds, DisplayCoordSpace, ErrorCode, InputInjectorPort, LlError, MouseButton, Platform,
};

use crate::keymap::{map_key_code_cross_os, web_code_to_mac_keycode};
use crate::WheelAccumulator;

type CGEventRef = *mut c_void;
type CGEventSourceRef = *const c_void;

const K_CG_HID_EVENT_TAP: u32 = 0;

// CGEventType constants
const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

// CGMouseButton constants
const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

// CGEventField constants
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;

// CGScrollEventUnit
const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;

// CGEventFlags
const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        ...
    ) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
    // CFIndex is a signed pointer-sized integer on macOS.
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    static kCFBooleanTrue: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> u8;
    static kAXTrustedCheckOptionPrompt: *const c_void;
}

/// Independent effective permission results from the current process. The
/// System Settings toggle alone is not proof of either result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacControlPermissionStatus {
    pub ax_trusted: bool,
    pub post_event_allowed: bool,
}

impl MacControlPermissionStatus {
    pub fn fully_granted(self) -> bool {
        self.ax_trusted && self.post_event_allowed
    }
}

/// Both queries are non-prompting. Evaluate them independently, even when AX
/// is denied, so diagnostics can distinguish trust from event-posting access.
pub fn mac_control_permission_status() -> MacControlPermissionStatus {
    // SAFETY: These public non-prompting system preflight routines accept no
    // arguments and return the current process's effective authorization.
    unsafe {
        MacControlPermissionStatus {
            ax_trusted: AXIsProcessTrusted() != 0,
            post_event_allowed: CGPreflightPostEventAccess(),
        }
    }
}

/// All native injection safety checks keep requiring BOTH actual OS checks.
pub fn is_accessibility_trusted() -> bool {
    mac_control_permission_status().fully_granted()
}

/// Invoked exclusively for an explicit local user request on the app's main
/// thread. Request untrusted AX access first, then event-posting access if AX
/// is already trusted. Only one system request per click; the caller must
/// always recheck both effective permissions rather than trusting its result.
pub fn request_accessibility_access() {
    let status = mac_control_permission_status();
    // SAFETY: all globals are immutable CoreFoundation singletons; the local
    // dictionary retains them using the standard callbacks and is released exactly once.
    unsafe {
        if !status.ax_trusted {
            let keys = [kAXTrustedCheckOptionPrompt];
            let values = [kCFBooleanTrue];
            let options = CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            );
            if !options.is_null() {
                let _ = AXIsProcessTrustedWithOptions(options);
                CFRelease(options);
            }
        } else if !status.post_event_allowed {
            let _ = CGRequestPostEventAccess();
        }
    }
}

#[derive(Default)]
struct MacInjectorState {
    last_cursor: Option<CGPoint>,
    held_buttons: HashSet<MouseButton>,
    active_key_map: HashMap<String, String>,
    held_effective_keys: HashSet<String>,
    wheel: WheelAccumulator,
}

impl MacInjectorState {
    fn modifier_flags(&self) -> u64 {
        let mut flags = 0u64;
        if self.held_effective_keys.contains("ShiftLeft")
            || self.held_effective_keys.contains("ShiftRight")
        {
            flags |= K_CG_EVENT_FLAG_MASK_SHIFT;
        }
        if self.held_effective_keys.contains("ControlLeft")
            || self.held_effective_keys.contains("ControlRight")
        {
            flags |= K_CG_EVENT_FLAG_MASK_CONTROL;
        }
        if self.held_effective_keys.contains("AltLeft")
            || self.held_effective_keys.contains("AltRight")
        {
            flags |= K_CG_EVENT_FLAG_MASK_ALTERNATE;
        }
        if self.held_effective_keys.contains("MetaLeft")
            || self.held_effective_keys.contains("MetaRight")
        {
            flags |= K_CG_EVENT_FLAG_MASK_COMMAND;
        }
        flags
    }

    fn move_event_type(&self) -> (u32, u32) {
        if self.held_buttons.contains(&MouseButton::Left) {
            (K_CG_EVENT_LEFT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_LEFT)
        } else if self.held_buttons.contains(&MouseButton::Right) {
            (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_RIGHT)
        } else if !self.held_buttons.is_empty() {
            (K_CG_EVENT_OTHER_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_CENTER)
        } else {
            (K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT)
        }
    }
}

/// Thin macOS CoreGraphics implementation of `InputInjectorPort`.
pub struct MacInputInjector {
    state: Mutex<MacInjectorState>,
}

impl Default for MacInputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl MacInputInjector {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(MacInjectorState::default()),
        }
    }

    fn ensure_accessibility() -> Result<(), LlError> {
        if !is_accessibility_trusted() {
            return Err(LlError::new(ErrorCode::CtrlAccessibilityDenied));
        }
        Ok(())
    }

    fn current_cursor_point(state: &mut MacInjectorState) -> CGPoint {
        if let Some(pt) = state.last_cursor {
            return pt;
        }
        let pt = unsafe {
            let ev = CGEventCreate(ptr::null());
            if ev.is_null() {
                CGPoint::default()
            } else {
                let loc = CGEventGetLocation(ev);
                CFRelease(ev as *const c_void);
                loc
            }
        };
        state.last_cursor = Some(pt);
        pt
    }

    unsafe fn post_mouse_and_release(event: CGEventRef, flags: u64) -> Result<(), LlError> {
        if !event.is_null() {
            CGEventSetFlags(event, flags);
        }
        Self::post_and_release(event)
    }

    unsafe fn post_and_release(event: CGEventRef) -> Result<(), LlError> {
        if event.is_null() {
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                "CGEventCreate* returned null",
            ));
        }
        CGEventPost(K_CG_HID_EVENT_TAP, event);
        CFRelease(event as *const c_void);
        Ok(())
    }
}

impl InputInjectorPort for MacInputInjector {
    fn move_abs(&self, px: i32, py: i32, bounds: DisplayBounds) -> Result<(), LlError> {
        Self::ensure_accessibility()?;
        if bounds.coord_space != DisplayCoordSpace::MacGlobalPt
            || bounds.width <= 0
            || bounds.height <= 0
        {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "macOS injector requires DisplayCoordSpace::MacGlobalPt logical points",
            ));
        }

        let clamped_x = px.clamp(bounds.x, bounds.x.saturating_add((bounds.width - 1).max(0)));
        let clamped_y = py.clamp(
            bounds.y,
            bounds.y.saturating_add((bounds.height - 1).max(0)),
        );
        let pt = CGPoint {
            x: clamped_x as f64,
            y: clamped_y as f64,
        };

        let (ev_type, btn, flags) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_cursor = Some(pt);
            let (ev_type, btn) = st.move_event_type();
            (ev_type, btn, st.modifier_flags())
        };

        unsafe {
            let ev = CGEventCreateMouseEvent(ptr::null(), ev_type, pt, btn);
            Self::post_mouse_and_release(ev, flags)
        }
    }

    fn move_rel(&self, dx: i16, dy: i16) -> Result<(), LlError> {
        Self::ensure_accessibility()?;
        let (pt, ev_type, btn, flags) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut cur = Self::current_cursor_point(&mut st);
            cur.x += dx as f64;
            cur.y += dy as f64;
            st.last_cursor = Some(cur);
            let (ev_type, btn) = st.move_event_type();
            (cur, ev_type, btn, st.modifier_flags())
        };

        unsafe {
            let ev = CGEventCreateMouseEvent(ptr::null(), ev_type, pt, btn);
            if !ev.is_null() {
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_X, dx as i64);
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_Y, dy as i64);
            }
            Self::post_mouse_and_release(ev, flags)
        }
    }

    fn mouse_button(&self, button: MouseButton, down: bool) -> Result<(), LlError> {
        Self::ensure_accessibility()?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !down && !st.held_buttons.contains(&button) {
            return Ok(());
        }
        let pt = Self::current_cursor_point(&mut st);

        let (ev_type, cg_btn) = match (button, down) {
            (MouseButton::Left, true) => (K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_MOUSE_BUTTON_LEFT),
            (MouseButton::Left, false) => (K_CG_EVENT_LEFT_MOUSE_UP, K_CG_MOUSE_BUTTON_LEFT),
            (MouseButton::Right, true) => (K_CG_EVENT_RIGHT_MOUSE_DOWN, K_CG_MOUSE_BUTTON_RIGHT),
            (MouseButton::Right, false) => (K_CG_EVENT_RIGHT_MOUSE_UP, K_CG_MOUSE_BUTTON_RIGHT),
            (MouseButton::Middle, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, K_CG_MOUSE_BUTTON_CENTER),
            (MouseButton::Middle, false) => (K_CG_EVENT_OTHER_MOUSE_UP, K_CG_MOUSE_BUTTON_CENTER),
            (MouseButton::X1, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 3),
            (MouseButton::X1, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 3),
            (MouseButton::X2, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 4),
            (MouseButton::X2, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 4),
        };

        unsafe {
            let ev = CGEventCreateMouseEvent(ptr::null(), ev_type, pt, cg_btn);
            Self::post_mouse_and_release(ev, st.modifier_flags())?;
        }
        if down {
            st.held_buttons.insert(button);
        } else {
            st.held_buttons.remove(&button);
        }
        Ok(())
    }

    fn mouse_wheel(&self, dx: f64, dy: f64) -> Result<(), LlError> {
        if !dx.is_finite() || !dy.is_finite() {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        Self::ensure_accessibility()?;
        // Web WheelEvent deltaY > 0 scrolls down; CoreGraphics wheel1 < 0 scrolls down.
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = st.wheel;
        let (wheel_x, wheel_y) = next.accumulate(-dx, -dy);
        if wheel_x == 0 && wheel_y == 0 {
            st.wheel = next;
            return Ok(());
        }
        unsafe {
            let ev = CGEventCreateScrollWheelEvent(
                ptr::null(),
                K_CG_SCROLL_EVENT_UNIT_PIXEL,
                2,
                wheel_y,
                wheel_x,
            );
            Self::post_mouse_and_release(ev, st.modifier_flags())?;
        }
        st.wheel = next;
        Ok(())
    }

    fn key_event(&self, code: &str, down: bool, smart_cross_os_map: bool) -> Result<(), LlError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !down && !st.active_key_map.contains_key(code) {
            return Ok(());
        }
        let effective = st.active_key_map.get(code).cloned().unwrap_or_else(|| {
            map_key_code_cross_os(code, smart_cross_os_map, Platform::Macos).to_owned()
        });
        let Some(keycode) = web_code_to_mac_keycode(&effective) else {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "unsupported native keyboard code",
            ));
        };
        Self::ensure_accessibility()?;

        unsafe {
            let ev = CGEventCreateKeyboardEvent(ptr::null(), keycode, down);
            if ev.is_null() {
                return Err(LlError::with_detail(
                    ErrorCode::Internal,
                    "CGEventCreateKeyboardEvent failed",
                ));
            }
            if down {
                st.active_key_map.insert(code.to_owned(), effective.clone());
                st.held_effective_keys.insert(effective);
            } else {
                st.active_key_map.remove(code);
                if !st.active_key_map.values().any(|other| other == &effective) {
                    st.held_effective_keys.remove(&effective);
                }
            }
            CGEventSetFlags(ev, st.modifier_flags());
            Self::post_and_release(ev)
        }
    }

    fn ime_commit(&self, text: &str) -> Result<(), LlError> {
        if text.len() > 512 {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        Self::ensure_accessibility()?;
        if text.is_empty() {
            return Ok(());
        }
        let utf16: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let ev_down = CGEventCreateKeyboardEvent(ptr::null(), 0, true);
            if !ev_down.is_null() {
                CGEventKeyboardSetUnicodeString(ev_down, utf16.len(), utf16.as_ptr());
            }
            Self::post_and_release(ev_down)?;

            let ev_up = CGEventCreateKeyboardEvent(ptr::null(), 0, false);
            if !ev_up.is_null() {
                CGEventKeyboardSetUnicodeString(ev_up, utf16.len(), utf16.as_ptr());
            }
            Self::post_and_release(ev_up)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_control_requires_both_ax_and_post_event_preflight() {
        for ax_trusted in [false, true] {
            for post_event_allowed in [false, true] {
                assert_eq!(
                    MacControlPermissionStatus {
                        ax_trusted,
                        post_event_allowed
                    }
                    .fully_granted(),
                    ax_trusted && post_event_allowed,
                );
            }
        }
    }

    #[test]
    fn tracked_remote_modifiers_apply_to_mouse_events() {
        let mut st = MacInjectorState::default();
        assert_eq!(st.modifier_flags(), 0);
        st.held_effective_keys.insert("ControlLeft".to_owned());
        st.held_effective_keys.insert("MetaRight".to_owned());
        assert_eq!(
            st.modifier_flags(),
            K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_COMMAND
        );
        st.held_effective_keys.remove("ControlLeft");
        assert_eq!(st.modifier_flags(), K_CG_EVENT_FLAG_MASK_COMMAND);
    }

    #[test]
    fn unsupported_native_key_is_rejected_without_injection() {
        let injector = MacInputInjector::new();
        assert_eq!(
            injector
                .key_event("UnknownKeyXYZ", true, false)
                .unwrap_err()
                .code,
            ErrorCode::InvalidState
        );
        assert!(injector.key_event("UnknownKeyXYZ", false, false).is_ok());
    }

    #[test]
    fn mac_injector_rejects_non_mac_global_pt_or_reports_accessibility_denied() {
        let injector = MacInputInjector::new();
        let wrong_bounds = DisplayBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        };
        let err = injector.move_abs(100, 100, wrong_bounds).unwrap_err();
        if is_accessibility_trusted() {
            assert_eq!(err.code, ErrorCode::InvalidState);
        } else {
            assert_eq!(err.code, ErrorCode::CtrlAccessibilityDenied);
        }
    }
}
