//! Thin, transparent Windows `user32::SendInput` native injector.
//!
//! Enforces docs/06-Detailed-Design.md § 5.3.2 & § 7.2:
//! - Multi-monitor negative-coordinate support via `GetSystemMetrics(SM_XVIRTUALSCREEN..SM_CYVIRTUALSCREEN)`
//!   and `MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
//! - Hardware scan codes with explicit `KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY` for arrows,
//!   navigation keys, Right Ctrl/Alt, Meta, NumpadEnter, and NumpadDivide.
//! - Chinese IME commit via `KEYEVENTF_UNICODE` UTF-16 pairs.
//! - 5-second throttled UIPI detection returning `LL_E_CTRL_ELEVATED_WINDOW` when `SendInput == 0`.

use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::sync::Mutex;

use ll_proto::{
    DisplayBounds, DisplayCoordSpace, ErrorCode, InputInjectorPort, LlError, MouseButton, Platform,
};

use crate::keymap::{map_key_code_cross_os, web_code_to_win_scancode};
use crate::uipi::ElevatedWindowNotifier;
use crate::WheelAccumulator;

const INPUT_MOUSE: u32 = 0;
const INPUT_KEYBOARD: u32 = 1;

const MOUSEEVENTF_MOVE: u32 = 0x0001;
const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
const MOUSEEVENTF_XDOWN: u32 = 0x0080;
const MOUSEEVENTF_XUP: u32 = 0x0100;
const MOUSEEVENTF_WHEEL: u32 = 0x0800;
const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;

const XBUTTON1: u32 = 0x0001;
const XBUTTON2: u32 = 0x0002;
const WHEEL_DELTA: f64 = 120.0;

const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
const KEYEVENTF_KEYUP: u32 = 0x0002;
const KEYEVENTF_UNICODE: u32 = 0x0004;
const KEYEVENTF_SCANCODE: u32 = 0x0008;

const SM_XVIRTUALSCREEN: i32 = 76;
const SM_YVIRTUALSCREEN: i32 = 77;
const SM_CXVIRTUALSCREEN: i32 = 78;
const SM_CYVIRTUALSCREEN: i32 = 79;

#[repr(C)]
#[derive(Clone, Copy)]
struct MouseInput {
    dx: i32,
    dy: i32,
    mouse_data: u32,
    dw_flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KeybdInput {
    w_vk: u16,
    w_scan: u16,
    dw_flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct HardwareInput {
    u_msg: u32,
    w_param_l: u16,
    w_param_h: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
union InputUnion {
    mi: MouseInput,
    ki: KeybdInput,
    hi: HardwareInput,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Input {
    r#type: u32,
    u: InputUnion,
}

#[link(name = "user32")]
extern "system" {
    fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
    fn GetSystemMetrics(n_index: i32) -> i32;
}

/// Queries the full Windows virtual desktop bounding box (supporting negative x/y
/// coordinates on left or top secondary monitors).
pub fn query_virtual_desktop_bounds() -> DisplayBounds {
    unsafe {
        DisplayBounds {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            coord_space: DisplayCoordSpace::WinVirtualPx,
        }
    }
}

/// Thin Windows `SendInput` implementation of `InputInjectorPort`.
pub struct WinInputInjector {
    uipi: ElevatedWindowNotifier,
    /// Remembers the effective mapped code injected for each pressed raw Web `code`
    /// so `ReleaseAction::KeyUp` always releases the exact scancode that was pressed.
    active_key_map: Mutex<HashMap<String, String>>,
    held_buttons: Mutex<HashSet<MouseButton>>,
    wheel: Mutex<WheelAccumulator>,
}

impl Default for WinInputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl WinInputInjector {
    pub fn new() -> Self {
        Self {
            uipi: ElevatedWindowNotifier::new(),
            active_key_map: Mutex::new(HashMap::new()),
            held_buttons: Mutex::new(HashSet::new()),
            wheel: Mutex::new(WheelAccumulator::default()),
        }
    }

    pub fn reset_uipi_throttle(&self) {
        self.uipi.reset();
    }

    fn send_inputs(&self, inputs: &[Input]) -> Result<(), LlError> {
        if inputs.is_empty() {
            return Ok(());
        }
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<Input>() as i32,
            )
        };
        if sent as usize != inputs.len() {
            // Capture GetLastError immediately. SendInput does not identify UIPI
            // reliably; an incomplete batch is never a successful delivery.
            let os_error = std::io::Error::last_os_error();
            if sent == 0 && os_error.raw_os_error() == Some(5) {
                if let Some(err) = self.uipi.try_notify() {
                    return Err(err);
                }
            }
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                format!("SendInput delivered {sent}/{}: {os_error}", inputs.len()),
            ));
        }
        Ok(())
    }

