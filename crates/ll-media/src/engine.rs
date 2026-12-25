//! Top-level `MediaEngine` implementing `ll_proto::MediaEnginePort` backed by
//! prebuilt `libwebrtc 0.5.2` (`PeerConnectionFactory::with_zero_playout_delay()`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};

use async_trait::async_trait;
use libwebrtc::peer_connection_factory::{
    ContinualGatheringPolicy, IceServer, IceTransportsType, PeerConnectionFactory,
    RtcConfiguration,
};
use libwebrtc::video_frame::VideoFrame;
use libwebrtc::video_source::native::NativeVideoSource;
use libwebrtc::video_source::VideoResolution;
use ll_proto::{
    CtrlRealtimePacket, CtrlReliableMsg, EncodedVideoCallback, ErrorCode, LlError, MediaEpoch,
    MediaEnginePort, MediaStatsSummary, PeerId, QualityPresetId, ShareEpoch, MAX_ROOM_PEERS,
};
use tokio::sync::{mpsc, Mutex};
use tracing::debug;

use crate::chat_dc::{encode_text_message, prepare_image_transfer, ChatDcSession};
use crate::peer::{
    now_unix_ms, IceCandidatePayload, InboundMediaEvent, OutboundSignal, PeerSession,
    PeerSessionParams, RoomMediaAuth,
};
use crate::video::{needs_turn_refresh, VideoTapHandle};

const MAX_REMOTE_PEERS: usize = MAX_ROOM_PEERS - 1; // Full-mesh up to 3 room members = 2 remote PCs

/// Construction options for [`MediaEngine`].
#[derive(Clone, Default)]
pub struct MediaEngineConfig {
    pub ice_servers: Vec<IceServer>,
    pub turn_expires_at_ms: u64,
    pub auth: Option<RoomMediaAuth>,
    pub share_preset: QualityPresetId,
}

struct RuntimeState {
    ice_servers: Vec<IceServer>,
    turn_expires_at_ms: u64,
    auth: Option<RoomMediaAuth>,
    share_preset: QualityPresetId,
    video_source: Option<NativeVideoSource>,
}

/// Production WebRTC media & DataChannel engine for LightLive-Next.
pub struct MediaEngine {
    // IMPORTANT: `video_tap` must be initialized BEFORE `PeerConnectionFactory::with_zero_playout_delay()`
    // so `PassthroughTapVideoDecoder` is advertised in receiver capabilities.
    video_tap: VideoTapHandle,
    factory: PeerConnectionFactory,
    runtime: Arc<RwLock<RuntimeState>>,
    peers: Arc<Mutex<HashMap<PeerId, PeerSession>>>,
    chat_session: Arc<StdMutex<ChatDcSession>>,
    outbound_signal_tx: mpsc::UnboundedSender<OutboundSignal>,
    outbound_signal_rx: StdMutex<Option<mpsc::UnboundedReceiver<OutboundSignal>>>,
    inbound_event_tx: mpsc::UnboundedSender<InboundMediaEvent>,
    inbound_event_rx: StdMutex<Option<mpsc::UnboundedReceiver<InboundMediaEvent>>>,
    keyframe_requests: Arc<AtomicU64>,
}

impl Default for MediaEngine {
    fn default() -> Self {
        Self::new(MediaEngineConfig::default())
    }
}

impl MediaEngine {
    pub fn new(config: MediaEngineConfig) -> Self {
        let video_tap = VideoTapHandle::register(0);
        let factory = PeerConnectionFactory::with_zero_playout_delay();
        let (outbound_signal_tx, outbound_signal_rx) = mpsc::unbounded_channel();
        let (inbound_event_tx, inbound_event_rx) = mpsc::unbounded_channel();

        Self {
            video_tap,
            factory,
            runtime: Arc::new(RwLock::new(RuntimeState {
                ice_servers: config.ice_servers,
                turn_expires_at_ms: config.turn_expires_at_ms,
                auth: config.auth,
                share_preset: config.share_preset,
                video_source: None,
            })),
            peers: Arc::new(Mutex::new(HashMap::new())),
            chat_session: Arc::new(StdMutex::new(ChatDcSession::new())),
            outbound_signal_tx,
            outbound_signal_rx: StdMutex::new(Some(outbound_signal_rx)),
            inbound_event_tx,
            inbound_event_rx: StdMutex::new(Some(inbound_event_rx)),
            keyframe_requests: Arc::new(AtomicU64::new(0)),
        }
    }

