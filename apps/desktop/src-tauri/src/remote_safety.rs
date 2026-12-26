//! Local safety boundary for remote input. A room write lock spans both the
//! eligibility decision and delivery or release, so a stale down cannot execute
//! after an emergency stop. Never hold the write lock across async or UI calls.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, RwLock};
use std::time::Instant;

use serde::Serialize;

use ll_input::{execute_guard_action, execute_releases};
use ll_proto::{
    CtrlRealtimePacket, CtrlReliableMsg, ErrorCode, InputInjectorPort, LlError, PeerId,
};
use ll_room::{GuardAction, ReleaseAction, RevokeReason, RoomSession};

// Fixed-size, privacy-safe local diagnostics. No peer IDs, positions, key
// codes, text, wall-clock timestamps or event payloads enter this store.
const HOST_LATENCY_WINDOW: usize = 128;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HostInputTiming {
    pub(crate) ingress_queue_us: Option<u64>,
    pub(crate) room_lock_wait_us: Option<u64>,
    pub(crate) permission_check_us: Option<u64>,
    pub(crate) window_visibility_us: Option<u64>,
    pub(crate) session_lock_wait_us: Option<u64>,
    pub(crate) guard_and_inject_us: Option<u64>,
    pub(crate) native_delivery_us: Option<u64>,
    pub(crate) dequeue_to_done_us: Option<u64>,
    pub(crate) handled: bool,
    pub(crate) failed: bool,
}

pub(crate) fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

#[derive(Clone, Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostLatencyPercentiles {
    samples: usize,
    p50_us: u64,
    p95_us: u64,
    p99_us: u64,
}

fn percentiles(mut samples: Vec<u64>) -> Option<HostLatencyPercentiles> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    let n = samples.len();
    let rank = |p: usize| samples[(n * p).div_ceil(100) - 1];
    Some(HostLatencyPercentiles {
        samples: n,
        p50_us: rank(50),
        p95_us: rank(95),
        p99_us: rank(99),
    })
}

#[derive(Default)]
struct HostLatencyWindow {
    generation: Option<u64>,
    samples: BTreeMap<&'static str, VecDeque<HostInputTiming>>,
}

#[derive(Default)]
pub(crate) struct HostInputLatency(Mutex<HostLatencyWindow>);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostLatencySummary {
    samples: usize,
    handled: usize,
    failed: usize,
    ignored: usize,
    ingress_queue: Option<HostLatencyPercentiles>,
    room_lock_wait: Option<HostLatencyPercentiles>,
    permission_check: Option<HostLatencyPercentiles>,
    window_visibility: Option<HostLatencyPercentiles>,
    session_lock_wait: Option<HostLatencyPercentiles>,
    guard_and_inject: Option<HostLatencyPercentiles>,
    native_delivery: Option<HostLatencyPercentiles>,
    dequeue_to_done: Option<HostLatencyPercentiles>,
}

impl HostInputLatency {
    pub(crate) fn record(&self, generation: u64, kind: &'static str, timing: HostInputTiming) {
        // Diagnostics never block the input worker on snapshot serialization.
        let Ok(mut window) = self.0.try_lock() else {
            return;
        };
        if window.generation.is_some_and(|g| g > generation) {
            return;
        }
        if window.generation != Some(generation) {
            window.generation = Some(generation);
            window.samples.clear();
        }
        let samples = window.samples.entry(kind).or_default();
        if samples.len() == HOST_LATENCY_WINDOW {
            samples.pop_front();
        }
        samples.push_back(timing);
    }

    pub(crate) fn snapshot(&self, generation: u64) -> BTreeMap<&'static str, HostLatencySummary> {
        // Sorting is deliberately performed outside the telemetry lock.
        let samples = self
            .0
            .lock()
            .ok()
            .and_then(|window| {
                (window.generation == Some(generation)).then(|| window.samples.clone())
            })
            .unwrap_or_default();
        samples
            .into_iter()
            .map(|(kind, samples)| {
                let stats = |f: fn(&HostInputTiming) -> Option<u64>| {
                    percentiles(samples.iter().filter_map(f).collect())
                };
                let handled = samples.iter().filter(|s| s.handled && !s.failed).count();
                let failed = samples.iter().filter(|s| s.failed).count();
                (
                    kind,
                    HostLatencySummary {
                        samples: samples.len(),
                        handled,
                        failed,
                        ignored: samples.len() - handled - failed,
                        ingress_queue: stats(|s| s.ingress_queue_us),
                        room_lock_wait: stats(|s| s.room_lock_wait_us),
                        permission_check: stats(|s| s.permission_check_us),
                        window_visibility: stats(|s| s.window_visibility_us),
                        session_lock_wait: stats(|s| s.session_lock_wait_us),
                        guard_and_inject: stats(|s| s.guard_and_inject_us),
                        native_delivery: stats(|s| s.native_delivery_us),
                        dequeue_to_done: stats(|s| s.dequeue_to_done_us),
                    },
                )
            })
            .collect()
    }
}

fn lock_error() -> LlError {
    LlError::new(ErrorCode::Internal)
}

/// Release all requested inputs, even if a particular one fails. Report any
/// failure instead of announcing that the safety boundary is intact.
pub fn release_locked(
    session: &mut RoomSession,
    input: &dyn InputInjectorPort,
    releases: &[ReleaseAction],
) -> Result<(), LlError> {
    // Keep an independent ledger across revocation, room departure and guard
    // reset. Only remove an entry after the native adapter acknowledges it.
    for action in releases {
        if !session.pending_remote_releases.contains(action) {
            session.pending_remote_releases.push(action.clone());
        }
    }
    let mut first_error = None;
    session.pending_remote_releases.retain(|action| {
        let error = execute_releases(input, std::slice::from_ref(action))
            .into_iter()
            .next();
        if let Some(error) = error {
            if first_error.is_none() {
                first_error = Some(error);
            }
            true
        } else {
            false
        }
    });
    first_error.map_or(Ok(()), Err)
}

/// The same lease deadline is checked on every message, not just periodic ticks.
fn expire_locked(
    session: &mut RoomSession,
    input: &dyn InputInjectorPort,
    now_ms: u64,
) -> Result<bool, LlError> {
    if let Some((_, releases)) = session.guard.tick_watchdog(now_ms) {
        let extra = session.on_emergency_hotkey();
        let mut releases = releases;
        releases.extend(extra);
        release_locked(session, input, &releases)?;
        return Ok(true);
    }
    Ok(false)
}

