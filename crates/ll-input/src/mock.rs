//! Deterministic `MockInputInjector` and canonical `GuardAction` / `ReleaseAction` executors.
//!
//! Enforces docs/06-Detailed-Design.md § 5.3.2 atomic move-before-click / move-before-wheel
//! so a dropped unreliable `ABS_MOVE` packet can never cause a misdirected click or scroll.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use ll_proto::{DisplayBounds, ErrorCode, InputInjectorPort, LlError, MouseButton, Platform};
use ll_room::{GuardAction, ReleaseAction};

use crate::keymap::map_key_code_cross_os;
use crate::uipi::ElevatedWindowNotifier;

/// Every event recorded by [`MockInputInjector`] for deterministic verification.
#[derive(Debug, Clone, PartialEq)]
pub enum RecordedInputEvent {
    MoveAbs {
        px: i32,
        py: i32,
        bounds: DisplayBounds,
    },
    MoveRel {
        dx: i16,
        dy: i16,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    MouseWheel {
        dx: f64,
        dy: f64,
    },
    KeyEvent {
        raw_code: String,
        mapped_code: String,
        down: bool,
        smart_cross_os_map: bool,
    },
    ImeCommit {
        text: String,
    },
}

/// Executes a single `RemoteGuard`-approved [`GuardAction`] against any [`InputInjectorPort`].
///
/// Guarantees § 5.3.2 **atomic move before click / wheel**:
/// - `GuardAction::MouseBtn` always calls `move_abs(px, py, bounds)` BEFORE `mouse_button(button, down)`.
/// - `GuardAction::Wheel` always calls `move_abs(px, py, bounds)` BEFORE `mouse_wheel(dx, dy)`.
pub fn execute_guard_action(
    injector: &dyn InputInjectorPort,
    action: &GuardAction,
) -> Result<(), LlError> {
    match action {
        GuardAction::Release(releases) => execute_releases(injector, releases)
            .into_iter()
            .next()
            .map_or(Ok(()), Err),
        GuardAction::MoveAbs { px, py, bounds } => injector.move_abs(*px, *py, *bounds),
        GuardAction::MoveRel { dx, dy } => injector.move_rel(*dx, *dy),
        GuardAction::MouseBtn {
            px,
            py,
            bounds,
            button,
            down,
        } => {
            if let Err(e) = injector.move_abs(*px, *py, *bounds) {
                // A failed positioning operation must not leave a prior remote
                // press stuck. Never synthesize a down if positioning failed.
                if !down {
                    injector.mouse_button(*button, false)?;
                }
                return Err(e);
            }
            injector.mouse_button(*button, *down)
        }
        GuardAction::Wheel {
            px,
            py,
            bounds,
            dx,
            dy,
        } => {
            injector.move_abs(*px, *py, *bounds)?;
            injector.mouse_wheel(*dx, *dy)
        }
        GuardAction::Key {
            code,
            down,
            smart_cross_os_map,
        } => injector.key_event(code, *down, *smart_cross_os_map),
        GuardAction::ImeCommit(text) => injector.ime_commit(text),
        GuardAction::Pong { .. } => Ok(()),
        GuardAction::Gamepad { .. } => Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "gamepad input requires the gamepad slot adapter",
        )),
    }
}

/// Executes every [`ReleaseAction`] emitted by `RemoteGuard::{pause, revoke, activate}`
/// to guarantee zero stuck keys/buttons. Never aborts early if a single release returns an error.
pub fn execute_releases(
    injector: &dyn InputInjectorPort,
    releases: &[ReleaseAction],
) -> Vec<LlError> {
    let mut errors = Vec::new();
    for release in releases {
        let res = match release {
            ReleaseAction::KeyUp(code) => injector.key_event(code, false, false),
            ReleaseAction::MouseUp(button) => injector.mouse_button(*button, false),
            ReleaseAction::GamepadResetAll => Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "gamepad reset requires the gamepad slot adapter",
            )),
        };
        if let Err(err) = res {
            errors.push(err);
        }
    }
    errors
}

#[derive(Default)]
struct MockState {
    events: Vec<RecordedInputEvent>,
    active_key_map: HashMap<String, String>,
    held_keys: BTreeSet<String>,
    held_buttons: BTreeSet<u8>,
}

impl MockState {
    fn btn_id(button: MouseButton) -> u8 {
        match button {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
            MouseButton::X1 => 3,
            MouseButton::X2 => 4,
        }
    }
}