    fn make_mouse_input(dx: i32, dy: i32, mouse_data: u32, dw_flags: u32) -> Input {
        Input {
            r#type: INPUT_MOUSE,
            u: InputUnion {
                mi: MouseInput {
                    dx,
                    dy,
                    mouse_data,
                    dw_flags,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        }
    }

    fn make_key_input(w_scan: u16, dw_flags: u32) -> Input {
        Input {
            r#type: INPUT_KEYBOARD,
            u: InputUnion {
                ki: KeybdInput {
                    w_vk: 0,
                    w_scan,
                    dw_flags,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        }
    }
}

impl InputInjectorPort for WinInputInjector {
    fn move_abs(&self, px: i32, py: i32, bounds: DisplayBounds) -> Result<(), LlError> {
        if bounds.coord_space != DisplayCoordSpace::WinVirtualPx
            || bounds.width <= 0
            || bounds.height <= 0
        {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "Windows injector requires DisplayCoordSpace::WinVirtualPx",
            ));
        }
        let clamped_x = px.clamp(bounds.x, bounds.x.saturating_add((bounds.width - 1).max(0)));
        let clamped_y = py.clamp(
            bounds.y,
            bounds.y.saturating_add((bounds.height - 1).max(0)),
        );
        let virtual_desktop = query_virtual_desktop_bounds();
        let (abs_x, abs_y) =
            DisplayBounds::to_win_virtualdesk_abs(clamped_x, clamped_y, virtual_desktop);
        let input = Self::make_mouse_input(
            abs_x,
            abs_y,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        );
        self.send_inputs(&[input])
    }

    fn move_rel(&self, dx: i16, dy: i16) -> Result<(), LlError> {
        let input = Self::make_mouse_input(dx as i32, dy as i32, 0, MOUSEEVENTF_MOVE);
        self.send_inputs(&[input])
    }

    fn mouse_button(&self, button: MouseButton, down: bool) -> Result<(), LlError> {
        let mut held = self.held_buttons.lock().unwrap_or_else(|e| e.into_inner());
        if !down && !held.contains(&button) {
            return Ok(());
        }
        let (flags, data) = match (button, down) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
            (MouseButton::X1, false) => (MOUSEEVENTF_XUP, XBUTTON1),
            (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
            (MouseButton::X2, false) => (MOUSEEVENTF_XUP, XBUTTON2),
        };
        let input = Self::make_mouse_input(0, 0, data, flags);
        self.send_inputs(&[input])?;
        if down {
            held.insert(button);
        } else {
            held.remove(&button);
        }
        Ok(())
    }

    fn mouse_wheel(&self, dx: f64, dy: f64) -> Result<(), LlError> {
        if !dx.is_finite() || !dy.is_finite() {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = *wheel;
        // A 100 CSS-pixel movement equals WHEEL_DELTA; Win32 vertical is
        // positive up and horizontal positive right. Preserve sub-detent units.
        let (h_delta, v_delta) =
            next.accumulate(dx / 100.0 * WHEEL_DELTA, -dy / 100.0 * WHEEL_DELTA);
        let mut inputs = Vec::with_capacity(2);
        if v_delta != 0 {
            inputs.push(Self::make_mouse_input(
                0,
                0,
                v_delta as u32,
                MOUSEEVENTF_WHEEL,
            ));
        }
        if h_delta != 0 {
            inputs.push(Self::make_mouse_input(
                0,
                0,
                h_delta as u32,
                MOUSEEVENTF_HWHEEL,
            ));
        }
        self.send_inputs(&inputs)?;
        *wheel = next;
        Ok(())
    }

    fn key_event(&self, code: &str, down: bool, smart_cross_os_map: bool) -> Result<(), LlError> {
        let mut map = self
            .active_key_map
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A release from this adapter must correspond to a press the OS accepted.
        if !down && !map.contains_key(code) {
            return Ok(());
        }
        let effective_code = map.get(code).cloned().unwrap_or_else(|| {
            map_key_code_cross_os(code, smart_cross_os_map, Platform::Windows).to_owned()
        });

        let Some(scan) = web_code_to_win_scancode(&effective_code) else {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "unsupported native keyboard code",
            ));
        };

        let mut flags = KEYEVENTF_SCANCODE;
        if scan.extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = Self::make_key_input(scan.scancode, flags);
        self.send_inputs(&[input])?;
        if down {
            map.insert(code.to_owned(), effective_code);
        } else {
            map.remove(code);
        }
        Ok(())
    }

    fn ime_commit(&self, text: &str) -> Result<(), LlError> {
        if text.len() > 512 {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if text.is_empty() {
            return Ok(());
        }
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let mut inputs = Vec::with_capacity(utf16.len() * 2);
        for unit in utf16 {
            inputs.push(Self::make_key_input(unit, KEYEVENTF_UNICODE));
            inputs.push(Self::make_key_input(
                unit,
                KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
            ));
        }
        self.send_inputs(&inputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_native_key_is_rejected_without_injection() {
        let injector = WinInputInjector::new();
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
    fn native_wheel_units_have_expected_direction_and_subdetents() {
        let mut acc = WheelAccumulator::default();
        assert_eq!(
            acc.accumulate(0.25 / 100.0 * WHEEL_DELTA, -0.25 / 100.0 * WHEEL_DELTA),
            (0, 0)
        );
        assert_eq!(
            acc.accumulate(1.0 / 100.0 * WHEEL_DELTA, -1.0 / 100.0 * WHEEL_DELTA),
            (1, -1)
        );
        assert_eq!(
            acc.accumulate(100.0 / 100.0 * WHEEL_DELTA, -100.0 / 100.0 * WHEEL_DELTA),
            (120, -120)
        );
    }
}
