//! Local safety boundary for remote input. A room write lock spans both the
//! eligibility decision and delivery or release, so a stale down cannot execute
//! after an emergency stop. Never hold the write lock across async or UI calls.

use std::sync::RwLock;

use ll_input::{execute_guard_action, execute_releases};
use ll_proto::{CtrlRealtimePacket, CtrlReliableMsg, ErrorCode, InputInjectorPort, LlError, PeerId};
use ll_room::{GuardAction, ReleaseAction, RevokeReason, RoomSession};

fn lock_error() -> LlError {
    LlError::new(ErrorCode::Internal)
}

/// Release all requested inputs, even if a particular one fails. Report any
/// failure instead of announcing that the safety boundary is intact.
pub fn release_locked(input: &dyn InputInjectorPort, releases: &[ReleaseAction]) -> Result<(), LlError> {
    let errors = execute_releases(input, releases);
    errors.into_iter().next().map_or(Ok(()), Err)
}

fn deliver_locked(session: &mut RoomSession, input: &dyn InputInjectorPort, action: GuardAction) -> Result<Option<GuardAction>, LlError> {
    if matches!(action, GuardAction::Pong { .. }) {
        return Ok(Some(action));
    }
    if let Err(error) = execute_guard_action(input, &action) {
        // A failed KeyUp / MouseUp was already removed from the guard's tracker.
        // Include that release explicitly in teardown. Native adapters independently
        // remember actual presses and ignore releases of keys they never held.
        let mut releases = session.on_emergency_hotkey();
        match action {
            GuardAction::Key { code, .. } => releases.push(ReleaseAction::KeyUp(code)),
            GuardAction::MouseBtn { button, .. } => releases.push(ReleaseAction::MouseUp(button)),
            GuardAction::Release(actions) => releases.extend(actions),
            _ => {}
        }
        session.guard.set_hotkey_registered(false);
        release_locked(input, &releases)?;
        return Err(error);
    }
    Ok(None)
}

pub fn handle_reliable_locked(
    session: &RwLock<RoomSession>, input: &dyn InputInjectorPort,
    peer: &PeerId, msg: &CtrlReliableMsg, now_ms: u64,
) -> Result<(), LlError> {
    let mut session = session.write().map_err(|_| lock_error())?;
    if let Some(action) = session.guard.handle_reliable(peer, msg, now_ms) {
        deliver_locked(&mut session, input, action)?;
    }
    Ok(())
}

pub fn handle_realtime_locked(
    session: &RwLock<RoomSession>, input: &dyn InputInjectorPort,
    peer: &PeerId, msg: &CtrlRealtimePacket, now_ms: u64,
) -> Result<Option<GuardAction>, LlError> {
    let mut session = session.write().map_err(|_| lock_error())?;
    match session.guard.handle_realtime(peer, msg, now_ms) {
        Some(action) => deliver_locked(&mut session, input, action),
        None => Ok(None),
    }
}

/// Call before emitting snapshots or hiding UI. Emergency revocation is purely
/// local and does not rely on the signaling channel being connected.
pub fn emergency_stop(session: &RwLock<RoomSession>, input: &dyn InputInjectorPort) -> Result<(), LlError> {
    let mut session = session.write().map_err(|_| lock_error())?;
    let releases = session.on_emergency_hotkey();
    let result = release_locked(input, &releases);
    if result.is_err() { session.guard.set_hotkey_registered(false); }
    result
}

