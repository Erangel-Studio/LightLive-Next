//! Controller-side focus lease. Native input is authorized only after an exact
//! host acknowledgement; local disarm always precedes any asynchronous command.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use ll_proto::{
    AppUiSnapshot, ControlCoordStatus, ControlViewMode, CtrlReliableMsg, ErrorCode, LlError,
    PeerId, Platform, RoomPhase, ShareCoordStatus, SCOPE_KM,
};
use tauri::Manager;
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use crate::wiring::AppRuntime;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FocusTarget {
    pub room_generation: u64,
    pub session_id: String,
    pub share_epoch: u32,
    pub control_epoch: u32,
    pub host: PeerId,
    pub controller_platform: Platform,
    pub host_platform: Platform,
}

/// Frontend evidence of the exact grant on which the user initiated a focus
/// action. Never recreate these fields from a newer room at IPC execution time.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControllerFocusStamp {
    pub room_session_id: String,
    pub share_epoch: u32,
    pub control_epoch: u32,
    pub focus_generation: u64,
}

impl ControllerFocusStamp {
    fn matches_target(&self, target: &FocusTarget) -> bool {
        self.room_session_id == target.session_id
            && self.share_epoch == target.share_epoch
            && self.control_epoch == target.control_epoch
    }

    fn accepts_generation(&self, current: u64, focused: bool, ready: bool) -> bool {
        self.focus_generation == current
            // A blur may race its own pending focus transition before the
            // frontend observes its newly allocated token. It may cancel only
            // that immediate transition of the same exact grant, never re-arm.
            || (!focused && !ready && self.focus_generation.checked_add(1) == Some(current))
    }
}

struct AwaitingAck {
    target: FocusTarget,
    token: u64,
    focused: bool,
    tx: oneshot::Sender<()>,
}

#[derive(Default)]
pub(crate) struct ControllerFocus {
    pub send_gate: AsyncMutex<()>,
    generation: AtomicU64,
    ready_generation: AtomicU64,
    pending: Mutex<Option<AwaitingAck>>,
    // Frontend input sequence is scoped to one confirmed focus token. Wire
    // sequence is separately allocated by the serialized native sender.
    frontend_seq: Mutex<(u64, u32)>,
}

impl ControllerFocus {
    pub fn invalidate(&self, standby_ready: bool) -> u64 {
        let token = self
            .generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        self.finish_invalidation(token, standby_ready);
        token
    }

    fn invalidate_if_current(&self, expected: u64) -> Option<u64> {
        let token = expected.checked_add(1)?;
        self.generation
            .compare_exchange(expected, token, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        self.finish_invalidation(token, false);
        Some(token)
    }

    fn finish_invalidation(&self, token: u64, standby_ready: bool) {
        if let Ok(mut pending) = self.pending.lock() {
            if pending.as_ref().is_some_and(|p| p.token < token) {
                pending.take();
            }
        }
        if standby_ready {
            self.ready_generation.store(token, Ordering::Release);
        }
    }

    pub fn is_current(&self, token: u64) -> bool {
        self.generation.load(Ordering::Acquire) == token
    }

    pub fn ready(&self) -> bool {
        let generation = self.generation.load(Ordering::Acquire);
        generation != 0 && self.ready_generation.load(Ordering::Acquire) == generation
    }

    pub fn pending_focus(&self) -> bool {
        self.pending
            .lock()
            .is_ok_and(|p| p.as_ref().is_some_and(|p| p.focused))
    }

    pub fn accept_frontend_seq(&self, token: u64, seq: u32) -> bool {
        if seq == 0 || !self.is_current(token) || !self.ready() {
            return false;
        }
        let Ok(mut last) = self.frontend_seq.lock() else {
            return false;
        };
        if last.0 != token {
            *last = (token, 0);
        }
        if seq <= last.1 {
            return false;
        }
        last.1 = seq;
        self.is_current(token)
    }
}

impl AppRuntime {
    pub(crate) fn controller_target(&self) -> Option<FocusTarget> {
        let room_generation = *self.room_generation.borrow();
        let session = self.session.read().ok()?;
        Self::target_for_session(room_generation, &session)
    }

