use std::collections::BTreeMap;

use ll_proto::{
    AppUiSnapshot, ChatUiState, ControlCoordStatus, ControlViewMode, ErrorCode, LlError,
    LocalControlUi, LocalShareUi, LocalVoiceUi, MicPermState, PeerId, QualityPresetId,
    RoomCoordSnapshot, RoomPhase, ShareCoordStatus, UpdaterUiState,
};

use crate::chat_store::ChatStore;
use crate::remote_guard::{RemoteGuard, RevokeReason};

/// Deterministic client-side Room Session state machine (Single Source of Truth in Rust).
#[derive(Debug, Default)]
pub struct RoomSession {
    pub phase: RoomPhase,
    pub self_peer_id: Option<PeerId>,
    pub room_key_masked: Option<String>,
    pub img_base_url: Option<String>,
    pub coord: Option<RoomCoordSnapshot>,
    pub local_voice: LocalVoiceUi,
    pub local_share: LocalShareUi,
    pub local_control: LocalControlUi,
    pub updater: UpdaterUiState,
    pub chat: ChatStore,
    pub guard: RemoteGuard,
    /// Native releases that have not yet been acknowledged by the adapter.
    /// This survives room/guard reset and blocks new input until cleanup succeeds.
    pub pending_remote_releases: Vec<crate::remote_guard::ReleaseAction>,
    // A snapshot from a previous connection cannot restore the old grant.
    disconnected_control_epoch: Option<ll_proto::ControlEpoch>,
    awaiting_fresh_control_request: bool,
}

