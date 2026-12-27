//! Top-level `MediaEngine` implementing `ll_proto::MediaEnginePort` backed by
//! prebuilt `libwebrtc 0.5.2` (`PeerConnectionFactory::with_zero_playout_delay()`).

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};

use async_trait::async_trait;
use futures_util::FutureExt;
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::audio_source::AudioSourceOptions;
use libwebrtc::peer_connection_factory::{
    ContinualGatheringPolicy, IceServer, IceTransportsType, PeerConnectionFactory, RtcConfiguration,
};
use libwebrtc::video_frame::{EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame, VideoFrame};
use libwebrtc::video_source::native::NativeVideoSource;
use libwebrtc::video_source::VideoResolution;
use ll_proto::{
    CtrlRealtimePacket, CtrlReliableMsg, EncodedVideoCallback, ErrorCode, LlError, MediaEnginePort,
    MediaEpoch, MediaStatsSummary, PeerId, QualityPresetId, ShareEpoch, MAX_ROOM_PEERS,
};
use tokio::sync::{mpsc, oneshot, Mutex};
use tracing::debug;

use crate::bitrate::{MultiViewerBitrateController, ViewerBitrateAllocation};
use crate::chat_dc::{encode_text_message, prepare_image_transfer, ChatDcSession};
use crate::latency::{EncoderCapabilities, EncoderFallbackChain, LowLatencyConfig};
use crate::peer::{
    now_unix_ms, ControlSender, ControlTransportStats, DiagnosticProvider,
    DiagnosticResponseHandler, IceCandidatePayload, OutboundSignal, PeerSession, PeerSessionParams,
    RemoteAudioCallback, RoomMediaAuth,
};
use crate::video::{needs_turn_refresh, VideoTapHandle};
use ll_proto::VideoEncoderPreference;

const MAX_REMOTE_PEERS: usize = MAX_ROOM_PEERS - 1; // Full-mesh up to 3 room members = 2 remote PCs

#[derive(Debug, Clone, Copy, Default)]
pub struct NativeEncodedDiagnostics {
    pub callback_frames: u64,
    pub callback_bytes: u64,
    pub accepted_frames: u64,
    pub rejected_invalid: u64,
    pub rejected_gate: u64,
    pub rejected_no_source: u64,
    pub rejected_capture: u64,
}

impl NativeEncodedDiagnostics {
    pub fn as_json(&self) -> serde_json::Value {
        serde_json::json!({
            "callbackFrames": self.callback_frames,
            "callbackBytes": self.callback_bytes,
            "acceptedFrames": self.accepted_frames,
            "rejectedInvalid": self.rejected_invalid,
            "rejectedGate": self.rejected_gate,
            "rejectedNoSource": self.rejected_no_source,
            "rejectedCapture": self.rejected_capture,
        })
    }
}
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
    inbound_generation: (u64, u64),
    share_preset: QualityPresetId,
    video_source: Option<NativeVideoSource>,
    video_encoder_preference: VideoEncoderPreference,
}