    fn build_rtc_config(&self) -> RtcConfiguration {
        let ice_servers = self
            .runtime
            .read()
            .map(|r| r.ice_servers.clone())
            .unwrap_or_default();
        let mut cfg = RtcConfiguration::default();
        cfg.ice_servers = ice_servers;
        cfg.continual_gathering_policy = ContinualGatheringPolicy::GatherContinually;
        cfg.ice_transport_type = IceTransportsType::All;
        cfg
    }

    /// Takes the outbound signaling receiver (`OutboundSignal::Sdp` / `IceCandidate`).
    pub fn take_outbound_signals(&self) -> Option<mpsc::UnboundedReceiver<OutboundSignal>> {
        self.outbound_signal_rx
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    /// Takes the inbound media event receiver (decoded chat, remote control, connection states).
    pub fn take_inbound_events(&self) -> Option<mpsc::UnboundedReceiver<InboundMediaEvent>> {
        self.inbound_event_rx
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    /// Updates room cryptographic identity (`roomId`, `selfPeerId`, `room_auth_key`) used for `dtlsProof`.
    pub fn set_room_auth(&self, auth: Option<RoomMediaAuth>) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.auth = auth;
        }
    }

    /// Updates active TURN/STUN `ice_servers` and expiry timestamp across future and existing peers.
    pub async fn update_turn_credentials(&self, ice_servers: Vec<IceServer>, expires_at_ms: u64) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.ice_servers = ice_servers;
            rt.turn_expires_at_ms = expires_at_ms;
        }
        let cfg = self.build_rtc_config();
        let peers = self.peers.lock().await;
        for session in peers.values() {
            let _ = session.set_configuration(cfg.clone());
        }
    }

    /// Returns `true` when cached TURN credentials are within 5 minutes of expiry.
    pub fn needs_turn_refresh(&self, now_ms: u64) -> bool {
        let expires = self
            .runtime
            .read()
            .map(|r| r.turn_expires_at_ms)
            .unwrap_or(0);
        if expires == 0 {
            return false;
        }
        needs_turn_refresh(now_ms, expires)
    }

    /// Updates the `share_epoch` stamped into every outgoing 24-byte `VideoFramePacket`.
    pub fn set_share_epoch(&self, epoch: ShareEpoch) {
        self.video_tap.set_share_epoch(epoch);
    }

    pub fn share_epoch(&self) -> ShareEpoch {
        self.video_tap.share_epoch()
    }

    /// Starts (or replaces) the local screen `NativeVideoSource`, attaches it to all connected
    /// peers with H.264 codec preference & preset bitrate, and returns the source handle for frame injection.
    pub async fn start_screen_video(
        &self,
        width: u32,
        height: u32,
        preset: QualityPresetId,
    ) -> Result<NativeVideoSource, LlError> {
        let source = NativeVideoSource::new(VideoResolution { width, height }, true);
        let auth = {
            let mut rt = self.runtime.write().expect("runtime rwlock poisoned");
            rt.share_preset = preset;
            rt.video_source = Some(source.clone());
            rt.auth.clone()
        };

        let mut peers = self.peers.lock().await;
        for session in peers.values_mut() {
            session.attach_video_track(&self.factory, &source, preset)?;
            // If peer already negotiated, emit a renegotiation offer.
            if session.connection_state() != libwebrtc::peer_connection::PeerConnectionState::New {
                let sig = session.create_offer(auth.as_ref(), false).await?;
                let _ = self.outbound_signal_tx.send(sig);
            }
        }

        Ok(source)
    }

    /// Injects a captured video frame into the active screen `NativeVideoSource`.
    pub fn push_video_frame<T: AsRef<dyn libwebrtc::video_frame::VideoBuffer>>(
        &self,
        frame: &VideoFrame<T>,
    ) -> bool {
        let source = self.runtime.read().ok().and_then(|r| r.video_source.clone());
        match source {
            Some(src) => src.capture_frame(frame),
            None => false,
        }
    }

    /// Stops screen video capture and detaches the video sender from connected peers.
    pub async fn stop_screen_video(&self) -> Result<(), LlError> {
        if let Ok(mut rt) = self.runtime.write() {
            rt.video_source = None;
        }
        let mut peers = self.peers.lock().await;
        for session in peers.values_mut() {
            session.detach_video_track()?;
        }
        Ok(())
    }

    /// Handles a remote SDP offer/answer with mandatory `dtlsProof` verification when auth is set.
    /// Automatically forwards generated Answer to `outbound_signal_tx` and also returns it.
    pub async fn handle_remote_sdp(
        &self,
        from_peer_id: &PeerId,
        media_epoch: MediaEpoch,
        sdp_type: &str,
        sdp: &str,
        dtls_proof: Option<&str>,
    ) -> Result<Option<OutboundSignal>, LlError> {
        let auth = self.runtime.read().ok().and_then(|r| r.auth.clone());
        let mut peers = self.peers.lock().await;
        let session = peers.get_mut(from_peer_id).ok_or_else(|| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                format!("unknown peer for remote SDP: {from_peer_id}"),
            )
        })?;

        let answer = session
            .handle_remote_sdp(
                from_peer_id,
                media_epoch,
                sdp_type,
                sdp,
                dtls_proof,
                auth.as_ref(),
            )
            .await?;

        if let Some(ref sig) = answer {
            let _ = self.outbound_signal_tx.send(sig.clone());
        }
        Ok(answer)
    }

    /// Adds (or queues until remote description is set) a remote ICE candidate for `from_peer_id`.
    pub async fn add_remote_ice_candidate(
        &self,
        from_peer_id: &PeerId,
        candidate: IceCandidatePayload,
    ) -> Result<(), LlError> {
        let mut peers = self.peers.lock().await;
        let session = peers.get_mut(from_peer_id).ok_or_else(|| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                format!("unknown peer for ICE candidate: {from_peer_id}"),
            )
        })?;
        session.add_remote_ice_candidate(candidate).await
    }

    /// Returns whether a named SCTP DataChannel (`chat`, `ctrl-reliable`, `ctrl-realtime`, `file`)
    /// is currently open for `peer_id`.
    pub async fn is_data_channel_open(&self, peer_id: &PeerId, label: &str) -> bool {
        let peers = self.peers.lock().await;
        peers
            .get(peer_id)
            .map(|s| s.data_channel_open(label))
            .unwrap_or(false)
    }

    /// Runs garbage collection on incomplete chat image reassemblies older than 30s.
    pub fn gc_chat_assemblies(&self, now_ms: u64) -> Vec<(PeerId, String)> {
        self.chat_session
            .lock()
            .map(|mut s| s.reassembler.gc_expired(now_ms))
            .unwrap_or_default()
    }

    /// Returns the list of peers that failed/timed out acking `msg_id`.
    pub fn chat_failed_peers(&self, msg_id: &str) -> Vec<PeerId> {
        self.chat_session
            .lock()
            .map(|s| s.delivery.failed_peers(msg_id))
            .unwrap_or_default()
    }

    /// Returns total keyframe requests issued via `request_keyframe()`.
    pub fn keyframe_request_count(&self) -> u64 {
        self.keyframe_requests.load(Ordering::Acquire)
    }
}

