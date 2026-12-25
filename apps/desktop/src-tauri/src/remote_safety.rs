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

/// Native gate must be checked under the same room write lock as delivery.
/// External native permission/window readiness checks are additional gates;
/// they are not substitutes for this exact session/authority binding.
fn validate_native_guard_locked(session: &mut RoomSession, input: &dyn InputInjectorPort) -> Result<bool, LlError> {
    use ll_proto::{ControlCoordStatus, RoomPhase, ShareCoordStatus, ShareSourceKind, SCOPE_KM};
    if session.guard.status != ll_room::GuardStatus::Active { return Ok(false); }
    let valid = session.phase == RoomPhase::Active
        && session.self_peer_id.is_some()
        && session.guard.host_hotkey_registered
        && session.local_control.mini_pill_visible
        && session.guard.locked_display.zip(session.guard.pill_rect)
            .is_some_and(|(display,pill)| contains_rect(display,pill))
        && session.coord.as_ref().is_some_and(|coord| {
            coord.control.status == ControlCoordStatus::Active
                && coord.control.control_epoch == session.guard.control_epoch
                && coord.control.host_peer_id == session.self_peer_id
                && coord.share.sharer_peer_id == session.self_peer_id
                && coord.control.controller_peer_id.is_some()
                && coord.control.controller_peer_id == session.guard.controller_peer_id
                && coord.control.granted_scope == SCOPE_KM
                && session.guard.granted_scope == SCOPE_KM
                && coord.share.status == ShareCoordStatus::Active
                && coord.share.source_kind == Some(ShareSourceKind::Display)
        });
    if valid { return Ok(true); }
    let releases = session.on_emergency_hotkey();
    release_locked(input,&releases)?;
    Err(LlError::new(ErrorCode::InvalidState))
}

pub fn handle_native_reliable_locked(
    session: &RwLock<RoomSession>, input: &dyn InputInjectorPort,
    peer: &PeerId, msg: &CtrlReliableMsg, now_ms: u64,
) -> Result<(), LlError> {
    let mut session = session.write().map_err(|_| lock_error())?;
    if !validate_native_guard_locked(&mut session,input)? { return Ok(()); }
    if session.guard.controller_peer_id.as_ref() != Some(peer) { return Ok(()); }
    // Relative capture and native dragging have not been verified to remain
    // inside one display and outside the safety UI. Never enable them on the
    // basis of a frontend claim.
    if matches!(msg, CtrlReliableMsg::FocusState { control_epoch, focused: true, relative_mouse: true }
        if *control_epoch == session.guard.control_epoch) {
        let releases = session.on_emergency_hotkey();
        release_locked(input,&releases)?;
        return Err(LlError::with_detail(ErrorCode::InvalidState,"native relative input is not verified"));
    }
    if !session.guard.pressed.is_empty()
        && matches!(msg, CtrlReliableMsg::MouseBtn { control_epoch, down: true, .. }
            | CtrlReliableMsg::Wheel { control_epoch, .. } if *control_epoch == session.guard.control_epoch)
    {
        let releases = session.on_emergency_hotkey();
        release_locked(input,&releases)?;
        return Err(LlError::with_detail(ErrorCode::InvalidState,"native pointer reposition during held input is not verified"));
    }
    if let Some(action) = session.guard.handle_reliable(peer,msg,now_ms) {
        // Release at the current position; never move while releasing a held
        // native button (which would itself generate a drag).
        let action = match action {
            GuardAction::MouseBtn {button, down: false, ..} =>
                GuardAction::Release(vec![ReleaseAction::MouseUp(button)]),
            other => other,
        };
        deliver_locked(&mut session,input,action)?;
    }
    Ok(())
}