pub fn watchdog_tick(session: &RwLock<RoomSession>, input: &dyn InputInjectorPort, now_ms: u64) -> Result<bool, LlError> {
    let mut session = session.write().map_err(|_| lock_error())?;
    if let Some((_, releases)) = session.guard.tick_watchdog(now_ms) {
        session.on_emergency_hotkey();
        release_locked(input, &releases)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Use in every control teardown path while holding the same session lock.
pub fn revoke_locked(session: &mut RoomSession, input: &dyn InputInjectorPort, reason: RevokeReason) -> Result<(), LlError> {
    let (_, releases) = session.guard.revoke(reason);
    let result = release_locked(input, &releases);
    if result.is_err() { session.guard.set_hotkey_registered(false); }
    result
}

/// Register only from application setup after installing the Rust-only plugin.
/// The caller keeps live control disabled unless all safety prerequisites have
/// independently succeeded. Do not grant the WebView shortcut permissions.
#[cfg(any(target_os = "windows", target_os = "macos"))]
pub fn register_emergency_shortcut<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>, callback: impl Fn() + Send + Sync + 'static,
) -> Result<(), LlError> {
    use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
    let shortcut = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT), Code::F10);
    app.global_shortcut().on_shortcut(shortcut, move |_, _, event| {
        if event.state == ShortcutState::Pressed {
            callback();
        }
    }).map_err(|e| LlError::with_detail(ErrorCode::CtrlHotkeyConflict, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ll_proto::{DisplayBounds, DisplayCoordSpace, SCOPE_KM};
    use ll_input::MockInputInjector;

    #[test]
    fn emergency_releases_and_fences_prior_epoch_without_native_io() {
        let session = RwLock::new(RoomSession::new());
        let injector = MockInputInjector::default();
        let peer = "controller".to_owned();
        let epoch = {
            let mut s = session.write().unwrap();
            s.guard.set_hotkey_registered(true);
            s.guard.activate(peer.clone(), SCOPE_KM, SCOPE_KM, Some(DisplayBounds {
                x: 0, y: 0, width: 1920, height: 1080,
                coord_space: DisplayCoordSpace::WinVirtualPx
            }), 10).unwrap().0
        };
        let key = CtrlReliableMsg::Key {
            control_epoch: epoch, seq: 1, code: "KeyA".to_owned(), down: true,
            repeat: false, smart_cross_os_map: false,
        };
        handle_reliable_locked(&session, &injector, &peer, &key, 11).unwrap();
        assert!(injector.has_any_held_input());
        emergency_stop(&session, &injector).unwrap();
        assert!(!injector.has_any_held_input());
        handle_reliable_locked(&session, &injector, &peer, &key, 12).unwrap();
        assert!(!injector.has_any_held_input());
    }

    #[test]
    fn concurrent_emergency_and_pending_delivery_leave_no_remote_press() {
        for _ in 0..50 {
            let session = RwLock::new(RoomSession::new());
            let injector = MockInputInjector::default();
            let peer = "controller".to_owned();
            let epoch = {
                let mut s = session.write().unwrap();
                s.guard.set_hotkey_registered(true);
                s.guard.activate(peer.clone(), SCOPE_KM, SCOPE_KM, Some(DisplayBounds {
                    x: 0, y: 0, width: 1920, height: 1080,
                    coord_space: DisplayCoordSpace::WinVirtualPx
                }), 10).unwrap().0
            };
            let key = CtrlReliableMsg::Key {
                control_epoch: epoch, seq: 1, code: "KeyA".to_owned(), down: true,
                repeat: false, smart_cross_os_map: false,
            };
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    handle_reliable_locked(&session, &injector, &peer, &key, 11).unwrap();
                });
                barrier.wait();
                emergency_stop(&session, &injector).unwrap();
            });
            assert!(!injector.has_any_held_input());
        }
    }

    #[test]
    fn simulated_delivery_failure_revokes_instead_of_leaving_grant_active() {
        let session = RwLock::new(RoomSession::new());
        let injector = MockInputInjector::default();
        let peer = "controller".to_owned();
        let epoch = {
            let mut s = session.write().unwrap();
            s.guard.set_hotkey_registered(true);
            s.guard.activate(peer.clone(), SCOPE_KM, SCOPE_KM, Some(DisplayBounds {
                x: 0, y: 0, width: 1920, height: 1080,
                coord_space: DisplayCoordSpace::WinVirtualPx
            }), 10).unwrap().0
        };
        injector.set_simulate_accessibility_denied(true);
        assert!(handle_reliable_locked(&session, &injector, &peer, &CtrlReliableMsg::Key {
            control_epoch: epoch, seq: 1, code: "KeyA".to_owned(), down: true,
            repeat: false, smart_cross_os_map: false,
        }, 12).is_err());
        let s = session.read().unwrap();
        assert_eq!(s.guard.status, ll_room::GuardStatus::Idle);
        assert!(!s.guard.host_hotkey_registered);
        assert!(!injector.has_any_held_input());
    }
}