fn enforce_lease_locked(
    session: &mut RoomSession,
    input: &dyn InputInjectorPort,
    now_ms: u64,
) -> Result<(), LlError> {
    if expire_locked(session, input, now_ms)? {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "remote input lease expired",
        ));
    }
    Ok(())
}

fn deliver_locked(
    session: &mut RoomSession,
    input: &dyn InputInjectorPort,
    action: GuardAction,
) -> Result<Option<GuardAction>, LlError> {
    if matches!(action, GuardAction::Pong { .. }) {
        return Ok(Some(action));
    }
    let result = if let GuardAction::Release(releases) = &action {
        release_locked(session, input, releases)
    } else {
        execute_guard_action(input, &action)
    };
    if let Err(error) = result {
        // A failed KeyUp / MouseUp was already removed from the guard's tracker.
        // Include that release explicitly in teardown. Native adapters independently
        // remember actual presses and ignore releases of keys they never held.
        let mut releases = session.on_emergency_hotkey();
        let release_failure = matches!(
            &action,
            GuardAction::Release(_)
                | GuardAction::Key { down: false, .. }
                | GuardAction::MouseBtn { down: false, .. }
        );
        match action {
            GuardAction::Key { code, .. } => releases.push(ReleaseAction::KeyUp(code)),
            GuardAction::MouseBtn { button, .. } => releases.push(ReleaseAction::MouseUp(button)),
            // Failed release actions are already retained in the ledger.
            GuardAction::Release(_) => {}
            _ => {}
        }
        if !release_failure {
            session.guard.set_hotkey_registered(false);
        }
        release_locked(session, input, &releases)?;
        return Err(error);
    }
    Ok(None)
}

pub fn handle_reliable_locked(
    session: &RwLock<RoomSession>,
    input: &dyn InputInjectorPort,
    peer: &PeerId,
    msg: &CtrlReliableMsg,
    now_ms: u64,
) -> Result<(), LlError> {
    let mut session = session.write().map_err(|_| lock_error())?;
    enforce_lease_locked(&mut session, input, now_ms)?;
    if let Some(action) = session.guard.handle_reliable(peer, msg, now_ms) {
        deliver_locked(&mut session, input, action)?;
    }
    Ok(())
}

pub fn handle_realtime_locked(
    session: &RwLock<RoomSession>,
    input: &dyn InputInjectorPort,
    peer: &PeerId,
    msg: &CtrlRealtimePacket,
    now_ms: u64,
) -> Result<Option<GuardAction>, LlError> {
    let mut session = session.write().map_err(|_| lock_error())?;
    enforce_lease_locked(&mut session, input, now_ms)?;
    match session.guard.handle_realtime(peer, msg, now_ms) {
        Some(action) => deliver_locked(&mut session, input, action),
        None => Ok(None),
    }
}

/// Native gate must be checked under the same room write lock as delivery.
/// External native permission/window readiness checks are additional gates;
/// they are not substitutes for this exact session/authority binding.
fn validate_native_guard_locked(
    session: &mut RoomSession,
    input: &dyn InputInjectorPort,
) -> Result<bool, LlError> {
    use ll_proto::{ControlCoordStatus, RoomPhase, ShareCoordStatus, ShareSourceKind, SCOPE_KM};
    if session.guard.status != ll_room::GuardStatus::Active {
        return Ok(false);
    }
    let valid = session.pending_remote_releases.is_empty()
        && session.phase == RoomPhase::Active
        && session.self_peer_id.is_some()
        && session.guard.host_hotkey_registered
        && session.local_control.mini_pill_visible
        && session
            .guard
            .locked_display
            .zip(session.guard.pill_rect)
            .is_some_and(|(display, pill)| contains_rect(display, pill))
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
    if valid {
        return Ok(true);
    }
    let releases = session.on_emergency_hotkey();
    release_locked(session, input, &releases)?;
    Err(LlError::new(ErrorCode::InvalidState))
}

pub fn handle_native_reliable_locked(
    session: &RwLock<RoomSession>,
    input: &dyn InputInjectorPort,
    peer: &PeerId,
    msg: &CtrlReliableMsg,
    now_ms: u64,
) -> Result<Option<CtrlReliableMsg>, LlError> {
    handle_native_reliable_timed(
        session,
        input,
        peer,
        msg,
        now_ms,
        &mut HostInputTiming::default(),
    )
}