pub fn handle_native_realtime_locked(
    session: &RwLock<RoomSession>, input: &dyn InputInjectorPort,
    peer: &PeerId, msg: &CtrlRealtimePacket, now_ms: u64,
) -> Result<Option<GuardAction>, LlError> {
    use ll_proto::CtrlRealtimePayload;
    let mut session = session.write().map_err(|_| lock_error())?;
    if !validate_native_guard_locked(&mut session,input)? { return Ok(None); }
    if session.guard.controller_peer_id.as_ref() != Some(peer) || msg.control_epoch != session.guard.control_epoch {
        return Ok(None);
    }
    if matches!(msg.payload, CtrlRealtimePayload::RelDelta { .. })
        || (matches!(msg.payload, CtrlRealtimePayload::AbsMove { .. }) && !session.guard.pressed.is_empty()) {
        let releases = session.on_emergency_hotkey();
        release_locked(input,&releases)?;
        return Err(LlError::with_detail(ErrorCode::InvalidState,"native relative movement and held-input drag are not verified"));
    }
    match session.guard.handle_realtime(peer,msg,now_ms) {
        Some(action) => deliver_locked(&mut session,input,action),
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

/// One-use, local-only evidence of a host's explicit approval. Construct in
/// the host command *after* verifying its selected local source is the entire
/// display and after showing/validating the safety pill. Never deserialize this
/// from signaling, never manufacture it from a coordinator snapshot alone.
#[derive(Debug)]
pub struct LocalGrantConsent {
    pub host_peer_id: PeerId,
    pub controller_peer_id: PeerId,
    pub granted_scope: ll_proto::ControlScopeMask,
    pub locked_display: ll_proto::DisplayBounds,
    pub source_display_id: String,
    pub share_epoch: ll_proto::ShareEpoch,
    pub expected_epoch: ll_proto::ControlEpoch,
}

fn contains_rect(outer: ll_proto::DisplayBounds, inner: ll_proto::DisplayBounds) -> bool {
    inner.coord_space == outer.coord_space &&
        outer.width > 0 && outer.height > 0 &&
        inner.width > 0 && inner.height > 0 &&
        inner.x.checked_add(inner.width - 1).zip(inner.y.checked_add(inner.height - 1))
            .is_some_and(|(x, y)| outer.contains(inner.x, inner.y) && outer.contains(x, y))
}

/// Called only after receiving the matching authoritative confirmation of a
/// fresh, local grant. Consumes the approval (including on failure) and never
/// lowers or reuses the locally fenced epoch. The caller must independently
/// verify native permission and power monitor readiness; otherwise no consent.
pub fn activate_confirmed_grant(
    session: &mut RoomSession,
    input: &dyn InputInjectorPort,
    consent: LocalGrantConsent,
    coord: &ll_proto::RoomCoordSnapshot,
    now_ms: u64,
) -> Result<(), LlError> {
    use ll_proto::{ControlCoordStatus, RoomPhase, ShareCoordStatus, ShareSourceKind, SCOPE_KM};
    let exact = session.phase == RoomPhase::Active
        && session.self_peer_id.as_ref() == Some(&consent.host_peer_id)
        && consent.host_peer_id != consent.controller_peer_id
        && coord.peers.iter().any(|peer| peer.peer_id == consent.host_peer_id)
        && coord.peers.iter().any(|peer| peer.peer_id == consent.controller_peer_id)
        && coord.share.status == ShareCoordStatus::Active
        && coord.share.sharer_peer_id.as_ref() == Some(&consent.host_peer_id)
        && coord.share.share_epoch == consent.share_epoch
        && coord.share.source_kind == Some(ShareSourceKind::Display)
        && coord.share.source_display_id.as_deref() == Some(consent.source_display_id.as_str())
        && !consent.source_display_id.is_empty()
        && coord.control.status == ControlCoordStatus::Active
        && coord.control.host_peer_id.as_ref() == Some(&consent.host_peer_id)
        && coord.control.controller_peer_id.as_ref() == Some(&consent.controller_peer_id)
        && consent.granted_scope == SCOPE_KM
        && coord.control.granted_scope == consent.granted_scope
        && coord.control.gamepad_slots.is_empty()
        && coord.control.control_epoch == consent.expected_epoch
        && consent.expected_epoch > session.guard.control_epoch
        && session.guard.host_hotkey_registered
        && session.local_control.mini_pill_visible
        && session.guard.pill_rect.is_some_and(|rect| contains_rect(consent.locked_display, rect));
    if !exact {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    // Stop any previous input before a fresh epoch becomes active. Do not
    // restore delivery if that cleanup failed.
    let releases = session.guard.pressed.drain_all();
    if let Err(error) = release_locked(input, &releases) {
        session.on_emergency_hotkey();
        session.guard.set_hotkey_registered(false);
        return Err(error);
    }
    let (_, releases) = session.guard.activate(
        consent.controller_peer_id, consent.granted_scope, consent.granted_scope,
        Some(consent.locked_display), now_ms,
    )?;
    if let Err(error) = release_locked(input, &releases) {
        session.on_emergency_hotkey();
        session.guard.set_hotkey_registered(false);
        return Err(error);
    }
    // The local guard transition incremented its epoch once. The server may
    // have advanced farther while no local grant existed; bind exactly the
    // verified, strictly newer epoch, never a lower epoch or reused one.
    session.guard.control_epoch = consent.expected_epoch;
    // Native grants always begin in standby, not focused. Only a fresh
    // authenticated focus acknowledgement in this epoch can resume delivery.
    if let Some(peer) = session.guard.controller_peer_id.clone() {
        let _ = session.guard.handle_reliable(&peer, &CtrlReliableMsg::FocusState {
            control_epoch: consent.expected_epoch, focused: false, relative_mouse: false,
        }, now_ms);
    }
    Ok(())
}

/// Authority can take rights away but cannot grant, resume, or migrate them.
/// Revoke on any identity/source/scope change or when the pill is lost. For
/// pause/resume, require a fresh local confirmation before input is restored.
pub fn reconcile_authoritative_control(
    session: &mut RoomSession, input: &dyn InputInjectorPort,
    coord: &ll_proto::RoomCoordSnapshot,
) -> Result<bool, LlError> {
    use ll_proto::{ControlCoordStatus, ShareCoordStatus, ShareSourceKind, SCOPE_KM};
    if session.guard.status == ll_room::GuardStatus::Idle { return Ok(false); }
    let matches_current = coord.control.status == ControlCoordStatus::Active
        && coord.control.control_epoch == session.guard.control_epoch
        && coord.control.host_peer_id.is_some()
        && coord.control.host_peer_id == session.self_peer_id
        && coord.share.sharer_peer_id == session.self_peer_id
        && coord.control.controller_peer_id == session.guard.controller_peer_id
        && coord.control.granted_scope == SCOPE_KM
        && session.guard.granted_scope == SCOPE_KM
        && coord.share.status == ShareCoordStatus::Active
        && coord.share.source_kind == Some(ShareSourceKind::Display)
        && session.coord.as_ref().is_some_and(|old| old.share.share_epoch == coord.share.share_epoch
            && old.share.source_display_id == coord.share.source_display_id)
        && session.guard.host_hotkey_registered
        && session.local_control.mini_pill_visible
        && session.guard.locked_display.zip(session.guard.pill_rect)
            .is_some_and(|(display, pill)| contains_rect(display, pill));
    if matches_current { return Ok(false); }
    revoke_locked(session, input, RevokeReason::SourceChanged)?;
    session.local_control.mini_pill_visible = false;
    session.local_control.relative_mouse_locked = false;
    session.local_control.view_mode = ll_proto::ControlViewMode::None;
    Ok(true)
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

    fn grant_fixture() -> (RoomSession, ll_proto::RoomCoordSnapshot, LocalGrantConsent) {
        use ll_proto::{ControlCoordState, ControlCoordStatus, PeerCapabilities, PeerSummary, Platform,
            RoomCoordSnapshot, RoomPhase, ShareCoordState, ShareCoordStatus, ShareSourceKind};
        let display = DisplayBounds {x: 0, y: 0, width: 1920, height: 1080,
            coord_space: DisplayCoordSpace::WinVirtualPx};
        let mut session = RoomSession::new();
        session.phase = RoomPhase::Active;
        session.self_peer_id = Some("host".into());
        session.guard.set_hotkey_registered(true);
        session.guard.update_pill_rect(Some(DisplayBounds { x: 780, y: 0, width: 360, height: 34, ..display }));
        session.local_control.mini_pill_visible = true;
        let peer = |peer_id: &str, avatar_slot| PeerSummary {
            peer_id: peer_id.into(), avatar_slot, nickname: peer_id.into(), platform: Platform::Windows,
            capabilities: PeerCapabilities { can_share_audio: true, can_be_controlled_km: true,
                can_be_controlled_gamepad: false, can_decode_hevc: false, app_version: "test".into() },
            voice_muted: true, joined_at_ms: 0,
        };
        let coord = RoomCoordSnapshot {
            proto_version: 1, state_epoch: 2, coordinator_peer_id: "host".into(),
            peers: vec![peer("host", 0), peer("controller", 1)],
            share: ShareCoordState { status: ShareCoordStatus::Active, share_epoch: 4,
                sharer_peer_id: Some("host".into()), source_kind: Some(ShareSourceKind::Display),
                source_display_id: Some("D1".into()), display_width: 1920, display_height: 1080,
                ..Default::default() },
            control: ControlCoordState { status: ControlCoordStatus::Active,
                host_peer_id: Some("host".into()), controller_peer_id: Some("controller".into()),
                control_epoch: 9, granted_scope: SCOPE_KM, ..Default::default() },
        };
        let consent = LocalGrantConsent { host_peer_id: "host".into(), controller_peer_id: "controller".into(),
            granted_scope: SCOPE_KM, locked_display: display, source_display_id: "D1".into(),
            share_epoch: 4, expected_epoch: 9 };
        (session, coord, consent)
    }

    #[test]
    fn only_exact_fresh_local_consent_allows_guard_activation() {
        let input = MockInputInjector::default();
        for change in 0..7 {
            let (mut session, mut coord, mut consent) = grant_fixture();
            match change {
                0 => coord.control.control_epoch += 1,
                1 => consent.controller_peer_id = "other".into(),
                2 => coord.share.source_kind = Some(ll_proto::ShareSourceKind::Window),
                3 => session.guard.set_hotkey_registered(false),
                4 => session.guard.update_pill_rect(None),
                5 => coord.share.share_epoch += 1,
                6 => session.guard.control_epoch = consent.expected_epoch,
                _ => unreachable!(),
            }
            assert!(activate_confirmed_grant(&mut session, &input, consent, &coord, 100).is_err());
            assert_eq!(session.guard.status, ll_room::GuardStatus::Idle);
        }
        let (mut session, coord, consent) = grant_fixture();
        activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
        assert_eq!(session.guard.control_epoch, 9);
        session.coord = Some(coord.clone());
        assert!(!reconcile_authoritative_control(&mut session, &input, &coord).unwrap());
        let mut amended = coord;
        amended.share.source_display_id = Some("D2".into());
        assert!(reconcile_authoritative_control(&mut session, &input, &amended).unwrap());
        assert_eq!(session.guard.status, ll_room::GuardStatus::Idle);
        assert!(session.guard.control_epoch > 9);
    }

    #[test]
    fn native_gate_requires_explicit_focus_and_revokes_when_pill_is_lost() {
        let (mut session, coord, consent) = grant_fixture();
        let input = MockInputInjector::default();
        activate_confirmed_grant(&mut session,&input,consent,&coord,100).unwrap();
        session.coord = Some(coord);
        let session = RwLock::new(session);
        let peer = "controller".to_owned();
        let down = CtrlReliableMsg::Key {
            control_epoch:9,seq:1,code:"KeyA".into(),down:true,repeat:false,smart_cross_os_map:false,
        };
        handle_native_reliable_locked(&session,&input,&peer,&down,101).unwrap();
        assert!(!input.has_any_held_input());
        handle_native_reliable_locked(&session,&input,&peer,&CtrlReliableMsg::FocusState{
            control_epoch:9, focused:true, relative_mouse:false
        },102).unwrap();
        handle_native_reliable_locked(&session,&input,&peer,&down,103).unwrap();
        assert!(input.has_any_held_input());
        session.write().unwrap().guard.update_pill_rect(None);
        assert!(handle_native_reliable_locked(&session,&input,&peer,&down,104).is_err());
        assert!(!input.has_any_held_input());
        assert_eq!(session.read().unwrap().guard.status,ll_room::GuardStatus::Idle);
    }

    #[test]
    fn native_gate_rejects_unverified_relative_mode_and_held_pointer_movement() {
        for relative in [true,false] {
            let (mut session, coord, consent) = grant_fixture();
            let input = MockInputInjector::default();
            activate_confirmed_grant(&mut session,&input,consent,&coord,100).unwrap();
            session.coord=Some(coord);
            let session=RwLock::new(session);
            let peer="controller".to_owned();
            let focus=CtrlReliableMsg::FocusState{control_epoch:9,focused:true,relative_mouse:false};
            handle_native_reliable_locked(&session,&input,&peer,&focus,101).unwrap();
            let click=CtrlReliableMsg::MouseBtn{control_epoch:9,seq:1,down:true,
                button:ll_proto::MouseButton::Left,x_norm:0.5,y_norm:0.5};
            handle_native_reliable_locked(&session,&input,&peer,&click,102).unwrap();
            assert!(input.has_any_held_input());
            let payload=if relative {ll_proto::CtrlRealtimePayload::RelDelta{dx:1,dy:1}} else {
                ll_proto::CtrlRealtimePayload::AbsMove{x_u16:20000,y_u16:20000}
            };
            assert!(handle_native_realtime_locked(&session,&input,&peer,&CtrlRealtimePacket{
                flags:0,control_epoch:9,seq:1,payload
            },103).is_err());
            assert!(!input.has_any_held_input());
            assert_eq!(session.read().unwrap().guard.status,ll_room::GuardStatus::Idle);
        }
    }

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