    fn target_for_session(
        room_generation: u64,
        session: &ll_room::RoomSession,
    ) -> Option<FocusTarget> {
        let coord = session.coord.as_ref()?;
        let controller = session.self_peer_id.as_ref()?;
        let host = coord.control.host_peer_id.as_ref()?;
        if session.phase != RoomPhase::Active
            || coord.control.status != ControlCoordStatus::Active
            || coord.control.controller_peer_id.as_ref() != Some(controller)
            || controller == host
            || coord.control.granted_scope != SCOPE_KM
            || coord.share.status != ShareCoordStatus::Active
            || coord.share.sharer_peer_id.as_ref() != Some(host)
        {
            return None;
        }
        let controller_platform = coord
            .peers
            .iter()
            .find(|p| &p.peer_id == controller)?
            .platform;
        let host_platform = coord.peers.iter().find(|p| &p.peer_id == host)?.platform;
        Some(FocusTarget {
            room_generation,
            session_id: session.img_base_url.clone()?,
            share_epoch: coord.share.share_epoch,
            control_epoch: coord.control.control_epoch,
            host: host.clone(),
            controller_platform,
            host_platform,
        })
    }

    pub(crate) fn controller_target_is_current(&self, target: &FocusTarget) -> bool {
        self.controller_target().as_ref() == Some(target)
    }