/// Deterministic mock injector recording all calls, tracking held keys/buttons,
/// and supporting simulated Windows UIPI (5s throttled) and macOS Accessibility failures.
pub struct MockInputInjector {
    host_platform: Platform,
    state: Mutex<MockState>,
    simulate_uipi: AtomicBool,
    simulate_accessibility_denied: AtomicBool,
    clock_ms: AtomicU64,
    uipi: ElevatedWindowNotifier,
}

impl Default for MockInputInjector {
    fn default() -> Self {
        Self::new(Platform::Windows)
    }
}

impl MockInputInjector {
    pub fn new(host_platform: Platform) -> Self {
        Self {
            host_platform,
            state: Mutex::new(MockState::default()),
            simulate_uipi: AtomicBool::new(false),
            simulate_accessibility_denied: AtomicBool::new(false),
            clock_ms: AtomicU64::new(0),
            uipi: ElevatedWindowNotifier::new(),
        }
    }

    pub fn set_clock_ms(&self, now_ms: u64) {
        self.clock_ms.store(now_ms, Ordering::SeqCst);
    }

    pub fn set_simulate_uipi(&self, blocked: bool) {
        self.simulate_uipi.store(blocked, Ordering::SeqCst);
    }

    pub fn set_simulate_accessibility_denied(&self, denied: bool) {
        self.simulate_accessibility_denied
            .store(denied, Ordering::SeqCst);
    }

    pub fn reset_uipi_throttle(&self) {
        self.uipi.reset();
    }

    pub fn take_events(&self) -> Vec<RecordedInputEvent> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut st.events)
    }

    pub fn events(&self) -> Vec<RecordedInputEvent> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .events
            .clone()
    }

    pub fn held_keys(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held_keys
            .iter()
            .cloned()
            .collect()
    }

    pub fn held_button_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held_buttons
            .len()
    }

    pub fn has_any_held_input(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.held_keys.is_empty() || !st.held_buttons.is_empty()
    }

    fn check_simulated_os_block(&self) -> Result<(), LlError> {
        if self.simulate_accessibility_denied.load(Ordering::SeqCst) {
            return Err(LlError::new(ErrorCode::CtrlAccessibilityDenied));
        }
        if self.simulate_uipi.load(Ordering::SeqCst) {
            let now_ms = self.clock_ms.load(Ordering::SeqCst);
            if let Some(err) = self.uipi.try_notify_at(now_ms) {
                return Err(err);
            }
            // Throttle the elevated-window hint, never acknowledge lost input.
            return Err(LlError::new(ErrorCode::Internal));
        }
        Ok(())
    }
}

impl InputInjectorPort for MockInputInjector {
    fn move_abs(&self, px: i32, py: i32, bounds: DisplayBounds) -> Result<(), LlError> {
        self.check_simulated_os_block()?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.events
            .push(RecordedInputEvent::MoveAbs { px, py, bounds });
        Ok(())
    }

    fn move_rel(&self, dx: i16, dy: i16) -> Result<(), LlError> {
        self.check_simulated_os_block()?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.events.push(RecordedInputEvent::MoveRel { dx, dy });
        Ok(())
    }

    fn mouse_button(&self, button: MouseButton, down: bool) -> Result<(), LlError> {
        self.check_simulated_os_block()?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = MockState::btn_id(button);
        if down {
            st.held_buttons.insert(id);
        } else {
            st.held_buttons.remove(&id);
        }
        st.events
            .push(RecordedInputEvent::MouseButton { button, down });
        Ok(())
    }

    fn mouse_wheel(&self, dx: f64, dy: f64) -> Result<(), LlError> {
        self.check_simulated_os_block()?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.events.push(RecordedInputEvent::MouseWheel { dx, dy });
        Ok(())
    }

    fn key_event(&self, code: &str, down: bool, smart_cross_os_map: bool) -> Result<(), LlError> {
        self.check_simulated_os_block()?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mapped = if down {
            let mapped = map_key_code_cross_os(code, smart_cross_os_map, self.host_platform);
            st.active_key_map.insert(code.to_owned(), mapped.to_owned());
            st.held_keys.insert(mapped.to_owned());
            mapped.to_owned()
        } else {
            let prev = st.active_key_map.remove(code).unwrap_or_else(|| {
                map_key_code_cross_os(code, smart_cross_os_map, self.host_platform).to_owned()
            });
            st.held_keys.remove(&prev);
            prev
        };
        st.events.push(RecordedInputEvent::KeyEvent {
            raw_code: code.to_owned(),
            mapped_code: mapped,
            down,
            smart_cross_os_map,
        });
        Ok(())
    }