#[async_trait]
impl MediaEnginePort for MediaEngine {
    fn set_encoded_video_callback(&self, cb: Option<EncodedVideoCallback>) {
        self.video_tap.set_callback(cb);
    }

    async fn connect_peer(&self, peer_id: &PeerId, polite: bool) -> Result<(), LlError> {
        let rtc_config = self.build_rtc_config();
        let (auth, share_preset, video_source) = {
            let rt = self.runtime.read().expect("runtime rwlock poisoned");
            (rt.auth.clone(), rt.share_preset, rt.video_source.clone())
        };

        let mut peers = self.peers.lock().await;
        if !peers.contains_key(peer_id) && peers.len() >= MAX_REMOTE_PEERS {
            return Err(LlError::new(ErrorCode::RoomFull));
        }

        // Cleanly close previous session if reconnecting same peer_id.
        let next_epoch = if let Some(prev) = peers.remove(peer_id) {
            prev.close();
            prev.media_epoch.saturating_add(1)
        } else {
            1
        };

        let mut session = PeerSession::new(
            &self.factory,
            PeerSessionParams {
                rtc_config,
                peer_id: peer_id.clone(),
                polite,
                media_epoch: next_epoch,
                chat_session: Arc::clone(&self.chat_session),
                outbound_signal_tx: self.outbound_signal_tx.clone(),
                inbound_event_tx: self.inbound_event_tx.clone(),
            },
        )?;

        if let Some(src) = &video_source {
            session.attach_video_track(&self.factory, src, share_preset)?;
        }

        // Impolite peer (`self_id < remote_id`) initiates the Offer per § 5.1.
        if !polite {
            let offer_sig = session.create_offer(auth.as_ref(), false).await?;
            let _ = self.outbound_signal_tx.send(offer_sig);
        }

        peers.insert(peer_id.clone(), session);
        Ok(())
    }

    async fn disconnect_peer(&self, peer_id: &PeerId) -> Result<(), LlError> {
        let mut peers = self.peers.lock().await;
        if let Some(session) = peers.remove(peer_id) {
            session.close();
        }
        if let Ok(mut chat) = self.chat_session.lock() {
            chat.remove_peer(peer_id);
        }
        Ok(())
    }