    pub(crate) fn begin_stamped_controller_transition(
        &self,
        stamp: &ControllerFocusStamp,
        focused: bool,
    ) -> Result<(FocusTarget, u64), LlError> {
        let target = self
            .controller_target()
            .filter(|target| stamp.matches_target(target))
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let token = self
            .with_current_room_sync(target.room_generation, || {
                let mut session = self
                    .session
                    .write()
                    .map_err(|_| LlError::new(ErrorCode::Internal))?;
                if Self::target_for_session(target.room_generation, &session).as_ref()
                    != Some(&target)
                {
                    return Err(LlError::new(ErrorCode::InvalidState));
                }
                let current = session.local_control.focus_generation;
                if !stamp.accepts_generation(current, focused, self.controller_focus.ready()) {
                    return Err(LlError::new(ErrorCode::InvalidState));
                }
                // CAS prevents concurrent native blur/room invalidation from
                // turning a stale frontend command into a new transition.
                let token = self
                    .controller_focus
                    .invalidate_if_current(current)
                    .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
                session.set_control_focus(false, false)?;
                session.local_control.focus_generation = token;
                Ok(token)
            })
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))??;
        self.restore_controller_cursor();
        Ok((target, token))
    }

    /// Fail only the exact transition which encountered an error. Fence the
    /// local disarm and signaling revoke against a concurrent room replacement.
    pub(crate) fn fail_controller_focus_if_current(&self, target: &FocusTarget, token: u64) {
        let failed = self.with_current_room_sync(target.room_generation, || {
            {
                let Ok(mut session) = self.session.write() else { return false; };
                if Self::target_for_session(target.room_generation, &session).as_ref() != Some(target) {
                    return false;
                }
                let Some(next) = self.controller_focus.invalidate_if_current(token) else { return false; };
                let _ = session.set_control_focus(false, false);
                session.local_control.focus_generation = next;
            }
            let _ = self.send_signaling_checked("ctrl_revoke", serde_json::json!({"controlEpoch":target.control_epoch,"reason":"focus_lost","nextLevel":"L2"}));
            true
        }).unwrap_or(false);
        if failed {
            self.restore_controller_cursor();
            self.emit_current_snapshot();
        }
    }

    /// Local input is blocked immediately, even while a previous command waits
    /// for the transport. This never requires the controller send gate.
    pub(crate) fn begin_controller_transition(&self) -> u64 {
        let token = self.controller_focus.invalidate(false);
        if let Ok(mut s) = self.session.write() {
            if self.controller_focus.is_current(token) {
                let _ = s.set_control_focus(false, false);
                s.local_control.focus_generation = token;
            }
        }
        self.restore_controller_cursor();
        token
    }

    pub(crate) fn restore_controller_cursor(&self) {
        if let Ok(handle) = self.app_handle.read() {
            if let Some(window) = handle
                .as_ref()
                .and_then(|app| app.get_webview_window("main"))
            {
                let _ = window.set_cursor_grab(false);
                let _ = window.set_cursor_visible(true);
            }
        }
    }

    fn controller_window_focused(&self) -> bool {
        self.app_handle
            .read()
            .ok()
            .and_then(|h| h.clone())
            .and_then(|a| a.get_webview_window("main"))
            .and_then(|w| w.is_focused().ok())
            .unwrap_or(false)
    }

    pub(crate) fn receive_focus_ack(&self, peer: &PeerId, epoch: u32, token: u64, focused: bool) {
        // Never allow an ACK from a different peer, share, old room or request.
        let current = self.controller_target();
        if let Ok(mut pending) = self.controller_focus.pending.lock() {
            if pending.as_ref().is_some_and(|p| {
                p.target.host == *peer
                    && p.target.control_epoch == epoch
                    && p.token == token
                    && p.focused == focused
                    && self.controller_focus.is_current(token)
                    && current.as_ref() == Some(&p.target)
            }) {
                if let Some(ack) = pending.take() {
                    let _ = ack.tx.send(());
                }
            }
        }
    }

    pub(crate) async fn controller_focus_request(
        &self,
        target: FocusTarget,
        token: u64,
        focused: bool,
        smart: Option<bool>,
    ) -> Result<AppUiSnapshot, LlError> {
        let _send = self.controller_focus.send_gate.lock().await;
        if !self.controller_focus.is_current(token)
            || !self.controller_target_is_current(&target)
            || (focused && !self.controller_window_focused())
        {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        let (tx, rx) = oneshot::channel();
        if let Ok(mut pending) = self.controller_focus.pending.lock() {
            *pending = Some(AwaitingAck {
                target: target.clone(),
                token,
                focused,
                tx,
            });
        } else {
            return Err(LlError::new(ErrorCode::Internal));
        }
        // Register pending before send, then re-check for a concurrent blur.
        let seq = self.ctrl_input_seq.fetch_add(1, Ordering::Relaxed);
        let sent = if self.controller_focus.is_current(token)
            && self.controller_target_is_current(&target)
        {
            tokio::time::timeout(
                Duration::from_millis(600),
                self.media.send_ctrl_reliable(
                    &target.host,
                    &CtrlReliableMsg::FocusRequest {
                        control_epoch: target.control_epoch,
                        focus_generation: token,
                        seq,
                        focused,
                        relative_mouse: false,
                    },
                ),
            )
            .await
            .is_ok_and(|r| r.is_ok())
        } else {
            false
        };
        let ack = sent
            && tokio::time::timeout(Duration::from_millis(1200), rx)
                .await
                .is_ok_and(|r| r.is_ok());
        if let Ok(mut pending) = self.controller_focus.pending.lock() {
            if pending.as_ref().is_some_and(|p| p.token == token) {
                pending.take();
            }
        }
        if !self.controller_focus.is_current(token) || !self.controller_target_is_current(&target) {
            // A newer operation owns the corrective FocusRequest; this one must
            // never revoke or mutate a newer binding.
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if !ack || (focused && !self.controller_window_focused()) {
            // No host ACK, no input. Host input-lease heartbeat is withheld and
            // signaling revoke is best effort; its independent watchdog is last resort.
            self.fail_controller_focus_if_current(&target, token);
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "远程控制焦点未获对端确认，已停止发送输入",
            ));
        }
        let snap = {
            let mut session = self
                .session
                .write()
                .map_err(|_| LlError::new(ErrorCode::Internal))?;
            if !self.controller_focus.is_current(token)
                || *self.room_generation.borrow() != target.room_generation
                || session.img_base_url.as_deref() != Some(target.session_id.as_str())
                || !session.coord.as_ref().is_some_and(|c| {
                    c.control.status == ControlCoordStatus::Active
                        && c.control.control_epoch == target.control_epoch
                        && c.share.share_epoch == target.share_epoch
                        && c.control.host_peer_id.as_ref() == Some(&target.host)
                        && c.control.controller_peer_id == session.self_peer_id
                })
            {
                return Err(LlError::new(ErrorCode::InvalidState));
            }
            session.set_control_focus(focused, false)?;
            session.local_control.focus_generation = token;
            if focused {
                session.local_control.smart_cross_os_map = ll_input::should_smart_map(
                    target.controller_platform,
                    target.host_platform,
                    smart.unwrap_or(session.local_control.smart_cross_os_map),
                    false,
                );
            }
            self.controller_focus
                .ready_generation
                .store(token, Ordering::Release);
            // A concurrent invalidate after the store always closes the lease.
            if !self.controller_focus.is_current(token) {
                let _ = session.set_control_focus(false, false);
                return Err(LlError::new(ErrorCode::InvalidState));
            }
            session.ui_snapshot()
        };
        self.emit_current_snapshot();
        Ok(snap)
    }

    pub(crate) fn controller_focused(&self) -> bool {
        self.session
            .read()
            .is_ok_and(|s| s.local_control.view_mode == ControlViewMode::L3bActive)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalidation_rejects_stale_frontend_sequences() {
        let focus = ControllerFocus::default();
        assert!(!focus.ready());
        let first = focus.invalidate(true);
        assert!(focus.accept_frontend_seq(first, 1));
        assert!(!focus.accept_frontend_seq(first, 1));
        assert!(focus.accept_frontend_seq(first, 5));
        let second = focus.invalidate(false);
        assert!(!focus.ready());
        assert!(!focus.accept_frontend_seq(first, 6));
        assert!(!focus.accept_frontend_seq(second, 1));
        let third = focus.invalidate(true);
        assert!(focus.accept_frontend_seq(third, 1));
        assert!(!focus.accept_frontend_seq(first, 99));
    }
}