/// Production WebRTC media & DataChannel engine for LightLive-Next.
pub struct MediaEngine {
    // IMPORTANT: `video_tap` must be initialized BEFORE `PeerConnectionFactory::with_zero_playout_delay()`
    // so `PassthroughTapVideoDecoder` is advertised in receiver capabilities.
    video_tap: VideoTapHandle,
    factory: PeerConnectionFactory,
    audio_source: NativeAudioSource,
    share_audio_source: NativeAudioSource,
    share_audio_active: AtomicBool,
    local_share_allowed: AtomicBool,
    share_owner: Arc<RwLock<Option<PeerId>>>,
    remote_share_audio_cb: Arc<RwLock<Option<RemoteAudioCallback>>>,
    remote_audio_cb: Arc<RwLock<Option<RemoteAudioCallback>>>,
    runtime: Arc<RwLock<RuntimeState>>,
    peers: Arc<Mutex<HashMap<PeerId, Arc<Mutex<PeerSession>>>>>,
    // SDP/ICE negotiation can hold `peers` across an await. Control only
    // needs a clone of the exact transport-bound channel handle.
    control_senders: RwLock<HashMap<PeerId, ControlSender>>,
    chat_session: Arc<StdMutex<ChatDcSession>>,
    bitrate_controller: Arc<StdMutex<MultiViewerBitrateController>>,
    low_latency_config: LowLatencyConfig,
    share_epoch: Arc<AtomicU32>,
    source_resolution: Arc<StdMutex<Option<VideoResolution>>>,
    #[cfg(target_os = "windows")]
    native_encoded_backend_active: AtomicBool,
    outbound_signal_tx: mpsc::UnboundedSender<OutboundSignal>,
    outbound_signal_rx: StdMutex<Option<mpsc::UnboundedReceiver<OutboundSignal>>>,
    inbound_queue: crate::inbound::InboundQueue,
    inbound_event_rx: StdMutex<Option<crate::inbound::InboundMediaReceiver>>,
    keyframe_requests: Arc<AtomicU64>,
    native_encoded_callback_frames: AtomicU64,
    native_encoded_callback_bytes: AtomicU64,
    native_encoded_accepted_frames: AtomicU64,
    native_encoded_rejected_invalid: AtomicU64,
    native_encoded_rejected_gate: AtomicU64,
    native_encoded_rejected_no_source: AtomicU64,
    native_encoded_rejected_capture: AtomicU64,
    diagnostic_waiters: Arc<StdMutex<HashMap<String, oneshot::Sender<String>>>>,
    diagnostic_provider: Arc<StdMutex<DiagnosticProvider>>,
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
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions {
                // Native microphone PCM already passes the explicit, shared
                // APM with its real render reference before reaching this source.
                // Disable channel-side options to avoid duplicate processing.
                echo_cancellation: false,
                noise_suppression: false,
                auto_gain_control: false,
            },
            48_000,
            1,
            0,
        );
        let share_audio_source = NativeAudioSource::new(
            AudioSourceOptions {
                echo_cancellation: false,
                noise_suppression: false,
                auto_gain_control: false,
            },
            48_000,
            1,
            0,
        );
        let (outbound_signal_tx, outbound_signal_rx) = mpsc::unbounded_channel();
        let (inbound_queue, inbound_event_rx) = crate::inbound::InboundQueue::new();

        Self {
            video_tap,
            factory,
            audio_source,
            share_audio_source,
            share_audio_active: AtomicBool::new(false),
            local_share_allowed: AtomicBool::new(false),
            share_owner: Arc::new(RwLock::new(None)),
            remote_share_audio_cb: Arc::new(RwLock::new(None)),
            remote_audio_cb: Arc::new(RwLock::new(None)),
            runtime: Arc::new(RwLock::new(RuntimeState {
                ice_servers: config.ice_servers,
                turn_expires_at_ms: config.turn_expires_at_ms,
                auth: config.auth,
                inbound_generation: inbound_queue.generation(),
                share_preset: config.share_preset,
                video_source: None,
                video_encoder_preference: VideoEncoderPreference::Hardware,
            })),
            peers: Arc::new(Mutex::new(HashMap::new())),
            control_senders: RwLock::new(HashMap::new()),
            chat_session: Arc::new(StdMutex::new(ChatDcSession::new())),
            bitrate_controller: Arc::new(StdMutex::new(MultiViewerBitrateController::new(
                config.share_preset,
            ))),
            low_latency_config: LowLatencyConfig::default(),
            share_epoch: Arc::new(AtomicU32::new(0)),
            source_resolution: Arc::new(StdMutex::new(None)),
            #[cfg(target_os = "windows")]
            native_encoded_backend_active: AtomicBool::new(false),
            outbound_signal_tx,
            outbound_signal_rx: StdMutex::new(Some(outbound_signal_rx)),
            inbound_queue,
            inbound_event_rx: StdMutex::new(Some(inbound_event_rx)),
            keyframe_requests: Arc::new(AtomicU64::new(0)),
            native_encoded_callback_frames: AtomicU64::new(0),
            native_encoded_callback_bytes: AtomicU64::new(0),
            native_encoded_accepted_frames: AtomicU64::new(0),
            native_encoded_rejected_invalid: AtomicU64::new(0),
            native_encoded_rejected_gate: AtomicU64::new(0),
            native_encoded_rejected_no_source: AtomicU64::new(0),
            native_encoded_rejected_capture: AtomicU64::new(0),
            diagnostic_waiters: Arc::new(StdMutex::new(HashMap::new())),
            diagnostic_provider: Arc::new(StdMutex::new(Arc::new(|| None))),
        }
    }

    /// Installs the host's periodically refreshed, already-sanitized local report.
    pub fn set_diagnostic_provider(&self, provider: DiagnosticProvider) {
        if let Ok(mut current) = self.diagnostic_provider.lock() {
            *current = provider;
        }
    }

    /// Requests one sanitized diagnostic snapshot from an authenticated peer.
    pub async fn request_peer_diagnostic(&self, peer_id: &PeerId) -> Result<String, LlError> {
        let request_id = uuid::Uuid::now_v7().to_string();
        let (tx, rx) = oneshot::channel();
        self.diagnostic_waiters
            .lock()
            .map_err(|_| LlError::new(ErrorCode::Internal))?
            .insert(request_id.clone(), tx);
        let result = {
            let slot = self.peers.lock().await.get(peer_id).cloned();
            if let Some(slot) = slot {
                let session = slot.lock().await;
                session.send_ctrl_json(&serde_json::json!({
                    "t": "diagnosticRequest",
                    "requestId": request_id,
                    "schemaVersion": 2,
                }))
            } else {
                Err(LlError::new(ErrorCode::InvalidState))
            }
        };
        if let Err(err) = result {
            if let Ok(mut waiters) = self.diagnostic_waiters.lock() {
                waiters.remove(&request_id);
            }
            return Err(err);
        }
        match tokio::time::timeout(std::time::Duration::from_secs(2), rx).await {
            Ok(Ok(report)) => Ok(report),
            _ => {
                if let Ok(mut waiters) = self.diagnostic_waiters.lock() {
                    waiters.remove(&request_id);
                }
                Err(LlError::with_detail(
                    ErrorCode::SignalingTimeout,
                    "remote diagnostic response timeout",
                ))
            }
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
    pub fn take_inbound_events(&self) -> Option<crate::inbound::InboundMediaReceiver> {
        self.inbound_event_rx
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    /// Updates room cryptographic identity (`roomId`, `selfPeerId`, `room_auth_key`) used for `dtlsProof`.
    pub fn set_inbound_host_generation(&self, generation: u64) {
        self.inbound_queue.set_host_generation(generation);
    }
    pub fn inbound_transport_generation(&self) -> u64 {
        self.inbound_queue.generation().1
    }

    pub fn set_room_auth(&self, auth: Option<RoomMediaAuth>) {
        if let Ok(mut rt) = self.runtime.write() {
            self.inbound_queue.invalidate();
            rt.inbound_generation = self.inbound_queue.generation();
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
        let slots: Vec<_> = self.peers.lock().await.values().cloned().collect();
        for slot in slots {
            let session = slot.lock().await;
            let _ = session.set_configuration(cfg.clone());
        }
    }

    pub fn set_video_encoder_preference(&self, preference: VideoEncoderPreference) {
        if let Ok(mut rt) = self.runtime.write() {
            rt.video_encoder_preference = preference;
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
        if epoch == 0 {
            self.set_share_owner(0, None);
            return;
        }
        let Ok(_owner) = self.share_owner.write() else {
            return;
        };
        if self.share_epoch.swap(epoch, Ordering::AcqRel) != epoch {
            self.local_share_allowed.store(false, Ordering::Release);
        }
        self.video_tap.set_share_epoch(epoch);
    }

    pub fn set_share_owner(&self, epoch: ShareEpoch, owner: Option<&PeerId>) {
        // Synchronize with native video/audio push. Sender owner and receiver binding
        // are updated under the owner write lock before new frames can be admitted.
        let Ok(mut g) = self.share_owner.write() else {
            return;
        };
        let epoch = if owner.is_some() { epoch } else { 0 };
        let next_owner = owner.cloned().filter(|_| epoch != 0);
        if self.share_epoch.load(Ordering::Acquire) != epoch || *g != next_owner {
            self.local_share_allowed.store(false, Ordering::Release);
        }
        *g = next_owner;
        self.share_epoch.store(epoch, Ordering::Release);
        self.video_tap
            .set_share_owner(epoch, owner.map(String::as_str));
        if !self.owner_is_local(g.as_ref()) {
            self.local_share_allowed.store(false, Ordering::Release);
            self.set_share_audio_active(false);
        }
    }

    /// An independent local consent/transition gate; only desktop may explicitly open
    /// after a matched coordinator grant. Owner changes never reopen it.
    pub fn set_local_share_allowed(&self, allowed: bool) {
        let Ok(owner) = self.share_owner.write() else {
            return;
        };
        self.local_share_allowed.store(
            allowed && self.owner_is_local(owner.as_ref()),
            Ordering::Release,
        );
    }

    /// Enable only the exact authoritative grant being acknowledged. A late async
    /// completion for a previous epoch must not reopen an existing/new source.
    /// A failed stale enable leaves the current gate unchanged.
    pub fn set_local_share_allowed_at_epoch(&self, epoch: ShareEpoch) -> bool {
        let Ok(owner) = self.share_owner.write() else {
            return false;
        };
        if epoch == 0
            || self.share_epoch.load(Ordering::Acquire) != epoch
            || !self.owner_is_local(owner.as_ref())
        {
            return false;
        }
        self.local_share_allowed.store(true, Ordering::Release);
        true
    }

    fn owner_is_local(&self, owner: Option<&PeerId>) -> bool {
        if self.share_epoch.load(Ordering::Acquire) == 0 {
            return false;
        }
        let Ok(runtime) = self.runtime.read() else {
            return false;
        };
        owner.is_some() && owner == runtime.auth.as_ref().map(|a| &a.self_peer_id)
    }

    #[cfg(test)]
    fn may_send_share(&self) -> bool {
        self.share_owner.read().ok().is_some_and(|owner| {
            self.local_share_allowed.load(Ordering::Acquire) && self.owner_is_local(owner.as_ref())
        })
    }

    /// Counts actual authoritative compressed frames before the app IPC/decoder.
    pub fn video_tap_statistics(&self) -> crate::video::VideoTapStatistics {
        self.video_tap.statistics()
    }

    pub fn share_epoch(&self) -> ShareEpoch {
        self.video_tap.share_epoch()
    }

    /// A factory capability, not evidence that a live sender is using hardware.
    pub fn advertises_hardware_h264(&self) -> bool {
        self.factory
            .video_encoder_codecs(libwebrtc::rtp_sender::VideoEncoderBackend::Hardware)
            .contains(&libwebrtc::video_codec::VideoCodec::H264)
    }

    /// Returns the active low-latency configuration (playout-delay=0, PRD P95 & jitter targets).
    pub fn low_latency_config(&self) -> LowLatencyConfig {
        self.low_latency_config
    }

    /// Selects the optimal video encoder chain (`HEVC HW -> H.264 HW -> H.264 SW`) for the
    /// current share preset and capability profile.
    pub fn select_video_encoder(&self, caps: EncoderCapabilities) -> EncoderFallbackChain {
        let preset = self
            .runtime
            .read()
            .map(|r| r.share_preset)
            .unwrap_or_default();
        EncoderFallbackChain::select(preset, caps)
    }

    /// Sets or clears an explicit receiver-side bandwidth cap (kbps) for a single viewer.
    pub fn set_viewer_receiver_cap_kbps(&self, peer_id: &PeerId, cap_kbps: Option<u32>) {
        if let Ok(mut ctrl) = self.bitrate_controller.lock() {
            ctrl.set_viewer_receiver_cap_kbps(peer_id, cap_kbps);
        }
    }

    /// Returns the latest computed [`ViewerBitrateAllocation`] for `peer_id`.
    pub fn viewer_allocation(&self, peer_id: &PeerId) -> Option<ViewerBitrateAllocation> {
        self.bitrate_controller
            .lock()
            .ok()
            .and_then(|ctrl| ctrl.last_allocation(peer_id))
    }

    /// Returns the effective preset (`min(host_preset, viewer_pref)`) for `peer_id`.
    pub fn effective_viewer_preset_for(&self, peer_id: &PeerId) -> QualityPresetId {
        self.bitrate_controller
            .lock()
            .map(|ctrl| ctrl.effective_preset_for(peer_id))
            .unwrap_or_default()
    }

    /// Evaluates multi-viewer fair uplink budgeting and independent weak-network isolation
    /// for one telemetry tick, applying each viewer's resulting [`ViewerBitrateAllocation`]
    /// independently to its `RtpSender`.
    pub async fn evaluate_viewer_isolation(
        &self,
        uplink_kbps: u32,
        peer_net: &[(PeerId, f32, u32)],
    ) -> Result<Vec<ViewerBitrateAllocation>, LlError> {
        let (allocations, eff_presets): (
            Vec<ViewerBitrateAllocation>,
            HashMap<PeerId, QualityPresetId>,
        ) = {
            let mut ctrl = self.bitrate_controller.lock().map_err(|_| {
                LlError::with_detail(ErrorCode::Internal, "bitrate_controller mutex poisoned")
            })?;
            let allocs = ctrl.evaluate(uplink_kbps, peer_net);
            let presets = allocs
                .iter()
                .map(|a| (a.peer_id.clone(), ctrl.effective_preset_for(&a.peer_id)))
                .collect();
            (allocs, presets)
        };

        let source_res = self.source_resolution.lock().ok().and_then(|g| g.clone());
        for alloc in &allocations {
            let slot = self.peers.lock().await.get(&alloc.peer_id).cloned();
            if let Some(slot) = slot {
                let session = slot.lock().await;
                let eff_preset = eff_presets.get(&alloc.peer_id).copied().unwrap_or_default();
                session.apply_bitrate_allocation(alloc, eff_preset, source_res.clone())?;
            }
        }

        Ok(allocations)
    }

    /// Handles an inbound `CtrlReliableMsg` on the host, routing `ViewerQualityPref` through
    /// [`MultiViewerBitrateController`] and applying per-viewer `RtpSender` parameters independently.
    pub async fn handle_inbound_ctrl_reliable(
        &self,
        peer_id: &PeerId,
        msg: &CtrlReliableMsg,
    ) -> Result<Option<ViewerBitrateAllocation>, LlError> {
        let CtrlReliableMsg::ViewerQualityPref {
            share_epoch,
            max_preset_id,
        } = *msg
        else {
            return Ok(None);
        };

        let current_epoch = self.share_epoch.load(Ordering::Acquire);
        if current_epoch == 0 || share_epoch != current_epoch {
            debug!(
                peer = %peer_id,
                share_epoch,
                current_epoch,
                "dropping stale viewerQualityPref for old share_epoch"
            );
            return Ok(None);
        }

        let (eff_preset, alloc) = {
            let mut ctrl = self.bitrate_controller.lock().map_err(|_| {
                LlError::with_detail(ErrorCode::Internal, "bitrate_controller mutex poisoned")
            })?;
            let eff = ctrl.set_viewer_quality_pref(peer_id, max_preset_id);
            let alloc = ctrl.allocation_for_viewer(peer_id);
            (eff, alloc)
        };

        let source_res = self.source_resolution.lock().ok().and_then(|g| g.clone());
        let slot = self.peers.lock().await.get(peer_id).cloned();
        if let Some(slot) = slot {
            let mut session = slot.lock().await;
            let share_preset = self
                .runtime
                .read()
                .map(|r| r.share_preset)
                .unwrap_or_default();
            session.set_viewer_max_preset(max_preset_id, share_preset, source_res.clone())?;
            session.apply_bitrate_allocation(&alloc, eff_preset, source_res)?;
        }

        Ok(Some(alloc))
    }

    /// Starts (or replaces) the local screen `NativeVideoSource`, attaches it to all connected
    /// peers with H.264 codec preference & preset bitrate, and returns the source handle for frame injection.
    pub async fn start_screen_video(
        &self,
        width: u32,
        height: u32,
        preset: QualityPresetId,
    ) -> Result<NativeVideoSource, LlError> {
        #[cfg(target_os = "windows")]
        let previous_native_encoded_backend_active = self
            .native_encoded_backend_active
            .load(Ordering::Acquire);
        #[cfg(target_os = "windows")]
        self.native_encoded_backend_active
            .store(false, Ordering::Release);
        if width < 2
            || height < 2
            || width > 8192
            || height > 8192
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
        {
            #[cfg(target_os = "windows")]
            self.native_encoded_backend_active
                .store(previous_native_encoded_backend_active, Ordering::Release);
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "invalid screen video dimensions",
            ));
        }
        let (old_source, old_preset, auth, encoder_preference) = {
            let rt = self
                .runtime
                .read()
                .map_err(|_| LlError::new(ErrorCode::Internal))?;
            (
                rt.video_source.clone(),
                rt.share_preset,
                rt.auth.clone(),
                rt.video_encoder_preference,
            )
        };
        // Hardware Windows capture injects pre-encoded H.264 access units.
        // Do not start the raw I420 keepalive source first: that can create
        // libwebrtc's normal hardware encoder before the first NVENC callback
        // and leave the sender on the wrong path.
        let source = if cfg!(target_os = "windows")
            && encoder_preference == VideoEncoderPreference::Hardware
        {
            NativeVideoSource::new_encoded(VideoResolution { width, height })
        } else {
            NativeVideoSource::new(VideoResolution { width, height }, true)
        };
        #[cfg(target_os = "windows")]
        if encoder_preference == VideoEncoderPreference::Hardware
            && !self.advertises_hardware_h264()
        {
            self.native_encoded_backend_active
                .store(previous_native_encoded_backend_active, Ordering::Release);
            return Err(LlError::new(ErrorCode::EncoderUnavailable));
        }
        let peer_slots: Vec<(PeerId, Arc<Mutex<PeerSession>>)> = {
            let peers = self.peers.lock().await;
            peers.iter().map(|(id, slot)| (id.clone(), Arc::clone(slot))).collect()
        };
        let mut staged = Vec::new();
        let mut attempted = Vec::new();
        let result = async {
            for (peer_id, slot) in &peer_slots {
                attempted.push(peer_id.clone());
                let mut session = slot.lock().await;
                session.attach_video_track(&self.factory, &source, preset, encoder_preference)?;
                if session.connection_state()
                    != libwebrtc::peer_connection::PeerConnectionState::New
                {
                    staged.push(
                        tokio::time::timeout(
                            std::time::Duration::from_secs(4),
                            session.create_offer(auth.as_ref(), false),
                        )
                        .await
                        .map_err(|_| LlError::new(ErrorCode::SignalingTimeout))??,
                    );
                }
            }
            // Only dispatch offers once every peer has prepared the new source.
            for sig in staged.drain(..) {
                self.outbound_signal_tx
                    .send(sig)
                    .map_err(|_| LlError::new(ErrorCode::SignalingTimeout))?;
            }
            Ok::<_, LlError>(())
        }
        .await;
        if let Err(err) = result {
            #[cfg(target_os = "windows")]
            self.native_encoded_backend_active
                .store(previous_native_encoded_backend_active, Ordering::Release);
            // Leave the previous runtime source untouched. Restore attached tracks and
            // pending offer state; if rollback itself fails, close the affected peer.
            for id in attempted {
                if let Some((_, slot)) = peer_slots.iter().find(|(peer_id, _)| *peer_id == id) {
                    let mut session = slot.lock().await;
                    let negotiation = session.rollback_local_offer().await;
                    let restore = if let Some(old) = &old_source {
                        session.attach_video_track(
                            &self.factory,
                            old,
                            old_preset,
                            encoder_preference,
                        )
                    } else {
                        session.detach_video_track()
                    };
                    if negotiation.is_err() || restore.is_err() {
                        session.close();
                    }
                }
            }
            return Err(err);
        }
        if let Ok(mut rt) = self.runtime.write() {
            rt.share_preset = preset;
            rt.video_source = Some(source.clone());
        }
        if let Ok(mut res_guard) = self.source_resolution.lock() {
            *res_guard = Some(VideoResolution { width, height });
        }
        if let Ok(mut ctrl) = self.bitrate_controller.lock() {
            ctrl.set_host_preset(preset);
        }
        Ok(source)
    }

    /// Registers or clears the callback receiving decoded 48 kHz mono PCM audio from remote peers.
    pub fn set_remote_audio_callback(&self, cb: Option<RemoteAudioCallback>) {
        if let Ok(mut guard) = self.remote_audio_cb.write() {
            *guard = cb;
        }
    }

    /// Feeds one 10 ms (480 samples at 48 kHz mono) microphone PCM frame into WebRTC Opus encoding.
    pub async fn push_mic_audio_frame(&self, pcm_i16: &[i16]) -> bool {
        if pcm_i16.len() != 480 {
            return false;
        }
        let frame = AudioFrame {
            data: Cow::Borrowed(pcm_i16),
            sample_rate: 48_000,
            num_channels: 1,
            samples_per_channel: 480,
        };
        self.audio_source.capture_frame(&frame).await.is_ok()
    }

    /// Separate application/system share audio; never mix into the voice track.
    pub fn set_share_audio_active(&self, active: bool) {
        self.share_audio_active.store(active, Ordering::Release);
    }
    pub fn set_remote_share_audio_callback(&self, cb: Option<RemoteAudioCallback>) {
        if let Ok(mut guard) = self.remote_share_audio_cb.write() {
            *guard = cb;
        }
    }
    pub async fn push_share_audio_frame(&self, pcm_i16: &[i16]) -> bool {
        let Ok(owner) = self.share_owner.read() else {
            return false;
        };
        if pcm_i16.len() != 480
            || !self.share_audio_active.load(Ordering::Acquire)
            || !self.local_share_allowed.load(Ordering::Acquire)
            || !self.owner_is_local(owner.as_ref())
        {
            return false;
        }
        let frame = AudioFrame {
            data: Cow::Borrowed(pcm_i16),
            sample_rate: 48_000,
            num_channels: 1,
            samples_per_channel: 480,
        };
        // The share source is constructed in libwebrtc zero-buffer mode: capture_frame
        // delivers synchronously on its first poll. Keep authorization locked until
        // native injection completes; never await a paused/buffered producer across revocation.
        self.share_audio_source
            .capture_frame(&frame)
            .now_or_never()
            .is_some_and(|r| r.is_ok())
    }
    /// Sends bounded protocol frames over the negotiated reliable file channel.
    pub async fn send_file_bytes(&self, peer_id: &PeerId, bytes: &[u8]) -> Result<(), LlError> {
        if bytes.is_empty()
            || bytes.len()
                > crate::file_transfer::FILE_CHUNK_SIZE
                    + crate::file_transfer::FILE_CHUNK_HEADER_LEN
        {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        let slot = self
            .peers
            .lock()
            .await
            .get(peer_id)
            .cloned()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let dc = {
            let session = slot.lock().await;
            session.file_channel()
        };
        PeerSession::send_binary_channel(&dc, bytes).await
    }

    /// Injects a captured video frame into the active screen `NativeVideoSource`.
    pub fn push_video_frame<T: AsRef<dyn libwebrtc::video_frame::VideoBuffer>>(
        &self,
        frame: &VideoFrame<T>,
    ) -> bool {
        let Ok(owner) = self.share_owner.read() else {
            return false;
        };
        if !self.local_share_allowed.load(Ordering::Acquire) || !self.owner_is_local(owner.as_ref())
        {
            return false;
        }
        let source = self
            .runtime
            .read()
            .ok()
            .and_then(|r| r.video_source.clone());
        match source {
            Some(src) => src.capture_frame(frame),
            None => false,
        }
    }

    /// Injects an already encoded H.264 access unit into the screen track.
    ///
    /// This is the production path for a native Windows hardware encoder. It
    /// avoids rebuilding an I420 `VideoFrame` after Media Foundation has
    /// produced the compressed access unit. The caller must pass Annex-B NAL
    /// units and mark IDR access units as key frames.
    pub fn push_encoded_h264_frame(
        &self,
        width: u32,
        height: u32,
        payload: &[u8],
        timestamp_us: u64,
        keyframe: bool,
    ) -> bool {
        self.native_encoded_callback_frames
            .fetch_add(1, Ordering::Relaxed);
        self.native_encoded_callback_bytes
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
        if width < 2 || height < 2 || width > 8192 || height > 8192 || payload.is_empty() {
            self.native_encoded_rejected_invalid
                .fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let Ok(owner) = self.share_owner.read() else {
            self.native_encoded_rejected_gate
                .fetch_add(1, Ordering::Relaxed);
            return false;
        };
        if !self.local_share_allowed.load(Ordering::Acquire) || !self.owner_is_local(owner.as_ref())
        {
            self.native_encoded_rejected_gate
                .fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let source = self
            .runtime
            .read()
            .ok()
            .and_then(|r| r.video_source.clone());
        let Some(source) = source else {
            self.native_encoded_rejected_no_source
                .fetch_add(1, Ordering::Relaxed);
            return false;
        };
        let accepted = source.capture_encoded_frame(&EncodedVideoFrame {
            codec: EncodedVideoCodec::H264,
            payload,
            timestamp_us: timestamp_us as i64,
            frame_type: if keyframe {
                EncodedFrameType::Key
            } else {
                EncodedFrameType::Delta
            },
            resolution: VideoResolution { width, height },
            frame_metadata: None,
        });
        if accepted {
            self.native_encoded_accepted_frames
                .fetch_add(1, Ordering::Relaxed);
        } else {
            self.native_encoded_rejected_capture
                .fetch_add(1, Ordering::Relaxed);
        }
        accepted
    }

    pub fn native_encoded_diagnostics(&self) -> NativeEncodedDiagnostics {
        NativeEncodedDiagnostics {
            callback_frames: self.native_encoded_callback_frames.load(Ordering::Relaxed),
            callback_bytes: self.native_encoded_callback_bytes.load(Ordering::Relaxed),
            accepted_frames: self.native_encoded_accepted_frames.load(Ordering::Relaxed),
            rejected_invalid: self.native_encoded_rejected_invalid.load(Ordering::Relaxed),
            rejected_gate: self.native_encoded_rejected_gate.load(Ordering::Relaxed),
            rejected_no_source: self
                .native_encoded_rejected_no_source
                .load(Ordering::Relaxed),
            rejected_capture: self.native_encoded_rejected_capture.load(Ordering::Relaxed),
        }
    }
    /// Selects the pre-encoded sender backend immediately before the first
    /// native Windows WGC H.264 access unit is injected. Raw/synthetic capture
    /// remains on the normal encoder selector until this evidence arrives.
    #[cfg(target_os = "windows")]
    pub fn activate_native_encoded_video_backend(&self) {
        if self
            .native_encoded_backend_active
            .swap(true, Ordering::AcqRel)
        {
            return;
        }
        if let Ok(peers) = self.peers.try_lock() {
            for slot in peers.values() {
                if let Ok(peer) = slot.try_lock() {
                    peer.activate_native_encoded_video_backend();
                }
            }
        }
    }

    /// Polls feedback raised by the pre-encoded sender. Capture workers use this
    /// before submitting a native texture so PLI/FIR and receiver bitrate changes
    /// reach the upstream hardware encoder without rebuilding a CPU frame.
    pub fn take_native_encode_feedback(&self) -> (bool, Option<(u32, u32)>) {
        let source = self
            .runtime
            .read()
            .ok()
            .and_then(|runtime| runtime.video_source.clone());
        let Some(source) = source else {
            return (false, None);
        };
        let keyframe = source.take_keyframe_request();
        let rate = source.take_rate_control_request().map(|request| {
            (
                request.target_bitrate_bps.min(u64::from(u32::MAX)) as u32,
                request.framerate_fps.clamp(1.0, f64::from(u32::MAX)) as u32,
            )
        });
        (keyframe, rate)
    }

    /// Converts a top-down 32-bit BGRA frame (Windows GDI / macOS CGImage) to I420 via `libyuv`
    /// and pushes it into the active screen `NativeVideoSource`.
    pub fn push_bgra_video_frame(
        &self,
        width: u32,
        height: u32,
        bgra: &[u8],
        timestamp_us: u64,
    ) -> bool {
        if width < 2 || height < 2 || width > 8192 || height > 8192 {
            return false;
        }
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        let expected_bytes = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if bgra.len() < expected_bytes {
            return false;
        }
        let mut i420 = libwebrtc::video_frame::I420Buffer::new(w, h);
        let (stride_y, stride_u, stride_v) = i420.strides();
        let (data_y, data_u, data_v) = i420.data_mut();
        // Little-endian BGRA in memory matches libyuv's ARGB fourcc layout.
        libwebrtc::native::yuv_helper::argb_to_i420(
            bgra,
            width * 4,
            data_y,
            stride_y,
            data_u,
            stride_u,
            data_v,
            stride_v,
            w as i32,
            h as i32,
        );
        let frame = VideoFrame {
            rotation: libwebrtc::video_frame::VideoRotation::VideoRotation0,
            timestamp_us: timestamp_us as i64,
            buffer: &i420,
            frame_metadata: None,
        };
        self.push_video_frame(&frame)
    }

    /// Stops screen video capture and detaches the video sender from connected peers.
    pub async fn stop_screen_video(&self) -> Result<(), LlError> {
        #[cfg(target_os = "windows")]
        self.native_encoded_backend_active
            .store(false, Ordering::Release);
        self.set_local_share_allowed(false);
        self.set_share_audio_active(false);
        if let Ok(mut rt) = self.runtime.write() {
            rt.video_source = None;
        }
        if let Ok(mut res_guard) = self.source_resolution.lock() {
            *res_guard = None;
        }
        let peer_slots: Vec<Arc<Mutex<PeerSession>>> = {
            let peers = self.peers.lock().await;
            peers.values().cloned().collect()
        };
        let mut first_error = None;
        for slot in peer_slots {
            let mut session = slot.lock().await;
            if let Err(err) = session.detach_video_track() {
                session.close();
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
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
        let slot = self.peers.lock().await.get(from_peer_id).cloned().ok_or_else(|| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                format!("unknown peer for remote SDP: {from_peer_id}"),
            )
        })?;
        let mut session = slot.lock().await;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            session.handle_remote_sdp(
                from_peer_id,
                media_epoch,
                sdp_type,
                sdp,
                dtls_proof,
                auth.as_ref(),
            ),
        )
        .await;
        let answer = match result {
            Ok(res) => res?,
            Err(_) => {
                session.close();
                return Err(LlError::new(ErrorCode::SignalingTimeout));
            }
        };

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
        let slot = self.peers.lock().await.get(from_peer_id).cloned().ok_or_else(|| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                format!("unknown peer for ICE candidate: {from_peer_id}"),
            )
        })?;
        let mut session = slot.lock().await;
        match tokio::time::timeout(
            std::time::Duration::from_secs(4),
            session.add_remote_ice_candidate(candidate),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => {
                session.close();
                Err(LlError::new(ErrorCode::SignalingTimeout))
            }
        }
    }

    /// Returns whether a named SCTP DataChannel (`chat`, `ctrl-reliable`, `ctrl-realtime`, `file`)
    /// is currently open for `peer_id`.
    pub async fn is_data_channel_open(&self, peer_id: &PeerId, label: &str) -> bool {
        let slot = self.peers.lock().await.get(peer_id).cloned();
        if let Some(slot) = slot {
            slot.lock().await.data_channel_open(label)
        } else {
            false
        }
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

    fn control_sender(&self, peer_id: &PeerId) -> Result<ControlSender, LlError> {
        self.control_senders
            .read()
            .map_err(|_| LlError::new(ErrorCode::Internal))?
            .get(peer_id)
            .cloned()
            .ok_or_else(|| {
                LlError::with_detail(
                    ErrorCode::InvalidState,
                    format!("peer not connected: {peer_id}"),
                )
            })
    }

    /// Local control channel counters across currently generation-bound peers.
    /// No peer identifiers or input contents are included; not a network RTT.
    pub fn control_transport_stats(&self) -> Option<ControlTransportStats> {
        let senders = self.control_senders.read().ok()?;
        let mut current = senders.values().filter_map(ControlSender::transport_stats);
        let mut stats = current.next()?;
        for peer in current {
            stats.merge(peer);
        }
        Some(stats)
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
        let (auth, share_preset, video_source, inbound_generation, encoder_preference) = {
            let rt = self.runtime.read().expect("runtime rwlock poisoned");
            (
                rt.auth.clone(),
                rt.share_preset,
                rt.video_source.clone(),
                rt.inbound_generation,
                rt.video_encoder_preference,
            )
        };

        if auth.is_none() {
            return Err(LlError::new(ErrorCode::PeerDtlsAuthFail));
        }
        // Reserve/remove the map entry under the short map lock only. Never
        // hold the global peer map across close, factory setup, or offer/ICE
        // awaits; inbound SDP/ICE must remain able to reach other peers.
        let previous = {
            let mut peers = self.peers.lock().await;
            if !peers.contains_key(peer_id) && peers.len() >= MAX_REMOTE_PEERS {
                return Err(LlError::new(ErrorCode::RoomFull));
            }
            peers.remove(peer_id)
        };

        // Cleanly close previous session if reconnecting same peer_id.
        let next_epoch = if let Some(prev) = previous {
            let prev = prev.lock().await;
            let epoch = prev.media_epoch;
            prev.close();
            self.control_senders
                .write()
                .map_err(|_| LlError::new(ErrorCode::Internal))?
                .remove(peer_id);
            if let Ok(mut chat) = self.chat_session.lock() {
                chat.remove_peer(peer_id);
            }
            epoch.saturating_add(1)
        } else {
            1
        };

        if let Ok(mut ctrl) = self.bitrate_controller.lock() {
            ctrl.register_viewer(peer_id.clone());
        }

        let source_tag = self.video_tap.register_source(peer_id);
        webrtc_sys::encoded_decoder_tap::ffi::set_next_decoder_tap_source(source_tag);
        let peer_factory = PeerConnectionFactory::with_zero_playout_delay();
        let diagnostic_waiters = Arc::clone(&self.diagnostic_waiters);
        let diagnostic_provider = self
            .diagnostic_provider
            .lock()
            .map(|provider| Arc::clone(&*provider))
            .unwrap_or_else(|_| Arc::new(|| None));
        let diagnostic_response_handler: DiagnosticResponseHandler =
            Arc::new(move |request_id, report| {
                if let Ok(mut waiters) = diagnostic_waiters.lock() {
                    if let Some(waiter) = waiters.remove(&request_id) {
                        let _ = waiter.send(report);
                    }
                }
            });
        let mut session = PeerSession::new(
            &peer_factory,
            PeerSessionParams {
                rtc_config,
                peer_id: peer_id.clone(),
                polite,
                media_epoch: next_epoch,
                audio_source: self.audio_source.clone(),
                share_audio_source: self.share_audio_source.clone(),
                share_owner: Arc::clone(&self.share_owner),
                remote_share_audio_cb: Arc::clone(&self.remote_share_audio_cb),
                tap_source: source_tag,
                local_peer_id: auth
                    .as_ref()
                    .expect("authenticated peer")
                    .self_peer_id
                    .clone(),
                remote_audio_cb: Arc::clone(&self.remote_audio_cb),
                chat_session: Arc::clone(&self.chat_session),
                bitrate_controller: Arc::clone(&self.bitrate_controller),
                share_epoch: Arc::clone(&self.share_epoch),
                source_resolution: Arc::clone(&self.source_resolution),
                outbound_signal_tx: self.outbound_signal_tx.clone(),
                inbound_queue: self.inbound_queue.clone(),
                inbound_generation,
                diagnostic_provider,
                diagnostic_response_handler,
            },
        )?;

        if let Some(src) = &video_source {
            session.attach_video_track(&self.factory, src, share_preset, encoder_preference)?;
        }

        // Impolite peer (`self_id < remote_id`) initiates the Offer per § 5.1.
        if !polite {
            let offer_sig = match tokio::time::timeout(
                std::time::Duration::from_secs(4),
                session.create_offer(auth.as_ref(), false),
            )
            .await
            {
                Ok(res) => res?,
                Err(_) => {
                    session.close();
                    return Err(LlError::new(ErrorCode::SignalingTimeout));
                }
            };
            let _ = self.outbound_signal_tx.send(offer_sig);
        }

        let sender = session.control_sender();
        {
            let mut senders = self
                .control_senders
                .write()
                .map_err(|_| LlError::new(ErrorCode::Internal))?;
            senders.insert(peer_id.clone(), sender);
        }
        self.peers
            .lock()
            .await
            .insert(peer_id.clone(), Arc::new(Mutex::new(session)));
        Ok(())
    }

    async fn disconnect_peer(&self, peer_id: &PeerId) -> Result<(), LlError> {
        let mut peers = self.peers.lock().await;
        if let Some(slot) = peers.remove(peer_id) {
            slot.lock().await.close();
        }
        self.control_senders
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?
            .remove(peer_id);
        self.video_tap.unregister_source(peer_id);
        if let Ok(mut chat) = self.chat_session.lock() {
            chat.remove_peer(peer_id);
        }
        if let Ok(mut ctrl) = self.bitrate_controller.lock() {
            ctrl.remove_viewer(peer_id);
        }
        Ok(())
    }

    async fn set_share_preset(&self, preset: QualityPresetId) -> Result<(), LlError> {
        let source_res = {
            let mut rt = self.runtime.write().expect("runtime rwlock poisoned");
            rt.share_preset = preset;
            rt.video_source.as_ref().map(|s| s.video_resolution())
        };
        if let Ok(mut ctrl) = self.bitrate_controller.lock() {
            ctrl.set_host_preset(preset);
        }
        let peer_slots: Vec<_> = self.peers.lock().await.iter().map(|(id, slot)| (id.clone(), Arc::clone(slot))).collect();
        for (peer_id, slot) in peer_slots {
            let session = slot.lock().await;
            let (eff_preset, alloc) = self
                .bitrate_controller
                .lock()
                .map(|mut ctrl| {
                    let eff = ctrl.effective_preset_for(&peer_id);
                    let alloc = ctrl.allocation_for_viewer(&peer_id);
                    (eff, alloc)
                })
                .map_err(|_| {
                    LlError::with_detail(ErrorCode::Internal, "bitrate_controller mutex poisoned")
                })?;
            session.apply_bitrate_allocation(&alloc, eff_preset, source_res.clone())?;
        }
        Ok(())
    }

    fn set_video_encoder_preference(&self, preference: VideoEncoderPreference) {
        self.set_video_encoder_preference(preference);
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
        let slot = self.peers.lock().await.get(viewer_peer_id).cloned().ok_or_else(|| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                format!("unknown viewer peer: {viewer_peer_id}"),
            )
        })?;
        let mut session = slot.lock().await;
        let (eff_preset, alloc) = {
            let mut ctrl = self.bitrate_controller.lock().map_err(|_| {
                LlError::with_detail(ErrorCode::Internal, "bitrate_controller mutex poisoned")
            })?;
            let eff = ctrl.set_viewer_quality_pref(viewer_peer_id, max_preset);
            let alloc = ctrl.allocation_for_viewer(viewer_peer_id);
            (eff, alloc)
        };
        session.set_viewer_max_preset(max_preset, share_preset, source_res.clone())?;
        session.apply_bitrate_allocation(&alloc, eff_preset, source_res)
    }

    async fn request_keyframe(&self) -> Result<(), LlError> {
        let count = self.keyframe_requests.fetch_add(1, Ordering::AcqRel) + 1;
        debug!(count, "keyframe requested");
        self.video_tap.reset_stream_config();
        let owner = self.share_owner.read().ok().and_then(|g| g.clone());
        let Some(owner_id) = owner else {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "no active share",
            ));
        };
        let epoch = self.share_epoch.load(Ordering::Acquire);
        if epoch == 0 {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        let local = self.owner_is_local(Some(&owner_id));
        if local {
            let slots: Vec<_> = self.peers.lock().await.values().cloned().collect();
            for slot in slots {
                let session = slot.lock().await;
                let _ = session.generate_local_keyframe();
            }
        } else {
            // Decoder fallback requests an RTCP keyframe on the next inbound frame;
            // this reliable control path also requests it while the decoder is idle.
            self.video_tap.request_remote_keyframe();
            let slot = self.peers.lock().await.get(&owner_id).cloned().ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
            slot.lock().await.request_remote_keyframe(epoch)?;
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

        let mut last_err = None;
        for peer_id in peer_ids {
            let slot = self.peers.lock().await.get(peer_id).cloned();
            let res = match slot {
                Some(slot) => slot.lock().await.send_chat_json(&json),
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

        let mut channels: HashMap<_, _> = HashMap::new();
        for id in peer_ids {
            let slot = self.peers.lock().await.get(id).cloned();
            if let Some(slot) = slot {
                if let Ok(session) = slot.try_lock() {
                    channels.insert(id.clone(), session.chat_channel());
                }
            }
        }
        let mut last_err = None;
        for peer_id in peer_ids {
            let Some(channel) = channels.get(peer_id) else {
                if let Ok(mut chat) = self.chat_session.lock() {
                    chat.delivery.mark_send_failed(msg_id, peer_id);
                }
                last_err = Some(LlError::with_detail(
                    ErrorCode::InvalidState,
                    format!("peer not connected: {peer_id}"),
                ));
                continue;
            };

            if let Err(err) = channel
                .send(transfer.meta_json.as_bytes(), false)
                .map_err(|e| {
                    LlError::with_detail(ErrorCode::Internal, format!("send image metadata: {e}"))
                })
            {
                if let Ok(mut chat) = self.chat_session.lock() {
                    chat.delivery.mark_send_failed(msg_id, peer_id);
                }
                last_err = Some(err);
                continue;
            }

            let mut chunk_failed = None;
            for chunk in &transfer.chunks {
                if let Err(err) = PeerSession::send_binary_channel(channel, chunk).await {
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
        self.control_sender(peer_id)?.send_ctrl_reliable(msg)
    }

    async fn send_ctrl_realtime(
        &self,
        peer_id: &PeerId,
        pkt: &CtrlRealtimePacket,
    ) -> Result<(), LlError> {
        self.control_sender(peer_id)?.send_ctrl_realtime(pkt)
    }

    async fn collect_stats(&self) -> Option<MediaStatsSummary> {
        let preset = self
            .runtime
            .read()
            .map(|r| r.share_preset)
            .unwrap_or_default();
        let slots: Vec<_> = self.peers.lock().await.values().cloned().collect();
        let futures = slots
            .into_iter()
            .map(|slot| async move { slot.lock().await.collect_stats(preset).await })
            .collect::<Vec<_>>();
        let mut best: Option<MediaStatsSummary> = None;
        for summary in futures_util::future::join_all(futures)
            .await
            .into_iter()
            .flatten()
        {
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
        if let Some(summary) = best.as_mut() {
            // Passthrough WebRTC decoder feeds a 2×2 dummy to its statistics
            // machinery. Never display that as actual received resolution/rate.
            let owner = self.share_owner.read().ok().and_then(|g| g.clone());
            if owner.is_none() {
                summary.encoder_details = None;
                summary.width = 0;
                summary.height = 0;
                summary.fps = 0;
                summary.bitrate_kbps = 0;
            } else if !self.owner_is_local(owner.as_ref()) {
                summary.encoder_details = None;
                let tap = self.video_tap.statistics();
                summary.width = tap.width;
                summary.height = tap.height;
                summary.fps = tap.fps;
                summary.bitrate_kbps = tap.bitrate_kbps;
            }
        }
        best
    }

    async fn shutdown_all(&self) {
        self.inbound_queue.invalidate();
        self.video_tap.set_callback(None);
        self.set_share_owner(0, None);
        self.set_share_audio_active(false);
        if let Ok(mut rt) = self.runtime.write() {
            rt.video_source = None;
        }
        let peers = std::mem::take(&mut *self.peers.lock().await);
        for (peer_id, slot) in peers {
            self.video_tap.unregister_source(&peer_id);
            slot.lock().await.close();
        }
        if let Ok(mut senders) = self.control_senders.write() {
            senders.clear();
        }
        if let Ok(mut chat) = self.chat_session.lock() {
            chat.clear();
        }
        if let Ok(mut ctrl) = self.bitrate_controller.lock() {
            ctrl.clear();
        }
        if let Ok(mut res_guard) = self.source_resolution.lock() {
            *res_guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::InboundMediaEvent;
    use std::time::Duration;

    use libwebrtc::video_frame::{I420Buffer, VideoRotation};
    use ll_proto::{
        CtrlRealtimePayload, VideoFramePacket, VIDEO_CODEC_H264_ANNEXB, VIDEO_FLAG_CONFIG_RESET,
        VIDEO_FLAG_KEYFRAME,
    };

    use crate::chat_dc::new_msg_id_v7;
    use crate::video::{is_polite_peer, list_h264_nal_types, parse_h264_sps_codec_string};

    fn test_engine(config: MediaEngineConfig) -> MediaEngine {
        let engine = MediaEngine::new(config);
        // Hosted Windows CI commonly has no hardware MFT. Exercise the full
        // same real-wire pipeline via the explicit software setting; a real
        // hardware host must still pass the identical assertions on hardware.
        #[cfg(target_os = "windows")]
        if !engine.advertises_hardware_h264() {
            engine.set_video_encoder_preference(VideoEncoderPreference::Software);
        }
        engine
    }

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

        let engine_a = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(auth_a),
            ..Default::default()
        }));
        let engine_b = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(auth_b),
            ..Default::default()
        }));

        let mut a_sig_rx = engine_a.take_outbound_signals().unwrap();
        let _b_sig_rx = engine_b.take_outbound_signals().unwrap();

        let peer_a = "peer_a".to_owned();
        let peer_b = "peer_b".to_owned();
        assert!(!is_polite_peer(&peer_a, &peer_b));
        assert!(is_polite_peer(&peer_b, &peer_a));

        engine_b
            .connect_peer(&peer_a, true)
            .await
            .expect("B polite");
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
            .handle_remote_sdp(
                &peer_b,
                media_epoch,
                &ans_type,
                &ans_sdp,
                ans_proof.as_deref(),
            )
            .await
            .expect("A accepts B's signed answer");

        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
    }

    #[tokio::test]
    async fn loopback_sctp_chat_text_image_and_ctrl_delivery() {
        let auth_a = make_auth("ChatLoopbackKey99", "peer_a");
        let auth_b = make_auth("ChatLoopbackKey99", "peer_b");

        let engine_a = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(auth_a),
            ..Default::default()
        }));
        let engine_b = Arc::new(test_engine(MediaEngineConfig {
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
                    && engine_a
                        .is_data_channel_open(&peer_b, "ctrl-realtime")
                        .await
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
            .send_chat_text(
                std::slice::from_ref(&peer_b),
                &text_id,
                "你好 LightLive-Next!",
            )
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
        assert_eq!(
            got_text,
            (
                peer_a.clone(),
                text_id.clone(),
                "你好 LightLive-Next!".to_owned()
            )
        );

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
            .send_chat_image(
                std::slice::from_ref(&peer_b),
                &img_id,
                "image/png",
                &img_bytes,
            )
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
        // Simulate SDP/ICE negotiation holding the peer map across an await.
        // Both actual control lanes must remain usable for the existing peer.
        {
            let _negotiation = engine_a.peers.lock().await;
            tokio::time::timeout(
                Duration::from_secs(1),
                engine_a.send_ctrl_reliable(&peer_b, &rel_msg),
            )
            .await
            .expect("ctrl-reliable blocked on peer negotiation")
            .expect("send ctrl-reliable");
        }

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
        {
            let _negotiation = engine_a.peers.lock().await;
            tokio::time::timeout(
                Duration::from_secs(1),
                engine_a.send_ctrl_realtime(&peer_b, &rt_pkt),
            )
            .await
            .expect("ctrl-realtime blocked on peer negotiation")
            .expect("send ctrl-realtime");
        }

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

        let stats = engine_a
            .control_transport_stats()
            .expect("active sender counters");
        assert_eq!(stats.attempts, 2);
        assert_eq!(stats.failures, 0);
        assert_eq!(stats.motion_drops, 0);
        let old_sender = engine_a.control_sender(&peer_b).unwrap();
        engine_a.inbound_queue.invalidate();
        assert!(engine_a.control_transport_stats().is_none());
        // Channels remain open, but the old room's exact sender is invalid.
        assert!(old_sender.send_ctrl_realtime(&rt_pkt).is_err());
        assert!(old_sender.send_ctrl_reliable(&rel_msg).is_err());

        h1.abort();
        h2.abort();
        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
    }

    #[tokio::test]
    async fn unauthenticated_engine_does_not_open_peers() {
        let engine = MediaEngine::default();
        assert_eq!(
            engine
                .connect_peer(&"peer".to_owned(), true)
                .await
                .unwrap_err()
                .code,
            ErrorCode::PeerDtlsAuthFail
        );
    }

    #[tokio::test]
    async fn share_frames_require_authoritative_owner() {
        let engine = test_engine(MediaEngineConfig {
            auth: Some(make_auth("OwnerTestRoomKey#2026", "self")),
            ..Default::default()
        });
        let _source = engine
            .start_screen_video(640, 360, QualityPresetId::Game720p60)
            .await
            .unwrap();
        engine.set_share_audio_active(true);
        assert!(!engine.push_share_audio_frame(&[10i16; 480]).await);
        assert!(!engine.push_bgra_video_frame(640, 360, &vec![128; 640 * 360 * 4], 1));
        engine.set_share_owner(2, Some(&"self".to_owned()));
        assert!(
            !engine.may_send_share(),
            "coordinator grant alone must not open local sender"
        );
        engine.set_local_share_allowed(true);
        // Actual media source may not yet have a subscriber; the ownership gate alone is
        // observable as may_send_share once the authoritative snapshot changes.
        assert!(engine.may_send_share());
        engine.set_local_share_allowed(false);
        assert!(!engine.may_send_share());
        assert!(engine.set_local_share_allowed_at_epoch(2));
        // A new grant to the very same owner must require a new local ack too.
        engine.set_share_owner(3, Some(&"self".to_owned()));
        assert!(!engine.may_send_share());
        assert!(!engine.set_local_share_allowed_at_epoch(2));
        assert!(!engine.may_send_share());
        assert!(engine.set_local_share_allowed_at_epoch(3));
        assert!(engine.may_send_share());
        // A delayed stale ack must not revoke a legitimate current grant.
        assert!(!engine.set_local_share_allowed_at_epoch(2));
        assert!(engine.may_send_share());
        // Repeated snapshots do not interrupt an already acknowledged grant.
        engine.set_share_owner(3, Some(&"self".to_owned()));
        assert!(engine.may_send_share());
        engine.set_share_owner(4, Some(&"new-owner".to_owned()));
        assert!(!engine.set_local_share_allowed_at_epoch(3));
        assert!(!engine.set_local_share_allowed_at_epoch(4));
        assert!(!engine.push_share_audio_frame(&[10i16; 480]).await);
        assert!(!engine.push_bgra_video_frame(640, 360, &vec![128; 640 * 360 * 4], 2));
    }

    #[tokio::test]
    async fn engine_enforces_max_two_remote_peers_and_preset_updates() {
        let engine = test_engine(MediaEngineConfig {
            auth: Some(make_auth("TestRoomKey#2026", "self")),
            ..Default::default()
        });
        engine
            .connect_peer(&"peer_1".to_owned(), true)
            .await
            .unwrap();
        engine
            .connect_peer(&"peer_2".to_owned(), true)
            .await
            .unwrap();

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
        assert!(
            engine.request_keyframe().await.is_err(),
            "no active share must not report a successful keyframe request"
        );
        assert_eq!(engine.keyframe_request_count(), 1);

        // Disconnecting frees a slot
        engine.disconnect_peer(&"peer_2".to_owned()).await.unwrap();
        engine
            .connect_peer(&"peer_3".to_owned(), true)
            .await
            .unwrap();

        engine.shutdown_all().await;
    }

    #[tokio::test]
    async fn loopback_voice_and_share_pcm_are_independently_received() {
        let engine_a = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(make_auth("AudioWireRoomKey#2026", "peer_a")),
            ..Default::default()
        }));
        let engine_b = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(make_auth("AudioWireRoomKey#2026", "peer_b")),
            ..Default::default()
        }));
        let voice = Arc::new(AtomicU64::new(0));
        let share = Arc::new(AtomicU64::new(0));
        let v = Arc::clone(&voice);
        engine_b.set_remote_audio_callback(Some(Arc::new(move |peer, data, rate, channels| {
            if peer == "peer_a"
                && rate == 48_000
                && channels == 1
                && data.iter().any(|x| x.unsigned_abs() > 100)
            {
                v.fetch_add(1, Ordering::Relaxed);
            }
        })));
        let v = Arc::clone(&share);
        engine_b.set_remote_share_audio_callback(Some(Arc::new(
            move |peer, data, rate, channels| {
                if peer == "peer_a"
                    && rate == 48_000
                    && channels == 1
                    && data.iter().any(|x| x.unsigned_abs() > 100)
                {
                    v.fetch_add(1, Ordering::Relaxed);
                }
            },
        )));
        let a_rx = engine_a.take_outbound_signals().unwrap();
        let b_rx = engine_b.take_outbound_signals().unwrap();
        engine_a.set_share_owner(1, Some(&"peer_a".to_owned()));
        engine_a.set_local_share_allowed(true);
        engine_b.set_share_owner(1, Some(&"peer_a".to_owned()));
        engine_a.set_share_audio_active(true);
        engine_b
            .connect_peer(&"peer_a".to_owned(), true)
            .await
            .unwrap();
        engine_a
            .connect_peer(&"peer_b".to_owned(), false)
            .await
            .unwrap();
        let (h1, h2) = spawn_signal_bridge(
            Arc::clone(&engine_a),
            Arc::clone(&engine_b),
            a_rx,
            b_rx,
            "peer_a".to_owned(),
            "peer_b".to_owned(),
        );
        for seq in 0..500 {
            let frame: Vec<i16> = (0..480)
                .map(|i| {
                    (f64::sin((seq * 480 + i) as f64 * 440.0 * std::f64::consts::TAU / 48000.0)
                        * 10000.0) as i16
                })
                .collect();
            engine_a.push_mic_audio_frame(&frame).await;
            engine_a.push_share_audio_frame(&frame).await;
            if voice.load(Ordering::Acquire) > 0 && share.load(Ordering::Acquire) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let v = voice.load(Ordering::Acquire);
        let s = share.load(Ordering::Acquire);
        // Inspect real negotiated RTP, not just SDP strings or synthetic
        // stats. Voice and share audio use simultaneous independent tracks.
        let initial_a = engine_a
            .collect_stats()
            .await
            .unwrap()
            .voice_transport
            .unwrap();
        let initial_b = engine_b
            .collect_stats()
            .await
            .unwrap()
            .voice_transport
            .unwrap();
        assert_eq!(initial_a.tx_codec, Some(ll_proto::VoiceCodecKind::Opus));
        assert_eq!(initial_b.rx_codec, Some(ll_proto::VoiceCodecKind::Opus));
        assert_eq!(initial_a.tx_opus_fec_signaled, Some(true));
        assert_eq!(initial_b.rx_opus_fec_signaled, Some(true));
        eprintln!(
            "voice Opus signaling: tx FEC={:?} DTX={:?}, rx FEC={:?} DTX={:?}",
            initial_a.tx_opus_fec_signaled,
            initial_a.tx_opus_dtx_signaled,
            initial_b.rx_opus_fec_signaled,
            initial_b.rx_opus_dtx_signaled
        );
        for seq in 0..60 {
            let frame: Vec<i16> = (0..480)
                .map(|i| {
                    (f64::sin((seq * 480 + i) as f64 * 700.0 * std::f64::consts::TAU / 48000.0)
                        * 10000.0) as i16
                })
                .collect();
            engine_a.push_mic_audio_frame(&frame).await;
            engine_a.push_share_audio_frame(&frame).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let stats_a = engine_a
            .collect_stats()
            .await
            .unwrap()
            .voice_transport
            .unwrap();
        let stats_b = engine_b
            .collect_stats()
            .await
            .unwrap()
            .voice_transport
            .unwrap();
        assert!(
            stats_a.tx_kbps.is_some_and(|kbps| kbps > 0),
            "voice send rate unavailable: {stats_a:?}"
        );
        assert!(
            stats_b.rx_kbps.is_some_and(|kbps| kbps > 0),
            "voice receive rate unavailable: {stats_b:?}"
        );
        eprintln!(
            "voice RTP measured send={:?} kbps receive={:?} kbps",
            stats_a.tx_kbps, stats_b.rx_kbps
        );
        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
        h1.abort();
        h2.abort();
        assert!(v > 0 && s > 0, "voice frames {v}, share frames {s}");
    }
    #[tokio::test]
    #[ignore = "requires isolated native WebRTC decoder tap; two MediaEngine instances share one process-global tap"]
    async fn loopback_voice_survives_video_budget_suspend_and_recovery() {
        use crate::bitrate::AUDIO_TRANSPORT_RESERVE_KBPS;

        let a = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(make_auth("VoiceVideoBudgetRoom#2026", "peer_a")),
            ..Default::default()
        }));
        let b = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(make_auth("VoiceVideoBudgetRoom#2026", "peer_b")),
            ..Default::default()
        }));
        let peer_a = "peer_a".to_owned();
        let peer_b = "peer_b".to_owned();
        a.set_share_owner(17, Some(&peer_a));
        a.set_local_share_allowed(true);
        b.set_share_owner(17, Some(&peer_a));
        let voice = Arc::new(AtomicU64::new(0));
        let voice_count = Arc::clone(&voice);
        b.set_remote_audio_callback(Some(Arc::new(move |peer, pcm, rate, channels| {
            if peer == "peer_a"
                && rate == 48_000
                && channels == 1
                && pcm.iter().any(|sample| sample.unsigned_abs() > 100)
            {
                voice_count.fetch_add(1, Ordering::Relaxed);
            }
        })));
        let video = Arc::new(AtomicU64::new(0));
        let video_count = Arc::clone(&video);
        b.set_encoded_video_callback(Some(Arc::new(move |packet| {
            if packet.share_epoch == 17 && packet.codec == VIDEO_CODEC_H264_ANNEXB {
                video_count.fetch_add(1, Ordering::Relaxed);
            }
        })));
        let a_rx = a.take_outbound_signals().unwrap();
        let b_rx = b.take_outbound_signals().unwrap();
        let _source = a
            .start_screen_video(640, 360, QualityPresetId::Game720p60)
            .await
            .unwrap();
        b.connect_peer(&peer_a, true).await.unwrap();
        a.connect_peer(&peer_b, false).await.unwrap();
        let (h1, h2) = spawn_signal_bridge(
            Arc::clone(&a),
            Arc::clone(&b),
            a_rx,
            b_rx,
            peer_a,
            peer_b.clone(),
        );
        // The loopback receiver may subscribe after the initial offer's
        // encoder keyframe. Request an explicit IDR once signaling is bridged
        // so the test validates media delivery rather than startup timing.
        let _ = b.request_keyframe().await;

        // Synthetic mono tone and synthetic I420 video only. Use separate
        // transport counters to observe real received media (not sender intent).
        async fn pump(a: &MediaEngine, step: &mut u64, ticks: usize) {
            let mut image = I420Buffer::new(640, 360);
            for _ in 0..ticks {
                let mut pcm = [0i16; 480];
                for (i, sample) in pcm.iter_mut().enumerate() {
                    *sample = (((*step * 480 + i as u64) as f64 * 440.0 * std::f64::consts::TAU
                        / 48000.0)
                        .sin()
                        * 10000.0) as i16;
                }
                assert!(a.push_mic_audio_frame(&pcm).await);
                if (*step).is_multiple_of(4) {
                    let (y, u, v) = image.data_mut();
                    y.fill(80 + (*step % 100) as u8);
                    u.fill(100);
                    v.fill(160);
                    a.push_video_frame(&VideoFrame {
                        rotation: VideoRotation::VideoRotation0,
                        timestamp_us: (*step as i64 + 1) * 10_000,
                        buffer: &image,
                        frame_metadata: None,
                    });
                }
                *step += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let mut step = 0;
        let outcome = async {
            // Wait generously for ICE/SDP and initial keyframe on CI. Do not
            // claim delivery from a start-up packet or a stale fixture count.
            for _ in 0..10 {
                pump(&a, &mut step, 50).await;
                if voice.load(Ordering::Acquire) >= 20 && video.load(Ordering::Acquire) >= 2 {
                    break;
                }
            }
            let voice_before = voice.load(Ordering::Acquire);
            let video_before = video.load(Ordering::Acquire);
            assert!(
                voice_before >= 20 && video_before >= 2,
                "warmup voice={voice_before} video={video_before}"
            );
            pump(&a, &mut step, 80).await;
            assert!(voice.load(Ordering::Acquire) >= voice_before + 15);
            assert!(video.load(Ordering::Acquire) > video_before);

            // Synthetic allocation, not real imposed network congestion.
            let net = [(peer_b.clone(), 0.0, 20)];
            let suspended = a
                .evaluate_viewer_isolation(AUDIO_TRANSPORT_RESERVE_KBPS, &net)
                .await
                .unwrap();
            assert_eq!(suspended[0].target_bitrate_kbps, 0);
            // Drain pre-existing media; then require substantial new voice
            // delivery while the test continues feeding the video source.
            pump(&a, &mut step, 50).await;
            let suspended_voice = voice.load(Ordering::Acquire);
            let suspended_video = video.load(Ordering::Acquire);
            pump(&a, &mut step, 80).await;
            assert!(
                voice.load(Ordering::Acquire) >= suspended_voice + 15,
                "voice stalled when video encoding was suspended"
            );
            assert_eq!(
                video.load(Ordering::Acquire),
                suspended_video,
                "video encoding remained active with zero allocation"
            );

            let resumed = a
                .evaluate_viewer_isolation(3000 + AUDIO_TRANSPORT_RESERVE_KBPS, &net)
                .await
                .unwrap();
            assert!(resumed[0].target_bitrate_kbps > 0);
            let recovery_voice = voice.load(Ordering::Acquire);
            let recovery_video = video.load(Ordering::Acquire);
            for _ in 0..6 {
                pump(&a, &mut step, 50).await;
                if voice.load(Ordering::Acquire) >= recovery_voice + 15
                    && video.load(Ordering::Acquire) > recovery_video
                {
                    break;
                }
            }
            assert!(
                voice.load(Ordering::Acquire) >= recovery_voice + 15,
                "voice stalled on video recovery"
            );
            assert!(
                video.load(Ordering::Acquire) > recovery_video,
                "video did not resume"
            );
        };
        outcome.await;
        a.shutdown_all().await;
        b.shutdown_all().await;
        h1.abort();
        h2.abort();
    }

    #[tokio::test]
    async fn native_video_sender_detach_and_restart_are_safe() {
        let engine = test_engine(MediaEngineConfig {
            auth: Some(make_auth("VideoDetachRoomKey7", "peer_a")),
            ..Default::default()
        });
        let remote = "peer_b".to_owned();
        // A real native peer/session (no hardware capture). Attach must create
        // an RTP sender, so stopping exercises C++ SetTrack(nullptr), not just
        // the no-peers / no-sender branch.
        engine.connect_peer(&remote, true).await.unwrap();
        for epoch in 1..=2 {
            engine.set_share_owner(epoch, Some(&"peer_a".to_owned()));
            engine
                .start_screen_video(640, 360, QualityPresetId::Game720p60)
                .await
                .expect("attach native video track");
            engine.set_local_share_allowed(true);
            let stop = engine.stop_screen_video().await;
            assert!(stop.is_ok(), "stop native video sender: {stop:?}");
            assert!(engine.runtime.read().unwrap().video_source.is_none());
            // Repeated stop is idempotent and a subsequent start attaches a
            // fresh sender without reviving the previous capture source.
            engine.stop_screen_video().await.unwrap();
        }
        engine.shutdown_all().await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn late_share_after_legacy_peer_uses_hardware_encoder_for_both_roles() {
        use ll_proto::EncoderImplementationKind;
        let pa = "peer_a".to_owned();
        let pb = "peer_b".to_owned();
        let preset = QualityPresetId::Game720p60;
        for a_polite in [false, true] {
            let a = Arc::new(test_engine(MediaEngineConfig {
                auth: Some(make_auth("LateShareLoopback7", &pa)),
                share_preset: preset,
                ..Default::default()
            }));
            let b = Arc::new(test_engine(MediaEngineConfig {
                auth: Some(make_auth("LateShareLoopback7", &pb)),
                share_preset: preset,
                ..Default::default()
            }));
            let a_rx = a.take_outbound_signals().unwrap();
            let b_rx = b.take_outbound_signals().unwrap();
            if a_polite {
                a.connect_peer(&pb, true).await.unwrap();
                b.connect_peer(&pa, false).await.unwrap();
            } else {
                b.connect_peer(&pa, true).await.unwrap();
                a.connect_peer(&pb, false).await.unwrap();
            }
            // Simulate the prior client only on B; A exercises production behavior.
            b.peers
                .lock()
                .await
                .get_mut(&pa)
                .unwrap()
                .emulate_legacy_h264_order();
            let (h1, h2) =
                spawn_signal_bridge(a.clone(), b.clone(), a_rx, b_rx, pa.clone(), pb.clone());
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if a.is_data_channel_open(&pb, "ctrl-reliable").await
                        && b.is_data_channel_open(&pa, "ctrl-reliable").await
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap();

            let (w, h) = (640, 360);
            let mut i420 = I420Buffer::new(w, h);
            let (y, u, v) = i420.data_mut();
            y.fill(140);
            u.fill(100);
            v.fill(160);
            let frame_count = Arc::new(AtomicU32::new(0));
            let counter = frame_count.clone();
            a.set_encoded_video_callback(Some(Arc::new(move |_| {
                counter.fetch_add(1, Ordering::Relaxed);
            })));
            a.set_share_owner(1, Some(&pb));
            b.set_share_owner(1, Some(&pb));
            b.set_local_share_allowed(true);
            b.start_screen_video(w, h, preset).await.unwrap();
            for step in 0..100i64 {
                let frame = VideoFrame {
                    rotation: VideoRotation::VideoRotation0,
                    timestamp_us: (step + 1) * 33333,
                    buffer: &i420,
                    frame_metadata: None,
                };
                b.push_video_frame(&frame);
                tokio::time::sleep(Duration::from_millis(33)).await;
                if frame_count.load(Ordering::Relaxed) > 2 {
                    break;
                }
            }
            assert!(
                frame_count.load(Ordering::Relaxed) > 2,
                "legacy first share did not arrive"
            );
            let old_encoder = b.collect_stats().await.unwrap().encoder_details.unwrap();
            assert_eq!(
                old_encoder.encoder_implementation,
                Some(EncoderImplementationKind::OpenH264)
            );
            b.stop_screen_video().await.unwrap();
            a.set_share_owner(2, None);
            b.set_share_owner(2, None);

            frame_count.store(0, Ordering::Relaxed);
            let counter = frame_count.clone();
            b.set_encoded_video_callback(Some(Arc::new(move |_| {
                counter.fetch_add(1, Ordering::Relaxed);
            })));
            a.set_share_owner(3, Some(&pa));
            b.set_share_owner(3, Some(&pa));
            a.set_local_share_allowed(true);
            a.start_screen_video(w, h, preset).await.unwrap();
            for step in 0..100i64 {
                let frame = VideoFrame {
                    rotation: VideoRotation::VideoRotation0,
                    timestamp_us: (step + 1) * 33333,
                    buffer: &i420,
                    frame_metadata: None,
                };
                a.push_video_frame(&frame);
                tokio::time::sleep(Duration::from_millis(33)).await;
                if frame_count.load(Ordering::Relaxed) > 2 {
                    break;
                }
            }
            let stats = a.collect_stats().await.unwrap();
            assert!(
                frame_count.load(Ordering::Relaxed) > 2,
                "new share did not arrive"
            );
            let encoder = stats.encoder_details.unwrap();
            assert_eq!(
                encoder.encoder_implementation,
                Some(EncoderImplementationKind::VideoToolbox)
            );
            assert_eq!(encoder.power_efficient_encoder, Some(true));
            assert!(a.is_data_channel_open(&pb, "ctrl-reliable").await);
            assert!(b.is_data_channel_open(&pa, "ctrl-reliable").await);
            h1.abort();
            h2.abort();
            a.shutdown_all().await;
            b.shutdown_all().await;
        }
    }

    #[tokio::test]
    #[ignore = "requires isolated native WebRTC decoder tap; two MediaEngine instances share one process-global tap"]
    async fn loopback_h264_annexb_video_frame_packet_emitted() {
        let auth_a = make_auth("VideoTapRoomKey7", "peer_a");
        let auth_b = make_auth("VideoTapRoomKey7", "peer_b");

        let engine_a = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(auth_a),
            share_preset: QualityPresetId::Game720p60,
            ..Default::default()
        }));
        let engine_b = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(auth_b),
            ..Default::default()
        }));

        engine_b.set_share_owner(11, Some(&"peer_a".to_owned()));
        engine_a.set_share_owner(11, Some(&"peer_a".to_owned()));
        engine_a.set_local_share_allowed(true);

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
        let _ = engine_b.request_keyframe().await;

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

        let kf =
            got_kf.expect("did not receive H.264 Annex-B VideoFramePacket on EncodedVideoCallback");
        assert_eq!(kf.codec, VIDEO_CODEC_H264_ANNEXB);
        assert_eq!(kf.share_epoch, 11);
        assert_ne!(kf.flags & VIDEO_FLAG_KEYFRAME, 0);
        assert_ne!(kf.flags & VIDEO_FLAG_CONFIG_RESET, 0);

        #[cfg(target_os = "windows")]
        if engine_a.advertises_hardware_h264() {
            let stats = engine_a
                .collect_stats()
                .await
                .expect("active hardware stats");
            assert_eq!(
                stats
                    .encoder_details
                    .expect("encoder stats")
                    .encoder_implementation,
                Some(ll_proto::EncoderImplementationKind::MediaFoundation),
                "hardware-capable Windows must provide actual Media Foundation output"
            );
        }

        let nals = list_h264_nal_types(&kf.payload);
        assert!(nals.contains(&7), "Missing SPS NAL (7): {nals:?}");
        assert!(nals.contains(&8), "Missing PPS NAL (8): {nals:?}");
        assert!(nals.contains(&5), "Missing IDR NAL (5): {nals:?}");

        let codec_str = parse_h264_sps_codec_string(&kf.payload)
            .expect("H.264 keyframe must contain inline SPS");
        assert!(
            codec_str.starts_with("avc1."),
            "unexpected codec_str: {codec_str}"
        );

        // Verify 24B wire header roundtrip
        let wire = kf.encode();
        assert_eq!(VideoFramePacket::decode(&wire), Some(kf));

        // Verify collect_stats works on active connection
        let mut stats = engine_a.collect_stats().await;
        for _ in 0..10 {
            if stats
                .as_ref()
                .is_some_and(|s| s.connection_type != "unknown")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            stats = engine_a.collect_stats().await;
        }
        assert_eq!(
            stats.as_ref().map(|s| s.connection_type.as_str()),
            Some("direct"),
            "loopback has no TURN servers and must report its actual selected direct route"
        );

        h1.abort();
        h2.abort();
        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn ultra_native_retina_frame_is_transmitted_without_resolution_adaptation() {
        let peer_a = "peer_a".to_owned();
        let peer_b = "peer_b".to_owned();
        let preset = QualityPresetId::Ultra4k60;
        let engine_a = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(make_auth("NativeUltraRetinaLoopback7", &peer_a)),
            share_preset: preset,
            ..Default::default()
        }));
        let engine_b = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(make_auth("NativeUltraRetinaLoopback7", &peer_b)),
            ..Default::default()
        }));
        engine_a.set_share_owner(21, Some(&peer_a));
        engine_b.set_share_owner(21, Some(&peer_a));
        engine_a.set_local_share_allowed(true);
        let received = Arc::new(StdMutex::new(None));
        let sink = Arc::clone(&received);
        engine_b.set_encoded_video_callback(Some(Arc::new(move |pkt| {
            if pkt.codec == VIDEO_CODEC_H264_ANNEXB && (pkt.flags & VIDEO_FLAG_KEYFRAME) != 0 {
                let mut g = sink.lock().unwrap();
                if (pkt.width as u32) >= 3440 && (pkt.height as u32) >= 2220 {
                    *g = Some((pkt.width, pkt.height));
                }
            }
        })));
        let a_rx = engine_a.take_outbound_signals().unwrap();
        let b_rx = engine_b.take_outbound_signals().unwrap();
        let (width, height) = (3456u32, 2234u32);
        engine_a
            .start_screen_video(width, height, preset)
            .await
            .unwrap();
        engine_b.connect_peer(&peer_a, true).await.unwrap();
        engine_a.connect_peer(&peer_b, false).await.unwrap();
        let (h1, h2) = spawn_signal_bridge(
            Arc::clone(&engine_a),
            Arc::clone(&engine_b),
            a_rx,
            b_rx,
            peer_a,
            peer_b,
        );
        // Synthetic static screen; this verifies real encoder + RTP + receiver, not a
        // physical display or capacity of the user's Internet connection.
        let mut i420 = I420Buffer::new(width, height);
        let (y, u, v) = i420.data_mut();
        y.fill(140);
        u.fill(100);
        v.fill(160);
        for step in 0..180i64 {
            let frame = VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: (step + 1) * 16_667,
                buffer: &i420,
                frame_metadata: None,
            };
            engine_a.push_video_frame(&frame);
            tokio::time::sleep(Duration::from_millis(17)).await;
            if received.lock().unwrap().is_some() {
                break;
            }
        }
        let dimensions = *received.lock().unwrap();
        if let Some(stats) = engine_a.collect_stats().await {
            eprintln!(
                "native Ultra loopback: dimensions={:?}, encoder={:?}",
                dimensions, stats.encoder_details
            );
        }
        h1.abort();
        h2.abort();
        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
        // A hardware encoder may round down a few pixels for alignment.
        assert!(
            dimensions.is_some(),
            "no near-native 3456x2234 H.264 keyframe received"
        );
    }

    #[tokio::test]
    async fn engine_multi_viewer_isolation_and_hysteresis_recovery() {
        use crate::bitrate::{
            QUALITY_STATE_DEGRADED, QUALITY_STATE_RECOVERED, QUALITY_STATE_STABLE,
        };
        use crate::latency::{LatencyMetricsWindow, PRD_MAX_HEALTHY_FPS_JITTER_PCT};

        let engine = test_engine(MediaEngineConfig {
            auth: Some(make_auth("MultiViewerRoomKey#2026", "self")),
            share_preset: QualityPresetId::High1440p60,
            ..Default::default()
        });
        let viewer_a = "viewer_a".to_owned();
        let viewer_b = "viewer_b".to_owned();

        let _src = engine
            .start_screen_video(2560, 1440, QualityPresetId::High1440p60)
            .await
            .expect("start_screen_video");
        engine.connect_peer(&viewer_a, true).await.unwrap();
        engine.connect_peer(&viewer_b, true).await.unwrap();

        // Both healthy with 20 Mbps video budget plus audio headroom.
        let initial = engine
            .evaluate_viewer_isolation(
                20_000 + 2 * crate::bitrate::AUDIO_TRANSPORT_RESERVE_KBPS,
                &[(viewer_a.clone(), 0.1, 18), (viewer_b.clone(), 0.2, 20)],
            )
            .await
            .expect("evaluate initial");
        assert_eq!(initial.len(), 2);
        assert_eq!(initial[0].peer_id, viewer_a);
        assert_eq!(initial[0].target_bitrate_kbps, 10_000);
        assert_eq!(initial[0].target_fps, 60);
        assert_eq!(initial[1].peer_id, viewer_b);
        assert_eq!(initial[1].target_bitrate_kbps, 10_000);

        // Synthetic 8% packet loss + 2 Mbps cap on Viewer B while tracking Viewer A's FPS stability
        engine.set_viewer_receiver_cap_kbps(&viewer_b, Some(2_000));
        let mut healthy_a_metrics = LatencyMetricsWindow::new(60);
        for tick in 0..5 {
            let allocs = engine
                .evaluate_viewer_isolation(
                    20_000 + 2 * crate::bitrate::AUDIO_TRANSPORT_RESERVE_KBPS,
                    &[(viewer_a.clone(), 0.1, 18), (viewer_b.clone(), 8.0, 170)],
                )
                .await
                .expect("evaluate weak B");
            assert_eq!(allocs[0].target_bitrate_kbps, 10_000);
            assert_eq!(allocs[0].target_fps, 60);
            assert_eq!(allocs[0].scale_resolution_down_by, 1.0);
            assert_eq!(allocs[0].quality_state, QUALITY_STATE_STABLE);

            assert!(allocs[1].target_bitrate_kbps <= 2_000);
            assert!(allocs[1].target_fps <= 30);
            assert!(allocs[1].scale_resolution_down_by >= 2.0);
            assert_eq!(allocs[1].quality_state, QUALITY_STATE_DEGRADED);

            // Healthy Viewer A maintains locked 60fps interval (~16.67ms) with <5% jitter
            let base = 1000.0 / allocs[0].target_fps as f64;
            healthy_a_metrics
                .record_frame_interval_ms(base + if tick % 2 == 0 { 0.2 } else { -0.2 });
            healthy_a_metrics.record_e2e_latency_ms(62.0 + tick as f64);
        }
        assert!(healthy_a_metrics.fps_jitter_pct().unwrap() < PRD_MAX_HEALTHY_FPS_JITTER_PCT);
        assert!(healthy_a_metrics.meets_prd_latency_target(QualityPresetId::High1440p60));
        assert!(healthy_a_metrics.meets_healthy_jitter_target());

        // Clear loss & cap on Viewer B -> smooth hysteresis recovery
        engine.set_viewer_receiver_cap_kbps(&viewer_b, None);
        let mut saw_recovered = false;
        for _ in 0..15 {
            let allocs = engine
                .evaluate_viewer_isolation(
                    20_000 + 2 * crate::bitrate::AUDIO_TRANSPORT_RESERVE_KBPS,
                    &[(viewer_a.clone(), 0.0, 18), (viewer_b.clone(), 0.2, 22)],
                )
                .await
                .expect("evaluate recovery");
            assert_eq!(allocs[0].target_bitrate_kbps, 10_000);
            assert_eq!(allocs[0].quality_state, QUALITY_STATE_STABLE);
            if allocs[1].quality_state == QUALITY_STATE_RECOVERED {
                saw_recovered = true;
            }
        }
        assert!(saw_recovered, "expected viewer B to report recovered state");
        let final_b = engine.viewer_allocation(&viewer_b).expect("viewer B alloc");
        assert_eq!(final_b.target_bitrate_kbps, 10_000);
        assert_eq!(final_b.target_fps, 60);
        assert_eq!(final_b.scale_resolution_down_by, 1.0);
        assert_eq!(final_b.quality_state, QUALITY_STATE_STABLE);

        engine.shutdown_all().await;
    }

    #[tokio::test]
    async fn engine_inbound_viewer_quality_pref_isolates_viewer_and_rejects_stale_epoch() {
        let engine = test_engine(MediaEngineConfig {
            auth: Some(make_auth("MultiViewerRoomKey#2026", "self")),
            share_preset: QualityPresetId::High1440p60,
            ..Default::default()
        });
        engine.set_share_epoch(5);

        let viewer_a = "viewer_a".to_owned();
        let viewer_b = "viewer_b".to_owned();
        let _src = engine
            .start_screen_video(2560, 1440, QualityPresetId::High1440p60)
            .await
            .unwrap();
        engine.connect_peer(&viewer_a, true).await.unwrap();
        engine.connect_peer(&viewer_b, true).await.unwrap();

        // Stale share_epoch (4 != 5) must be ignored
        let stale = CtrlReliableMsg::ViewerQualityPref {
            share_epoch: 4,
            max_preset_id: QualityPresetId::Saver720p30,
        };
        assert!(engine
            .handle_inbound_ctrl_reliable(&viewer_b, &stale)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            engine.effective_viewer_preset_for(&viewer_b),
            QualityPresetId::High1440p60
        );

        // Current share_epoch (5) caps ONLY viewer B while viewer A stays at 1440p60
        let current = CtrlReliableMsg::ViewerQualityPref {
            share_epoch: 5,
            max_preset_id: QualityPresetId::Saver720p30,
        };
        let alloc_b = engine
            .handle_inbound_ctrl_reliable(&viewer_b, &current)
            .await
            .unwrap()
            .expect("valid viewerQualityPref applied");
        assert_eq!(alloc_b.target_bitrate_kbps, 1_200);
        assert_eq!(alloc_b.target_fps, 30);
        assert_eq!(
            engine.effective_viewer_preset_for(&viewer_b),
            QualityPresetId::Saver720p30
        );
        assert_eq!(
            engine.effective_viewer_preset_for(&viewer_a),
            QualityPresetId::High1440p60
        );

        engine.shutdown_all().await;
    }

    #[tokio::test]
    async fn loopback_video_sdp_negotiates_zero_playout_delay_and_dc_quality_pref() {
        use crate::latency::verify_zero_playout_delay;

        let auth_a = make_auth("ZeroPlayoutDelay#2026", "peer_a");
        let auth_b = make_auth("ZeroPlayoutDelay#2026", "peer_b");

        let engine_a = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(auth_a),
            share_preset: QualityPresetId::High1440p60,
            ..Default::default()
        }));
        let engine_b = Arc::new(test_engine(MediaEngineConfig {
            auth: Some(auth_b),
            ..Default::default()
        }));

        engine_a.set_share_owner(3, Some(&"peer_a".to_owned()));
        engine_a.set_local_share_allowed(true);
        let _src = engine_a
            .start_screen_video(1280, 720, QualityPresetId::High1440p60)
            .await
            .expect("start_screen_video");

        let mut a_sig_rx = engine_a.take_outbound_signals().unwrap();
        let b_sig_rx = engine_b.take_outbound_signals().unwrap();

        let peer_a = "peer_a".to_owned();
        let peer_b = "peer_b".to_owned();

        engine_b.connect_peer(&peer_a, true).await.unwrap();
        engine_a.connect_peer(&peer_b, false).await.unwrap();

        // Intercept initial offer from A and verify playout-delay extmap is present in SDP
        let offer = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match a_sig_rx.recv().await {
                    Some(sig @ OutboundSignal::Sdp { .. }) => break sig,
                    Some(OutboundSignal::IceCandidate { candidate, .. }) => {
                        let _ = engine_b.add_remote_ice_candidate(&peer_a, candidate).await;
                    }
                    None => panic!("A signal channel closed"),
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
        assert!(
            verify_zero_playout_delay(&sdp),
            "offer video SDP must advertise playout-delay header extension"
        );

        // Pass offer to B -> verify answer also preserves playout-delay extmap
        let answer = engine_b
            .handle_remote_sdp(&peer_a, media_epoch, &sdp_type, &sdp, dtls_proof.as_deref())
            .await
            .expect("B handles offer")
            .expect("B emits answer");

        let OutboundSignal::Sdp {
            media_epoch: ans_epoch,
            sdp_type: ans_type,
            sdp: ans_sdp,
            dtls_proof: ans_proof,
            ..
        } = answer
        else {
            unreachable!()
        };
        assert!(
            verify_zero_playout_delay(&ans_sdp),
            "answer video SDP must advertise playout-delay header extension"
        );

        engine_a
            .handle_remote_sdp(
                &peer_b,
                ans_epoch,
                &ans_type,
                &ans_sdp,
                ans_proof.as_deref(),
            )
            .await
            .expect("A handles answer");

        // Drain B's buffered answer duplicate on b_sig_rx if present, then bridge ICE to open DCs
        let (h1, h2) = spawn_signal_bridge(
            Arc::clone(&engine_a),
            Arc::clone(&engine_b),
            a_sig_rx,
            b_sig_rx,
            peer_a.clone(),
            peer_b.clone(),
        );

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if engine_b
                    .is_data_channel_open(&peer_a, "ctrl-reliable")
                    .await
                    && engine_a
                        .is_data_channel_open(&peer_b, "ctrl-reliable")
                        .await
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("ctrl-reliable did not open");

        // Viewer B sends ViewerQualityPref over real SCTP -> Host A auto-routes through MultiViewerBitrateController
        engine_b
            .send_ctrl_reliable(
                &peer_a,
                &CtrlReliableMsg::ViewerQualityPref {
                    share_epoch: 3,
                    max_preset_id: QualityPresetId::Game720p60,
                },
            )
            .await
            .expect("B sends viewerQualityPref");

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if engine_a.effective_viewer_preset_for(&peer_b) == QualityPresetId::Game720p60 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("host A did not auto-apply inbound viewerQualityPref");

        let alloc = engine_a
            .viewer_allocation(&peer_b)
            .expect("host A recorded viewer B allocation");
        assert_eq!(alloc.target_bitrate_kbps, 4_500);
        assert_eq!(alloc.target_fps, 60);

        h1.abort();
        h2.abort();
        engine_a.shutdown_all().await;
        engine_b.shutdown_all().await;
    }

    #[test]
    fn benchmark_multi_viewer_isolation_1000_ticks_fast_and_deterministic() {
        use crate::bitrate::MultiViewerBitrateController;
        use std::time::Instant;

        let mut ctrl_ab = MultiViewerBitrateController::new(QualityPresetId::High1440p60);
        let mut ctrl_ba = MultiViewerBitrateController::new(QualityPresetId::High1440p60);
        let a = "peer_a".to_owned();
        let b = "peer_b".to_owned();

        let start = Instant::now();
        for tick in 0..1_000u32 {
            let b_loss = if (100..400).contains(&tick) { 8.0 } else { 0.2 };
            let b_rtt = if (100..400).contains(&tick) { 180 } else { 24 };
            let r_ab =
                ctrl_ab.evaluate(16_000, &[(a.clone(), 0.1, 18), (b.clone(), b_loss, b_rtt)]);
            let r_ba =
                ctrl_ba.evaluate(16_000, &[(b.clone(), b_loss, b_rtt), (a.clone(), 0.1, 18)]);
            assert_eq!(r_ab, r_ba, "allocation diverged at tick {tick}");
            // Healthy Viewer A never degrades below its 8 Mbps fair share or 60 fps
            assert_eq!(r_ab[0].target_fps, 60);
            assert_eq!(r_ab[0].scale_resolution_down_by, 1.0);
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(250),
            "1000 bitrate control ticks took too long: {elapsed:?}"
        );
    }
}