    async fn set_share_preset(&self, preset: QualityPresetId) -> Result<(), LlError> {
        let source_res = {
            let mut rt = self.runtime.write().expect("runtime rwlock poisoned");
            rt.share_preset = preset;
            rt.video_source.as_ref().map(|s| s.video_resolution())
        };
        let peers = self.peers.lock().await;
        for session in peers.values() {
            session.apply_video_preset(preset, source_res.clone())?;
        }
        Ok(())
    }

    async fn set_viewer_preset(
        &self,
        viewer_peer_id: &PeerId,
        max_preset: QualityPresetId,
    ) -> Result<(), LlError> {
        let (share_preset, source_res) = {
            let rt = self.runtime.read().expect("runtime rwlock poisoned");
            (
                rt.share_preset,
                rt.video_source.as_ref().map(|s| s.video_resolution()),
            )
        };
        let mut peers = self.peers.lock().await;
        let session = peers.get_mut(viewer_peer_id).ok_or_else(|| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                format!("unknown viewer peer: {viewer_peer_id}"),
            )
        })?;
        session.set_viewer_max_preset(max_preset, share_preset, source_res)
    }

    async fn request_keyframe(&self) -> Result<(), LlError> {
        let count = self.keyframe_requests.fetch_add(1, Ordering::AcqRel) + 1;
        debug!(count, "keyframe requested");
        self.video_tap.reset_stream_config();

        // Re-apply sender parameters if sharing locally to nudge encoder reconfiguration.
        let (share_preset, source_res) = {
            let rt = self.runtime.read().expect("runtime rwlock poisoned");
            (
                rt.share_preset,
                rt.video_source.as_ref().map(|s| s.video_resolution()),
            )
        };
        let peers = self.peers.lock().await;
        for session in peers.values() {
            let _ = session.apply_video_preset(share_preset, source_res.clone());
        }
        Ok(())
    }

    async fn send_chat_text(
        &self,
        peer_ids: &[PeerId],
        msg_id: &str,
        text: &str,
    ) -> Result<(), LlError> {
        let now = now_unix_ms();
        let json = encode_text_message(msg_id, now, text)?;
        if let Ok(mut chat) = self.chat_session.lock() {
            chat.delivery.register(msg_id, peer_ids, now);
        }

        let peers = self.peers.lock().await;
        let mut last_err = None;
        for peer_id in peer_ids {
            let res = match peers.get(peer_id) {
                Some(session) => session.send_chat_json(&json),
                None => Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    format!("peer not connected: {peer_id}"),
                )),
            };
            if let Err(err) = res {
                if let Ok(mut chat) = self.chat_session.lock() {
                    chat.delivery.mark_send_failed(msg_id, peer_id);
                }
                last_err = Some(err);
            }
        }
        if let Some(err) = last_err {
            return Err(err);
        }
        Ok(())
    }

    async fn send_chat_image(
        &self,
        peer_ids: &[PeerId],
        msg_id: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<(), LlError> {
        let now = now_unix_ms();
        let transfer = prepare_image_transfer(msg_id, now, mime, 0, 0, bytes)?;
        if let Ok(mut chat) = self.chat_session.lock() {
            chat.delivery.register(msg_id, peer_ids, now);
        }

        let peers = self.peers.lock().await;
        let mut last_err = None;
        for peer_id in peer_ids {
            let Some(session) = peers.get(peer_id) else {
                if let Ok(mut chat) = self.chat_session.lock() {
                    chat.delivery.mark_send_failed(msg_id, peer_id);
                }
                last_err = Some(LlError::with_detail(
                    ErrorCode::InvalidState,
                    format!("peer not connected: {peer_id}"),
                ));
                continue;
            };

            if let Err(err) = session.send_chat_json(&transfer.meta_json) {
                if let Ok(mut chat) = self.chat_session.lock() {
                    chat.delivery.mark_send_failed(msg_id, peer_id);
                }
                last_err = Some(err);
                continue;
            }

            let mut chunk_failed = None;
            for chunk in &transfer.chunks {
                if let Err(err) = session.send_chat_binary_chunk(chunk).await {
                    chunk_failed = Some(err);
                    break;
                }
            }
            if let Some(err) = chunk_failed {
                if let Ok(mut chat) = self.chat_session.lock() {
                    chat.delivery.mark_send_failed(msg_id, peer_id);
                }
                last_err = Some(err);
            }
        }

        if let Some(err) = last_err {
            return Err(err);
        }
        Ok(())
    }

    async fn send_ctrl_reliable(
        &self,
        peer_id: &PeerId,
        msg: &CtrlReliableMsg,
    ) -> Result<(), LlError> {
        let peers = self.peers.lock().await;
        let session = peers.get(peer_id).ok_or_else(|| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                format!("peer not connected: {peer_id}"),
            )
        })?;
        session.send_ctrl_reliable(msg)
    }

    async fn send_ctrl_realtime(
        &self,
        peer_id: &PeerId,
        pkt: &CtrlRealtimePacket,
    ) -> Result<(), LlError> {
        let peers = self.peers.lock().await;
        let session = peers.get(peer_id).ok_or_else(|| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                format!("peer not connected: {peer_id}"),
            )
        })?;
        session.send_ctrl_realtime(pkt)
    }

    async fn collect_stats(&self) -> Option<MediaStatsSummary> {
        let preset = self
            .runtime
            .read()
            .map(|r| r.share_preset)
            .unwrap_or_default();
        let peers = self.peers.lock().await;
        let mut best: Option<MediaStatsSummary> = None;
        for session in peers.values() {
            if let Some(summary) = session.collect_stats(preset).await {
                let replace = match &best {
                    None => true,
                    Some(prev) => {
                        summary.width * summary.height > prev.width * prev.height
                            || (summary.bitrate_kbps > prev.bitrate_kbps)
                    }
                };
                if replace {
                    best = Some(summary);
                }
            }
        }
        best
    }

    async fn shutdown_all(&self) {
        self.video_tap.set_callback(None);
        if let Ok(mut rt) = self.runtime.write() {
            rt.video_source = None;
        }
        let mut peers = self.peers.lock().await;
        for (_, session) in peers.drain() {
            session.close();
        }
        if let Ok(mut chat) = self.chat_session.lock() {
            chat.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use libwebrtc::video_frame::{I420Buffer, VideoRotation};
    use ll_proto::{
        CtrlRealtimePayload, VideoFramePacket, VIDEO_CODEC_H264_ANNEXB, VIDEO_FLAG_CONFIG_RESET,
        VIDEO_FLAG_KEYFRAME,
    };

    use crate::chat_dc::new_msg_id_v7;
    use crate::video::{is_polite_peer, list_h264_nal_types, parse_h264_sps_codec_string};

    fn make_auth(room_key: &str, peer_id: &str) -> RoomMediaAuth {
        let derived = ll_crypto::derive_room_keys(room_key).expect("derive room keys");
        RoomMediaAuth {
            room_id: derived.room_id,
            self_peer_id: peer_id.to_owned(),
            room_auth_key: Arc::new(derived.room_auth_key),
        }
    }

    /// Helper: bridges outbound signals (SDP + ICE) between two `MediaEngine` instances in loopback.
    fn spawn_signal_bridge(
        a: Arc<MediaEngine>,
        b: Arc<MediaEngine>,
        mut a_sig_rx: mpsc::UnboundedReceiver<OutboundSignal>,
        mut b_sig_rx: mpsc::UnboundedReceiver<OutboundSignal>,
        peer_a_id: String,
        peer_b_id: String,
    ) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
        let b_for_a = Arc::clone(&b);
        let from_a = peer_a_id.clone();
        let h_a2b = tokio::spawn(async move {
            while let Some(sig) = a_sig_rx.recv().await {
                match sig {
                    OutboundSignal::Sdp {
                        media_epoch,
                        sdp_type,
                        sdp,
                        dtls_proof,
                        ..
                    } => {
                        let _ = b_for_a
                            .handle_remote_sdp(
                                &from_a,
                                media_epoch,
                                &sdp_type,
                                &sdp,
                                dtls_proof.as_deref(),
                            )
                            .await;
                    }
                    OutboundSignal::IceCandidate { candidate, .. } => {
                        let _ = b_for_a.add_remote_ice_candidate(&from_a, candidate).await;
                    }
                }
            }
        });

        let a_for_b = Arc::clone(&a);
        let from_b = peer_b_id;
        let h_b2a = tokio::spawn(async move {
            while let Some(sig) = b_sig_rx.recv().await {
                match sig {
                    OutboundSignal::Sdp {
                        media_epoch,
                        sdp_type,
                        sdp,
                        dtls_proof,
                        ..
                    } => {
                        let _ = a_for_b
                            .handle_remote_sdp(
                                &from_b,
                                media_epoch,
                                &sdp_type,
                                &sdp,
                                dtls_proof.as_deref(),
                            )
                            .await;
                    }
                    OutboundSignal::IceCandidate { candidate, .. } => {
                        let _ = a_for_b.add_remote_ice_candidate(&from_b, candidate).await;
                    }
                }
            }
        });

        (h_a2b, h_b2a)
    }

    #[tokio::test]
    async fn peer_dtls_proof_rejects_tampered_and_accepts_valid() {
        let auth_a = make_auth("TestRoomKey#2026", "peer_a");
        let auth_b = make_auth("TestRoomKey#2026", "peer_b");

        let engine_a = Arc::new(MediaEngine::new(MediaEngineConfig {
            auth: Some(auth_a),
            ..Default::default()
        }));
        let engine_b = Arc::new(MediaEngine::new(MediaEngineConfig {
            auth: Some(auth_b),
            ..Default::default()
        }));

        let mut a_sig_rx = engine_a.take_outbound_signals().unwrap();
        let _b_sig_rx = engine_b.take_outbound_signals().unwrap();

        let peer_a = "peer_a".to_owned();
        let peer_b = "peer_b".to_owned();
        assert!(!is_polite_peer(&peer_a, &peer_b));
        assert!(is_polite_peer(&peer_b, &peer_a));

        engine_b.connect_peer(&peer_a, true).await.expect("B polite");
        engine_a
            .connect_peer(&peer_b, false)
            .await
            .expect("A impolite offerer");

        // Grab A's offer
        let offer = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match a_sig_rx.recv().await {
                    Some(sig @ OutboundSignal::Sdp { .. }) => break sig,
                    Some(OutboundSignal::IceCandidate { .. }) => continue,
                    None => panic!("outbound signal channel closed"),
                }
            }
        })
        .await
        .expect("offer timeout");

        let OutboundSignal::Sdp {
            media_epoch,
            sdp_type,
            sdp,
            dtls_proof,
            ..
        } = offer
        else {
            unreachable!()
        };
        let valid_proof = dtls_proof.expect("offer must carry dtlsProof");

        // 1. Missing dtlsProof rejected with LL_E_PEER_DTLS_AUTH_FAIL
        let err_missing = engine_b
            .handle_remote_sdp(&peer_a, media_epoch, &sdp_type, &sdp, None)
            .await
            .unwrap_err();
        assert_eq!(err_missing.code, ErrorCode::PeerDtlsAuthFail);

        // 2. Tampered dtlsProof rejected with LL_E_PEER_DTLS_AUTH_FAIL
        let tampered_proof = format!("ff{}", &valid_proof[2..]);
        let err_tampered = engine_b
            .handle_remote_sdp(&peer_a, media_epoch, &sdp_type, &sdp, Some(&tampered_proof))
            .await
            .unwrap_err();
        assert_eq!(err_tampered.code, ErrorCode::PeerDtlsAuthFail);

        // 3. Valid dtlsProof accepted and produces signed Answer
        let answer = engine_b
            .handle_remote_sdp(&peer_a, media_epoch, &sdp_type, &sdp, Some(&valid_proof))
            .await
            .expect("valid dtlsProof must succeed")
            .expect("offer must produce answer");

        let OutboundSignal::Sdp {
            sdp_type: ans_type,
            sdp: ans_sdp,
            dtls_proof: ans_proof,
            ..
        } = answer
        else {
            panic!("expected SDP answer");
        };
        assert_eq!(ans_type, "answer");
        assert!(ans_proof.is_some());

        engine_a
            .handle_remote_sdp(&peer_b, media_epoch, &ans_type, &ans_sdp, ans_proof.as_deref())
            .await
            .expect("A accepts B's signed answer");

        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
    }

    #[tokio::test]
    async fn loopback_sctp_chat_text_image_and_ctrl_delivery() {
        let auth_a = make_auth("ChatLoopbackKey99", "peer_a");
        let auth_b = make_auth("ChatLoopbackKey99", "peer_b");

        let engine_a = Arc::new(MediaEngine::new(MediaEngineConfig {
            auth: Some(auth_a),
            ..Default::default()
        }));
        let engine_b = Arc::new(MediaEngine::new(MediaEngineConfig {
            auth: Some(auth_b),
            ..Default::default()
        }));

        let a_sig_rx = engine_a.take_outbound_signals().unwrap();
        let b_sig_rx = engine_b.take_outbound_signals().unwrap();
        let mut a_evt_rx = engine_a.take_inbound_events().unwrap();
        let mut b_evt_rx = engine_b.take_inbound_events().unwrap();

        let peer_a = "peer_a".to_owned();
        let peer_b = "peer_b".to_owned();

        // Connect B (polite) and A (impolite offerer)
        engine_b.connect_peer(&peer_a, true).await.unwrap();
        engine_a.connect_peer(&peer_b, false).await.unwrap();

        let (h1, h2) = spawn_signal_bridge(
            Arc::clone(&engine_a),
            Arc::clone(&engine_b),
            a_sig_rx,
            b_sig_rx,
            peer_a.clone(),
            peer_b.clone(),
        );

        // Wait until chat & ctrl channels are open on both sides
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if engine_a.is_data_channel_open(&peer_b, "chat").await
                    && engine_b.is_data_channel_open(&peer_a, "chat").await
                    && engine_a.is_data_channel_open(&peer_b, "ctrl-realtime").await
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("SCTP DataChannels did not open in time");

        // 1. Send chat text A -> B and verify B receives text + A receives automatic ack
        let text_id = new_msg_id_v7();
        engine_a
            .send_chat_text(std::slice::from_ref(&peer_b), &text_id, "你好 LightLive-Next!")
            .await
            .expect("send chat text");

        let got_text = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = b_evt_rx.recv().await {
                if let InboundMediaEvent::ChatText {
                    peer_id,
                    msg_id,
                    body,
                    ..
                } = ev
                {
                    return (peer_id, msg_id, body);
                }
            }
            panic!("event stream closed");
        })
        .await
        .expect("chat text receive timeout");
        assert_eq!(got_text, (peer_a.clone(), text_id.clone(), "你好 LightLive-Next!".to_owned()));

        let got_ack = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = a_evt_rx.recv().await {
                if let InboundMediaEvent::ChatAck {
                    peer_id,
                    msg_id,
                    ok,
                } = ev
                {
                    if msg_id == text_id {
                        return (peer_id, ok);
                    }
                }
            }
            panic!("ack stream closed");
        })
        .await
        .expect("chat ack receive timeout");
        assert_eq!(got_ack, (peer_b.clone(), true));

        // 2. Send multi-chunk image (128 KiB = 8 chunks) A -> B and verify exact SHA-256 + ack
        let img_id = new_msg_id_v7();
        let img_bytes: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
        engine_a
            .send_chat_image(std::slice::from_ref(&peer_b), &img_id, "image/png", &img_bytes)
            .await
            .expect("send chat image");

        let got_img = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(ev) = b_evt_rx.recv().await {
                if let InboundMediaEvent::ChatImage(img) = ev {
                    return img;
                }
            }
            panic!("event stream closed");
        })
        .await
        .expect("chat image receive timeout");
        assert_eq!(got_img.msg_id, img_id);
        assert_eq!(got_img.mime, "image/png");
        assert_eq!(got_img.bytes, img_bytes);

        let got_img_ack = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = a_evt_rx.recv().await {
                if let InboundMediaEvent::ChatAck { msg_id, ok, .. } = ev {
                    if msg_id == img_id {
                        return ok;
                    }
                }
            }
            panic!("ack stream closed");
        })
        .await
        .expect("chat image ack timeout");
        assert!(got_img_ack);

        // 3. Verify ctrl-reliable JSON delivery
        let rel_msg = CtrlReliableMsg::ViewerQualityPref {
            share_epoch: 2,
            max_preset_id: QualityPresetId::Saver720p30,
        };
        engine_a
            .send_ctrl_reliable(&peer_b, &rel_msg)
            .await
            .expect("send ctrl-reliable");

        let got_rel = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = b_evt_rx.recv().await {
                if let InboundMediaEvent::CtrlReliable { msg, .. } = ev {
                    return msg;
                }
            }
            panic!("event stream closed");
        })
        .await
        .expect("ctrl-reliable receive timeout");
        assert_eq!(got_rel, rel_msg);

        // 4. Verify ctrl-realtime binary packet delivery
        let rt_pkt = CtrlRealtimePacket {
            flags: 0,
            control_epoch: 3,
            seq: 42,
            payload: CtrlRealtimePayload::AbsMove {
                x_u16: 12345,
                y_u16: 54321,
            },
        };
        engine_a
            .send_ctrl_realtime(&peer_b, &rt_pkt)
            .await
            .expect("send ctrl-realtime");

        let got_rt = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = b_evt_rx.recv().await {
                if let InboundMediaEvent::CtrlRealtime { packet, .. } = ev {
                    return packet;
                }
            }
            panic!("event stream closed");
        })
        .await
        .expect("ctrl-realtime receive timeout");
        assert_eq!(got_rt, rt_pkt);

        h1.abort();
        h2.abort();
        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
    }

    #[tokio::test]
    async fn engine_enforces_max_two_remote_peers_and_preset_updates() {
        let engine = MediaEngine::default();
        engine.connect_peer(&"peer_1".to_owned(), true).await.unwrap();
        engine.connect_peer(&"peer_2".to_owned(), true).await.unwrap();

        // 3rd remote peer (4th room member) must fail with LL_E_ROOM_FULL
        let err = engine
            .connect_peer(&"peer_3".to_owned(), true)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RoomFull);

        // Preset & viewer preset updates work smoothly
        engine
            .set_share_preset(QualityPresetId::Ultra4k60)
            .await
            .expect("set_share_preset");
        engine
            .set_viewer_preset(&"peer_1".to_owned(), QualityPresetId::Saver720p30)
            .await
            .expect("set_viewer_preset");
        engine.request_keyframe().await.expect("request_keyframe");
        assert_eq!(engine.keyframe_request_count(), 1);

        // Disconnecting frees a slot
        engine.disconnect_peer(&"peer_2".to_owned()).await.unwrap();
        engine.connect_peer(&"peer_3".to_owned(), true).await.unwrap();

        engine.shutdown_all().await;
    }

    #[tokio::test]
    async fn loopback_h264_annexb_video_frame_packet_emitted() {
        let auth_a = make_auth("VideoTapRoomKey7", "peer_a");
        let auth_b = make_auth("VideoTapRoomKey7", "peer_b");

        let engine_a = Arc::new(MediaEngine::new(MediaEngineConfig {
            auth: Some(auth_a),
            share_preset: QualityPresetId::Game720p60,
            ..Default::default()
        }));
        let engine_b = Arc::new(MediaEngine::new(MediaEngineConfig {
            auth: Some(auth_b),
            ..Default::default()
        }));

        engine_b.set_share_epoch(11);

        let captured = Arc::new(StdMutex::new(Vec::<VideoFramePacket>::new()));
        let cap_cb = Arc::clone(&captured);
        engine_b.set_encoded_video_callback(Some(Arc::new(move |pkt| {
            if let Ok(mut guard) = cap_cb.lock() {
                if guard.len() < 16 {
                    guard.push(pkt);
                }
            }
        })));

        let a_sig_rx = engine_a.take_outbound_signals().unwrap();
        let b_sig_rx = engine_b.take_outbound_signals().unwrap();

        let peer_a = "peer_a".to_owned();
        let peer_b = "peer_b".to_owned();

        // Start screen video BEFORE connect so initial SDP includes H.264 video track
        let width = 640u32;
        let height = 360u32;
        let _source = engine_a
            .start_screen_video(width, height, QualityPresetId::Game720p60)
            .await
            .expect("start_screen_video");

        engine_b.connect_peer(&peer_a, true).await.unwrap();
        engine_a.connect_peer(&peer_b, false).await.unwrap();

        let (h1, h2) = spawn_signal_bridge(
            Arc::clone(&engine_a),
            Arc::clone(&engine_b),
            a_sig_rx,
            b_sig_rx,
            peer_a,
            peer_b,
        );

        // Pump synthetic I420 frames through MediaEngine::push_video_frame
        let mut i420 = I420Buffer::new(width, height);
        let (y, u, v) = i420.data_mut();
        y.fill(140);
        u.fill(100);
        v.fill(160);

        let mut got_kf = None;
        for step in 0..80u64 {
            let frame = VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: (step as i64 + 1) * 33_333,
                buffer: &i420,
                frame_metadata: None,
            };
            engine_a.push_video_frame(&frame);
            tokio::time::sleep(Duration::from_millis(50)).await;

            if let Ok(guard) = captured.lock() {
                if let Some(kf) = guard.iter().find(|p| {
                    p.codec == VIDEO_CODEC_H264_ANNEXB && (p.flags & VIDEO_FLAG_KEYFRAME) != 0
                }) {
                    got_kf = Some(kf.clone());
                    break;
                }
            }
        }

        let kf = got_kf.expect("did not receive H.264 Annex-B VideoFramePacket on EncodedVideoCallback");
        assert_eq!(kf.codec, VIDEO_CODEC_H264_ANNEXB);
        assert_eq!(kf.share_epoch, 11);
        assert_ne!(kf.flags & VIDEO_FLAG_KEYFRAME, 0);
        assert_ne!(kf.flags & VIDEO_FLAG_CONFIG_RESET, 0);

        let nals = list_h264_nal_types(&kf.payload);
        assert!(nals.contains(&7), "Missing SPS NAL (7): {nals:?}");
        assert!(nals.contains(&8), "Missing PPS NAL (8): {nals:?}");
        assert!(nals.contains(&5), "Missing IDR NAL (5): {nals:?}");

        let codec_str = parse_h264_sps_codec_string(&kf.payload)
            .expect("H.264 keyframe must contain inline SPS");
        assert!(codec_str.starts_with("avc1."), "unexpected codec_str: {codec_str}");

        // Verify 24B wire header roundtrip
        let wire = kf.encode();
        assert_eq!(VideoFramePacket::decode(&wire), Some(kf));

        // Verify collect_stats works on active connection
        let stats = engine_a.collect_stats().await;
        assert!(stats.is_some(), "expected MediaStatsSummary from active connection");

        h1.abort();
        h2.abort();
        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
    }
}