pub(crate) fn handle_native_reliable_timed(
    session: &RwLock<RoomSession>,
    input: &dyn InputInjectorPort,
    peer: &PeerId,
    msg: &CtrlReliableMsg,
    now_ms: u64,
    timing: &mut HostInputTiming,
) -> Result<Option<CtrlReliableMsg>, LlError> {
    let waiting = Instant::now();
    let mut session = session.write().map_err(|_| lock_error())?;
    timing.session_lock_wait_us = Some(elapsed_us(waiting));
    enforce_lease_locked(&mut session, input, now_ms)?;
    if !validate_native_guard_locked(&mut session, input)? {
        return Ok(None);
    }
    if session.guard.controller_peer_id.as_ref() != Some(peer) {
        return Ok(None);
    }
    if let CtrlReliableMsg::FocusRequest {
        control_epoch,
        focus_generation,
        seq,
        focused,
        relative_mouse,
    } = msg
    {
        if *control_epoch != session.guard.control_epoch {
            return Ok(None);
        }
        let Some(mut releases) = session.guard.apply_native_focus_request(
            peer,
            *control_epoch,
            *focus_generation,
            *seq,
            *focused,
        ) else {
            return Ok(None);
        };
        if *focused && *relative_mouse {
            releases.extend(session.on_emergency_hotkey());
            release_locked(&mut session, input, &releases)?;
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "native relative input is not verified",
            ));
        }
        let started = Instant::now();
        let result = release_locked(&mut session, input, &releases);
        if !releases.is_empty() {
            timing.native_delivery_us = Some(elapsed_us(started));
        }
        if let Err(error) = result {
            let extra = session.on_emergency_hotkey();
            let _ = release_locked(&mut session, input, &extra);
            return Err(error);
        }
        timing.handled = true;
        return Ok(Some(CtrlReliableMsg::FocusAck {
            control_epoch: *control_epoch,
            focus_generation: *focus_generation,
            focused: *focused,
        }));
    }
    if matches!(msg, CtrlReliableMsg::FocusAck { .. }) {
        return Ok(None);
    }
    // Legacy focus=true cannot arm a native grant: the controller must wait
    // for a generation-bound Ack before sending any input. Legacy blur is safe.
    if matches!(msg, CtrlReliableMsg::FocusState { focused: true, .. }) {
        return Ok(None);
    }
    // Relative capture and native dragging have not been verified to remain
    // inside one display and outside the safety UI. Never enable them on the
    // basis of a frontend claim.
    if session.guard.pressed.has_held_mouse_buttons()
        && matches!(msg, CtrlReliableMsg::MouseBtn { control_epoch, down: true, .. }
            | CtrlReliableMsg::Wheel { control_epoch, .. } if *control_epoch == session.guard.control_epoch)
    {
        // Do not reposition during a held button, but keep the matching Up
        // path available. Keyboard modifiers are not a native drag.
        return Ok(None);
    }
    // Authenticate the platform pair before interpreting physical modifier keys.
    let mut validated = std::borrow::Cow::Borrowed(msg);
    if let CtrlReliableMsg::Key {
        code,
        smart_cross_os_map,
        ..
    } = msg
    {
        let Some(coord) = session.coord.as_ref() else {
            return Ok(None);
        };
        let Some(controller) = coord.peers.iter().find(|p| &p.peer_id == peer) else {
            return Ok(None);
        };
        let Some(host) = coord
            .peers
            .iter()
            .find(|p| Some(&p.peer_id) == session.self_peer_id.as_ref())
        else {
            return Ok(None);
        };
        let smart = ll_input::should_smart_map(
            controller.platform,
            host.platform,
            *smart_cross_os_map,
            false,
        );
        let mapped = ll_input::map_key_code_cross_os(code, smart, host.platform);
        if !ll_input::is_supported_key(mapped, host.platform) {
            return Ok(None);
        }
        if smart != *smart_cross_os_map {
            if let CtrlReliableMsg::Key {
                smart_cross_os_map, ..
            } = validated.to_mut()
            {
                *smart_cross_os_map = smart;
            }
        }
    }
    if let Some(action) = session.guard.handle_reliable(peer, &validated, now_ms) {
        // Release at the current position; never move while releasing a held
        // native button (which would itself generate a drag).
        let action = match action {
            GuardAction::MouseBtn {
                button,
                down: false,
                ..
            } => GuardAction::Release(vec![ReleaseAction::MouseUp(button)]),
            other => other,
        };
        let started = Instant::now();
        let result = deliver_locked(&mut session, input, action);
        timing.native_delivery_us = Some(elapsed_us(started));
        timing.handled = result.is_ok();
        result?;
    }
    Ok(None)
}

pub fn handle_native_realtime_locked(
    session: &RwLock<RoomSession>,
    input: &dyn InputInjectorPort,
    peer: &PeerId,
    msg: &CtrlRealtimePacket,
    now_ms: u64,
) -> Result<Option<GuardAction>, LlError> {
    handle_native_realtime_timed(
        session,
        input,
        peer,
        msg,
        now_ms,
        &mut HostInputTiming::default(),
    )
}

pub(crate) fn handle_native_realtime_timed(
    session: &RwLock<RoomSession>,
    input: &dyn InputInjectorPort,
    peer: &PeerId,
    msg: &CtrlRealtimePacket,
    now_ms: u64,
    timing: &mut HostInputTiming,
) -> Result<Option<GuardAction>, LlError> {
    use ll_proto::CtrlRealtimePayload;
    let waiting = Instant::now();
    let mut session = session.write().map_err(|_| lock_error())?;
    timing.session_lock_wait_us = Some(elapsed_us(waiting));
    enforce_lease_locked(&mut session, input, now_ms)?;
    if !validate_native_guard_locked(&mut session, input)? {
        return Ok(None);
    }
    if session.guard.controller_peer_id.as_ref() != Some(peer)
        || msg.control_epoch != session.guard.control_epoch
    {
        return Ok(None);
    }
    if !matches!(msg.payload, CtrlRealtimePayload::Ping { .. })
        && !session.guard.native_realtime_sequence_is_current(msg.seq)
    {
        return Ok(None);
    }
    if matches!(msg.payload, CtrlRealtimePayload::RelDelta { .. }) {
        let releases = session.on_emergency_hotkey();
        release_locked(&mut session, input, &releases)?;
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "native relative movement is not verified",
        ));
    }
    // Reliable button-down and unreliable pointer movement are separate lanes.
    // An older queued move can arrive during an ordinary click. Drop the move
    // rather than revoke control or accidentally generate a native drag.
    if matches!(msg.payload, CtrlRealtimePayload::AbsMove { .. })
        && session.guard.pressed.has_held_mouse_buttons()
    {
        return Ok(None);
    }
    match session.guard.handle_realtime(peer, msg, now_ms) {
        Some(action) => {
            let is_pong = matches!(action, GuardAction::Pong { .. });
            let started = Instant::now();
            let result = deliver_locked(&mut session, input, action);
            if !is_pong {
                timing.native_delivery_us = Some(elapsed_us(started));
            }
            timing.handled = result.is_ok();
            result
        }
        None => Ok(None),
    }
}

/// Call before emitting snapshots or hiding UI. Emergency revocation is purely
/// local and does not rely on the signaling channel being connected.
pub fn emergency_stop(
    session: &RwLock<RoomSession>,
    input: &dyn InputInjectorPort,
) -> Result<(), LlError> {
    let mut session = session.write().map_err(|_| lock_error())?;
    let releases = session.on_emergency_hotkey();
    release_locked(&mut session, input, &releases)
}

pub fn watchdog_tick(
    session: &RwLock<RoomSession>,
    input: &dyn InputInjectorPort,
    now_ms: u64,
) -> Result<bool, LlError> {
    let mut session = session.write().map_err(|_| lock_error())?;
    // Retry an incomplete native release even after the grant is idle. No
    // new input may be granted while this ledger remains non-empty.
    if !session.pending_remote_releases.is_empty() {
        release_locked(&mut session, input, &[])?;
    }
    expire_locked(&mut session, input, now_ms)
}