impl RoomSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_join(&mut self, masked_key: String, img_base_url: String) {
        self.phase = RoomPhase::Connecting;
        self.room_key_masked = Some(masked_key);
        self.img_base_url = Some(img_base_url);
        self.local_voice = LocalVoiceUi::default();
        self.local_share = LocalShareUi::default();
        self.local_control = LocalControlUi::default();
        self.chat.clear();
        self.disconnected_control_epoch = None;
        self.awaiting_fresh_control_request = false;
    }

    pub fn on_welcome(&mut self, self_peer_id: PeerId, snapshot: RoomCoordSnapshot) {
        self.phase = RoomPhase::Active;
        self.self_peer_id = Some(self_peer_id);
        self.apply_coord_snapshot(snapshot);
    }

    pub fn apply_coord_snapshot(&mut self, mut snapshot: RoomCoordSnapshot) {
        // A new server snapshot after a reconnect is not evidence that the user
        // requested/accepted a new control grant. Require a fresh request first.
        if self.phase == RoomPhase::Active
            && snapshot.control.status == ControlCoordStatus::Pending
            && snapshot.control.pending_request.is_some()
        {
            self.awaiting_fresh_control_request = false;
        }
        let is_grant = matches!(
            snapshot.control.status,
            ControlCoordStatus::Active | ControlCoordStatus::Paused
        );
        if is_grant
            && (self.awaiting_fresh_control_request
                || self
                    .disconnected_control_epoch
                    .is_some_and(|epoch| snapshot.control.control_epoch <= epoch))
        {
            snapshot.control = ll_proto::ControlCoordState {
                control_epoch: snapshot.control.control_epoch,
                ..Default::default()
            };
        }
        // Sync local control view_mode from authoritative coordinator snapshot
        let self_id = self.self_peer_id.as_deref();
        let share_active = snapshot.share.status == ShareCoordStatus::Active;

        if !share_active {
            // Leaving share clears emergency still-sharing banner & mirror flags
            self.local_control.emergency_still_sharing_banner = false;
            self.local_share.hide_local_mirror = false;
        }

        match snapshot.control.status {
            ControlCoordStatus::None => {
                self.local_control.view_mode = ControlViewMode::None;
                self.local_control.relative_mouse_locked = false;
                self.local_control.mini_pill_visible = false;
            }
            ControlCoordStatus::Pending => {
                self.local_control.view_mode = ControlViewMode::None;
                self.local_control.relative_mouse_locked = false;
                if let Some(req) = &snapshot.control.pending_request {
                    if self_id == Some(req.requester_peer_id.as_str()) {
                        self.local_control.view_mode = ControlViewMode::Requesting;
                    } else if self_id == Some(req.target_peer_id.as_str()) {
                        self.local_control.view_mode = ControlViewMode::IncomingApproval;
                    }
                }
            }
            ControlCoordStatus::Active => {
                if self_id.is_some() && self_id == snapshot.control.host_peer_id.as_deref() {
                    self.local_control.view_mode = ControlViewMode::HostActive;
                } else if self_id.is_some()
                    && self_id == snapshot.control.controller_peer_id.as_deref()
                {
                    // Never auto-jump into L3b active focus!
                    if self.local_control.view_mode != ControlViewMode::L3bActive {
                        self.local_control.view_mode = ControlViewMode::L3aStandby;
                    }
                } else {
                    self.local_control.view_mode = ControlViewMode::None;
                }
            }
            ControlCoordStatus::Paused => {
                self.local_control.relative_mouse_locked = false;
                if self_id.is_some() && self_id == snapshot.control.host_peer_id.as_deref() {
                    self.local_control.view_mode = ControlViewMode::HostPaused;
                } else if self_id.is_some()
                    && self_id == snapshot.control.controller_peer_id.as_deref()
                {
                    self.local_control.view_mode = ControlViewMode::L3aStandby;
                } else {
                    self.local_control.view_mode = ControlViewMode::None;
                }
            }
        }

        self.coord = Some(snapshot);
    }

    /// A fresh local host approval is independent evidence of consent. Only
    /// call after validating the exact newer authoritative grant and arming
    /// the local guard. This must not be used by a controller on snapshot alone.
    pub fn accept_confirmed_local_grant(&mut self, epoch: ll_proto::ControlEpoch) {
        if self.guard.status == crate::remote_guard::GuardStatus::Active
            && self.guard.control_epoch == epoch
            && self
                .disconnected_control_epoch
                .is_none_or(|old| epoch > old)
        {
            self.awaiting_fresh_control_request = false;
            self.disconnected_control_epoch = None;
        }
    }

    /// Key reveal is strictly forbidden during screen share or remote control.
    pub fn can_reveal_key(&self) -> bool {
        if self.phase != RoomPhase::Active {
            return false;
        }
        let Some(coord) = &self.coord else {
            return false;
        };
        coord.share.status == ShareCoordStatus::Idle
            && coord.control.status == ControlCoordStatus::None
    }

    pub fn request_reveal_key(&self) -> Result<(), LlError> {
        if !self.can_reveal_key() {
            return Err(LlError::new(ErrorCode::KeyHiddenInShare));
        }
        Ok(())
    }

    /// Muting is allowed during Reconnecting and MUST stick after reconnect finishes.
    pub fn set_muted(&mut self, muted: bool) -> Result<(), LlError> {
        if self.phase == RoomPhase::Reconnecting && !muted {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if !muted
            && matches!(
                self.local_voice.mic_perm,
                MicPermState::Denied | MicPermState::PermanentlyDenied
            )
        {
            return Err(LlError::new(ErrorCode::MicPermDenied));
        }
        self.local_voice.muted = muted;
        Ok(())
    }

    pub fn set_peer_volume(&mut self, peer_id: PeerId, gain: f32) {
        if !gain.is_finite() {
            return;
        }
        self.local_voice
            .peer_volumes
            .insert(peer_id, gain.clamp(0.0, 2.0));
    }

    pub fn set_share_gains(&mut self, send_gain: Option<f32>, recv_gain: Option<f32>) {
        if let Some(g) = send_gain.filter(|v| v.is_finite()) {
            self.local_voice.send_share_gain = g.clamp(0.0, 1.0);
        }
        if let Some(g) = recv_gain.filter(|v| v.is_finite()) {
            self.local_voice.recv_share_gain = g.clamp(0.0, 1.0);
        }
    }

    pub fn on_network_reconnecting(&mut self) -> Vec<crate::remote_guard::ReleaseAction> {
        if self.phase == RoomPhase::Active {
            self.phase = RoomPhase::Reconnecting;
            self.disconnected_control_epoch = self.coord.as_ref().map(|c| c.control.control_epoch);
            self.awaiting_fresh_control_request = true;
            self.local_voice.muted = true;
            // Never preserve L3 across network drops
            let (_, releases) = self.guard.revoke(RevokeReason::NetworkDisconnect);
            self.local_control.view_mode = ControlViewMode::None;
            self.local_control.relative_mouse_locked = false;
            self.local_control.mini_pill_visible = false;
            return releases;
        }
        Vec::new()
    }

    pub fn on_network_reconnected(&mut self, snapshot: RoomCoordSnapshot) {
        self.phase = RoomPhase::Active;
        self.local_voice.muted = true;
        self.apply_coord_snapshot(snapshot);
    }

    /// Triggered by global emergency hotkey: revokes control -> L2 and shows persistent red banner.
    pub fn on_emergency_hotkey(&mut self) -> Vec<crate::remote_guard::ReleaseAction> {
        let (_ep, releases) = self.guard.revoke(RevokeReason::EmergencyHotkey);
        self.disconnected_control_epoch = self.coord.as_ref().map(|c| c.control.control_epoch);
        self.awaiting_fresh_control_request = true;
        self.local_control.view_mode = ControlViewMode::None;
        self.local_control.relative_mouse_locked = false;
        self.local_control.mini_pill_visible = false;
        if self
            .coord
            .as_ref()
            .is_some_and(|c| c.share.status == ShareCoordStatus::Active)
        {
            self.local_control.emergency_still_sharing_banner = true;
        }
        releases
    }

    /// Explicit user click on 「保持共享画面」 to dismiss the persistent emergency banner.
    pub fn dismiss_emergency_banner(&mut self) {
        self.local_control.emergency_still_sharing_banner = false;
    }

    /// Switching focus L3a <-> L3b (or decoder stall fallback).
    pub fn set_control_focus(
        &mut self,
        focused: bool,
        relative_mouse: bool,
    ) -> Result<(), LlError> {
        if focused
            && (self.phase != RoomPhase::Active
                || !self.coord.as_ref().is_some_and(|c| {
                    c.control.status == ControlCoordStatus::Active
                        && c.control.controller_peer_id.is_some()
                        && c.control.controller_peer_id == self.self_peer_id
                }))
        {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        match self.local_control.view_mode {
            ControlViewMode::L3aStandby | ControlViewMode::L3bActive => {
                if focused {
                    self.local_control.view_mode = ControlViewMode::L3bActive;
                    self.local_control.relative_mouse_locked = relative_mouse;
                } else {
                    self.local_control.view_mode = ControlViewMode::L3aStandby;
                    self.local_control.relative_mouse_locked = false;
                }
                Ok(())
            }
            _ => Err(LlError::new(ErrorCode::InvalidState)),
        }
    }

    pub fn set_viewer_max_preset(&mut self, preset: Option<QualityPresetId>) {
        self.local_share.viewer_max_preset = preset;
    }

    /// Full cleanup on leaving room: revokes control, clears chat & per-room volumes, resets to Lobby.
    pub fn leave_room(&mut self) -> Vec<crate::remote_guard::ReleaseAction> {
        let (_ep, releases) = self.guard.revoke(RevokeReason::StopShare);
        self.guard.blocked_peers.clear();
        self.guard.cooldowns.clear();
        self.phase = RoomPhase::Lobby;
        self.self_peer_id = None;
        self.room_key_masked = None;
        self.img_base_url = None;
        self.coord = None;
        self.local_voice = LocalVoiceUi {
            peer_volumes: BTreeMap::new(),
            peer_muted: BTreeMap::new(),
            ..LocalVoiceUi::default()
        };
        self.local_share = LocalShareUi::default();
        self.local_control = LocalControlUi::default();
        self.chat.clear();
        self.disconnected_control_epoch = None;
        self.awaiting_fresh_control_request = false;
        releases
    }

    pub fn ui_snapshot(&self) -> AppUiSnapshot {
        let peer_count = self.coord.as_ref().map_or(0, |c| c.peers.len());
        AppUiSnapshot {
            phase: self.phase,
            self_peer_id: self.self_peer_id.clone(),
            room_key_masked: self.room_key_masked.clone(),
            can_reveal_key: self.can_reveal_key(),
            img_base_url: self.img_base_url.clone(),
            coord: self.coord.clone(),
            local_voice: self.local_voice.clone(),
            local_share: self.local_share.clone(),
            local_control: self.local_control.clone(),
            chat: ChatUiState {
                can_send: self.phase == RoomPhase::Active && peer_count >= 2,
                messages: self.chat.messages_meta(),
            },
            updater: self.updater.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ll_proto::{
        ControlCoordState, PeerCapabilities, PeerSummary, Platform, ShareCoordState,
        ShareSourceKind, SCOPE_KM,
    };

    fn peer(id: &str, slot: u8) -> PeerSummary {
        PeerSummary {
            peer_id: id.into(),
            avatar_slot: slot,
            nickname: id.into(),
            platform: Platform::Macos,
            capabilities: PeerCapabilities {
                can_share_audio: true,
                can_be_controlled_km: true,
                can_be_controlled_gamepad: false,
                can_decode_hevc: true,
                app_version: "1.0.0".into(),
            },
            voice_muted: true,
            joined_at_ms: 1000,
        }
    }

    fn base_coord(peers: Vec<PeerSummary>, sharing: bool) -> RoomCoordSnapshot {
        RoomCoordSnapshot {
            proto_version: 1,
            state_epoch: 1,
            coordinator_peer_id: "peerA".into(),
            peers,
            share: if sharing {
                ShareCoordState {
                    status: ShareCoordStatus::Active,
                    share_epoch: 1,
                    sharer_peer_id: Some("peerA".into()),
                    preset_id: QualityPresetId::Office1080p30,
                    source_kind: Some(ShareSourceKind::Display),
                    source_display_id: Some("D1".into()),
                    display_width: 2560,
                    display_height: 1440,
                    has_audio: true,
                    pending_swap: None,
                }
            } else {
                ShareCoordState::default()
            },
            control: ControlCoordState::default(),
        }
    }

    #[test]
    fn key_reveal_blocked_in_share_and_reconnect_mute_sticks() {
        let mut sess = RoomSession::new();
        sess.begin_join("••••-••••".into(), "ll-img://localhost/nonce".into());
        sess.on_welcome(
            "peerA".into(),
            base_coord(vec![peer("peerA", 0), peer("peerB", 1)], false),
        );

        assert!(sess.can_reveal_key());
        assert!(sess.ui_snapshot().chat.can_send);

        // Open mic, then drop network and mute during reconnect
        sess.set_muted(false).unwrap();
        assert!(!sess.local_voice.muted);
        sess.on_network_reconnecting();
        assert!(!sess.ui_snapshot().chat.can_send);
        sess.set_muted(true).unwrap();

        // Reconnect restores Active, but forced mute MUST stick
        sess.on_network_reconnected(base_coord(vec![peer("peerA", 0), peer("peerB", 1)], true));
        assert!(sess.local_voice.muted);
        // Sharing forbids key reveal
        assert!(!sess.can_reveal_key());
        assert_eq!(
            sess.request_reveal_key().unwrap_err().code,
            ErrorCode::KeyHiddenInShare
        );
    }

    #[test]
    fn reconnect_returns_remote_releases_keeps_chat_and_requires_fresh_focus() {
        let mut sess = RoomSession::new();
        let mut coord = base_coord(vec![peer("peerA", 0), peer("peerB", 1)], true);
        coord.control.status = ControlCoordStatus::Active;
        coord.control.control_epoch = 4;
        coord.control.host_peer_id = Some("peerB".into());
        coord.control.controller_peer_id = Some("peerA".into());
        sess.on_welcome("peerA".into(), coord.clone());
        sess.set_control_focus(true, true).unwrap();
        sess.chat
            .push_text("msg".into(), "peerA".into(), 1, "kept".into(), &[], false)
            .unwrap();
        sess.guard.pressed.record_key_down("KeyA");
        assert_eq!(
            sess.on_network_reconnecting(),
            vec![crate::ReleaseAction::KeyUp("KeyA".into())]
        );
        assert!(sess.on_network_reconnecting().is_empty());
        assert!(sess.set_muted(false).is_err());
        assert!(sess.local_voice.muted);
        sess.on_network_reconnected(coord.clone());
        coord.control.control_epoch += 1;
        sess.apply_coord_snapshot(coord);
        assert_eq!(sess.local_control.view_mode, ControlViewMode::None);
        assert!(sess.set_control_focus(true, true).is_err());
        assert_eq!(sess.chat.messages_meta().len(), 1);
    }

    #[test]
    fn emergency_banner_persists_until_explicit_dismiss_or_stop_share() {
        let mut sess = RoomSession::new();
        sess.begin_join("••••-••••".into(), "ll-img://localhost/nonce".into());
        let mut coord = base_coord(vec![peer("peerA", 0), peer("peerB", 1)], true);
        coord.control.status = ControlCoordStatus::Active;
        coord.control.host_peer_id = Some("peerA".into());
        coord.control.controller_peer_id = Some("peerB".into());
        coord.control.granted_scope = SCOPE_KM;
        sess.on_welcome("peerA".into(), coord);

        let _ = sess.on_emergency_hotkey();
        assert!(sess.local_control.emergency_still_sharing_banner);

        sess.dismiss_emergency_banner();
        assert!(!sess.local_control.emergency_still_sharing_banner);
    }

    #[test]
    fn denied_mic_and_invalid_gains_do_not_change_audio_state() {
        let mut sess = RoomSession::new();
        sess.local_voice.mic_perm = MicPermState::PermanentlyDenied;
        assert_eq!(
            sess.set_muted(false).unwrap_err().code,
            ErrorCode::MicPermDenied
        );
        assert!(sess.local_voice.muted);
        sess.set_peer_volume("p".into(), f32::NAN);
        sess.set_share_gains(Some(f32::NAN), Some(f32::INFINITY));
        assert!(sess.local_voice.peer_volumes.is_empty());
        assert_eq!(
            (
                sess.local_voice.send_share_gain,
                sess.local_voice.recv_share_gain
            ),
            (1., 1.)
        );
    }

    #[test]
    fn leave_room_wipes_chat_and_per_room_gains() {
        let mut sess = RoomSession::new();
        sess.begin_join("••••-••••".into(), "ll-img://localhost/nonce".into());
        sess.on_welcome(
            "peerA".into(),
            base_coord(vec![peer("peerA", 0), peer("peerB", 1)], false),
        );
        sess.set_peer_volume("peerB".into(), 1.8);
        sess.set_share_gains(Some(0.4), Some(0.6));
        sess.chat
            .push_text("m1".into(), "peerA".into(), 10, "secret".into(), &[], false)
            .unwrap();

        sess.leave_room();
        assert_eq!(sess.phase, RoomPhase::Lobby);
        assert!(sess.chat.messages_meta().is_empty());
        assert!(sess.local_voice.peer_volumes.is_empty());
        assert_eq!(sess.local_voice.send_share_gain, 1.0);
    }
}