    fn ime_commit(&self, text: &str) -> Result<(), LlError> {
        self.check_simulated_os_block()?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.events.push(RecordedInputEvent::ImeCommit {
            text: text.to_owned(),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ll_proto::{
        CtrlRealtimePacket, CtrlRealtimePayload, CtrlReliableMsg, DisplayCoordSpace, SCOPE_KM,
    };
    use ll_room::{RemoteGuard, RevokeReason};

    use crate::pill_geometry::native_window_rect_to_display_bounds;

    fn win_left_display() -> DisplayBounds {
        DisplayBounds {
            x: -2560,
            y: 0,
            width: 2560,
            height: 1440,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        }
    }

    #[test]
    fn mock_injector_executes_full_remote_guard_actions_with_atomic_move_before_click_and_wheel() {
        let mut guard = RemoteGuard::new();
        guard.set_hotkey_registered(true);
        let disp = win_left_display();
        let (ep, _) = guard
            .activate("peerB".into(), SCOPE_KM, SCOPE_KM, Some(disp), 1_000)
            .unwrap();
        let injector = MockInputInjector::new(Platform::Windows);

        // 1. Reliable MouseBtn -> MUST inject MoveAbs BEFORE MouseButton
        let click = CtrlReliableMsg::MouseBtn {
            control_epoch: ep,
            seq: 1,
            down: true,
            button: MouseButton::Left,
            x_norm: 0.5,
            y_norm: 0.5,
        };
        let action = guard
            .handle_reliable(&"peerB".into(), &click, 1_100)
            .unwrap();
        execute_guard_action(&injector, &action).unwrap();

        // 2. Reliable Wheel -> MUST inject MoveAbs BEFORE MouseWheel
        let wheel = CtrlReliableMsg::Wheel {
            control_epoch: ep,
            seq: 2,
            dx: 0.0,
            dy: 120.0,
            x_norm: 0.25,
            y_norm: 0.75,
        };
        let action = guard
            .handle_reliable(&"peerB".into(), &wheel, 1_150)
            .unwrap();
        execute_guard_action(&injector, &action).unwrap();

        // 3. Realtime RelDelta
        let rel = CtrlRealtimePacket {
            flags: 1,
            control_epoch: ep,
            seq: 1,
            payload: CtrlRealtimePayload::RelDelta { dx: -15, dy: 22 },
        };
        let action = guard.handle_realtime(&"peerB".into(), &rel, 1_200).unwrap();
        execute_guard_action(&injector, &action).unwrap();

        // 4. Cross-OS Cmd+C (Mac -> Win) + IME commit
        let cmd_down = CtrlReliableMsg::Key {
            control_epoch: ep,
            seq: 3,
            down: true,
            code: "MetaLeft".into(),
            repeat: false,
            smart_cross_os_map: true,
        };
        let action = guard
            .handle_reliable(&"peerB".into(), &cmd_down, 1_250)
            .unwrap();
        execute_guard_action(&injector, &action).unwrap();

        let ime = CtrlReliableMsg::ImeCommit {
            control_epoch: ep,
            seq: 4,
            text: "你好轻播".into(),
        };
        let action = guard.handle_reliable(&"peerB".into(), &ime, 1_300).unwrap();
        execute_guard_action(&injector, &action).unwrap();

        let events = injector.take_events();
        assert_eq!(events.len(), 7);
        assert!(matches!(events[0], RecordedInputEvent::MoveAbs { .. }));
        assert_eq!(
            events[1],
            RecordedInputEvent::MouseButton {
                button: MouseButton::Left,
                down: true,
            }
        );
        assert!(matches!(events[2], RecordedInputEvent::MoveAbs { .. }));
        assert_eq!(
            events[3],
            RecordedInputEvent::MouseWheel { dx: 0.0, dy: 120.0 }
        );
        assert_eq!(events[4], RecordedInputEvent::MoveRel { dx: -15, dy: 22 });
        assert_eq!(
            events[5],
            RecordedInputEvent::KeyEvent {
                raw_code: "MetaLeft".into(),
                mapped_code: "ControlLeft".into(),
                down: true,
                smart_cross_os_map: true,
            }
        );
        assert_eq!(
            events[6],
            RecordedInputEvent::ImeCommit {
                text: "你好轻播".into(),
            }
        );

        // Revoke releases both Left mouse button AND ControlLeft (via tracked MetaLeft -> ControlLeft)!
        let (_ep2, releases) = guard.revoke(RevokeReason::EmergencyHotkey);
        let errs = execute_releases(&injector, &releases);
        assert!(errs.is_empty());
        assert!(!injector.has_any_held_input());
        let rel_events = injector.take_events();
        assert!(rel_events.contains(&RecordedInputEvent::KeyEvent {
            raw_code: "MetaLeft".into(),
            mapped_code: "ControlLeft".into(),
            down: false,
            smart_cross_os_map: false,
        }));
        assert!(rel_events.contains(&RecordedInputEvent::MouseButton {
            button: MouseButton::Left,
            down: false,
        }));
    }

    #[test]
    fn stress_test_50x_rapid_hold_and_emergency_release_zero_stuck_keys() {
        let mut guard = RemoteGuard::new();
        guard.set_hotkey_registered(true);
        let disp = DisplayBounds {
            x: 0,
            y: 0,
            width: 1728,
            height: 1117,
            coord_space: DisplayCoordSpace::MacGlobalPt,
        };
        // Simulate 2x Retina pill rect converted to MacGlobalPt
        let pill = native_window_rect_to_display_bounds(1368, 0, 720, 68, 2.0, Platform::Macos);
        guard.update_pill_rect(Some(pill));

        let injector = MockInputInjector::new(Platform::Macos);
        let keys = [
            "KeyW",
            "KeyA",
            "KeyS",
            "KeyD",
            "ShiftLeft",
            "ControlLeft",
            "MetaLeft",
            "ArrowUp",
            "Space",
        ];
        let buttons = [MouseButton::Left, MouseButton::Right, MouseButton::Middle];

        let mut now_ms = 10_000u64;
        for round in 0..50u32 {
            let (ep, prev_releases) = guard
                .activate("peerB".into(), SCOPE_KM, SCOPE_KM, Some(disp), now_ms)
                .unwrap();
            assert!(prev_releases.is_empty());

            // Press a mix of regular, extended, cross-OS-mapped keys and mouse buttons
            let smart_map = round % 2 == 0;
            for (idx, key) in keys.iter().enumerate() {
                now_ms += 5;
                let msg = CtrlReliableMsg::Key {
                    control_epoch: ep,
                    seq: (idx + 1) as u32,
                    down: true,
                    code: (*key).to_owned(),
                    repeat: false,
                    smart_cross_os_map: smart_map,
                };
                if let Some(act) = guard.handle_reliable(&"peerB".into(), &msg, now_ms) {
                    execute_guard_action(&injector, &act).unwrap();
                }
            }
            for (idx, btn) in buttons.iter().enumerate() {
                now_ms += 5;
                let msg = CtrlReliableMsg::MouseBtn {
                    control_epoch: ep,
                    seq: (100 + idx) as u32,
                    down: true,
                    button: *btn,
                    x_norm: 0.5,
                    y_norm: 0.5,
                };
                if let Some(act) = guard.handle_reliable(&"peerB".into(), &msg, now_ms) {
                    execute_guard_action(&injector, &act).unwrap();
                }
            }

            assert!(injector.has_any_held_input());

            // Alternate between EmergencyHotkey, HostLockOrSleep, and HeartbeatTimeout revokes
            let reason = match round % 3 {
                0 => RevokeReason::EmergencyHotkey,
                1 => RevokeReason::HostLockOrSleep,
                _ => RevokeReason::HeartbeatTimeout,
            };
            let (_ep_next, releases) = guard.revoke(reason);
            let errs = execute_releases(&injector, &releases);
            assert!(errs.is_empty(), "round {round}: unexpected release errors");
            assert!(
                !injector.has_any_held_input(),
                "round {round}: stuck keys={:?}, stuck buttons={}",
                injector.held_keys(),
                injector.held_button_count()
            );
            assert!(guard.pressed.is_empty());
            now_ms += 50;
        }
    }

    #[test]
    fn mock_uipi_simulation_throttles_every_5_seconds() {
        let injector = MockInputInjector::new(Platform::Windows);
        injector.set_simulate_uipi(true);

        injector.set_clock_ms(1_000);
        let err = injector.move_rel(10, 0).unwrap_err();
        assert_eq!(err.code, ErrorCode::CtrlElevatedWindow);

        // Within 5s: no repeat elevation hint; delivery still fails.
        injector.set_clock_ms(3_500);
        assert_eq!(
            injector.move_rel(10, 0).unwrap_err().code,
            ErrorCode::Internal
        );
        assert!(!injector.has_any_held_input());

        // At +5s: emits LL_E_CTRL_ELEVATED_WINDOW again
        injector.set_clock_ms(6_000);
        let err2 = injector.key_event("KeyA", true, false).unwrap_err();
        assert_eq!(err2.code, ErrorCode::CtrlElevatedWindow);
    }
}