/// Use in every control teardown path while holding the same session lock.
pub fn revoke_locked(
    session: &mut RoomSession,
    input: &dyn InputInjectorPort,
    reason: RevokeReason,
) -> Result<(), LlError> {
    let (_, releases) = session.guard.revoke(reason);
    release_locked(session, input, &releases)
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
    inner.coord_space == outer.coord_space
        && outer.width > 0
        && outer.height > 0
        && inner.width > 0
        && inner.height > 0
        && inner
            .x
            .checked_add(inner.width - 1)
            .zip(inner.y.checked_add(inner.height - 1))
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
        && coord
            .peers
            .iter()
            .any(|peer| peer.peer_id == consent.host_peer_id)
        && coord
            .peers
            .iter()
            .any(|peer| peer.peer_id == consent.controller_peer_id)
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
        && session
            .guard
            .pill_rect
            .is_some_and(|rect| contains_rect(consent.locked_display, rect));
    if !exact {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    // Stop any previous input before a fresh epoch becomes active. Do not
    // restore delivery if that cleanup failed.
    let releases = session.guard.pressed.drain_all();
    if let Err(error) = release_locked(session, input, &releases) {
        let extra = session.on_emergency_hotkey();
        let _ = release_locked(session, input, &extra);
        return Err(error);
    }
    let (_, releases) = session.guard.activate(
        consent.controller_peer_id,
        consent.granted_scope,
        consent.granted_scope,
        Some(consent.locked_display),
        now_ms,
    )?;
    if let Err(error) = release_locked(session, input, &releases) {
        let extra = session.on_emergency_hotkey();
        let _ = release_locked(session, input, &extra);
        return Err(error);
    }
    // The local guard transition incremented its epoch once. The server may
    // have advanced farther while no local grant existed; bind exactly the
    // verified, strictly newer epoch, never a lower epoch or reused one.
    session.guard.control_epoch = consent.expected_epoch;
    session.accept_confirmed_local_grant(consent.expected_epoch);
    // Native grants always begin in standby, not focused. Only a fresh
    // authenticated focus acknowledgement in this epoch can resume delivery.
    if let Some(peer) = session.guard.controller_peer_id.clone() {
        let _ = session.guard.handle_reliable(
            &peer,
            &CtrlReliableMsg::FocusState {
                control_epoch: consent.expected_epoch,
                focused: false,
                relative_mouse: false,
            },
            now_ms,
        );
    }
    Ok(())
}

/// Authority can take rights away but cannot grant, resume, or migrate them.
/// Revoke on any identity/source/scope change or when the pill is lost. For
/// pause/resume, require a fresh local confirmation before input is restored.
pub fn reconcile_authoritative_control(
    session: &mut RoomSession,
    input: &dyn InputInjectorPort,
    coord: &ll_proto::RoomCoordSnapshot,
) -> Result<bool, LlError> {
    use ll_proto::{ControlCoordStatus, ShareCoordStatus, ShareSourceKind, SCOPE_KM};
    if session.guard.status == ll_room::GuardStatus::Idle {
        return Ok(false);
    }
    let status_matches = match session.guard.status {
        ll_room::GuardStatus::Active => {
            coord.control.status == ControlCoordStatus::Active
                && coord.control.control_epoch == session.guard.control_epoch
        }
        ll_room::GuardStatus::Paused => {
            (coord.control.status == ControlCoordStatus::Paused
            && coord.control.control_epoch == session.guard.control_epoch)
            // During a local pause, an unrelated sync may still carry the
            // previous Active epoch. This does not re-arm our paused guard.
            || (coord.control.status == ControlCoordStatus::Active
                && coord.control.control_epoch.checked_add(1) == Some(session.guard.control_epoch))
        }
        ll_room::GuardStatus::Idle => false,
    };
    let matches_current = status_matches
        && session.pending_remote_releases.is_empty()
        && coord.control.host_peer_id.is_some()
        && coord.control.host_peer_id == session.self_peer_id
        && coord.share.sharer_peer_id == session.self_peer_id
        && coord.control.controller_peer_id == session.guard.controller_peer_id
        && coord.control.granted_scope == SCOPE_KM
        && session.guard.granted_scope == SCOPE_KM
        && coord.share.status == ShareCoordStatus::Active
        && coord.share.source_kind == Some(ShareSourceKind::Display)
        && session.coord.as_ref().is_some_and(|old| {
            old.share.share_epoch == coord.share.share_epoch
                && old.share.source_display_id == coord.share.source_display_id
        })
        && session.guard.host_hotkey_registered
        && session.local_control.mini_pill_visible
        && session
            .guard
            .locked_display
            .zip(session.guard.pill_rect)
            .is_some_and(|(display, pill)| contains_rect(display, pill));
    if matches_current {
        return Ok(false);
    }
    let result = revoke_locked(session, input, RevokeReason::SourceChanged);
    session.local_control.mini_pill_visible = false;
    session.local_control.relative_mouse_locked = false;
    session.local_control.view_mode = ll_proto::ControlViewMode::None;
    result.map(|_| true)
}

/// Register only from application setup after installing the Rust-only plugin.
/// The caller keeps live control disabled unless all safety prerequisites have
/// independently succeeded. Do not grant the WebView shortcut permissions.
#[cfg(any(target_os = "windows", target_os = "macos"))]
pub fn register_emergency_shortcut<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    callback: impl Fn() + Send + Sync + 'static,
) -> Result<(), LlError> {
    use tauri_plugin_global_shortcut::{
        Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState,
    };
    let shortcut = Shortcut::new(
        Some(Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT),
        Code::F10,
    );
    app.global_shortcut()
        .on_shortcut(shortcut, move |_, _, event| {
            if event.state == ShortcutState::Pressed {
                callback();
            }
        })
        .map_err(|e| LlError::with_detail(ErrorCode::CtrlHotkeyConflict, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ll_input::MockInputInjector;
    use ll_proto::{DisplayBounds, DisplayCoordSpace, SCOPE_KM};

    #[test]
    fn host_latency_is_bounded_generation_scoped_and_sanitized() {
        let latency = HostInputLatency::default();
        assert!(latency.snapshot(1).is_empty());
        for n in 0..=128 {
            latency.record(
                1,
                "mouseMove",
                HostInputTiming {
                    ingress_queue_us: Some(n),
                    native_delivery_us: (n != 128).then_some(n),
                    handled: n != 128,
                    ..Default::default()
                },
            );
        }
        let summary = latency.snapshot(1);
        let motion = &summary["mouseMove"];
        assert_eq!(motion.samples, 128);
        assert_eq!((motion.handled, motion.ignored, motion.failed), (127, 1, 0));
        assert_eq!(
            motion.ingress_queue,
            Some(HostLatencyPercentiles {
                samples: 128,
                p50_us: 64,
                p95_us: 122,
                p99_us: 127
            })
        );
        assert_eq!(motion.native_delivery.as_ref().unwrap().samples, 127);
        let json = serde_json::to_value(summary).unwrap();
        assert_eq!(json["mouseMove"]["ingressQueue"]["p95Us"], 122);
        assert!(json["mouseMove"]["windowVisibility"].is_null());
        assert!(latency.snapshot(2).is_empty());
        latency.record(
            2,
            "heartbeat",
            HostInputTiming {
                handled: true,
                ..Default::default()
            },
        );
        latency.record(1, "mouseMove", HostInputTiming::default());
        assert!(latency.snapshot(1).is_empty());
        assert_eq!(
            latency.snapshot(2).keys().copied().collect::<Vec<_>>(),
            vec!["heartbeat"]
        );
    }

    #[test]
    fn host_timing_distinguishes_accepted_motion_stale_packets_and_heartbeats() {
        let (mut session, coord, consent) = grant_fixture();
        let input = MockInputInjector::default();
        activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
        session.coord = Some(coord);
        let session = RwLock::new(session);
        let peer = "controller".into();
        handle_native_reliable_locked(
            &session,
            &input,
            &peer,
            &CtrlReliableMsg::FocusRequest {
                control_epoch: 9,
                focus_generation: 1,
                seq: 1,
                focused: true,
                relative_mouse: false,
            },
            101,
        )
        .unwrap();
        let motion = CtrlRealtimePacket {
            flags: 0,
            control_epoch: 9,
            seq: 2,
            payload: ll_proto::CtrlRealtimePayload::AbsMove {
                x_u16: 20_000,
                y_u16: 20_000,
            },
        };
        let mut accepted = HostInputTiming::default();
        handle_native_realtime_timed(&session, &input, &peer, &motion, 102, &mut accepted).unwrap();
        assert!(accepted.handled && accepted.native_delivery_us.is_some());
        let mut stale = HostInputTiming::default();
        handle_native_realtime_timed(&session, &input, &peer, &motion, 103, &mut stale).unwrap();
        assert!(!stale.handled && stale.native_delivery_us.is_none());
        let ping = CtrlRealtimePacket {
            flags: 2,
            control_epoch: 9,
            seq: 3,
            payload: ll_proto::CtrlRealtimePayload::Ping { sent_ts_ms: 100 },
        };
        let mut heartbeat = HostInputTiming::default();
        assert!(matches!(
            handle_native_realtime_timed(&session, &input, &peer, &ping, 104, &mut heartbeat)
                .unwrap(),
            Some(GuardAction::Pong { .. })
        ));
        assert!(heartbeat.handled && heartbeat.native_delivery_us.is_none());
    }

    fn grant_fixture() -> (RoomSession, ll_proto::RoomCoordSnapshot, LocalGrantConsent) {
        use ll_proto::{
            ControlCoordState, ControlCoordStatus, PeerCapabilities, PeerSummary, Platform,
            RoomCoordSnapshot, RoomPhase, ShareCoordState, ShareCoordStatus, ShareSourceKind,
        };
        let display = DisplayBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        };
        let mut session = RoomSession::new();
        session.phase = RoomPhase::Active;
        session.self_peer_id = Some("host".into());
        session.guard.set_hotkey_registered(true);
        session.guard.update_pill_rect(Some(DisplayBounds {
            x: 780,
            y: 0,
            width: 360,
            height: 34,
            ..display
        }));
        session.local_control.mini_pill_visible = true;
        let peer = |peer_id: &str, avatar_slot| PeerSummary {
            peer_id: peer_id.into(),
            avatar_slot,
            nickname: peer_id.into(),
            platform: Platform::Windows,
            capabilities: PeerCapabilities {
                can_share_audio: true,
                can_be_controlled_km: true,
                can_be_controlled_gamepad: false,
                can_decode_hevc: false,
                app_version: "test".into(),
            },
            voice_muted: true,
            joined_at_ms: 0,
        };
        let coord = RoomCoordSnapshot {
            proto_version: 1,
            state_epoch: 2,
            coordinator_peer_id: "host".into(),
            peers: vec![peer("host", 0), peer("controller", 1)],
            share: ShareCoordState {
                status: ShareCoordStatus::Active,
                share_epoch: 4,
                sharer_peer_id: Some("host".into()),
                source_kind: Some(ShareSourceKind::Display),
                source_display_id: Some("D1".into()),
                display_width: 1920,
                display_height: 1080,
                ..Default::default()
            },
            control: ControlCoordState {
                status: ControlCoordStatus::Active,
                host_peer_id: Some("host".into()),
                controller_peer_id: Some("controller".into()),
                control_epoch: 9,
                granted_scope: SCOPE_KM,
                ..Default::default()
            },
        };
        let consent = LocalGrantConsent {
            host_peer_id: "host".into(),
            controller_peer_id: "controller".into(),
            granted_scope: SCOPE_KM,
            locked_display: display,
            source_display_id: "D1".into(),
            share_epoch: 4,
            expected_epoch: 9,
        };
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
    fn fresh_confirmed_host_grant_after_emergency_is_not_filtered_as_stale() {
        let (mut session, mut coord, consent) = grant_fixture();
        let input = MockInputInjector::default();
        activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
        session.apply_coord_snapshot(coord.clone());
        let releases = session.on_emergency_hotkey();
        release_locked(&mut session, &input, &releases).unwrap();
        session.apply_coord_snapshot(coord.clone());
        assert_eq!(
            session.coord.as_ref().unwrap().control.status,
            ll_proto::ControlCoordStatus::None
        );
        let (fresh, _, mut new_consent) = grant_fixture();
        new_consent.expected_epoch = 11;
        coord.control.control_epoch = 11;
        session.local_control.mini_pill_visible = true;
        session.guard.update_pill_rect(fresh.guard.pill_rect);
        activate_confirmed_grant(&mut session, &input, new_consent, &coord, 101).unwrap();
        session.apply_coord_snapshot(coord);
        assert_eq!(session.guard.control_epoch, 11);
        assert_eq!(
            session.coord.as_ref().unwrap().control.status,
            ll_proto::ControlCoordStatus::Active
        );
    }

    #[test]
    fn native_gate_requires_explicit_focus_and_revokes_when_pill_is_lost() {
        let (mut session, coord, consent) = grant_fixture();
        let input = MockInputInjector::default();
        activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
        session.coord = Some(coord);
        let session = RwLock::new(session);
        let peer = "controller".to_owned();
        let down = CtrlReliableMsg::Key {
            control_epoch: 9,
            seq: 2,
            code: "KeyA".into(),
            down: true,
            repeat: false,
            smart_cross_os_map: false,
        };
        handle_native_reliable_locked(&session, &input, &peer, &down, 101).unwrap();
        assert!(!input.has_any_held_input());
        handle_native_reliable_locked(
            &session,
            &input,
            &peer,
            &CtrlReliableMsg::FocusRequest {
                control_epoch: 9,
                focus_generation: 1,
                seq: 1,
                focused: true,
                relative_mouse: false,
            },
            102,
        )
        .unwrap();
        handle_native_reliable_locked(&session, &input, &peer, &down, 103).unwrap();
        assert!(input.has_any_held_input());
        session.write().unwrap().guard.update_pill_rect(None);
        assert!(handle_native_reliable_locked(&session, &input, &peer, &down, 104).is_err());
        assert!(!input.has_any_held_input());
        assert_eq!(
            session.read().unwrap().guard.status,
            ll_room::GuardStatus::Idle
        );
    }

    #[test]
    fn native_gate_rejects_relative_mode_but_drops_late_pointer_movement_without_revocation() {
        for relative in [true, false] {
            let (mut session, coord, consent) = grant_fixture();
            let input = MockInputInjector::default();
            activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
            session.coord = Some(coord);
            let session = RwLock::new(session);
            let peer = "controller".to_owned();
            let focus = CtrlReliableMsg::FocusRequest {
                control_epoch: 9,
                focus_generation: 1,
                seq: 1,
                focused: true,
                relative_mouse: false,
            };
            handle_native_reliable_locked(&session, &input, &peer, &focus, 101).unwrap();
            let click = CtrlReliableMsg::MouseBtn {
                control_epoch: 9,
                seq: 2,
                down: true,
                button: ll_proto::MouseButton::Left,
                x_norm: 0.5,
                y_norm: 0.5,
            };
            handle_native_reliable_locked(&session, &input, &peer, &click, 102).unwrap();
            assert!(input.has_any_held_input());
            let payload = if relative {
                ll_proto::CtrlRealtimePayload::RelDelta { dx: 1, dy: 1 }
            } else {
                ll_proto::CtrlRealtimePayload::AbsMove {
                    x_u16: 20000,
                    y_u16: 20000,
                }
            };
            let result = handle_native_realtime_locked(
                &session,
                &input,
                &peer,
                &CtrlRealtimePacket {
                    flags: 0,
                    control_epoch: 9,
                    seq: 3,
                    payload,
                },
                103,
            );
            if relative {
                assert!(result.is_err());
                assert!(!input.has_any_held_input());
                assert_eq!(
                    session.read().unwrap().guard.status,
                    ll_room::GuardStatus::Idle
                );
            } else {
                assert!(result.unwrap().is_none());
                assert!(input.has_any_held_input());
                assert_eq!(
                    session.read().unwrap().guard.status,
                    ll_room::GuardStatus::Active
                );
                let up = CtrlReliableMsg::MouseBtn {
                    control_epoch: 9,
                    seq: 4,
                    down: false,
                    button: ll_proto::MouseButton::Left,
                    x_norm: 0.6,
                    y_norm: 0.6,
                };
                handle_native_reliable_locked(&session, &input, &peer, &up, 104).unwrap();
                assert!(!input.has_any_held_input());
                assert_eq!(
                    session.read().unwrap().guard.status,
                    ll_room::GuardStatus::Active
                );
            }
        }
    }

    #[test]
    fn native_authoritative_pause_and_resume_use_exact_epochs() {
        let (mut session, mut coord, consent) = grant_fixture();
        let input = MockInputInjector::default();
        activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
        session.coord = Some(coord.clone());
        let (paused_epoch, releases) = session.guard.pause(true).unwrap();
        release_locked(&mut session, &input, &releases).unwrap();
        assert_eq!(paused_epoch, 10);
        assert!(!reconcile_authoritative_control(&mut session, &input, &coord).unwrap());
        assert_eq!(session.guard.status, ll_room::GuardStatus::Paused);
        coord.control.status = ll_proto::ControlCoordStatus::Paused;
        coord.control.control_epoch = 10;
        assert!(!reconcile_authoritative_control(&mut session, &input, &coord).unwrap());
        session.apply_coord_snapshot(coord.clone());
        assert_eq!(session.guard.control_epoch, 10);
        assert!(session.local_control.mini_pill_visible);
        let (_, _, mut consent) = grant_fixture();
        consent.expected_epoch = 11;
        coord.control.status = ll_proto::ControlCoordStatus::Active;
        coord.control.control_epoch = 11;
        activate_confirmed_grant(&mut session, &input, consent, &coord, 10000).unwrap();
        session.apply_coord_snapshot(coord);
        let session = RwLock::new(session);
        let peer = "controller".into();
        let key = CtrlReliableMsg::Key {
            control_epoch: 11,
            seq: 2,
            code: "KeyA".into(),
            down: true,
            repeat: false,
            smart_cross_os_map: false,
        };
        handle_native_reliable_locked(&session, &input, &peer, &key, 10001).unwrap();
        assert!(!input.has_any_held_input());
        handle_native_reliable_locked(
            &session,
            &input,
            &peer,
            &CtrlReliableMsg::FocusRequest {
                control_epoch: 11,
                focus_generation: 1,
                seq: 1,
                focused: true,
                relative_mouse: false,
            },
            10002,
        )
        .unwrap();
        handle_native_reliable_locked(&session, &input, &peer, &key, 10003).unwrap();
        assert!(input.has_any_held_input());
    }

    #[test]
    fn failed_native_release_survives_revocation_and_guard_reset_until_ack() {
        let (mut session, mut coord, consent) = grant_fixture();
        let input = MockInputInjector::default();
        activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
        session.coord = Some(coord.clone());
        let session = RwLock::new(session);
        let peer = "controller".into();
        handle_native_reliable_locked(
            &session,
            &input,
            &peer,
            &CtrlReliableMsg::FocusRequest {
                control_epoch: 9,
                focus_generation: 1,
                seq: 1,
                focused: true,
                relative_mouse: false,
            },
            101,
        )
        .unwrap();
        let key = CtrlReliableMsg::Key {
            control_epoch: 9,
            seq: 2,
            code: "KeyA".into(),
            down: true,
            repeat: false,
            smart_cross_os_map: false,
        };
        handle_native_reliable_locked(&session, &input, &peer, &key, 102).unwrap();
        input.set_simulate_accessibility_denied(true);
        assert!(emergency_stop(&session, &input).is_err());
        assert!(input.has_any_held_input());
        {
            let mut s = session.write().unwrap();
            assert_eq!(s.guard.status, ll_room::GuardStatus::Idle);
            assert_eq!(
                s.pending_remote_releases,
                vec![ReleaseAction::KeyUp("KeyA".into())]
            );
            // The room join path replaces the guard; failed native releases
            // belong to the adapter lifetime, not the room lifetime.
            let _ = s.leave_room();
            s.guard = ll_room::RemoteGuard::default();
            assert_eq!(s.pending_remote_releases.len(), 1);
            let (fresh, _, mut new_consent) = grant_fixture();
            s.phase = fresh.phase;
            s.self_peer_id = fresh.self_peer_id;
            s.guard = fresh.guard;
            s.local_control = fresh.local_control;
            new_consent.expected_epoch = 12;
            coord.control.control_epoch = 12;
            assert!(activate_confirmed_grant(&mut s, &input, new_consent, &coord, 110).is_err());
            assert_eq!(s.guard.status, ll_room::GuardStatus::Idle);
            assert_eq!(s.pending_remote_releases.len(), 1);
        }
        input.set_simulate_accessibility_denied(false);
        assert!(!watchdog_tick(&session, &input, 120).unwrap());
        assert!(!input.has_any_held_input());
        let s = session.read().unwrap();
        assert!(s.pending_remote_releases.is_empty());
    }

    #[test]
    fn native_keyboard_modifier_allows_pointer_and_click() {
        let (mut session, coord, consent) = grant_fixture();
        let input = MockInputInjector::default();
        activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
        session.coord = Some(coord);
        let session = RwLock::new(session);
        let peer = "controller".into();
        handle_native_reliable_locked(
            &session,
            &input,
            &peer,
            &CtrlReliableMsg::FocusRequest {
                control_epoch: 9,
                focus_generation: 1,
                seq: 1,
                focused: true,
                relative_mouse: false,
            },
            101,
        )
        .unwrap();
        let key = CtrlReliableMsg::Key {
            control_epoch: 9,
            seq: 2,
            code: "ControlLeft".into(),
            down: true,
            repeat: false,
            smart_cross_os_map: false,
        };
        handle_native_reliable_locked(&session, &input, &peer, &key, 102).unwrap();
        let move_packet = CtrlRealtimePacket {
            flags: 0,
            control_epoch: 9,
            seq: 3,
            payload: ll_proto::CtrlRealtimePayload::AbsMove {
                x_u16: 20000,
                y_u16: 20000,
            },
        };
        handle_native_realtime_locked(&session, &input, &peer, &move_packet, 103).unwrap();
        for (down, seq) in [(true, 4), (false, 5)] {
            let click = CtrlReliableMsg::MouseBtn {
                control_epoch: 9,
                seq,
                down,
                button: ll_proto::MouseButton::Left,
                x_norm: 0.5,
                y_norm: 0.5,
            };
            handle_native_reliable_locked(&session, &input, &peer, &click, 104).unwrap();
        }
        assert!(input.has_any_held_input());
        assert_eq!(
            session.read().unwrap().guard.status,
            ll_room::GuardStatus::Active
        );
        emergency_stop(&session, &input).unwrap();
        assert!(!input.has_any_held_input());
    }

    #[test]
    fn native_late_packet_cannot_extend_remote_lease_before_watchdog_tick() {
        let (mut session, coord, consent) = grant_fixture();
        let input = MockInputInjector::default();
        activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
        session.coord = Some(coord);
        let session = RwLock::new(session);
        let peer = "controller".into();
        handle_native_reliable_locked(
            &session,
            &input,
            &peer,
            &CtrlReliableMsg::FocusRequest {
                control_epoch: 9,
                focus_generation: 1,
                seq: 1,
                focused: true,
                relative_mouse: false,
            },
            101,
        )
        .unwrap();
        let key = CtrlReliableMsg::Key {
            control_epoch: 9,
            seq: 2,
            code: "KeyA".into(),
            down: true,
            repeat: false,
            smart_cross_os_map: false,
        };
        handle_native_reliable_locked(&session, &input, &peer, &key, 102).unwrap();
        let ping = CtrlRealtimePacket {
            flags: 2,
            control_epoch: 9,
            seq: 3,
            payload: ll_proto::CtrlRealtimePayload::Ping { sent_ts_ms: 2102 },
        };
        assert!(handle_native_realtime_locked(&session, &input, &peer, &ping, 2102).is_err());
        assert!(!input.has_any_held_input());
        assert_eq!(
            session.read().unwrap().guard.status,
            ll_room::GuardStatus::Idle
        );
    }

    #[test]
    fn native_focus_ack_and_generation_fence_reject_delayed_input() {
        let (mut session, coord, consent) = grant_fixture();
        let input = MockInputInjector::default();
        activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
        session.coord = Some(coord);
        let session = RwLock::new(session);
        let peer = "controller".into();
        let request = |focus_generation, seq, focused| CtrlReliableMsg::FocusRequest {
            control_epoch: 9,
            focus_generation,
            seq,
            focused,
            relative_mouse: false,
        };
        let key = |seq| CtrlReliableMsg::Key {
            control_epoch: 9,
            seq,
            code: "KeyA".into(),
            down: true,
            repeat: false,
            smart_cross_os_map: false,
        };
        let legacy = CtrlReliableMsg::FocusState {
            control_epoch: 9,
            focused: true,
            relative_mouse: false,
        };
        assert!(
            handle_native_reliable_locked(&session, &input, &peer, &legacy, 101)
                .unwrap()
                .is_none()
        );
        handle_native_reliable_locked(&session, &input, &peer, &key(11), 101).unwrap();
        assert!(!input.has_any_held_input());
        assert_eq!(
            handle_native_reliable_locked(&session, &input, &peer, &request(1, 10, true), 102)
                .unwrap(),
            Some(CtrlReliableMsg::FocusAck {
                control_epoch: 9,
                focus_generation: 1,
                focused: true
            })
        );
        handle_native_reliable_locked(&session, &input, &peer, &key(11), 103).unwrap();
        assert!(input.has_any_held_input());
        assert_eq!(
            handle_native_reliable_locked(&session, &input, &peer, &request(2, 20, false), 104)
                .unwrap(),
            Some(CtrlReliableMsg::FocusAck {
                control_epoch: 9,
                focus_generation: 2,
                focused: false
            })
        );
        assert!(!input.has_any_held_input());
        assert!(
            handle_native_reliable_locked(&session, &input, &peer, &request(1, 10, true), 105)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            handle_native_reliable_locked(&session, &input, &peer, &request(3, 30, true), 106)
                .unwrap(),
            Some(CtrlReliableMsg::FocusAck {
                control_epoch: 9,
                focus_generation: 3,
                focused: true
            })
        );
        handle_native_reliable_locked(&session, &input, &peer, &key(11), 107).unwrap();
        assert!(!input.has_any_held_input());
        let stale_move = CtrlRealtimePacket {
            flags: 0,
            control_epoch: 9,
            seq: 29,
            payload: ll_proto::CtrlRealtimePayload::AbsMove {
                x_u16: 20000,
                y_u16: 20000,
            },
        };
        let before = input.events().len();
        handle_native_realtime_locked(&session, &input, &peer, &stale_move, 108).unwrap();
        assert_eq!(input.events().len(), before);
        let ping = |flags, seq| CtrlRealtimePacket {
            flags,
            control_epoch: 9,
            seq,
            payload: ll_proto::CtrlRealtimePayload::Ping { sent_ts_ms: 0 },
        };
        assert!(
            handle_native_realtime_locked(&session, &input, &peer, &ping(0, 31), 109)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            handle_native_realtime_locked(&session, &input, &peer, &ping(2, 32), 110).unwrap(),
            Some(GuardAction::Pong { .. })
        ));
        handle_native_reliable_locked(&session, &input, &peer, &key(33), 111).unwrap();
        assert!(input.has_any_held_input());
        input.set_simulate_accessibility_denied(true);
        assert!(handle_native_reliable_locked(
            &session,
            &input,
            &peer,
            &request(4, 40, false),
            112
        )
        .is_err());
        assert_eq!(
            session.read().unwrap().guard.status,
            ll_room::GuardStatus::Idle
        );
        assert_eq!(session.read().unwrap().pending_remote_releases.len(), 1);
        input.set_simulate_accessibility_denied(false);
        watchdog_tick(&session, &input, 120).unwrap();
        assert!(!input.has_any_held_input());
    }

    #[test]
    fn native_host_validates_platform_mapping_and_unknown_keys_before_ledger() {
        let (mut session, coord, consent) = grant_fixture();
        let input = MockInputInjector::default();
        activate_confirmed_grant(&mut session, &input, consent, &coord, 100).unwrap();
        session.coord = Some(coord);
        let session = RwLock::new(session);
        let peer = "controller".into();
        handle_native_reliable_locked(
            &session,
            &input,
            &peer,
            &CtrlReliableMsg::FocusRequest {
                control_epoch: 9,
                focus_generation: 1,
                seq: 1,
                focused: true,
                relative_mouse: false,
            },
            101,
        )
        .unwrap();
        let key = |code: &str, seq, down| CtrlReliableMsg::Key {
            control_epoch: 9,
            seq,
            code: code.into(),
            down,
            repeat: false,
            smart_cross_os_map: true,
        };
        let before = input.events().len();
        handle_native_reliable_locked(&session, &input, &peer, &key("NotARealKey", 2, true), 102)
            .unwrap();
        assert_eq!(input.events().len(), before);
        handle_native_reliable_locked(&session, &input, &peer, &key("MetaLeft", 3, true), 103)
            .unwrap();
        assert!(
            matches!(input.events().last(), Some(ll_input::RecordedInputEvent::KeyEvent{mapped_code,smart_cross_os_map:false,..}) if mapped_code=="MetaLeft")
        );
        handle_native_reliable_locked(&session, &input, &peer, &key("MetaLeft", 4, false), 104)
            .unwrap();
        assert!(!input.has_any_held_input());
    }

    #[test]
    fn emergency_releases_and_fences_prior_epoch_without_native_io() {
        let session = RwLock::new(RoomSession::new());
        let injector = MockInputInjector::default();
        let peer = "controller".to_owned();
        let epoch = {
            let mut s = session.write().unwrap();
            s.guard.set_hotkey_registered(true);
            s.guard
                .activate(
                    peer.clone(),
                    SCOPE_KM,
                    SCOPE_KM,
                    Some(DisplayBounds {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        coord_space: DisplayCoordSpace::WinVirtualPx,
                    }),
                    10,
                )
                .unwrap()
                .0
        };
        let key = CtrlReliableMsg::Key {
            control_epoch: epoch,
            seq: 1,
            code: "KeyA".to_owned(),
            down: true,
            repeat: false,
            smart_cross_os_map: false,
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
                s.guard
                    .activate(
                        peer.clone(),
                        SCOPE_KM,
                        SCOPE_KM,
                        Some(DisplayBounds {
                            x: 0,
                            y: 0,
                            width: 1920,
                            height: 1080,
                            coord_space: DisplayCoordSpace::WinVirtualPx,
                        }),
                        10,
                    )
                    .unwrap()
                    .0
            };
            let key = CtrlReliableMsg::Key {
                control_epoch: epoch,
                seq: 1,
                code: "KeyA".to_owned(),
                down: true,
                repeat: false,
                smart_cross_os_map: false,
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
            s.guard
                .activate(
                    peer.clone(),
                    SCOPE_KM,
                    SCOPE_KM,
                    Some(DisplayBounds {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        coord_space: DisplayCoordSpace::WinVirtualPx,
                    }),
                    10,
                )
                .unwrap()
                .0
        };
        injector.set_simulate_accessibility_denied(true);
        assert!(handle_reliable_locked(
            &session,
            &injector,
            &peer,
            &CtrlReliableMsg::Key {
                control_epoch: epoch,
                seq: 1,
                code: "KeyA".to_owned(),
                down: true,
                repeat: false,
                smart_cross_os_map: false,
            },
            12
        )
        .is_err());
        let s = session.read().unwrap();
        assert_eq!(s.guard.status, ll_room::GuardStatus::Idle);
        assert!(!s.guard.host_hotkey_registered);
        assert!(!injector.has_any_held_input());
    }
}