#[cfg(test)]
mod stamp_tests {
    use super::*;

    #[test]
    fn old_room_share_grant_and_focus_tokens_cannot_rebind() {
        let target = FocusTarget {
            room_generation: 20,
            session_id: "room-two".into(),
            share_epoch: 7,
            control_epoch: 9,
            host: "host".into(),
            controller_platform: Platform::Macos,
            host_platform: Platform::Windows,
        };
        let mut stamp = ControllerFocusStamp {
            room_session_id: "room-one".into(),
            share_epoch: 7,
            control_epoch: 9,
            focus_generation: 3,
        };
        assert!(!stamp.matches_target(&target));
        stamp.room_session_id = "room-two".into();
        stamp.share_epoch = 6;
        assert!(!stamp.matches_target(&target));
        stamp.share_epoch = 7;
        stamp.control_epoch = 8;
        assert!(!stamp.matches_target(&target));
        stamp.control_epoch = 9;
        assert!(stamp.matches_target(&target));
        assert!(stamp.accepts_generation(3, true, true));
        assert!(!stamp.accepts_generation(4, true, false));
        // Pending blur may cancel only its immediate predecessor.
        assert!(stamp.accepts_generation(4, false, false));
        assert!(!stamp.accepts_generation(4, false, true));
        assert!(!stamp.accepts_generation(5, false, false));
    }

    #[test]
    fn compare_invalidate_does_not_replace_newer_focus() {
        let focus = ControllerFocus::default();
        let initial = focus.invalidate(true);
        assert!(focus.ready());
        let next = focus.invalidate_if_current(initial).unwrap();
        assert!(!focus.ready());
        assert!(!focus.is_current(initial));
        assert_eq!(focus.invalidate_if_current(initial), None);
        assert!(focus.is_current(next));
    }
}
