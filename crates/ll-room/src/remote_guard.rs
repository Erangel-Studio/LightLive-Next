use std::collections::{BTreeSet, HashMap, HashSet};

use ll_proto::{
    ControlEpoch, ControlScopeMask, CtrlRealtimePacket, CtrlRealtimePayload, CtrlReliableMsg,
    DisplayBounds, ErrorCode, LlError, MouseButton, PeerId, CTRL_COOLDOWN_MS,
    CTRL_HANDSHAKE_GRACE_MS, CTRL_WATCHDOG_MS, PILL_GUARD_MARGIN_PX, SCOPE_KM, SCOPE_NONE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GuardStatus {
    #[default]
    Idle,
    Active,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeReason {
    UserRevokeOnly,
    StopShare,
    EmergencyHotkey,
    HeartbeatTimeout,
    HostLockOrSleep,
    SourceChanged,
    SwapShare,
    Preempted,
    NetworkDisconnect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseAction {
    KeyUp(String),
    MouseUp(MouseButton),
    GamepadResetAll,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GuardAction {
    Release(Vec<ReleaseAction>),
    MoveAbs {
        px: i32,
        py: i32,
        bounds: DisplayBounds,
    },
    MoveRel {
        dx: i16,
        dy: i16,
    },
    MouseBtn {
        px: i32,
        py: i32,
        bounds: DisplayBounds,
        button: MouseButton,
        down: bool,
    },
    Wheel {
        px: i32,
        py: i32,
        bounds: DisplayBounds,
        dx: f64,
        dy: f64,
    },
    Key {
        code: String,
        down: bool,
        smart_cross_os_map: bool,
    },
    ImeCommit(String),
    Pong {
        control_epoch: ControlEpoch,
        seq: u32,
        sent_ts_ms: u32,
    },
    Gamepad {
        slot: u8,
        buttons: u16,
        lx: i16,
        ly: i16,
        rx: i16,
        ry: i16,
        lt: u8,
        rt: u8,
    },
}

/// Tracks ONLY keys & mouse buttons actually injected as Down during the current
/// remote session, guaranteeing zero stuck keys without touching local host keys.
#[derive(Debug, Default, Clone)]
pub struct PressedStateTracker {
    keys: BTreeSet<String>,
    buttons: BTreeSet<u8>,
}

impl PressedStateTracker {
    fn btn_id(b: MouseButton) -> u8 {
        match b {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
            MouseButton::X1 => 3,
            MouseButton::X2 => 4,
        }
    }

    fn btn_from_id(id: u8) -> MouseButton {
        match id {
            0 => MouseButton::Left,
            1 => MouseButton::Right,
            2 => MouseButton::Middle,
            3 => MouseButton::X1,
            _ => MouseButton::X2,
        }
    }

    pub fn record_key_down(&mut self, code: &str) {
        self.keys.insert(code.to_owned());
    }

    /// Returns `true` only if the key was previously pressed by remote (prevents stray Up).
    pub fn record_key_up(&mut self, code: &str) -> bool {
        self.keys.remove(code)
    }

    pub fn record_mouse_down(&mut self, button: MouseButton) {
        self.buttons.insert(Self::btn_id(button));
    }

    /// Returns `true` only if the button was previously pressed by remote (prevents stray Up).
    pub fn record_mouse_up(&mut self, button: MouseButton) -> bool {
        self.buttons.remove(&Self::btn_id(button))
    }

    pub fn drain_all(&mut self) -> Vec<ReleaseAction> {
        let mut actions = Vec::with_capacity(self.keys.len() + self.buttons.len());
        for code in std::mem::take(&mut self.keys) {
            actions.push(ReleaseAction::KeyUp(code));
        }
        for id in std::mem::take(&mut self.buttons) {
            actions.push(ReleaseAction::MouseUp(Self::btn_from_id(id)));
        }
        actions
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    /// Only a held pointer button makes movement unsafe native dragging.
    pub fn has_held_mouse_buttons(&self) -> bool {
        !self.buttons.is_empty()
    }
}

#[derive(Debug, Default)]
struct SeqTracker {
    abs_move: Option<u32>,
    rel_delta: Option<u32>,
    ping: Option<u32>,
    gamepad_by_slot: [Option<u32>; 4],
}

impl SeqTracker {
    fn reset(&mut self) {
        self.abs_move = None;
        self.rel_delta = None;
        self.ping = None;
        self.gamepad_by_slot = [None; 4];
    }

    fn accept(slot: &mut Option<u32>, seq: u32) -> bool {
        match *slot {
            Some(prev) if seq <= prev => false,
            _ => {
                *slot = Some(seq);
                true
            }
        }
    }
}

/// Host-side security guard enforcing all 7 hard invariants from docs/06-Detailed-Design.md § 7.2.
#[derive(Debug, Default)]
pub struct RemoteGuard {
    pub control_epoch: ControlEpoch,
    pub host_hotkey_registered: bool,
    pub status: GuardStatus,
    pub controller_peer_id: Option<PeerId>,
    pub granted_scope: ControlScopeMask,
    pub locked_display: Option<DisplayBounds>,
    pub pill_rect: Option<DisplayBounds>,
    pub activated_at_ms: u64,
    pub first_heartbeat_seen: bool,
    pub last_heartbeat_ms: u64,
    pub pressed: PressedStateTracker,
    pub cooldowns: HashMap<PeerId, u64>,
    pub blocked_peers: HashSet<PeerId>,
    seq: SeqTracker,
    controller_blurred: bool,
    native_focus_generation: Option<u64>,
    // Reliable input is ordered and has one sequence space with realtime
    // packets. Focus transitions fence the older unreliable lane as well.
    focus_seq_floor: Option<u32>,
    reliable_seq: Option<u32>,
}

impl RemoteGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_hotkey_registered(&mut self, registered: bool) {
        self.host_hotkey_registered = registered;
    }

    pub fn update_pill_rect(&mut self, rect: Option<DisplayBounds>) {
        self.pill_rect = rect;
    }

    pub fn can_accept_request_from(&self, peer_id: &PeerId, now_ms: u64) -> Result<(), LlError> {
        if self.blocked_peers.contains(peer_id) {
            return Err(LlError::new(ErrorCode::CtrlBlockedByHost));
        }
        if let Some(&until) = self.cooldowns.get(peer_id) {
            if now_ms < until {
                return Err(LlError::new(ErrorCode::CtrlCooldown));
            }
        }
        Ok(())
    }

    pub fn record_rejection(&mut self, peer_id: PeerId, now_ms: u64, block_future: bool) {
        self.cooldowns
            .insert(peer_id.clone(), now_ms.saturating_add(CTRL_COOLDOWN_MS));
        if block_future {
            self.blocked_peers.insert(peer_id);
        }
    }

    /// Activates remote control (enforcing Invariants 1, 2, 3, 7).
    /// Returns any release actions if preempting an existing controller.
    pub fn activate(
        &mut self,
        controller_peer_id: PeerId,
        requested_scope: ControlScopeMask,
        granted_scope: ControlScopeMask,
        locked_display: Option<DisplayBounds>,
        now_ms: u64,
    ) -> Result<(ControlEpoch, Vec<ReleaseAction>), LlError> {
        // Invariant 1: Fail-Closed when global emergency hotkey is not registered
        if !self.host_hotkey_registered {
            return Err(LlError::new(ErrorCode::CtrlHotkeyConflict));
        }
        // Invariant 2: No privilege escalation
        if requested_scope & !(SCOPE_KM | ll_proto::SCOPE_GAMEPAD) != 0
            || granted_scope == SCOPE_NONE
            || (granted_scope & !requested_scope) != 0
        {
            return Err(LlError::new(ErrorCode::CtrlPrivilegeEscalation));
        }
        // Keyboard+Mouse requires a locked single full display
        if (granted_scope & SCOPE_KM) != 0
            && !locked_display.is_some_and(|r| {
                r.width > 0
                    && r.height > 0
                    && r.x.checked_add(r.width - 1).is_some()
                    && r.y.checked_add(r.height - 1).is_some()
            })
        {
            return Err(LlError::new(ErrorCode::CtrlWindowOnlyDeny));
        }

        self.can_accept_request_from(&controller_peer_id, now_ms)?;
        let releases = self.drain_remote_inputs();
        self.control_epoch = self.control_epoch.wrapping_add(1).max(1);
        self.status = GuardStatus::Active;
        self.controller_blurred = false;
        self.controller_peer_id = Some(controller_peer_id);
        self.granted_scope = granted_scope;
        self.locked_display = locked_display;
        self.activated_at_ms = now_ms;
        self.first_heartbeat_seen = false;
        self.last_heartbeat_ms = now_ms;
        self.reset_input_fences();

        Ok((self.control_epoch, releases))
    }

    /// Host-only pause: increments epoch, drains pressed keys/buttons, drops further inputs.
    pub fn pause(
        &mut self,
        is_local_host: bool,
    ) -> Result<(ControlEpoch, Vec<ReleaseAction>), LlError> {
        if !is_local_host {
            return Err(LlError::new(ErrorCode::CtrlHostOnly));
        }
        if self.status != GuardStatus::Active {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        self.control_epoch = self.control_epoch.wrapping_add(1).max(1);
        self.status = GuardStatus::Paused;
        self.reset_input_fences();
        Ok((self.control_epoch, self.drain_remote_inputs()))
    }

    /// Host-only resume: increments epoch and RESETS two-phase watchdog timers so resuming
    /// after a long pause never immediately triggers HeartbeatTimeout.
    pub fn resume(&mut self, is_local_host: bool, now_ms: u64) -> Result<ControlEpoch, LlError> {
        if !is_local_host {
            return Err(LlError::new(ErrorCode::CtrlHostOnly));
        }
        if self.status != GuardStatus::Paused {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if !self.host_hotkey_registered {
            return Err(LlError::new(ErrorCode::CtrlHotkeyConflict));
        }
        self.control_epoch = self.control_epoch.wrapping_add(1).max(1);
        self.status = GuardStatus::Active;
        self.activated_at_ms = now_ms;
        self.first_heartbeat_seen = false;
        self.last_heartbeat_ms = now_ms;
        self.reset_input_fences();
        Ok(self.control_epoch)
    }

    fn reset_input_fences(&mut self) {
        self.seq.reset();
        self.native_focus_generation = None;
        self.focus_seq_floor = None;
        self.reliable_seq = None;
    }

    /// Apply a new authenticated focus generation, which always flushes any
    /// prior input state before the caller acknowledges the new lease. Reject
    /// replayed/wrapped generations/sequences; the next epoch resets fences.
    pub fn apply_native_focus_request(
        &mut self,
        peer: &PeerId,
        epoch: ControlEpoch,
        generation: u64,
        seq: u32,
        focused: bool,
    ) -> Option<Vec<ReleaseAction>> {
        if self.status != GuardStatus::Active
            || !self.host_hotkey_registered
            || self.controller_peer_id.as_ref() != Some(peer)
            || epoch != self.control_epoch
            || generation == 0
            || self
                .native_focus_generation
                .is_some_and(|prev| generation <= prev)
            || self.reliable_seq.is_some_and(|prev| seq <= prev)
        {
            return None;
        }
        self.native_focus_generation = Some(generation);
        self.focus_seq_floor = Some(seq);
        self.reliable_seq = Some(seq);
        self.controller_blurred = !focused;
        Some(self.drain_remote_inputs())
    }

    /// Realtime control created before the latest focus or reliable input
    /// barrier must not execute even when delivered by a different lane.
    pub fn native_realtime_sequence_is_current(&self, seq: u32) -> bool {
        self.focus_seq_floor.is_none_or(|floor| seq > floor)
            && self.reliable_seq.is_none_or(|floor| seq > floor)
    }

    fn drain_remote_inputs(&mut self) -> Vec<ReleaseAction> {
        let mut releases = self.pressed.drain_all();
        if self.granted_scope & ll_proto::SCOPE_GAMEPAD != 0 {
            releases.push(ReleaseAction::GamepadResetAll);
        }
        releases
    }

    /// Atomically revokes control, bumps epoch, and releases only remote-held inputs.
    pub fn revoke(&mut self, _reason: RevokeReason) -> (ControlEpoch, Vec<ReleaseAction>) {
        let releases = self.drain_remote_inputs();
        // Duplicate teardown/error callbacks must not advance the epoch again.
        // Otherwise a locally repeated stop can outrun the next server grant.
        if self.status != GuardStatus::Idle {
            self.control_epoch = self.control_epoch.wrapping_add(1).max(1);
        }
        self.status = GuardStatus::Idle;
        self.controller_peer_id = None;
        self.granted_scope = SCOPE_NONE;
        self.locked_display = None;
        self.first_heartbeat_seen = false;
        self.reset_input_fences();
        (self.control_epoch, releases)
    }

    /// Periodic watchdog check (Invariant 7):
    /// - Before first heartbeat in epoch: 5,000 ms handshake grace
    /// - After first heartbeat: strict 2,000 ms watchdog
    pub fn tick_watchdog(&mut self, now_ms: u64) -> Option<(ControlEpoch, Vec<ReleaseAction>)> {
        if self.status != GuardStatus::Active {
            return None;
        }
        let timed_out = if !self.first_heartbeat_seen {
            now_ms.saturating_sub(self.activated_at_ms) >= CTRL_HANDSHAKE_GRACE_MS
        } else {
            now_ms.saturating_sub(self.last_heartbeat_ms) >= CTRL_WATCHDOG_MS
        };
        if timed_out {
            Some(self.revoke(RevokeReason::HeartbeatTimeout))
        } else {
            None
        }
    }

    fn hits_pill(&self, px: i32, py: i32) -> bool {
        self.pill_rect
            .map(|r| r.inflate(PILL_GUARD_MARGIN_PX).contains(px, py))
            .unwrap_or(false)
    }

    fn refresh_heartbeat(&mut self, now_ms: u64) {
        self.first_heartbeat_seen = true;
        self.last_heartbeat_ms = now_ms;
    }

    /// Filters a reliable control message through epoch fence, scope, display clamp,
    /// pill rejection, and zero-stuck-key tracker.
    pub fn handle_reliable(
        &mut self,
        from_peer: &PeerId,
        msg: &CtrlReliableMsg,
        now_ms: u64,
    ) -> Option<GuardAction> {
        if self.status != GuardStatus::Active {
            return None;
        }
        // An event arriving after the lease deadline must not renew it, even
        // when the periodic watchdog has not yet been scheduled.
        if let Some((_, releases)) = self.tick_watchdog(now_ms) {
            return Some(GuardAction::Release(releases));
        }
        if !self.host_hotkey_registered || self.controller_peer_id.as_ref() != Some(from_peer) {
            return None;
        }

        if let CtrlReliableMsg::FocusState {
            control_epoch,
            focused,
            ..
        } = msg
        {
            if *control_epoch != self.control_epoch {
                return None;
            }
            self.controller_blurred = !focused;
            return (!focused).then(|| GuardAction::Release(self.drain_remote_inputs()));
        }
        if self.controller_blurred {
            return None;
        }
        if self.native_focus_generation.is_some() {
            let (epoch, seq) = match msg {
                CtrlReliableMsg::Key {
                    control_epoch, seq, ..
                }
                | CtrlReliableMsg::MouseBtn {
                    control_epoch, seq, ..
                }
                | CtrlReliableMsg::Wheel {
                    control_epoch, seq, ..
                }
                | CtrlReliableMsg::ImeCommit {
                    control_epoch, seq, ..
                } => (*control_epoch, *seq),
                _ => return None,
            };
            if epoch != self.control_epoch || !SeqTracker::accept(&mut self.reliable_seq, seq) {
                return None;
            }
        }

        match msg {
            CtrlReliableMsg::Key {
                control_epoch,
                down,
                code,
                smart_cross_os_map,
                ..
            } => {
                if *control_epoch != self.control_epoch || (self.granted_scope & SCOPE_KM) == 0 {
                    return None;
                }
                // Web physical key names are bounded ASCII identifiers.
                if code.is_empty()
                    || code.len() > 64
                    || !code.bytes().all(|b| b.is_ascii_alphanumeric())
                    || (*down
                        && self.pressed.keys.len() >= 128
                        && !self.pressed.keys.contains(code))
                {
                    return None;
                }
                if *down {
                    self.pressed.record_key_down(code);
                } else if !self.pressed.record_key_up(code) {
                    // Drop stray KeyUp not pressed by remote
                    return None;
                }
                self.refresh_heartbeat(now_ms);
                Some(GuardAction::Key {
                    code: code.clone(),
                    down: *down,
                    smart_cross_os_map: *smart_cross_os_map,
                })
            }
            CtrlReliableMsg::MouseBtn {
                control_epoch,
                down,
                button,
                x_norm,
                y_norm,
                ..
            } => {
                if *control_epoch != self.control_epoch || (self.granted_scope & SCOPE_KM) == 0 {
                    return None;
                }
                if !x_norm.is_finite() || !y_norm.is_finite() {
                    return None;
                }
                let bounds = self.locked_display?;
                let (px, py) = bounds.map_normalized(*x_norm, *y_norm);
                // Invariant 5: Reject all clicks hitting expanded 34px pill area (+4px)
                if self.hits_pill(px, py) {
                    // Do not move into or press the emergency control. A drag
                    // ending here still needs to release a remote-held button.
                    return (!*down && self.pressed.record_mouse_up(*button))
                        .then(|| GuardAction::Release(vec![ReleaseAction::MouseUp(*button)]));
                }
                if *down {
                    self.pressed.record_mouse_down(*button);
                } else if !self.pressed.record_mouse_up(*button) {
                    // Prevent stray MouseUp when Down was blocked inside pill
                    return None;
                }
                self.refresh_heartbeat(now_ms);
                Some(GuardAction::MouseBtn {
                    px,
                    py,
                    bounds,
                    button: *button,
                    down: *down,
                })
            }
            CtrlReliableMsg::Wheel {
                control_epoch,
                dx,
                dy,
                x_norm,
                y_norm,
                ..
            } => {
                if *control_epoch != self.control_epoch || (self.granted_scope & SCOPE_KM) == 0 {
                    return None;
                }
                if !x_norm.is_finite() || !y_norm.is_finite() {
                    return None;
                }
                let bounds = self.locked_display?;
                let (px, py) = bounds.map_normalized(*x_norm, *y_norm);
                if self.hits_pill(px, py) {
                    return None;
                }
                if !dx.is_finite() || !dy.is_finite() {
                    return None;
                }
                self.refresh_heartbeat(now_ms);
                Some(GuardAction::Wheel {
                    px,
                    py,
                    bounds,
                    dx: *dx,
                    dy: *dy,
                })
            }
            CtrlReliableMsg::ImeCommit {
                control_epoch,
                text,
                ..
            } => {
                if *control_epoch != self.control_epoch
                    || (self.granted_scope & SCOPE_KM) == 0
                    || text.is_empty()
                    || text.len() > 512
                {
                    return None;
                }
                self.refresh_heartbeat(now_ms);
                Some(GuardAction::ImeCommit(text.clone()))
            }
            CtrlReliableMsg::FocusState { .. }
            | CtrlReliableMsg::FocusRequest { .. }
            | CtrlReliableMsg::FocusAck { .. }
            | CtrlReliableMsg::ViewerQualityPref { .. } => None,
        }
    }

    /// Filters a binary unreliable realtime packet with INDEPENDENT `last_seq` per msg_type
    /// so high-frequency mouse moves never drop heartbeat PINGs.
    pub fn handle_realtime(
        &mut self,
        from_peer: &PeerId,
        pkt: &CtrlRealtimePacket,
        now_ms: u64,
    ) -> Option<GuardAction> {
        if self.status != GuardStatus::Active {
            return None;
        }
        // An event arriving after the lease deadline must not renew it, even
        // when the periodic watchdog has not yet been scheduled.
        if let Some((_, releases)) = self.tick_watchdog(now_ms) {
            return Some(GuardAction::Release(releases));
        }
        if !self.host_hotkey_registered || self.controller_peer_id.as_ref() != Some(from_peer) {
            return None;
        }
        if pkt.control_epoch != self.control_epoch {
            return None;
        }

        if self.controller_blurred && !matches!(pkt.payload, CtrlRealtimePayload::Ping { .. }) {
            return None;
        }
        if self.native_focus_generation.is_some() {
            match pkt.payload {
                CtrlRealtimePayload::Ping { .. } => {
                    // A stale standby heartbeat cannot extend a focused-input lease.
                    let focused = pkt.flags & 0x02 != 0;
                    if focused == self.controller_blurred
                        || self.focus_seq_floor.is_some_and(|floor| pkt.seq <= floor)
                    {
                        return None;
                    }
                }
                _ if !self.native_realtime_sequence_is_current(pkt.seq) => return None,
                _ => {}
            }
        }
        match pkt.payload {
            CtrlRealtimePayload::AbsMove { x_u16, y_u16 } => {
                if (self.granted_scope & SCOPE_KM) == 0 {
                    return None;
                }
                if !SeqTracker::accept(&mut self.seq.abs_move, pkt.seq) {
                    return None;
                }
                let bounds = self.locked_display?;
                self.refresh_heartbeat(now_ms);
                let (px, py) =
                    bounds.map_normalized(x_u16 as f64 / 65535.0, y_u16 as f64 / 65535.0);
                Some(GuardAction::MoveAbs { px, py, bounds })
            }
            CtrlRealtimePayload::RelDelta { dx, dy } => {
                if (self.granted_scope & SCOPE_KM) == 0 {
                    return None;
                }
                if !SeqTracker::accept(&mut self.seq.rel_delta, pkt.seq) {
                    return None;
                }
                self.refresh_heartbeat(now_ms);
                Some(GuardAction::MoveRel { dx, dy })
            }
            CtrlRealtimePayload::Ping { sent_ts_ms } => {
                if !SeqTracker::accept(&mut self.seq.ping, pkt.seq) {
                    return None;
                }
                self.refresh_heartbeat(now_ms);
                Some(GuardAction::Pong {
                    control_epoch: pkt.control_epoch,
                    seq: pkt.seq,
                    sent_ts_ms,
                })
            }
            CtrlRealtimePayload::Pong { .. } => None,
            CtrlRealtimePayload::Gamepad {
                slot,
                buttons,
                lx,
                ly,
                rx,
                ry,
                lt,
                rt,
            } => {
                if (self.granted_scope & ll_proto::SCOPE_GAMEPAD) == 0 {
                    return None;
                }
                let entry = self.seq.gamepad_by_slot.get_mut(slot as usize)?;
                if !SeqTracker::accept(entry, pkt.seq) {
                    return None;
                }
                self.refresh_heartbeat(now_ms);
                Some(GuardAction::Gamepad {
                    slot,
                    buttons,
                    lx,
                    ly,
                    rx,
                    ry,
                    lt,
                    rt,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ll_proto::{DisplayCoordSpace, SCOPE_GAMEPAD};

    fn display_mac() -> DisplayBounds {
        DisplayBounds {
            x: 0,
            y: 0,
            width: 1728,
            height: 1117,
            coord_space: DisplayCoordSpace::MacGlobalPt,
        }
    }

    #[test]
    fn overdue_messages_revoke_before_renewing_heartbeat() {
        let peer = "peerB".to_owned();
        for reliable in [true, false] {
            let mut g = RemoteGuard::new();
            g.set_hotkey_registered(true);
            let (ep, _) = g
                .activate(peer.clone(), SCOPE_KM, SCOPE_KM, Some(display_mac()), 100)
                .unwrap();
            let key = CtrlReliableMsg::Key {
                control_epoch: ep,
                seq: 1,
                code: "KeyA".into(),
                down: true,
                repeat: false,
                smart_cross_os_map: false,
            };
            assert!(matches!(
                g.handle_reliable(&peer, &key, 101),
                Some(GuardAction::Key { down: true, .. })
            ));
            let now = 101 + CTRL_WATCHDOG_MS;
            let action = if reliable {
                g.handle_reliable(&peer, &key, now)
            } else {
                g.handle_realtime(
                    &peer,
                    &CtrlRealtimePacket {
                        flags: 0,
                        control_epoch: ep,
                        seq: 2,
                        payload: CtrlRealtimePayload::Ping { sent_ts_ms: 0 },
                    },
                    now,
                )
            };
            assert_eq!(
                action,
                Some(GuardAction::Release(vec![ReleaseAction::KeyUp(
                    "KeyA".into()
                )]))
            );
            assert_eq!(g.status, GuardStatus::Idle);
            let revoked_epoch = g.control_epoch;
            assert_eq!(g.revoke(RevokeReason::EmergencyHotkey).0, revoked_epoch);
        }
    }

    #[test]
    fn invariant_1_fail_closed_without_hotkey() {
        let mut g = RemoteGuard::new();
        let err = g
            .activate(
                "peerB".into(),
                SCOPE_KM,
                SCOPE_KM,
                Some(display_mac()),
                1000,
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::CtrlHotkeyConflict);
        assert_eq!(g.status, GuardStatus::Idle);
    }

    #[test]
    fn invariant_2_no_privilege_escalation_and_full_display_required() {
        let mut g = RemoteGuard::new();
        g.set_hotkey_registered(true);
        // Escalation rejected
        let err = g
            .activate(
                "peerB".into(),
                SCOPE_GAMEPAD,
                SCOPE_KM | SCOPE_GAMEPAD,
                Some(display_mac()),
                1000,
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::CtrlPrivilegeEscalation);
        // KM without display rejected
        let err = g
            .activate("peerB".into(), SCOPE_KM, SCOPE_KM, None, 1000)
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::CtrlWindowOnlyDeny);
        // Gamepad-only without display allowed
        assert!(g
            .activate("peerB".into(), SCOPE_GAMEPAD, SCOPE_GAMEPAD, None, 1000)
            .is_ok());
    }

    #[test]
    fn invariant_3_and_6_epoch_fencing_and_zero_stuck_keys() {
        let mut g = RemoteGuard::new();
        g.set_hotkey_registered(true);
        let (ep1, _) = g
            .activate(
                "peerB".into(),
                SCOPE_KM,
                SCOPE_KM,
                Some(display_mac()),
                1000,
            )
            .unwrap();

        let down_w = CtrlReliableMsg::Key {
            control_epoch: ep1,
            seq: 1,
            down: true,
            code: "KeyW".into(),
            repeat: false,
            smart_cross_os_map: false,
        };
        assert!(g.handle_reliable(&"peerB".into(), &down_w, 1050).is_some());

        // Emergency revoke releases KeyW and bumps epoch
        let (ep2, releases) = g.revoke(RevokeReason::EmergencyHotkey);
        assert!(ep2 > ep1);
        assert_eq!(releases, vec![ReleaseAction::KeyUp("KeyW".into())]);
        assert!(g.pressed.is_empty());

        // Stale packet from ep1 is dropped in O(1)
        assert!(g.handle_reliable(&"peerB".into(), &down_w, 1060).is_none());
    }

    #[test]
    fn invariant_5_pill_rejection_and_no_stray_mouse_up() {
        let mut g = RemoteGuard::new();
        g.set_hotkey_registered(true);
        let d = display_mac();
        // 34px pill centered at top: x=664..1064, y=0..34
        g.update_pill_rect(Some(DisplayBounds {
            x: 664,
            y: 0,
            width: 400,
            height: 34,
            coord_space: DisplayCoordSpace::MacGlobalPt,
        }));
        let (ep, _) = g
            .activate("peerB".into(), SCOPE_KM, SCOPE_KM, Some(d), 1000)
            .unwrap();

        // Click inside pill + 4px margin (y=36 -> normalized ~0.032) MUST be rejected
        let click_in_pill = CtrlReliableMsg::MouseBtn {
            control_epoch: ep,
            seq: 1,
            down: true,
            button: MouseButton::Left,
            x_norm: 0.5,
            y_norm: 36.0 / 1116.0,
        };
        assert!(g
            .handle_reliable(&"peerB".into(), &click_in_pill, 1100)
            .is_none());

        // Subsequent MouseUp outside pill MUST ALSO be dropped because Down was never recorded!
        let up_outside = CtrlReliableMsg::MouseBtn {
            control_epoch: ep,
            seq: 2,
            down: false,
            button: MouseButton::Left,
            x_norm: 0.5,
            y_norm: 0.5,
        };
        assert!(g
            .handle_reliable(&"peerB".into(), &up_outside, 1120)
            .is_none());
    }

    #[test]
    fn invariant_7_two_phase_watchdog_resume_reset_and_independent_seq() {
        let mut g = RemoteGuard::new();
        g.set_hotkey_registered(true);
        let (ep1, _) = g
            .activate(
                "peerB".into(),
                SCOPE_KM,
                SCOPE_KM,
                Some(display_mac()),
                10_000,
            )
            .unwrap();

        // Before first heartbeat, 3s does NOT time out (5s grace)
        assert!(g.tick_watchdog(13_000).is_none());

        // High-seq mouse move arrives at seq=500, followed by lower-seq PING seq=1 (must NOT be dropped!)
        let mv = CtrlRealtimePacket {
            flags: 0,
            control_epoch: ep1,
            seq: 500,
            payload: CtrlRealtimePayload::AbsMove {
                x_u16: 1000,
                y_u16: 1000,
            },
        };
        let ping = CtrlRealtimePacket {
            flags: 0,
            control_epoch: ep1,
            seq: 1,
            payload: CtrlRealtimePayload::Ping { sent_ts_ms: 13_100 },
        };
        assert!(g.handle_realtime(&"peerB".into(), &mv, 13_100).is_some());
        assert!(g.handle_realtime(&"peerB".into(), &ping, 13_200).is_some());

        // Now after first heartbeat, 2,000 ms silence triggers revoke
        assert!(g.tick_watchdog(15_199).is_none());

        // Host pauses for 30 seconds, then resumes — resume MUST reset watchdog (no instant kick!)
        assert_eq!(g.pause(false).unwrap_err().code, ErrorCode::CtrlHostOnly);
        let (_ep_p, _) = g.pause(true).unwrap();
        let _ep_r = g.resume(true, 45_000).unwrap();
        assert!(g.tick_watchdog(46_500).is_none());
        // After 5,000 ms with zero heartbeat under resumed epoch, revokes cleanly
        assert!(g.tick_watchdog(50_000).is_some());
        assert_eq!(g.status, GuardStatus::Idle);
    }

    #[test]
    fn zero_sequence_is_consumed_per_gamepad_and_reset_on_new_epoch() {
        let mut g = RemoteGuard::new();
        g.set_hotkey_registered(true);
        let scope = ll_proto::SCOPE_GAMEPAD;
        let peer = "pad".to_owned();
        let (epoch, _) = g.activate(peer.clone(), scope, scope, None, 1).unwrap();
        let packet = |slot, seq, control_epoch| CtrlRealtimePacket {
            flags: 0,
            control_epoch,
            seq,
            payload: CtrlRealtimePayload::Gamepad {
                slot,
                buttons: 0,
                lx: 0,
                ly: 0,
                rx: 0,
                ry: 0,
                lt: 0,
                rt: 0,
            },
        };
        assert!(g.handle_realtime(&peer, &packet(0, 0, epoch), 2).is_some());
        assert!(g.handle_realtime(&peer, &packet(0, 0, epoch), 3).is_none());
        assert_eq!(g.last_heartbeat_ms, 2);
        assert!(g.handle_realtime(&peer, &packet(1, 0, epoch), 4).is_some());
        assert!(g.handle_realtime(&peer, &packet(4, 0, epoch), 5).is_none());
        assert_eq!(
            g.pause(true).unwrap().1,
            vec![ReleaseAction::GamepadResetAll]
        );
        let resumed = g.resume(true, 10).unwrap();
        assert!(g.handle_realtime(&peer, &packet(0, 1, epoch), 11).is_none());
        assert!(g
            .handle_realtime(&peer, &packet(0, 0, resumed), 12)
            .is_some());
    }

    #[test]
    fn malformed_pointer_input_and_stale_blur_cannot_change_held_state() {
        let mut g = RemoteGuard::new();
        g.set_hotkey_registered(true);
        let peer = "peer".to_owned();
        let (ep, _) = g
            .activate(peer.clone(), SCOPE_KM, SCOPE_KM, Some(display_mac()), 0)
            .unwrap();
        let click = |x_norm| CtrlReliableMsg::MouseBtn {
            control_epoch: ep,
            seq: 0,
            down: true,
            button: MouseButton::Left,
            x_norm,
            y_norm: 0.5,
        };
        let wheel = CtrlReliableMsg::Wheel {
            control_epoch: ep,
            seq: 1,
            dx: 0.0,
            dy: f64::INFINITY,
            x_norm: 0.5,
            y_norm: 0.5,
        };
        assert!(g.handle_reliable(&peer, &click(f64::NAN), 1).is_none());
        assert!(g.handle_reliable(&peer, &wheel, 1).is_none());
        assert!(!g.first_heartbeat_seen && g.pressed.is_empty());
        assert!(g.handle_reliable(&peer, &click(0.5), 2).is_some());
        let blur = |control_epoch| CtrlReliableMsg::FocusState {
            control_epoch,
            focused: false,
            relative_mouse: false,
        };
        assert!(g.handle_reliable(&peer, &blur(ep - 1), 3).is_none());
        assert_eq!(
            g.handle_reliable(&peer, &blur(ep), 4),
            Some(GuardAction::Release(vec![ReleaseAction::MouseUp(
                MouseButton::Left
            )]))
        );
        assert!(g.pressed.is_empty());
        assert!(g.handle_reliable(&peer, &click(0.5), 5).is_none());
        let focus = CtrlReliableMsg::FocusState {
            control_epoch: ep,
            focused: true,
            relative_mouse: false,
        };
        g.handle_reliable(&peer, &focus, 6);
        assert!(g.handle_reliable(&peer, &click(0.5), 7).is_some());
    }

    #[test]
    fn cooldown_and_block_future_enforced() {
        let mut g = RemoteGuard::new();
        g.record_rejection("peerC".into(), 1000, false);
        assert_eq!(
            g.can_accept_request_from(&"peerC".into(), 50_000)
                .unwrap_err()
                .code,
            ErrorCode::CtrlCooldown
        );
        assert!(g.can_accept_request_from(&"peerC".into(), 61_000).is_ok());

        g.record_rejection("peerC".into(), 62_000, true);
        assert_eq!(
            g.can_accept_request_from(&"peerC".into(), 999_999)
                .unwrap_err()
                .code,
            ErrorCode::CtrlBlockedByHost
        );
    }
}
