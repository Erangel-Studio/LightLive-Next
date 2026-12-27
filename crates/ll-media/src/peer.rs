//! Per-peer `libwebrtc` `PeerConnection` wrapper:
//! - Perfect Negotiation (Polite vs Impolite peer) + `dtlsProof` verification
//! - 4 pre-negotiated SCTP DataChannels (`0=chat`, `1=ctrl-reliable`, `2=ctrl-realtime`, `3=file`)
//! - H.264 codec preference & 6-preset bitrate/framerate/degradation control
//! - 1 Hz `MediaStatsSummary` extraction

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::audio_stream::native::NativeAudioStream;
use libwebrtc::data_channel::{DataChannel, DataChannelInit, DataChannelState};
use libwebrtc::ice_candidate::IceCandidate;
use libwebrtc::media_stream_track::MediaStreamTrack;
use libwebrtc::peer_connection::{
    AnswerOptions, BitrateSettings, OfferOptions, PeerConnection, PeerConnectionState,
    SignalingState, TrackEvent,
};
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::peer_connection_factory::{PeerConnectionFactory, RtcConfiguration};
use libwebrtc::rtp_parameters::{Priority, RtpEncodingParameters};
use libwebrtc::rtp_sender::RtpSender;
use libwebrtc::session_description::{SdpType, SessionDescription};
use libwebrtc::stats::{
    IceCandidatePairState, IceCandidateType, IceServerTransportProtocol, IceTransportState,
    InboundRtpStats, OutboundRtpStats, QualityLimitationReason, RtcStats,
};
use libwebrtc::video_source::native::NativeVideoSource;
use libwebrtc::video_source::VideoResolution;
use libwebrtc::MediaType;
use ll_proto::{
    CtrlRealtimePacket, CtrlRealtimePayload, CtrlReliableMsg, EncoderImplementationKind,
    EncoderLimitation, ErrorCode, IceAddressKind, IceCandidateKind, IcePortKind, IceRouteProtocol,
    LlError, MediaEncoderDetails, MediaEpoch, MediaIceRouteDetails, MediaStatsSummary, PeerId,
    MediaVideoInboundStats, QualityPresetId, VideoEncoderPreference, VoiceCodecKind,
    VoiceTransportStats,
};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use zeroize::Zeroizing;

use crate::bitrate::{
    MultiViewerBitrateController, ViewerBitrateAllocation, AUDIO_TRANSPORT_RESERVE_KBPS,
};
use crate::chat_dc::{ChatDcJsonMsg, ChatDcSession, ChatInboundAction, CompletedChatImage};
use crate::latency::{inject_playout_delay_ext, verify_zero_playout_delay};
use crate::video::{
    effective_viewer_preset, extract_sdp_dtls_fingerprint, map_degradation_preference,
};

pub const DC_ID_CHAT: i32 = 0;
pub const DC_ID_CTRL_RELIABLE: i32 = 1;
pub const DC_ID_CTRL_REALTIME: i32 = 2;
pub const DC_ID_FILE: i32 = 3;

pub const DC_LABEL_CHAT: &str = "chat";
pub const DC_LABEL_CTRL_RELIABLE: &str = "ctrl-reliable";
pub const DC_LABEL_CTRL_REALTIME: &str = "ctrl-realtime";
pub const DC_LABEL_FILE: &str = "file";
const DIAGNOSTIC_MAX_MESSAGE_BYTES: usize = 128 * 1024;

/// Sanitized diagnostic exchange hooks owned by the host application.
pub type DiagnosticProvider = Arc<dyn Fn() -> Option<String> + Send + Sync>;
pub type DiagnosticResponseHandler = Arc<dyn Fn(String, String) + Send + Sync>;

const SCTP_BACKPRESSURE_THRESHOLD_BYTES: u64 = 128 * 1024;
const SCTP_BACKPRESSURE_MAX_WAIT_ITERS: usize = 400; // up to ~2s per chunk
const CTRL_RELIABLE_MAX_MESSAGE_BYTES: usize = 4096;
const CTRL_REALTIME_MAX_MESSAGE_BYTES: usize = ll_proto::CTRL_RT_HEADER_LEN + 13; // gamepad snapshot
const CTRL_RELIABLE_MAX_BUFFER_BYTES: u64 = 32 * 1024;
const CTRL_MOTION_MAX_BUFFER_BYTES: u64 = 512;
const CTRL_REALTIME_MAX_BUFFER_BYTES: u64 = 4096;

#[cfg(target_os = "windows")]
fn configure_windows_encoder(
    factory: &PeerConnectionFactory,
    sender: &RtpSender,
    preference: VideoEncoderPreference,
) {
    let backend = match preference {
        // Native Windows capture produces Annex-B H.264 before this sender sees a
        // raw frame. Select the pass-through encoder before SetTrack/offer creation;
        // selecting Hardware here races the first raw keepalive frame and leaves
        // the sender on a raw MFT even after the first native callback switches it.
        VideoEncoderPreference::Hardware => libwebrtc::rtp_sender::VideoEncoderBackend::PreEncoded,
        VideoEncoderPreference::Software => libwebrtc::rtp_sender::VideoEncoderBackend::Software,
    };
    if matches!(preference, VideoEncoderPreference::Software) {
        sender.set_video_encoder_backend(backend);
        return;
    }
    // The selector must be installed before SetTrack so replacement tracks do
    // not keep the previous OpenH264 encoder. An unavailable MFT is reported
    // as a hard failure; software must be selected explicitly by the user.
    let codecs = factory.video_encoder_codecs(backend);
    if !codecs.contains(&libwebrtc::video_codec::VideoCodec::H264) {
        warn!("Windows Media Foundation H.264 encoder is unavailable; hardware share will fail unless software is selected explicitly");
    }
    // Always install the preference, even when capability discovery is empty.
    sender.set_video_encoder_backend(backend);
}

#[cfg(target_os = "windows")]
fn reselect_windows_hardware_encoder(sender: &RtpSender) -> Result<(), LlError> {
    // SetEncoderSelector is consulted on the next encoder creation. Re-applying
    // the current track forces that creation immediately instead of waiting for
    // a later bitrate/resolution callback, which otherwise leaves OpenH264 active.
    if let Some(track) = sender.track() {
        sender.set_track(Some(track)).map_err(|e| {
            LlError::with_detail(
                ErrorCode::Internal,
                format!("reselect Windows encoder: {e}"),
            )
        })?;
    }
    Ok(())
}

fn control_buffer_has_capacity(buffered: u64, message_len: usize, limit: u64) -> bool {
    buffered.saturating_add(message_len as u64) <= limit
}

/// Cryptographic room identity used to compute and verify `dtlsProof` on every SDP exchange.
#[derive(Clone)]
pub struct RoomMediaAuth {
    pub room_id: String,
    pub self_peer_id: PeerId,
    pub room_auth_key: Arc<Zeroizing<[u8; 32]>>,
}

impl std::fmt::Debug for RoomMediaAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomMediaAuth")
            .field("room_id", &self.room_id)
            .field("self_peer_id", &self.self_peer_id)
            .field("room_auth_key", &"[REDACTED]")
            .finish()
    }
}

/// Wire-serializable ICE candidate payload for signaling transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceCandidatePayload {
    pub sdp_mid: String,
    pub sdp_mline_index: i32,
    pub candidate: String,
}

/// Outbound signaling messages emitted by `ll-media` for forwarding via `workers/signaling`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundSignal {
    Sdp {
        to_peer_id: PeerId,
        media_epoch: MediaEpoch,
        sdp_type: String,
        sdp: String,
        dtls_proof: Option<String>,
    },
    IceCandidate {
        to_peer_id: PeerId,
        media_epoch: MediaEpoch,
        candidate: IceCandidatePayload,
    },
}

/// Inbound events decoded from remote SCTP DataChannels and PeerConnection state transitions.
#[derive(Debug, Clone, PartialEq)]
pub enum InboundMediaEvent {
    ChatText {
        peer_id: PeerId,
        msg_id: String,
        sent_at_ms: u64,
        body: String,
    },
    ChatImage(CompletedChatImage),
    ChatAck {
        peer_id: PeerId,
        msg_id: String,
        ok: bool,
    },
    CtrlReliable {
        peer_id: PeerId,
        msg: CtrlReliableMsg,
    },
    CtrlRealtime {
        peer_id: PeerId,
        packet: CtrlRealtimePacket,
    },
    FileChunk {
        peer_id: PeerId,
        bytes: Vec<u8>,
    },
    QueueOverload {
        peer_id: PeerId,
    },
    PeerConnectionStateChanged {
        peer_id: PeerId,
        state: String,
    },
    DataChannelOpen {
        peer_id: PeerId,
        label: String,
    },
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn negotiated_dc_init(id: i32, ordered: bool, max_retransmits: Option<i32>) -> DataChannelInit {
    DataChannelInit {
        ordered,
        max_retransmit_time: None,
        max_retransmits,
        protocol: String::new(),
        negotiated: true,
        id,
        priority: None,
    }
}

/// Callback invoked with decoded remote 48 kHz mono `i16` PCM audio frames from a peer.
pub type RemoteAudioCallback = Arc<dyn Fn(&PeerId, &[i16], u32, u32) + Send + Sync>;

/// Per-connection measured outbound RTP payload rate. The encoder's target is
/// not evidence of bytes sent. Reset at source/epoch changes and counter resets.
#[derive(Default)]
struct SentVideoRate {
    generation: u64,
    epoch: u32,
    last: Option<(Instant, u64)>,
    kbps: u32,
    pair: PairRate,
    encoder: EncoderRate,
    stream_id: Option<String>,
    sent_frames: EncoderRate,
}

impl SentVideoRate {
    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.last = None;
        self.kbps = 0;
        self.pair = PairRate::default();
        self.encoder = EncoderRate::default();
        self.stream_id = None;
        self.sent_frames = EncoderRate::default();
    }

    fn sample(&mut self, generation: u64, epoch: u32, at: Instant, bytes: u64) -> u32 {
        if generation != self.generation || epoch == 0 {
            return 0;
        }
        if self.epoch != epoch {
            self.epoch = epoch;
            self.last = None;
            self.kbps = 0;
        }
        if let Some((before, previous)) = self.last {
            let elapsed = at.saturating_duration_since(before);
            if bytes >= previous && elapsed < Duration::from_millis(100) {
                // Additional diagnostics queries must not shorten the 1 Hz rate interval.
                return self.kbps;
            }
            self.kbps = if bytes >= previous && elapsed <= Duration::from_secs(5) {
                let bits = (bytes - previous).saturating_mul(8);
                ((bits as f64) / elapsed.as_secs_f64() / 1000.0).round() as u32
            } else {
                0
            };
        } else {
            self.kbps = 0;
        }
        self.last = Some((at, bytes));
        self.kbps
    }
}

/// Sample the selected transport's byte rate independently of video payload bytes.
#[derive(Default)]
struct PairRate {
    last: Option<(String, Instant, u64, u64)>,
    rate: (Option<u32>, Option<u32>),
}

impl PairRate {
    fn sample(&mut self, id: &str, at: Instant, tx: u64, rx: u64) -> (Option<u32>, Option<u32>) {
        self.rate = match self.last.as_ref() {
            Some((previous_id, previous_at, previous_tx, previous_rx))
                if previous_id == id && tx >= *previous_tx && rx >= *previous_rx =>
            {
                let elapsed = at.saturating_duration_since(*previous_at);
                if elapsed < Duration::from_millis(100) {
                    return self.rate;
                }
                if elapsed <= Duration::from_secs(5) {
                    let rate = |bytes: u64| {
                        Some((bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1000.0).round() as u32)
                    };
                    (rate(tx - previous_tx), rate(rx - previous_rx))
                } else {
                    (None, None)
                }
            }
            _ => (None, None),
        };
        self.last = Some((id.to_owned(), at, tx, rx));
        self.rate
    }
}

/// Recent frame/encode-time deltas for the exact primary outbound stream.
/// Never carry samples across epochs, SSRC/ID changes, counter resets or gaps.
#[derive(Default)]
struct EncoderRate {
    last: Option<(u32, String, Instant, u32, f64)>,
    rate: (Option<u32>, Option<f64>),
}

/// A separate sample window for microphone voice RTP. It is not affected by
/// screen source/epoch changes, and never derives rates from transport totals.
#[derive(Default)]
struct VoiceRate {
    tx: VoiceLaneRate,
    rx: VoiceLaneRate,
}

#[derive(Default)]
struct VoiceLaneRate {
    previous: Option<VoiceCounterSample>,
    measured: VoiceMeasurements,
}

struct VoiceCounterSample {
    id: String,
    ssrc: u32,
    timestamp: i64,
    at: Instant,
    bytes: u64,
    received: Option<(u64, i64)>,
    jitter_buffer: Option<(u64, f64)>,
    concealment: Option<(u64, u64)>,
}

#[derive(Clone, Copy, Default)]
struct VoiceMeasurements {
    kbps: Option<u32>,
    loss_pct: Option<f64>,
    jitter_buffer_ms: Option<f64>,
    concealed_samples: Option<u64>,
}

impl VoiceLaneRate {
    fn sample(&mut self, current: VoiceCounterSample) -> VoiceMeasurements {
        // A missing/unnegotiated source cannot bridge a prior stream's sample.
        if current.id.is_empty() || current.ssrc == 0 {
            *self = Self::default();
            return self.measured;
        }
        self.measured = match self.previous.as_ref() {
            Some(before) if before.id == current.id && before.ssrc == current.ssrc => {
                // Native collection may be requested by both the UI ticker and
                // a diagnostic export. Ignore a delayed older report entirely.
                if before.timestamp > 0
                    && current.timestamp > 0
                    && current.timestamp < before.timestamp
                {
                    return VoiceMeasurements::default();
                }
                let elapsed = current.at.saturating_duration_since(before.at);
                if before.timestamp > 0 && current.timestamp == before.timestamp {
                    // A cached copy is not a new sample. Keep the last rate
                    // only within the same bounded sampling age.
                    return if elapsed <= Duration::from_secs(5) {
                        self.measured
                    } else {
                        VoiceMeasurements::default()
                    };
                }
                if current.bytes < before.bytes || elapsed > Duration::from_secs(5) {
                    VoiceMeasurements::default()
                } else if elapsed < Duration::from_millis(100) {
                    return self.measured;
                } else {
                    let kbps = (before.bytes > 0 || current.bytes > 0).then(|| {
                        ((current.bytes - before.bytes) as f64 * 8.0
                            / elapsed.as_secs_f64()
                            / 1000.0)
                            .round() as u32
                    });
                    let loss_pct = before.received.zip(current.received).and_then(
                        |((old_rx, old_lost), (rx, lost))| {
                            if old_lost < 0 || lost < 0 {
                                return None;
                            }
                            let received = rx.checked_sub(old_rx)?;
                            let lost = lost.checked_sub(old_lost)?;
                            // RTP cumulative loss can decrease with late arrivals.
                            // That interval isn't a reliable percentage.
                            if lost < 0 {
                                return None;
                            }
                            let total = received as f64 + lost as f64;
                            if total > 0.0 {
                                Some(lost as f64 * 100.0 / total)
                            } else {
                                None
                            }
                        },
                    );
                    let jitter_buffer_ms = before
                        .jitter_buffer
                        .zip(current.jitter_buffer)
                        .and_then(|((old_count, old_delay), (count, delay))| {
                            let n = count.checked_sub(old_count)?;
                            let d = delay - old_delay;
                            let ms = d / n as f64 * 1000.0;
                            (n > 0 && ms.is_finite() && ms > 0.0).then_some(ms)
                        });
                    let concealed_samples = before.concealment.zip(current.concealment).and_then(
                        |((old_total, old_concealed), (total, concealed))| {
                            // The wrapper defaults missing counters to zero. A
                            // reported nonzero value is evidence that concealment
                            // is available; don't assert healthy zero otherwise.
                            if total <= old_total
                                || old_concealed > old_total
                                || concealed > total
                                || (old_concealed == 0 && concealed == 0)
                            {
                                return None;
                            }
                            concealed.checked_sub(old_concealed)
                        },
                    );
                    VoiceMeasurements {
                        kbps,
                        loss_pct,
                        jitter_buffer_ms,
                        concealed_samples,
                    }
                }
            }
            _ => VoiceMeasurements::default(),
        };
        self.previous = Some(current);
        self.measured
    }
}

impl EncoderRate {
    fn sample(
        &mut self,
        epoch: u32,
        id: &str,
        at: Instant,
        count: u32,
        seconds: f64,
    ) -> (Option<u32>, Option<f64>) {
        self.rate = match self.last.as_ref() {
            Some((old_epoch, old_id, old_at, old_count, old_seconds))
                if *old_epoch == epoch
                    && old_id == id
                    && count >= *old_count
                    && seconds.is_finite()
                    && seconds >= *old_seconds =>
            {
                let elapsed = at.saturating_duration_since(*old_at);
                if elapsed < Duration::from_millis(100) {
                    return self.rate;
                }
                if elapsed <= Duration::from_secs(5) && epoch != 0 {
                    let frames = count - old_count;
                    let fps = Some((f64::from(frames) / elapsed.as_secs_f64()).round() as u32);
                    let mean =
                        (frames > 0).then(|| (seconds - old_seconds) * 1000.0 / f64::from(frames));
                    (fps, mean)
                } else {
                    (None, None)
                }
            }
            _ => (None, None),
        };
        self.last = Some((epoch, id.to_owned(), at, count, seconds));
        self.rate
    }
}

/// Parameters for creating a [`PeerSession`].
pub struct PeerSessionParams {
    pub rtc_config: RtcConfiguration,
    pub peer_id: PeerId,
    pub polite: bool,
    pub media_epoch: MediaEpoch,
    pub audio_source: NativeAudioSource,
    pub share_audio_source: NativeAudioSource,
    pub share_owner: Arc<RwLock<Option<PeerId>>>,
    pub remote_share_audio_cb: Arc<RwLock<Option<RemoteAudioCallback>>>,
    pub tap_source: u64,
    pub local_peer_id: PeerId,
    pub remote_audio_cb: Arc<RwLock<Option<RemoteAudioCallback>>>,
    pub chat_session: Arc<Mutex<ChatDcSession>>,
    pub bitrate_controller: Arc<Mutex<MultiViewerBitrateController>>,
    pub share_epoch: Arc<AtomicU32>,
    pub source_resolution: Arc<Mutex<Option<VideoResolution>>>,
    pub outbound_signal_tx: mpsc::UnboundedSender<OutboundSignal>,
    pub(crate) inbound_queue: crate::inbound::InboundQueue,
    pub(crate) inbound_generation: (u64, u64),
    pub diagnostic_provider: DiagnosticProvider,
    pub diagnostic_response_handler: DiagnosticResponseHandler,
}

/// Manages a single `PeerConnection` to one remote peer and its 4 negotiated SCTP DataChannels.
pub struct PeerSession {
    pub peer_id: PeerId,
    pub polite: bool,
    pub media_epoch: MediaEpoch,
    pc: PeerConnection,
    _factory: PeerConnectionFactory,
    tap_source: u64,
    closed: Arc<AtomicBool>,
    close_tx: tokio::sync::watch::Sender<bool>,
    dc_chat: DataChannel,
    control_sender: ControlSender,
    dc_ctrl_reliable: DataChannel,
    dc_ctrl_realtime: DataChannel,
    dc_file: DataChannel,
    video_sender: Arc<Mutex<Option<RtpSender>>>,
    viewer_max_preset: Arc<Mutex<Option<QualityPresetId>>>,
    last_allocation: Arc<Mutex<Option<ViewerBitrateAllocation>>>,
    share_epoch: Arc<AtomicU32>,
    sent_video_rate: Arc<Mutex<SentVideoRate>>,
    voice_rate: Arc<Mutex<VoiceRate>>,
    remote_description_set: bool,
    making_offer: bool,
    pending_remote_ice: Vec<IceCandidatePayload>,
    #[cfg(all(test, target_os = "macos"))]
    legacy_h264_order_for_test: bool,
}

impl PeerSession {
    pub fn new(
        factory: &PeerConnectionFactory,
        params: PeerSessionParams,
    ) -> Result<Self, LlError> {
        let PeerSessionParams {
            rtc_config,
            peer_id,
            polite,
            media_epoch,
            audio_source,
            share_audio_source,
            share_owner,
            remote_share_audio_cb,
            tap_source,
            local_peer_id,
            remote_audio_cb,
            chat_session,
            bitrate_controller,
            share_epoch,
            source_resolution,
            outbound_signal_tx,
            inbound_queue,
            inbound_generation,
            diagnostic_provider,
            diagnostic_response_handler,
        } = params;
        let pc = factory.create_peer_connection(rtc_config).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("create_peer_connection: {e}"))
        })?;
        let closed = Arc::new(AtomicBool::new(false));
        let (close_tx, close_rx) = tokio::sync::watch::channel(false);
        let inbound_event_tx =
            inbound_queue.peer(&peer_id, inbound_generation, Arc::clone(&closed));

        // Attach local Opus voice track upfront so initial SDP negotiates bidirectional audio.
        let local_voice = factory.create_audio_track("voice", audio_source);
        let voice_sender = pc
            .add_track(MediaStreamTrack::Audio(local_voice), &["voice-stream"])
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("add voice track failed: {e}"))
            })?;
        set_audio_network_priority(&voice_sender, Priority::High);

        let share_track = factory.create_audio_track("share-audio", share_audio_source);
        let share_sender = pc
            .add_track(
                MediaStreamTrack::Audio(share_track),
                &["share-audio-stream"],
            )
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("add share audio track: {e}"))
            })?;
        set_audio_network_priority(&share_sender, Priority::Medium);

        // Subscribe to inbound remote Opus audio tracks and pump decoded 48 kHz mono PCM.
        let track_peer = peer_id.clone();
        let track_cb = remote_audio_cb;
        let track_closed = Arc::clone(&closed);
        let owner_for_tracks = Arc::clone(&share_owner);
        let rt_handle = tokio::runtime::Handle::try_current().ok();
        pc.on_track(Some(Box::new(move |ev: TrackEvent| {
            if let MediaStreamTrack::Audio(remote_track) = ev.track {
                let track_id = MediaStreamTrack::Audio(remote_track.clone()).id();
                let stream_ids: Vec<_> = ev.streams.iter().map(|stream| stream.id()).collect();
                let is_share = track_id == "share-audio"
                    || stream_ids.iter().any(|id| id == "share-audio-stream");
                let is_voice =
                    track_id == "voice" || stream_ids.iter().any(|id| id == "voice-stream");
                // Require a recognized, unambiguous media lane; never route share as voice.
                if is_share == is_voice {
                    return;
                }
                let Some(handle) = rt_handle.clone() else {
                    return;
                };
                let peer_for_task = track_peer.clone();
                let cb_for_task = if is_share {
                    Arc::clone(&remote_share_audio_cb)
                } else {
                    Arc::clone(&track_cb)
                };
                let owner_for_task = Arc::clone(&owner_for_tracks);
                let closed_for_task = Arc::clone(&track_closed);
                let mut cancel = close_rx.clone();
                handle.spawn(async move {
                    let mut stream = NativeAudioStream::new(remote_track, 48_000, 1);
                    while !closed_for_task.load(Ordering::Acquire) {
                        let frame = tokio::select! { biased;
                            _ = cancel.changed() => break,
                            frame = stream.next() => frame,
                        };
                        let Some(frame) = frame else {
                            break;
                        };
                        if closed_for_task.load(Ordering::Acquire) {
                            break;
                        }
                        if is_share
                            && owner_for_task
                                .read()
                                .ok()
                                .and_then(|g| g.clone())
                                .as_deref()
                                != Some(&peer_for_task)
                        {
                            continue;
                        }
                        let cb_opt = cb_for_task.read().ok().and_then(|g| g.clone());
                        // A disconnected track may have been preempted while
                        // looking up the global callback. Never feed an old
                        // source into a callback installed by a new transport.
                        if closed_for_task.load(Ordering::Acquire) {
                            break;
                        }
                        if let Some(cb) = cb_opt {
                            cb(
                                &peer_for_task,
                                frame.data.as_ref(),
                                frame.sample_rate,
                                frame.num_channels,
                            );
                        }
                    }
                    stream.close();
                });
            }
        })));

        // Wire ICE candidates -> outbound signaling
        let ice_peer = peer_id.clone();
        let ice_tx = outbound_signal_tx;
        pc.on_ice_candidate(Some(Box::new(move |cand| {
            let _ = ice_tx.send(OutboundSignal::IceCandidate {
                to_peer_id: ice_peer.clone(),
                media_epoch,
                candidate: IceCandidatePayload {
                    sdp_mid: cand.sdp_mid(),
                    sdp_mline_index: cand.sdp_mline_index(),
                    candidate: cand.candidate(),
                },
            });
        })));

        // Wire PeerConnection state -> inbound events
        let state_peer = peer_id.clone();
        let state_tx = inbound_event_tx.clone();
        pc.on_connection_state_change(Some(Box::new(move |state| {
            let state_str = match state {
                PeerConnectionState::New => "new",
                PeerConnectionState::Connecting => "connecting",
                PeerConnectionState::Connected => "connected",
                PeerConnectionState::Disconnected => "disconnected",
                PeerConnectionState::Failed => "failed",
                PeerConnectionState::Closed => "closed",
            };
            let _ = state_tx.send(InboundMediaEvent::PeerConnectionStateChanged {
                peer_id: state_peer.clone(),
                state: state_str.to_owned(),
            });
        })));

        // Pre-create all 4 negotiated SCTP DataChannels (zero DCEP handshake latency)
        let dc_chat = pc
            .create_data_channel(DC_LABEL_CHAT, negotiated_dc_init(DC_ID_CHAT, true, None))
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("create dc chat: {e}"))
            })?;

        let dc_ctrl_reliable = pc
            .create_data_channel(
                DC_LABEL_CTRL_RELIABLE,
                negotiated_dc_init(DC_ID_CTRL_RELIABLE, true, None),
            )
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("create dc ctrl-reliable: {e}"))
            })?;

        let dc_ctrl_realtime = pc
            .create_data_channel(
                DC_LABEL_CTRL_REALTIME,
                negotiated_dc_init(DC_ID_CTRL_REALTIME, false, Some(0)),
            )
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("create dc ctrl-realtime: {e}"))
            })?;

        let dc_file = pc
            .create_data_channel(DC_LABEL_FILE, negotiated_dc_init(DC_ID_FILE, true, None))
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("create dc file: {e}"))
            })?;

        let video_sender: Arc<Mutex<Option<RtpSender>>> = Arc::new(Mutex::new(None));
        let viewer_max_preset: Arc<Mutex<Option<QualityPresetId>>> = Arc::new(Mutex::new(None));
        let last_allocation: Arc<Mutex<Option<ViewerBitrateAllocation>>> =
            Arc::new(Mutex::new(None));

        Self::wire_chat_dc(&dc_chat, &peer_id, chat_session, inbound_event_tx.clone());
        Self::wire_ctrl_reliable_dc(
            &dc_ctrl_reliable,
            &peer_id,
            bitrate_controller,
            Arc::clone(&share_epoch),
            share_owner,
            local_peer_id,
            tap_source,
            source_resolution,
            Arc::clone(&video_sender),
            Arc::clone(&viewer_max_preset),
            Arc::clone(&last_allocation),
            inbound_event_tx.clone(),
            diagnostic_provider,
            diagnostic_response_handler,
        );
        Self::wire_ctrl_realtime_dc(&dc_ctrl_realtime, &peer_id, inbound_event_tx.clone());
        Self::wire_file_dc(&dc_file, &peer_id, inbound_event_tx.clone());

        Ok(Self {
            peer_id,
            polite,
            media_epoch,
            pc,
            _factory: factory.clone(),
            tap_source,
            closed,
            close_tx,
            dc_chat,
            control_sender: ControlSender {
                ingress: inbound_event_tx,
                reliable: dc_ctrl_reliable.clone(),
                realtime: dc_ctrl_realtime.clone(),
                gate: Arc::new(Mutex::new(())),
                counters: Arc::new(ControlTransportCounters::default()),
            },
            dc_ctrl_reliable,
            dc_ctrl_realtime,
            dc_file,
            video_sender,
            viewer_max_preset,
            last_allocation,
            share_epoch,
            sent_video_rate: Arc::new(Mutex::new(SentVideoRate::default())),
            voice_rate: Arc::new(Mutex::new(VoiceRate::default())),
            remote_description_set: false,
            making_offer: false,
            pending_remote_ice: Vec::new(),
            #[cfg(all(test, target_os = "macos"))]
            legacy_h264_order_for_test: false,
        })
    }

    fn wire_open_event(
        dc: &DataChannel,
        peer_id: &str,
        label: &'static str,
        tx: crate::inbound::PeerIngress,
    ) {
        let peer = peer_id.to_owned();
        dc.on_state_change(Some(Box::new(move |state| {
            if state == DataChannelState::Open {
                let _ = tx.send(InboundMediaEvent::DataChannelOpen {
                    peer_id: peer.clone(),
                    label: label.to_owned(),
                });
            }
        })));
    }

    fn wire_chat_dc(
        dc: &DataChannel,
        peer_id: &str,
        chat_session: Arc<Mutex<ChatDcSession>>,
        tx: crate::inbound::PeerIngress,
    ) {
        Self::wire_open_event(dc, peer_id, DC_LABEL_CHAT, tx.clone());
        let peer = peer_id.to_owned();
        let dc_for_ack = dc.clone();
        dc.on_message(Some(Box::new(move |buf| {
            if !tx.is_current() {
                return;
            }
            let now = now_unix_ms();
            let (action, duplicate_ack) = {
                let Ok(mut guard) = chat_session.lock() else {
                    return;
                };
                let Ok(res) = guard.on_incoming_frame(&peer, buf.data, buf.binary, now) else {
                    return;
                };
                match res.action.as_ref() {
                    Some(ChatInboundAction::Text { msg_id, .. }) => {
                        guard.defer_receipt(&peer, msg_id)
                    }
                    Some(ChatInboundAction::Image(img)) => guard.defer_receipt(&peer, &img.msg_id),
                    _ => {}
                }
                let duplicate_ack = if res.action.is_none() {
                    res.reply_ack_json.filter(|ack| {
                        match serde_json::from_str::<ChatDcJsonMsg>(ack) {
                            Ok(ChatDcJsonMsg::Ack { msg_id, .. }) => {
                                !guard.receipt_pending(&msg_id)
                            }
                            _ => false,
                        }
                    })
                } else {
                    None
                };
                (res.action, duplicate_ack)
            };
            if let Some(ack) = duplicate_ack {
                if tx.is_current() {
                    let _ = dc_for_ack.send(ack.as_bytes(), false);
                }
            }
            match action {
                Some(ChatInboundAction::Text {
                    peer_id,
                    msg_id,
                    sent_at_ms,
                    body,
                }) => {
                    let id = msg_id.clone();
                    let _ = tx.send_chat(
                        InboundMediaEvent::ChatText {
                            peer_id,
                            msg_id,
                            sent_at_ms,
                            body,
                        },
                        dc_for_ack.clone(),
                        Arc::clone(&chat_session),
                        id,
                    );
                }
                Some(ChatInboundAction::Image(img)) => {
                    let id = img.msg_id.clone();
                    let _ = tx.send_chat(
                        InboundMediaEvent::ChatImage(img),
                        dc_for_ack.clone(),
                        Arc::clone(&chat_session),
                        id,
                    );
                }
                Some(ChatInboundAction::Ack {
                    peer_id,
                    msg_id,
                    ok,
                }) => {
                    let _ = tx.send(InboundMediaEvent::ChatAck {
                        peer_id,
                        msg_id,
                        ok,
                    });
                }
                None => {}
            }
        })));
    }

    #[allow(clippy::too_many_arguments)]
    fn wire_ctrl_reliable_dc(
        dc: &DataChannel,
        peer_id: &str,
        bitrate_controller: Arc<Mutex<MultiViewerBitrateController>>,
        share_epoch: Arc<AtomicU32>,
        share_owner: Arc<RwLock<Option<PeerId>>>,
        local_peer_id: PeerId,
        tap_source: u64,
        source_resolution: Arc<Mutex<Option<VideoResolution>>>,
        video_sender: Arc<Mutex<Option<RtpSender>>>,
        viewer_max_preset: Arc<Mutex<Option<QualityPresetId>>>,
        last_allocation: Arc<Mutex<Option<ViewerBitrateAllocation>>>,
        tx: crate::inbound::PeerIngress,
        diagnostic_provider: DiagnosticProvider,
        diagnostic_response_handler: DiagnosticResponseHandler,
    ) {
        Self::wire_open_event(dc, peer_id, DC_LABEL_CTRL_RELIABLE, tx.clone());
        let peer = peer_id.to_owned();
        let last_keyframe_request_ms = AtomicU64::new(0);
        let last_diagnostic_request_ms = AtomicU64::new(0);
        let diagnostic_dc = dc.clone();
        dc.on_message(Some(Box::new(move |buf| {
            if !tx.is_current() || buf.binary || buf.data.len() > DIAGNOSTIC_MAX_MESSAGE_BYTES {
                return;
            }
            // Immediate authenticated peer-to-peer keyframe message (works even before the
            // receiver has decoded its first frame). Decoder-triggered RTCP remains a fallback.
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(buf.data) {
                if value.get("t").and_then(|v| v.as_str()) == Some("diagnosticRequest") {
                    if buf.data.len() > CTRL_RELIABLE_MAX_MESSAGE_BYTES {
                        return;
                    }
                    let Some(request_id) = value.get("requestId").and_then(|v| v.as_str()) else {
                        return;
                    };
                    let now = now_unix_ms();
                    if now.saturating_sub(last_diagnostic_request_ms.load(Ordering::Acquire))
                        < 5_000
                    {
                        return;
                    }
                    last_diagnostic_request_ms.store(now, Ordering::Release);
                    let Some(report) = (diagnostic_provider)() else {
                        return;
                    };
                    let Ok(report_value) = serde_json::from_str::<serde_json::Value>(&report)
                    else {
                        return;
                    };
                    let response = serde_json::json!({
                        "t": "diagnosticResponse",
                        "requestId": request_id,
                        "report": report_value,
                    });
                    let Ok(encoded) = serde_json::to_vec(&response) else {
                        return;
                    };
                    if encoded.len() <= DIAGNOSTIC_MAX_MESSAGE_BYTES
                        && control_buffer_has_capacity(
                            diagnostic_dc.buffered_amount(),
                            encoded.len(),
                            DIAGNOSTIC_MAX_MESSAGE_BYTES as u64,
                        )
                    {
                        let _ = diagnostic_dc.send(&encoded, false);
                    }
                    return;
                }
                if value.get("t").and_then(|v| v.as_str()) == Some("diagnosticResponse") {
                    if buf.data.len() > DIAGNOSTIC_MAX_MESSAGE_BYTES {
                        return;
                    }
                    let Some(request_id) = value.get("requestId").and_then(|v| v.as_str()) else {
                        return;
                    };
                    let Some(report) = value.get("report") else {
                        return;
                    };
                    if let Ok(report) = serde_json::to_string(report) {
                        diagnostic_response_handler(request_id.to_owned(), report);
                    }
                    return;
                }
                if value.get("t").and_then(|v| v.as_str()) == Some("videoKeyframeRequest") {
                    let epoch = share_epoch.load(Ordering::Acquire);
                    let owner = share_owner.read().ok();
                    let allowed = owner.as_ref().and_then(|g| g.as_ref()) == Some(&local_peer_id)
                        && epoch != 0
                        && value.get("shareEpoch").and_then(|v| v.as_u64())
                            == Some(u64::from(epoch));
                    let now = now_unix_ms();
                    if allowed
                        && now.saturating_sub(last_keyframe_request_ms.load(Ordering::Acquire))
                            >= 500
                    {
                        last_keyframe_request_ms.store(now, Ordering::Release);
                        let _ = webrtc_sys::encoded_decoder_tap::ffi::generate_tap_sender_keyframe(
                            tap_source,
                        );
                    }
                    return;
                }
            }
            if let Ok(msg) = serde_json::from_slice::<CtrlReliableMsg>(buf.data) {
                if let CtrlReliableMsg::ViewerQualityPref {
                    share_epoch: msg_epoch,
                    max_preset_id,
                } = msg
                {
                    let current_epoch = share_epoch.load(Ordering::Acquire);
                    if current_epoch != 0 && msg_epoch == current_epoch {
                        if let Ok(mut max_guard) = viewer_max_preset.lock() {
                            *max_guard = Some(max_preset_id);
                        }
                        let applied = bitrate_controller.lock().ok().map(|mut ctrl| {
                            let eff = ctrl.set_viewer_quality_pref(&peer, max_preset_id);
                            let alloc = ctrl.allocation_for_viewer(&peer);
                            (eff, alloc)
                        });
                        if let Some((eff_preset, alloc)) = applied {
                            if let Ok(mut alloc_guard) = last_allocation.lock() {
                                *alloc_guard = Some(alloc.clone());
                            }
                            let src_res = source_resolution.lock().ok().and_then(|g| g.clone());
                            if let Ok(sender_guard) = video_sender.lock() {
                                if let Some(sender) = sender_guard.as_ref() {
                                    if let Err(err) = apply_allocation_to_sender(
                                        sender, &alloc, eff_preset, src_res,
                                    ) {
                                        warn!(
                                            peer = %peer,
                                            error = %err,
                                            "failed to apply inbound viewerQualityPref"
                                        );
                                    }
                                }
                            }
                        }
                    } else {
                        debug!(
                            peer = %peer,
                            msg_epoch,
                            current_epoch,
                            "ignoring stale inbound viewerQualityPref"
                        );
                    }
                }
                let _ = tx.send(InboundMediaEvent::CtrlReliable {
                    peer_id: peer.clone(),
                    msg,
                });
            }
        })));
    }

    fn wire_ctrl_realtime_dc(dc: &DataChannel, peer_id: &str, tx: crate::inbound::PeerIngress) {
        Self::wire_open_event(dc, peer_id, DC_LABEL_CTRL_REALTIME, tx.clone());
        let peer = peer_id.to_owned();
        dc.on_message(Some(Box::new(move |buf| {
            if !tx.is_current() || !buf.binary || buf.data.len() > CTRL_REALTIME_MAX_MESSAGE_BYTES {
                return;
            }
            if let Some(packet) = CtrlRealtimePacket::decode(buf.data) {
                let _ = tx.send(InboundMediaEvent::CtrlRealtime {
                    peer_id: peer.clone(),
                    packet,
                });
            }
        })));
    }

    fn wire_file_dc(dc: &DataChannel, peer_id: &str, tx: crate::inbound::PeerIngress) {
        Self::wire_open_event(dc, peer_id, DC_LABEL_FILE, tx.clone());
        dc.on_message(Some(Box::new(move |buf| {
            if buf.data.is_empty()
                || buf.data.len()
                    > crate::file_transfer::FILE_CHUNK_SIZE
                        + crate::file_transfer::FILE_CHUNK_HEADER_LEN
            {
                return;
            }
            let _ = tx.send_file(buf.data);
        })));
    }

    pub fn set_configuration(&self, config: RtcConfiguration) -> Result<(), LlError> {
        self.pc.set_configuration(config).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("set_configuration: {e}"))
        })
    }

    pub fn data_channel_open(&self, label: &str) -> bool {
        let dc = match label {
            DC_LABEL_CHAT => &self.dc_chat,
            DC_LABEL_CTRL_RELIABLE => &self.dc_ctrl_reliable,
            DC_LABEL_CTRL_REALTIME => &self.dc_ctrl_realtime,
            DC_LABEL_FILE => &self.dc_file,
            _ => return false,
        };
        dc.state() == DataChannelState::Open
    }

    /// Attaches a screen `NativeVideoSource`, enforces H.264 codec preference on the video
    /// transceiver, and applies the preset bitrate/framerate/degradation parameters.
    pub fn attach_video_track(
        &mut self,
        _factory: &PeerConnectionFactory,
        source: &NativeVideoSource,
        share_preset: QualityPresetId,
        encoder_preference: VideoEncoderPreference,
    ) -> Result<(), LlError> {
        // A PeerConnection must receive tracks created by the same factory
        // that created the connection. The engine also owns a bootstrap
        // factory for audio/initialization, but using it here after a peer
        // reconnect can create a track outside the peer's decoder/encoder
        // factory and leave the video m-line absent while capture/NVENC keeps
        // running. Always use the factory retained by this PeerSession.
        let factory = &self._factory;
        if let Ok(mut rate) = self.sent_video_rate.lock() {
            rate.reset();
        }
        let already_attached = self
            .video_sender
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        if already_attached {
            let track = factory.create_video_track("screen", source.clone());
            let guard = self
                .video_sender
                .lock()
                .map_err(|_| LlError::new(ErrorCode::Internal))?;
            if let Some(sender) = guard.as_ref() {
                #[cfg(target_os = "windows")]
                configure_windows_encoder(factory, sender, encoder_preference);
                sender
                    .set_track(Some(MediaStreamTrack::Video(track)))
                    .map_err(|e| {
                        LlError::with_detail(
                            ErrorCode::Internal,
                            format!("replace video track: {e}"),
                        )
                    })?;
                #[cfg(target_os = "windows")]
                {
                    reselect_windows_hardware_encoder(sender)?;
                }
            }
            drop(guard);
            self.prefer_h264_on_video_transceivers(factory, encoder_preference);
            return self.apply_video_preset(share_preset, Some(source.video_resolution()));
        }

        let track = factory.create_video_track("screen", source.clone());
        let sender = self
            .pc
            .add_track(MediaStreamTrack::Video(track), &["screen-stream"])
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("add video track: {e}"))
            })?;

        #[cfg(target_os = "windows")]
        {
            configure_windows_encoder(factory, &sender, encoder_preference);
            reselect_windows_hardware_encoder(&sender)?;
        }
        self.prefer_h264_on_video_transceivers(factory, encoder_preference);
        if let Ok(mut guard) = self.video_sender.lock() {
            *guard = Some(sender);
        }
        self.apply_video_preset(share_preset, Some(source.video_resolution()))
    }

    /// Switch an already attached Windows sender to the pre-encoded passthrough
    /// backend once WGC has produced a native H.264 access unit. Selecting the
    /// ordinary hardware backend for the initial track is intentional: it
    /// keeps synthetic/raw capture working until the native GPU path proves it
    /// is active.
    #[cfg(target_os = "windows")]
    pub fn activate_native_encoded_video_backend(&self) {
        if let Ok(guard) = self.video_sender.lock() {
            if let Some(sender) = guard.as_ref() {
                sender.set_video_encoder_backend(
                    libwebrtc::rtp_sender::VideoEncoderBackend::PreEncoded,
                );
                // SetEncoderSelector is only consulted when libwebrtc creates
                // the encoder. Re-applying the current track is required here;
                // otherwise the sender keeps the already-created MF raw-frame
                // encoder and the first native access unit is still reported as
                // the CPU I420 path.
                if let Some(track) = sender.track() {
                    if let Err(error) = sender.set_track(Some(track)) {
                        warn!(%error, "failed to reselect pre-encoded Windows video backend");
                    }
                }
            }
        }
    }

    /// Removes the attached screen video track if present.
    pub fn detach_video_track(&mut self) -> Result<(), LlError> {
        if let Ok(mut rate) = self.sent_video_rate.lock() {
            rate.reset();
        }
        let sender = self
            .video_sender
            .lock()
            .map_err(|_| LlError::new(ErrorCode::Internal))?
            .clone();
        if let Some(sender) = sender {
            // Clear track before removing sender so an error is fail-closed. Keep the
            // sender handle on error to permit explicit retry/cleanup.
            sender.set_track(None).map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("clear video track: {e}"))
            })?;
            self.pc.remove_track(sender).map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("remove video track: {e}"))
            })?;
            if let Ok(mut g) = self.video_sender.lock() {
                *g = None;
            }
        }
        Ok(())
    }

    pub(crate) async fn rollback_local_offer(&mut self) -> Result<(), LlError> {
        if self.pc.signaling_state() == SignalingState::HaveLocalOffer {
            let rollback = SessionDescription::parse("", SdpType::Rollback).map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("parse rollback: {e}"))
            })?;
            self.pc.set_local_description(rollback).await.map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("rollback local offer: {e}"))
            })?;
        }
        Ok(())
    }

    fn prefer_h264_on_video_transceivers(
        &self,
        factory: &PeerConnectionFactory,
        _encoder_preference: VideoEncoderPreference,
    ) {
        let sender_caps = factory.get_rtp_sender_capabilities(MediaType::Video);
        let h264_codecs: Vec<_> = sender_caps
            .codecs
            .into_iter()
            .filter(|c| c.mime_type.eq_ignore_ascii_case("video/H264"))
            .collect();
        // A Windows hardware MFT currently advertises only constrained baseline,
        // packetization-mode=1. Selecting an unconstrained software profile
        // prevents the explicit hardware backend from ever creating an encoder.
        #[cfg(target_os = "windows")]
        let h264_codecs = if _encoder_preference == VideoEncoderPreference::Hardware {
            h264_codecs
                .into_iter()
                .filter(|codec| windows_hardware_h264_profile(codec.sdp_fmtp_line.as_deref()))
                .collect::<Vec<_>>()
        } else {
            h264_codecs
        };
        // The native Mac VideoToolbox H.264 factory advertises packetization-mode=1
        // constrained-high and constrained-baseline. libwebrtc's combined capability
        // list otherwise starts with unconstrained OpenH264 software profiles.
        // Prefer hardware-compatible formats without removing fallback formats,
        // so peers that cannot decode them still negotiate normally.
        #[cfg(all(test, target_os = "macos"))]
        let legacy_order = self.legacy_h264_order_for_test;
        #[cfg(all(not(test), target_os = "macos"))]
        let legacy_order = false;
        #[cfg(target_os = "macos")]
        let h264_codecs = {
            let mut codecs = h264_codecs;
            if !legacy_order {
                codecs.sort_by_key(|codec| mac_h264_profile_rank(codec.sdp_fmtp_line.as_deref()));
            }
            codecs
        };
        #[cfg(target_os = "macos")]
        let remote_sdp = if legacy_order {
            None
        } else {
            self.pc
                .current_remote_description()
                .map(|desc| desc.to_string())
        };
        if h264_codecs.is_empty() {
            warn!(peer = %self.peer_id, "no H.264 sender codecs reported by libwebrtc");
            return;
        }
        for tr in self.pc.transceivers() {
            if matches!(tr.sender().track(), Some(MediaStreamTrack::Video(_))) {
                // A re-used video transceiver may have been the remote's sender.
                // Its prior codec preference can override our new offer order in
                // the answer. Only narrow to the exact hardware-compatible
                // profiles already advertised by this video's receiving MID.
                #[cfg(target_os = "macos")]
                let preferred = tr
                    .mid()
                    .zip(remote_sdp.as_deref())
                    .map(|(mid, sdp)| select_known_remote_hardware_codecs(&h264_codecs, sdp, &mid))
                    .unwrap_or_else(|| h264_codecs.clone());
                #[cfg(not(target_os = "macos"))]
                let preferred = h264_codecs.clone();
                if let Err(e) = tr.set_codec_preferences(preferred) {
                    warn!(peer = %self.peer_id, error = %e, "set_codec_preferences(H264) failed");
                }
            }
        }
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn emulate_legacy_h264_order(&mut self) {
        self.legacy_h264_order_for_test = true;
    }

    pub fn viewer_max_preset(&self) -> Option<QualityPresetId> {
        self.viewer_max_preset.lock().ok().and_then(|g| *g)
    }

    pub fn last_allocation(&self) -> Option<ViewerBitrateAllocation> {
        self.last_allocation.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_viewer_max_preset(
        &mut self,
        max_preset: QualityPresetId,
        share_preset: QualityPresetId,
        source_resolution: Option<VideoResolution>,
    ) -> Result<(), LlError> {
        if let Ok(mut guard) = self.viewer_max_preset.lock() {
            *guard = Some(max_preset);
        }
        self.apply_video_preset(share_preset, source_resolution)
    }

    /// Applies an independent [`ViewerBitrateAllocation`] to this peer's video `RtpSender`
    /// and PeerConnection bandwidth estimator without affecting any other viewer.
    pub fn apply_bitrate_allocation(
        &self,
        alloc: &ViewerBitrateAllocation,
        effective_preset: QualityPresetId,
        source_resolution: Option<VideoResolution>,
    ) -> Result<(), LlError> {
        if let Ok(mut guard) = self.last_allocation.lock() {
            *guard = Some(alloc.clone());
        }

        let sender_guard = self.video_sender.lock().map_err(|_| {
            LlError::with_detail(ErrorCode::Internal, "video_sender mutex poisoned")
        })?;
        if let Some(sender) = sender_guard.as_ref() {
            apply_allocation_to_sender(sender, alloc, effective_preset, source_resolution)?;
        }

        // The per-track allocation caps video payload only. The connection
        // also carries voice, shared audio and protocol/FEC traffic. Do not
        // force the estimator to keep sending a preset's minimum video rate.
        if let Err(error) = self
            .pc
            .set_bitrate(voice_first_connection_bitrate(alloc.target_bitrate_kbps))
        {
            warn!(peer = %self.peer_id, %error, "failed to apply connection bitrate headroom");
        }

        Ok(())
    }

    /// Applies preset bitrate/framerate/degradation parameters to this peer's video `RtpSender`
    /// and connection-level bandwidth estimator.
    pub fn apply_video_preset(
        &self,
        share_preset: QualityPresetId,
        source_resolution: Option<VideoResolution>,
    ) -> Result<(), LlError> {
        let eff_preset = effective_viewer_preset(share_preset, self.viewer_max_preset());
        let spec = eff_preset.spec();
        let alloc = ViewerBitrateAllocation {
            peer_id: self.peer_id.clone(),
            target_bitrate_kbps: spec.max_bitrate_kbps,
            target_fps: spec.fps,
            scale_resolution_down_by: 1.0,
            quality_state: crate::bitrate::QUALITY_STATE_STABLE.to_owned(),
        };
        self.apply_bitrate_allocation(&alloc, eff_preset, source_resolution)
    }

    /// Creates an SDP offer, sets local description, and computes `dtlsProof` when `auth` is present.
    pub async fn create_offer(
        &mut self,
        auth: Option<&RoomMediaAuth>,
        ice_restart: bool,
    ) -> Result<OutboundSignal, LlError> {
        if auth.is_none() {
            return Err(LlError::new(ErrorCode::PeerDtlsAuthFail));
        }
        self.making_offer = true;
        let opts = OfferOptions {
            ice_restart,
            offer_to_receive_audio: None,
            offer_to_receive_video: None,
        };
        let offer_res = self.pc.create_offer(opts).await;
        let offer = match offer_res {
            Ok(o) => o,
            Err(e) => {
                self.making_offer = false;
                return Err(LlError::with_detail(
                    ErrorCode::Internal,
                    format!("create_offer: {e}"),
                ));
            }
        };

        let raw_sdp = offer.to_string();
        let (final_offer, sdp_str) =
            if raw_sdp.contains("m=video ") && !verify_zero_playout_delay(&raw_sdp) {
                let munged = inject_playout_delay_ext(&raw_sdp);
                match SessionDescription::parse(&munged, SdpType::Offer) {
                    Ok(parsed) => (parsed, munged),
                    Err(_) => (offer, raw_sdp),
                }
            } else {
                (offer, raw_sdp)
            };
        let set_res = self.pc.set_local_description(final_offer).await;
        self.making_offer = false;
        set_res.map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("set_local_description: {e}"))
        })?;

        let dtls_proof = Self::compute_local_proof(&sdp_str, auth)?;

        Ok(OutboundSignal::Sdp {
            to_peer_id: self.peer_id.clone(),
            media_epoch: self.media_epoch,
            sdp_type: "offer".to_owned(),
            sdp: sdp_str,
            dtls_proof,
        })
    }

    /// Verifies remote `dtlsProof` (BEFORE `setRemoteDescription`), handles Perfect Negotiation
    /// glare, applies the remote SDP, flushes buffered ICE candidates, and returns an Answer when
    /// processing an Offer.
    pub async fn handle_remote_sdp(
        &mut self,
        from_peer_id: &str,
        media_epoch: MediaEpoch,
        sdp_type_str: &str,
        sdp: &str,
        dtls_proof: Option<&str>,
        auth: Option<&RoomMediaAuth>,
    ) -> Result<Option<OutboundSignal>, LlError> {
        // Hard security gate: verify DTLS fingerprint HMAC BEFORE touching libwebrtc.
        if from_peer_id != self.peer_id || media_epoch == 0 {
            return Err(LlError::new(ErrorCode::PeerDtlsAuthFail));
        }
        {
            let auth_ctx = auth.ok_or_else(|| LlError::new(ErrorCode::PeerDtlsAuthFail))?;
            let proof = dtls_proof.ok_or_else(|| LlError::new(ErrorCode::PeerDtlsAuthFail))?;
            let remote_fp = extract_sdp_dtls_fingerprint(sdp)
                .ok_or_else(|| LlError::new(ErrorCode::PeerDtlsAuthFail))?;
            ll_crypto::verify_dtls_proof(
                &auth_ctx.room_auth_key,
                &auth_ctx.room_id,
                from_peer_id,
                &remote_fp,
                proof,
            )?;
        }

        // A PeerSession is recreated with a monotonically increasing media
        // epoch on reconnect.  Delayed SDP from the previous session must not
        // be applied to the new RTCPeerConnection: doing so can move the
        // signaling state backwards after a share/source transition and leave
        // the sender/receiver m-lines out of sync.  Newer epochs are allowed
        // because the remote side may reconnect first; the answer below then
        // carries the adopted epoch back to it.
        if is_stale_media_epoch(media_epoch, self.media_epoch) {
            debug!(
                peer = %self.peer_id,
                incoming_epoch = media_epoch,
                current_epoch = self.media_epoch,
                "ignoring stale remote SDP media epoch"
            );
            return Ok(None);
        }

        let sdp_type: SdpType = sdp_type_str.parse().map_err(|_| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                format!("unknown SDP type: {sdp_type_str}"),
            )
        })?;

        let desc = SessionDescription::parse(sdp, sdp_type).map_err(|e| {
            LlError::with_detail(ErrorCode::InvalidState, format!("parse remote SDP: {e}"))
        })?;

        let is_offer = sdp_type == SdpType::Offer;
        let offer_collision =
            is_offer && (self.making_offer || self.pc.signaling_state() != SignalingState::Stable);

        if offer_collision {
            if !self.polite {
                debug!(peer = %self.peer_id, "impolite peer ignoring colliding remote offer");
                return Ok(None);
            }
            debug!(peer = %self.peer_id, "polite peer rolling back local offer on glare");
            if let Ok(rollback) = SessionDescription::parse("", SdpType::Rollback) {
                let _ = self.pc.set_local_description(rollback).await;
            }
        }

        if media_epoch > self.media_epoch {
            self.media_epoch = media_epoch;
        }

        self.pc.set_remote_description(desc).await.map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("set_remote_description: {e}"))
        })?;
        self.remote_description_set = true;

        // Drain any remote ICE candidates that arrived before remote description.
        let buffered = std::mem::take(&mut self.pending_remote_ice);
        for cand in buffered {
            let _ = self.apply_ice_candidate_now(&cand).await;
        }

        if is_offer {
            let answer = self
                .pc
                .create_answer(AnswerOptions::default())
                .await
                .map_err(|e| {
                    LlError::with_detail(ErrorCode::Internal, format!("create_answer: {e}"))
                })?;
            let raw_answer_sdp = answer.to_string();
            let (final_answer, answer_sdp) = if raw_answer_sdp.contains("m=video ")
                && !verify_zero_playout_delay(&raw_answer_sdp)
            {
                let munged = inject_playout_delay_ext(&raw_answer_sdp);
                match SessionDescription::parse(&munged, SdpType::Answer) {
                    Ok(parsed) => (parsed, munged),
                    Err(_) => (answer, raw_answer_sdp),
                }
            } else {
                (answer, raw_answer_sdp)
            };
            self.pc
                .set_local_description(final_answer)
                .await
                .map_err(|e| {
                    LlError::with_detail(
                        ErrorCode::Internal,
                        format!("set_local_description(answer): {e}"),
                    )
                })?;
            let proof = Self::compute_local_proof(&answer_sdp, auth)?;
            return Ok(Some(OutboundSignal::Sdp {
                to_peer_id: self.peer_id.clone(),
                media_epoch: self.media_epoch,
                sdp_type: "answer".to_owned(),
                sdp: answer_sdp,
                dtls_proof: proof,
            }));
        }

        Ok(None)
    }

    fn compute_local_proof(
        sdp: &str,
        auth: Option<&RoomMediaAuth>,
    ) -> Result<Option<String>, LlError> {
        let auth_ctx = auth.ok_or_else(|| LlError::new(ErrorCode::PeerDtlsAuthFail))?;
        let local_fp = extract_sdp_dtls_fingerprint(sdp).ok_or_else(|| {
            LlError::with_detail(ErrorCode::Internal, "local SDP missing DTLS fingerprint")
        })?;
        Ok(Some(ll_crypto::compute_dtls_proof(
            &auth_ctx.room_auth_key,
            &auth_ctx.room_id,
            &auth_ctx.self_peer_id,
            &local_fp,
        )))
    }

    pub async fn add_remote_ice_candidate(
        &mut self,
        candidate: IceCandidatePayload,
    ) -> Result<(), LlError> {
        if !self.remote_description_set {
            if self.pending_remote_ice.len() >= 256 {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "too many queued ICE candidates",
                ));
            }
            self.pending_remote_ice.push(candidate);
            return Ok(());
        }
        self.apply_ice_candidate_now(&candidate).await
    }

    async fn apply_ice_candidate_now(
        &self,
        candidate: &IceCandidatePayload,
    ) -> Result<(), LlError> {
        let parsed = IceCandidate::parse(
            &candidate.sdp_mid,
            candidate.sdp_mline_index,
            &candidate.candidate,
        )
        .map_err(|e| {
            LlError::with_detail(ErrorCode::InvalidState, format!("parse ICE candidate: {e}"))
        })?;
        self.pc.add_ice_candidate(parsed).await.map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("add_ice_candidate: {e}"))
        })
    }

    pub fn send_chat_json(&self, json: &str) -> Result<(), LlError> {
        if self.dc_chat.state() != DataChannelState::Open {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!("chat DataChannel not open for peer {}", self.peer_id),
            ));
        }
        self.dc_chat
            .send(json.as_bytes(), false)
            .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("send chat text: {e}")))
    }

    /// Sends one binary image chunk over `chat` DC, applying gentle SCTP backpressure
    /// so large (up to 10 MiB) image transfers never overflow the SCTP send buffer.
    pub fn chat_channel(&self) -> DataChannel {
        self.dc_chat.clone()
    }
    pub fn file_channel(&self) -> DataChannel {
        self.dc_file.clone()
    }
    pub async fn send_chat_binary_chunk(&self, chunk: &[u8]) -> Result<(), LlError> {
        Self::send_binary_channel(&self.dc_chat, chunk).await
    }
    pub(crate) async fn send_binary_channel(dc: &DataChannel, chunk: &[u8]) -> Result<(), LlError> {
        for _ in 0..SCTP_BACKPRESSURE_MAX_WAIT_ITERS {
            if dc.state() != DataChannelState::Open {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "data channel closed",
                ));
            }
            if dc.buffered_amount() <= SCTP_BACKPRESSURE_THRESHOLD_BYTES {
                return dc.send(chunk, true).map_err(|e| {
                    LlError::with_detail(ErrorCode::Internal, format!("send binary chunk: {e}"))
                });
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "data channel backpressure timeout",
        ))
    }

    pub fn request_remote_keyframe(&self, epoch: u32) -> Result<(), LlError> {
        self.control_sender.request_remote_keyframe(epoch)
    }

    pub fn generate_local_keyframe(&self) -> bool {
        webrtc_sys::encoded_decoder_tap::ffi::generate_tap_sender_keyframe(self.tap_source)
    }

    pub(crate) fn control_sender(&self) -> ControlSender {
        self.control_sender.clone()
    }

    pub fn send_ctrl_reliable(&self, msg: &CtrlReliableMsg) -> Result<(), LlError> {
        self.control_sender.send_ctrl_reliable(msg)
    }

    /// Sends a bounded non-input JSON message on the reliable control channel.
    /// Diagnostic exchange messages are authenticated by the already-established
    /// peer connection and must never fault the remote-input safety watchdog.
    pub fn send_ctrl_json(&self, value: &serde_json::Value) -> Result<(), LlError> {
        if !self.control_sender.ingress.is_current()
            || self.dc_ctrl_reliable.state() != DataChannelState::Open
        {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "ctrl-reliable DataChannel not open",
            ));
        }
        let json = serde_json::to_vec(value).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("serialize diagnostic: {e}"))
        })?;
        if json.len() > DIAGNOSTIC_MAX_MESSAGE_BYTES
            || !control_buffer_has_capacity(
                self.dc_ctrl_reliable.buffered_amount(),
                json.len(),
                DIAGNOSTIC_MAX_MESSAGE_BYTES as u64,
            )
        {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "diagnostic response backpressure",
            ));
        }
        self.dc_ctrl_reliable
            .send(&json, false)
            .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("send diagnostic: {e}")))
    }

    pub fn send_ctrl_realtime(&self, pkt: &CtrlRealtimePacket) -> Result<(), LlError> {
        self.control_sender.send_ctrl_realtime(pkt)
    }

    pub fn send_file_bytes(&self, bytes: &[u8]) -> Result<(), LlError> {
        if self.dc_file.state() != DataChannelState::Open {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!("file DataChannel not open for peer {}", self.peer_id),
            ));
        }
        self.dc_file
            .send(bytes, true)
            .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("send file bytes: {e}")))
    }

    pub fn connection_state(&self) -> PeerConnectionState {
        self.pc.connection_state()
    }

    /// Collects WebRTC stats for this peer and maps them into `MediaStatsSummary`.
    pub fn collect_stats(
        &self,
        preset: QualityPresetId,
    ) -> impl std::future::Future<Output = Option<MediaStatsSummary>> + Send + 'static {
        // Snapshot owned handles/settings, so the engine can drop its global map lock
        // before waiting for a native asynchronous stats callback.
        let pc = self.pc.clone();
        let sender = self
            .video_sender
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        let allocation = self.last_allocation();
        let viewer_preset = self.viewer_max_preset();
        let sent_rate = Arc::clone(&self.sent_video_rate);
        let voice_rate = Arc::clone(&self.voice_rate);
        let closed = Arc::clone(&self.closed);
        let share_epoch = Arc::clone(&self.share_epoch);
        let epoch = share_epoch.load(Ordering::Acquire);
        let generation = sent_rate.lock().ok().map(|rate| rate.generation);
        async move {
            // The PC-wide report includes retired senders and the receiver's
            // passthrough decoder (which intentionally reports 2x2 dummy frames).
            // Query only the currently attached sender for outbound video, in
            // parallel with the PC report needed for ICE and voice statistics.
            let (stats, sender_stats) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(2), pc.get_stats()),
                async {
                    match sender.as_ref() {
                        Some(sender) => {
                            tokio::time::timeout(Duration::from_secs(2), sender.get_stats())
                                .await
                                .ok()
                                .and_then(Result::ok)
                                .unwrap_or_default()
                        }
                        None => Vec::new(),
                    }
                }
            );
            let stats = stats.ok()?.ok()?;
            if closed.load(Ordering::Acquire) {
                return None;
            }
            let mids = voice_mids(&pc);
            let voice_transport = voice_rate.lock().ok().and_then(|mut rate| {
                voice_transport_details(&stats, &mids, &mut rate, Instant::now())
            });
            let outbound = video_outbound(&sender_stats);
            let mut selected = selected_ice_route_details(&stats, outbound);
            let connection_type = selected.connection_type.to_owned();
            let rtt_ms = selected.rtt_ms;
            let mut encoder_details =
                outbound.map(|ob| encoder_details(&sender_stats, ob, allocation.as_ref()));
            let (width, height) = outbound_video_dimensions(outbound);
            let mut fps = outbound.map_or(0, |ob| ob.outbound.frames_per_second.round() as u32);
            let video_bytes_sent = outbound.map_or(0, |ob| ob.sent.bytes_sent);
            let mut loss_pct = 0.0f32;
            let limited = outbound.is_some_and(|ob| {
                ob.outbound.quality_limitation_reason != QualityLimitationReason::None
            });

            for st in &stats {
                match st {
                    RtcStats::InboundRtp(ib) if ib.stream.kind == "video" && sender.is_none() => {
                        let total =
                            ib.received.packets_received as i64 + ib.received.packets_lost.max(0);
                        if total > 0 {
                            loss_pct =
                                (ib.received.packets_lost.max(0) as f32 / total as f32) * 100.0;
                        }
                    }
                    RtcStats::RemoteInboundRtp(rib)
                        if outbound.is_some_and(|ob| ob.rtc.id == rib.remote_inbound.local_id)
                            && rib.stream.kind == "video"
                            && rib.remote_inbound.fraction_lost > 0.0 =>
                    {
                        loss_pct = loss_pct.max((rib.remote_inbound.fraction_lost * 100.0) as f32);
                    }
                    _ => {}
                }
            }

            let bitrate_kbps = if let (Some(generation), Ok(mut rate)) =
                (generation, sent_rate.lock())
            {
                if share_epoch.load(Ordering::Acquire) == epoch && generation == rate.generation {
                    let at = Instant::now();
                    if let (Some(id), Some(details)) = (selected.pair_id, selected.details.as_mut())
                    {
                        (details.tx_kbps, details.rx_kbps) =
                            rate.pair
                                .sample(id, at, details.bytes_sent, details.bytes_received);
                    } else {
                        rate.pair = PairRate::default();
                    }
                    if let (Some(ob), Some(details)) = (outbound, encoder_details.as_mut()) {
                        if rate.stream_id.as_deref() != Some(ob.rtc.id.as_str()) {
                            // SSRC/encoding changes cannot share a byte-rate baseline.
                            rate.last = None;
                            rate.kbps = 0;
                            rate.stream_id = Some(ob.rtc.id.clone());
                        }
                        (details.encoded_fps, details.mean_encode_ms) = rate.encoder.sample(
                            epoch,
                            &ob.rtc.id,
                            at,
                            ob.outbound.frames_encoded,
                            ob.outbound.total_encode_time,
                        );
                        // Some native encoders expose sent-frame counters but no
                        // usable encoder counters. Use measured RTP cadence for
                        // overall FPS without presenting it as encoding cadence.
                        let (sent_fps, _) = rate.sent_frames.sample(
                            epoch,
                            &ob.rtc.id,
                            at,
                            ob.outbound.frames_sent,
                            0.0,
                        );
                        if fps == 0 {
                            fps = sent_fps.unwrap_or(0);
                        }
                    } else {
                        rate.encoder = EncoderRate::default();
                        rate.sent_frames = EncoderRate::default();
                        rate.stream_id = None;
                        rate.last = None;
                        rate.kbps = 0;
                    }
                    if outbound.is_some() {
                        rate.sample(generation, epoch, at, video_bytes_sent)
                    } else {
                        0
                    }
                } else {
                    // The asynchronous native callback raced a share transition.
                    // Do not publish dimensions or counters from a retired sender.
                    return None;
                }
            } else {
                return None;
            };

            // The native outbound-rtp `framesPerSecond` field is a separate
            // WebRTC estimate and can lag or describe only one simulcast layer
            // (e.g. 22 fps while the frame/encode counters are 52 fps). For a
            // sharer, prefer the counter-derived encoded rate when available;
            // this is the same one-second window used by encoder diagnostics
            // and prevents the UI from reporting a stale layer estimate.
            fps = effective_video_fps(
                fps,
                encoder_details
                    .as_ref()
                    .and_then(|details| details.encoded_fps),
            );

            let observed_encoder_shortfall = encoder_details.as_mut().is_some_and(|details| {
                let measured = details.encoded_fps.unwrap_or(fps);
                details.fps_below_target = details.sender_target_fps.map(|target| {
                    target > 0 && measured.saturating_mul(4) < target.saturating_mul(3)
                });
                // A static screen is allowed to be quiet. Only call low FPS
                // degradation when native source produces materially more frames.
                details.source_fps.is_some_and(|source| {
                    source >= 10 && measured.saturating_mul(4) < source.saturating_mul(3)
                })
            });
            let quality_state =
                if limited || observed_encoder_shortfall || loss_pct >= 5.0 || rtt_ms >= 250 {
                    "degraded".to_owned()
                } else if let Some(alloc) = allocation {
                    alloc.quality_state
                } else {
                    "stable".to_owned()
                };

            Some(MediaStatsSummary {
                preset: effective_viewer_preset(preset, viewer_preset),
                connection_type,
                width,
                height,
                fps,
                bitrate_kbps,
                rtt_ms,
                loss_pct,
                quality_state,
                ice_route_details: selected.details,
                encoder_details,
                voice_transport,
                video_inbound: video_inbound(&stats),
            })
        }
    }

    pub fn close(&self) {
        {
            // Linearize close against an already-cloned sender. After this point
            // every new send on this transport fails even if the native channel
            // has not yet finished closing.
            let _send = self
                .control_sender
                .gate
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.closed.store(true, Ordering::Release);
        }
        self.close_tx.send_replace(true);
        self.dc_chat.close();
        self.dc_ctrl_reliable.close();
        self.dc_ctrl_realtime.close();
        self.dc_file.close();
        self.pc.close();
    }
}

#[inline]
fn is_stale_media_epoch(incoming: MediaEpoch, current: MediaEpoch) -> bool {
    incoming < current
}

/// A cloneable, generation-scoped sender, independent of SDP/ICE's async peer map.
#[derive(Clone)]
pub(crate) struct ControlSender {
    ingress: crate::inbound::PeerIngress,
    reliable: DataChannel,
    realtime: DataChannel,
    gate: Arc<Mutex<()>>,
    counters: Arc<ControlTransportCounters>,
}

/// Aggregate, local-only control transport diagnostics. The send duration ends
/// when the native SDK accepts the enqueue; it is not a remote delivery RTT.
#[derive(Debug, Default, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlTransportStats {
    pub attempts: u64,
    pub failures: u64,
    pub motion_drops: u64,
    pub max_gate_wait_us: u64,
    pub max_send_us: u64,
    pub max_buffered_bytes: u64,
}

impl ControlTransportStats {
    pub(crate) fn merge(&mut self, peer: Self) {
        self.attempts = self.attempts.saturating_add(peer.attempts);
        self.failures = self.failures.saturating_add(peer.failures);
        self.motion_drops = self.motion_drops.saturating_add(peer.motion_drops);
        self.max_gate_wait_us = self.max_gate_wait_us.max(peer.max_gate_wait_us);
        self.max_send_us = self.max_send_us.max(peer.max_send_us);
        self.max_buffered_bytes = self.max_buffered_bytes.max(peer.max_buffered_bytes);
    }
}

#[derive(Default)]
struct ControlTransportCounters {
    attempts: AtomicU64,
    failures: AtomicU64,
    motion_drops: AtomicU64,
    max_gate_wait_us: AtomicU64,
    max_send_us: AtomicU64,
    max_buffered_bytes: AtomicU64,
}

fn elapsed_us(start: Instant) -> u64 {
    start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

impl ControlSender {
    pub(crate) fn transport_stats(&self) -> Option<ControlTransportStats> {
        self.ingress
            .transport_is_current()
            .then(|| ControlTransportStats {
                attempts: self.counters.attempts.load(Ordering::Relaxed),
                failures: self.counters.failures.load(Ordering::Relaxed),
                motion_drops: self.counters.motion_drops.load(Ordering::Relaxed),
                max_gate_wait_us: self.counters.max_gate_wait_us.load(Ordering::Relaxed),
                max_send_us: self.counters.max_send_us.load(Ordering::Relaxed),
                max_buffered_bytes: self.counters.max_buffered_bytes.load(Ordering::Relaxed),
            })
    }

    fn buffered_amount(&self, dc: &DataChannel) -> u64 {
        let buffered = dc.buffered_amount();
        self.counters
            .max_buffered_bytes
            .fetch_max(buffered, Ordering::Relaxed);
        buffered
    }

    fn with_current<T>(&self, send: impl FnOnce() -> Result<T, LlError>) -> Result<T, LlError> {
        let start = Instant::now();
        self.counters.attempts.fetch_add(1, Ordering::Relaxed);
        let result = (|| {
            let _send = self
                .gate
                .lock()
                .map_err(|_| LlError::new(ErrorCode::Internal))?;
            self.ingress
                .with_current_outbound(|| {
                    self.counters
                        .max_gate_wait_us
                        .fetch_max(elapsed_us(start), Ordering::Relaxed);
                    let send_start = Instant::now();
                    let result = send();
                    self.counters
                        .max_send_us
                        .fetch_max(elapsed_us(send_start), Ordering::Relaxed);
                    result
                })
                .unwrap_or_else(|| {
                    Err(LlError::with_detail(
                        ErrorCode::InvalidState,
                        "control transport is no longer current",
                    ))
                })
        })();
        if result.is_err() {
            self.counters.failures.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    fn request_remote_keyframe(&self, epoch: u32) -> Result<(), LlError> {
        self.with_current(|| self.request_remote_keyframe_inner(epoch))
    }

    fn request_remote_keyframe_inner(&self, epoch: u32) -> Result<(), LlError> {
        if !self.ingress.is_current() || self.reliable.state() != DataChannelState::Open {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "keyframe request channel not ready",
            ));
        }
        let json = serde_json::json!({"t":"videoKeyframeRequest","shareEpoch":epoch}).to_string();
        if !control_buffer_has_capacity(
            self.buffered_amount(&self.reliable),
            json.len(),
            CTRL_RELIABLE_MAX_BUFFER_BYTES / 2,
        ) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "keyframe request backpressure",
            ));
        }
        self.reliable.send(json.as_bytes(), false).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("request keyframe: {e}"))
        })
    }

    pub(crate) fn send_ctrl_reliable(&self, msg: &CtrlReliableMsg) -> Result<(), LlError> {
        let is_input = !matches!(msg, CtrlReliableMsg::ViewerQualityPref { .. });
        let result = self.with_current(|| {
            let result = self.send_ctrl_reliable_inner(msg);
            // Never silently discard a reliable input edge. Fault this exact
            // peer before permitting another send on the same transport.
            if is_input && result.is_err() {
                self.ingress.overload();
            }
            result
        });
        // A poisoned gate must fail closed as well. A stale sender's overload
        // is ignored by the transport-generation/peer-instance check.
        if is_input && result.is_err() {
            self.ingress.overload();
        }
        result
    }

    fn send_ctrl_reliable_inner(&self, msg: &CtrlReliableMsg) -> Result<(), LlError> {
        let is_input = !matches!(msg, CtrlReliableMsg::ViewerQualityPref { .. });
        if !self.ingress.is_current() || self.reliable.state() != DataChannelState::Open {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "ctrl-reliable DataChannel not open",
            ));
        }
        let json = serde_json::to_string(msg).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("serialize ctrl-reliable: {e}"))
        })?;
        if json.len() > CTRL_RELIABLE_MAX_MESSAGE_BYTES {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "ctrl-reliable message too large",
            ));
        }
        let limit = if is_input {
            CTRL_RELIABLE_MAX_BUFFER_BYTES
        } else {
            CTRL_RELIABLE_MAX_BUFFER_BYTES / 2
        };
        if !control_buffer_has_capacity(self.buffered_amount(&self.reliable), json.len(), limit) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "ctrl-reliable backpressure",
            ));
        }
        self.reliable.send(json.as_bytes(), false).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("send ctrl-reliable: {e}"))
        })
    }

    pub(crate) fn send_ctrl_realtime(&self, pkt: &CtrlRealtimePacket) -> Result<(), LlError> {
        self.with_current(|| self.send_ctrl_realtime_inner(pkt))
    }

    fn send_ctrl_realtime_inner(&self, pkt: &CtrlRealtimePacket) -> Result<(), LlError> {
        if !self.ingress.is_current() || self.realtime.state() != DataChannelState::Open {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "ctrl-realtime DataChannel not open",
            ));
        }
        let encoded = pkt.encode();
        let motion = matches!(pkt.payload, CtrlRealtimePayload::AbsMove { .. });
        let limit = if motion {
            CTRL_MOTION_MAX_BUFFER_BYTES
        } else {
            CTRL_REALTIME_MAX_BUFFER_BYTES
        };
        if !control_buffer_has_capacity(self.buffered_amount(&self.realtime), encoded.len(), limit)
        {
            // A dropped absolute snapshot is harmless; a later snapshot replaces
            // it. Keep buffer room for heartbeats and report non-motion failures.
            return if motion {
                self.counters.motion_drops.fetch_add(1, Ordering::Relaxed);
                Ok(())
            } else {
                Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "ctrl-realtime backpressure",
                ))
            };
        }
        self.realtime.send(&encoded, true).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("send ctrl-realtime: {e}"))
        })
    }
}

#[cfg(any(target_os = "windows", test))]
fn windows_hardware_h264_profile(fmtp: Option<&str>) -> bool {
    mac_h264_profile_rank(fmtp) == 1
}

/// Lower ranks are VideoToolbox-compatible profiles; keep every other codec
/// in its original relative order as a cross-platform software fallback.
#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn mac_h264_profile_rank(fmtp: Option<&str>) -> u8 {
    let mut packetization_mode = None;
    let mut profile = None;
    for parameter in fmtp.unwrap_or_default().split(';') {
        if let Some((key, value)) = parameter.split_once('=') {
            match key.trim() {
                "packetization-mode" => packetization_mode = Some(value.trim()),
                "profile-level-id" => profile = Some(value.trim().to_ascii_lowercase()),
                _ => {}
            }
        }
    }
    if packetization_mode != Some("1") {
        return 2;
    }
    match profile.as_deref() {
        Some(id) if id.starts_with("640c") && id.len() == 6 => 0,
        Some(id) if id.starts_with("42e0") && id.len() == 6 => 1,
        _ => 2,
    }
}

/// On a previously negotiated video MID, use only profiles that the remote
/// receiver explicitly advertised as supported and the Mac encoder can use.
/// If there is no such evidence, preserve the normal ordered fallback list.
#[cfg(any(target_os = "macos", test))]
fn select_known_remote_hardware_codecs(
    local: &[libwebrtc::rtp_parameters::RtpCodecCapability],
    remote_sdp: &str,
    mid: &str,
) -> Vec<libwebrtc::rtp_parameters::RtpCodecCapability> {
    let mut support = [false; 2];
    for section in remote_sdp.split("\nm=").skip(1) {
        let mut lines = section.lines().map(str::trim);
        let Some(media) = lines.next() else {
            continue;
        };
        let mut fields = media.split_whitespace();
        if fields.next() != Some("video") || fields.next().is_none_or(|port| port == "0") {
            continue;
        }
        let Some(_protocol) = fields.next() else {
            continue;
        };
        let payloads: Vec<_> = fields.collect();
        let attributes: Vec<_> = lines.collect();
        if !attributes
            .iter()
            .any(|line| line.strip_prefix("a=mid:") == Some(mid))
            || attributes
                .iter()
                .any(|line| matches!(*line, "a=inactive" | "a=sendonly"))
        {
            continue;
        }
        for line in &attributes {
            let Some((payload, parameters)) = line
                .strip_prefix("a=fmtp:")
                .and_then(|line| line.split_once(' '))
            else {
                continue;
            };
            if !payloads.contains(&payload)
                || !attributes.iter().any(|line| {
                    line.strip_prefix("a=rtpmap:")
                        .and_then(|line| line.split_once(' '))
                        .is_some_and(|(pt, codec)| {
                            pt == payload && codec.eq_ignore_ascii_case("H264/90000")
                        })
                })
            {
                continue;
            }
            let rank = mac_h264_profile_rank(Some(parameters)) as usize;
            if let Some(entry) = support.get_mut(rank) {
                *entry = true;
            }
        }
        // SDP MIDs identify at most one media section.
        break;
    }
    let compatible: Vec<_> = local
        .iter()
        .filter(|codec| {
            let rank = mac_h264_profile_rank(codec.sdp_fmtp_line.as_deref()) as usize;
            support.get(rank).copied().unwrap_or(false)
        })
        .cloned()
        .collect();
    if compatible.is_empty() {
        local.to_vec()
    } else {
        compatible
    }
}

/// Apply transport priority as best effort: the exposed SDK field maps to
/// `network_priority`, not an encoder bitrate reservation. OS/network QoS may
/// ignore it, so do not make room negotiation depend on this setting.
fn set_audio_network_priority(sender: &RtpSender, priority: Priority) {
    let mut params = sender.parameters();
    for encoding in &mut params.encodings {
        encoding.priority = priority;
    }
    if !params.encodings.is_empty() {
        if let Err(error) = sender.set_parameters(params) {
            warn!(%error, "audio network priority unavailable");
        }
    }
}

fn voice_first_connection_bitrate(video_kbps: u32) -> BitrateSettings {
    BitrateSettings {
        min_bitrate_bps: Some(0),
        start_bitrate_bps: None,
        max_bitrate_bps: Some(
            (u64::from(video_kbps) + u64::from(AUDIO_TRANSPORT_RESERVE_KBPS)) * 1000,
        ),
    }
}

#[test]
fn video_connection_budget_reserves_audio_without_forcing_video_floor() {
    for video in [0, 350, 1_200, 12_000] {
        let settings = voice_first_connection_bitrate(video);
        assert_eq!(settings.min_bitrate_bps, Some(0));
        assert_eq!(
            settings.max_bitrate_bps,
            Some((u64::from(video) + u64::from(AUDIO_TRANSPORT_RESERVE_KBPS)) * 1000)
        );
        assert_eq!(settings.start_bitrate_bps, None);
    }
}

#[test]
fn media_fps_prefers_counter_derived_encoder_rate_over_stale_rtp_estimate() {
    assert_eq!(effective_video_fps(22, Some(52)), 52);
    assert_eq!(effective_video_fps(22, Some(0)), 22);
    assert_eq!(effective_video_fps(22, None), 22);
}

fn apply_video_encoding_budget(encoding: &mut RtpEncodingParameters, video_kbps: u32) {
    // SetParameters operates on this sender's existing negotiated encoding;
    // suspend it when starved, and reactivate when budget returns. Preserve
    // its existing network priority (normally Low) to avoid a QoS-only
    // SetParameters rejection turning into a video quality update failure.
    encoding.active = video_kbps > 0;
    encoding.max_bitrate = (video_kbps > 0).then_some(u64::from(video_kbps) * 1000);
}

#[test]
fn video_encoding_suspends_at_zero_and_reactivates_without_replacing_track() {
    let mut encoding = RtpEncodingParameters::default();
    let original_priority = encoding.priority;
    apply_video_encoding_budget(&mut encoding, 350);
    assert!(encoding.active);
    assert_eq!(encoding.max_bitrate, Some(350_000));
    apply_video_encoding_budget(&mut encoding, 0);
    assert!(!encoding.active);
    assert_eq!(encoding.max_bitrate, None);
    apply_video_encoding_budget(&mut encoding, 1_200);
    assert!(encoding.active);
    assert_eq!(encoding.max_bitrate, Some(1_200_000));
    assert_eq!(encoding.priority, original_priority);
}

/// Applies per-viewer bitrate, framerate, resolution downscaling, and degradation preference
/// directly to a single remote peer's video `RtpSender`.
fn apply_allocation_to_sender(
    sender: &RtpSender,
    alloc: &ViewerBitrateAllocation,
    effective_preset: QualityPresetId,
    source_resolution: Option<VideoResolution>,
) -> Result<(), LlError> {
    let spec = effective_preset.spec();
    let mut params = sender.parameters();
    params.set_degradation_preference(map_degradation_preference(spec.degradation));

    let preset_scale = source_resolution
        .map(|res| resolution_scale_for_preset(res, effective_preset))
        .unwrap_or(1.0);
    let combined_scale = preset_scale * alloc.scale_resolution_down_by.max(1.0);
    let scale_down = (combined_scale > 1.001).then_some(combined_scale);

    for enc in &mut params.encodings {
        apply_video_encoding_budget(enc, alloc.target_bitrate_kbps);
        enc.max_framerate = Some(alloc.target_fps as f64);
        enc.scale_resolution_down_by = scale_down;
    }

    if !params.encodings.is_empty() {
        sender.set_parameters(params).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("sender set_parameters: {e}"))
        })?;
    }

    Ok(())
}

/// Honor both receiver dimensions unless the source was already admitted by
/// the capture pipeline as a native-size frame within Ultra's 4K pixel budget.
fn resolution_scale_for_preset(res: VideoResolution, preset: QualityPresetId) -> f64 {
    if preset.allows_native_ultra_dimensions(res.width, res.height) {
        return 1.0;
    }
    let spec = preset.spec();
    (f64::from(res.width) / f64::from(spec.width))
        .max(f64::from(res.height) / f64::from(spec.height))
        .max(1.0)
}

#[cfg(test)]
mod resolution_scale_tests {
    use super::*;

    #[test]
    fn windows_hardware_h264_only_negotiates_supported_profile() {
        assert!(windows_hardware_h264_profile(Some(
            "profile-level-id=42E01f;packetization-mode=1"
        )));
        assert!(windows_hardware_h264_profile(Some(
            "packetization-mode=1;profile-level-id=42e034"
        )));
        assert!(!windows_hardware_h264_profile(Some(
            "profile-level-id=42001f;packetization-mode=1"
        )));
        assert!(!windows_hardware_h264_profile(Some(
            "profile-level-id=640c34;packetization-mode=1"
        )));
        assert!(!windows_hardware_h264_profile(Some(
            "profile-level-id=42e01f;packetization-mode=0"
        )));
        assert!(!windows_hardware_h264_profile(None));
    }

    #[test]
    fn stale_media_epoch_is_rejected_but_newer_epoch_can_be_adopted() {
        assert!(is_stale_media_epoch(1, 2));
        assert!(!is_stale_media_epoch(2, 2));
        assert!(!is_stale_media_epoch(3, 2));
    }

    #[test]
    fn hardware_codec_narrowing_requires_exact_remote_receiving_mid_and_payload() {
        let codec = |profile| libwebrtc::rtp_parameters::RtpCodecCapability {
            channels: None,
            clock_rate: Some(90000),
            mime_type: "video/H264".into(),
            sdp_fmtp_line: Some(format!("packetization-mode=1;profile-level-id={profile}")),
        };
        let ordered = vec![codec("640c34"), codec("42e01f"), codec("42001f")];
        let sdp = concat!(
            "v=0\r\n",
            "m=video 9 UDP/TLS/RTP/SAVPF 109\r\na=mid:other\r\n",
            "a=rtpmap:109 H264/90000\r\na=fmtp:109 packetization-mode=1;profile-level-id=640c34\r\n",
            "m=video 9 UDP/TLS/RTP/SAVPF 96 98\r\na=mid:screen\r\na=sendrecv\r\n",
            "a=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;profile-level-id=42e033\r\n",
            "a=rtpmap:98 H264/90000\r\na=fmtp:98 packetization-mode=1;profile-level-id=420033\r\n"
        );
        let selected = select_known_remote_hardware_codecs(&ordered, sdp, "screen");
        assert_eq!(selected.len(), 1);
        assert!(selected[0]
            .sdp_fmtp_line
            .as_deref()
            .unwrap()
            .ends_with("42e01f"));
        assert_eq!(
            select_known_remote_hardware_codecs(&ordered, sdp, "absent").len(),
            3
        );
        assert_eq!(
            select_known_remote_hardware_codecs(
                &ordered,
                &sdp.replace("a=sendrecv", "a=sendonly"),
                "screen"
            )
            .len(),
            3
        );
        assert_eq!(
            select_known_remote_hardware_codecs(
                &ordered,
                &sdp.replace("rtpmap:96 H264", "rtpmap:96 VP8"),
                "screen"
            )
            .len(),
            3
        );
        assert_eq!(
            select_known_remote_hardware_codecs(
                &ordered,
                &sdp.replace("profile-level-id=42e033", "profile-level-id=420033"),
                "screen"
            )
            .len(),
            3
        );
    }

    #[test]
    fn mac_h264_negotiation_prefers_hardware_compatible_formats_without_removing_fallback() {
        let software_baseline = "profile-level-id=42001f;packetization-mode=1";
        let mode_zero = "profile-level-id=42e034;packetization-mode=0";
        let hardware_baseline = "packetization-mode=1;profile-level-id=42e034";
        let hardware_high =
            "level-asymmetry-allowed=1; profile-level-id=640C34; packetization-mode=1";
        let mut formats = vec![
            software_baseline,
            mode_zero,
            hardware_baseline,
            hardware_high,
        ];
        formats.sort_by_key(|format| mac_h264_profile_rank(Some(format)));
        assert_eq!(
            formats,
            vec![
                hardware_high,
                hardware_baseline,
                software_baseline,
                mode_zero
            ]
        );
        assert_eq!(mac_h264_profile_rank(None), 2);
    }

    #[test]
    fn native_retina_full_quality_and_lower_viewer_caps() {
        let native = VideoResolution {
            width: 3456,
            height: 2234,
        };
        assert_eq!(
            resolution_scale_for_preset(native.clone(), QualityPresetId::Ultra4k60),
            1.0
        );
        let half = resolution_scale_for_preset(native.clone(), QualityPresetId::High1440p60);
        assert!(f64::from(native.width) / half <= 2560.0);
        assert!(f64::from(native.height) / half <= 1440.0);
        assert!((f64::from(native.height) / half - 1440.0).abs() < 0.001);
        let office = resolution_scale_for_preset(native.clone(), QualityPresetId::Office1080p30);
        assert!(f64::from(native.width) / office <= 1920.0);
        assert!(f64::from(native.height) / office <= 1080.0);

        let regular = VideoResolution {
            width: 3840,
            height: 2160,
        };
        assert_eq!(
            resolution_scale_for_preset(regular, QualityPresetId::Game1080p60),
            2.0
        );
        let excessive = VideoResolution {
            width: 3600,
            height: 2700,
        };
        assert_eq!(
            resolution_scale_for_preset(excessive, QualityPresetId::Ultra4k60),
            1.25
        );
        let small = VideoResolution {
            width: 640,
            height: 480,
        };
        assert_eq!(
            resolution_scale_for_preset(small, QualityPresetId::Ultra4k60),
            1.0
        );
    }
}

/// MID fallback is permitted only for native transceivers whose actual
/// sender/receiver track identity proved the lane. Never infer by m-line order.
#[derive(Default)]
struct VoiceMids {
    tx: Option<String>,
    rx: Option<(String, String)>,
}

fn one<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn voice_mids(pc: &PeerConnection) -> VoiceMids {
    let transceivers = pc.transceivers();
    let tx = one(transceivers.iter().filter_map(|tr| {
        let MediaStreamTrack::Audio(track) = tr.sender().track()? else {
            return None;
        };
        (track.id() == "voice").then(|| tr.mid()).flatten()
    }));
    let rx = one(transceivers.iter().filter_map(|tr| {
        let receiver = tr.receiver();
        let MediaStreamTrack::Audio(track) = receiver.track()? else {
            return None;
        };
        let track_id = track.id();
        let streams = receiver.stream_ids();
        let share =
            track_id == "share-audio" || streams.iter().any(|id| id == "share-audio-stream");
        let voice = track_id == "voice" || streams.iter().any(|id| id == "voice-stream");
        (voice && !share)
            .then(|| tr.mid().map(|mid| (mid, track_id)))
            .flatten()
    }));
    VoiceMids { tx, rx }
}

fn voice_outbound<'a>(stats: &'a [RtcStats], mids: &VoiceMids) -> Option<&'a OutboundRtpStats> {
    one(stats.iter().filter_map(|s| {
        let RtcStats::OutboundRtp(ob) = s else {
            return None;
        };
        if ob.stream.kind != "audio" {
            return None;
        }
        let source = stats.iter().find_map(|s| match s {
            RtcStats::MediaSource(src)
                if !ob.outbound.media_source_id.is_empty()
                    && src.rtc.id == ob.outbound.media_source_id
                    && src.source.kind == "audio"
                    && !src.source.track_identifier.is_empty() =>
            {
                Some(src.source.track_identifier.as_str())
            }
            _ => None,
        });
        let known_mid = mids.tx.as_deref().filter(|_| !ob.outbound.mid.is_empty());
        // A contradictory known MID is ambiguous, not voice.
        if known_mid.is_some_and(|mid| mid != ob.outbound.mid) {
            return None;
        }
        match source {
            Some("voice") => Some(ob),
            Some(_) => None,
            None if known_mid.is_some() => Some(ob),
            None => None,
        }
    }))
}

fn voice_inbound<'a>(stats: &'a [RtcStats], mids: &VoiceMids) -> Option<&'a InboundRtpStats> {
    one(stats.iter().filter_map(|s| {
        let RtcStats::InboundRtp(ib) = s else {
            return None;
        };
        if ib.stream.kind != "audio" || ib.inbound.track_identifier == "share-audio" {
            return None;
        }
        let known_mid = mids.rx.as_ref().filter(|_| !ib.inbound.mid.is_empty());
        if known_mid.is_some_and(|(mid, track)| {
            mid != &ib.inbound.mid
                || (!ib.inbound.track_identifier.is_empty()
                    && track != &ib.inbound.track_identifier)
        }) {
            return None;
        }
        (ib.inbound.track_identifier == "voice" || known_mid.is_some()).then_some(ib)
    }))
}

/// The only codec text allowed to leave this collector is a fixed enum.
/// Missing fmtp/parameters in the SDK are unknown, not disabled.
fn voice_codec(
    stats: &[RtcStats],
    codec_id: &str,
) -> (Option<VoiceCodecKind>, Option<bool>, Option<bool>) {
    let codec = one(stats.iter().filter_map(|s| match s {
        RtcStats::Codec(c) if !codec_id.is_empty() && c.rtc.id == codec_id => Some(&c.codec),
        _ => None,
    }));
    let Some(codec) = codec else {
        return (None, None, None);
    };
    let mime = codec.mime_type.to_ascii_lowercase();
    if mime == "audio/opus" {
        let flag = |name: &str| {
            one(codec.sdp_fmtp_line.split(';').filter_map(|part| {
                let (key, value) = part.trim().split_once('=')?;
                key.trim()
                    .eq_ignore_ascii_case(name)
                    .then_some(match value.trim() {
                        "1" => Some(true),
                        "0" => Some(false),
                        _ => None,
                    })
            }))
            .flatten()
        };
        (
            Some(VoiceCodecKind::Opus),
            flag("useinbandfec"),
            flag("usedtx"),
        )
    } else if mime.starts_with("audio/") && mime.len() > "audio/".len() {
        (Some(VoiceCodecKind::Other), None, None)
    } else {
        (None, None, None)
    }
}

fn voice_transport_details(
    stats: &[RtcStats],
    mids: &VoiceMids,
    rate: &mut VoiceRate,
    at: Instant,
) -> Option<VoiceTransportStats> {
    let outbound = voice_outbound(stats, mids);
    let inbound = voice_inbound(stats, mids);
    let tx = if let Some(ob) = outbound {
        rate.tx.sample(VoiceCounterSample {
            id: ob.rtc.id.clone(),
            ssrc: ob.stream.ssrc,
            timestamp: ob.rtc.timestamp,
            at,
            bytes: ob.sent.bytes_sent,
            received: None,
            jitter_buffer: None,
            concealment: None,
        })
    } else {
        rate.tx = VoiceLaneRate::default();
        VoiceMeasurements::default()
    };
    let rx = if let Some(ib) = inbound {
        rate.rx.sample(VoiceCounterSample {
            id: ib.rtc.id.clone(),
            ssrc: ib.stream.ssrc,
            timestamp: ib.rtc.timestamp,
            at,
            bytes: ib.inbound.bytes_received,
            // packetsLost is required for a live inbound RTP stream. Only use
            // counter deltas after at least one packet was actually observed.
            received: (ib.received.packets_received > 0)
                .then_some((ib.received.packets_received, ib.received.packets_lost)),
            jitter_buffer: (ib.inbound.jitter_buffer_emitted_count > 0
                && ib.inbound.jitter_buffer_delay.is_finite()
                && ib.inbound.jitter_buffer_delay > 0.0)
                .then_some((
                    ib.inbound.jitter_buffer_emitted_count,
                    ib.inbound.jitter_buffer_delay,
                )),
            concealment: (ib.inbound.total_samples_received > 0).then_some((
                ib.inbound.total_samples_received,
                ib.inbound.concealed_samples,
            )),
        })
    } else {
        rate.rx = VoiceLaneRate::default();
        VoiceMeasurements::default()
    };
    if outbound.is_none() && inbound.is_none() {
        return None;
    }

    // Audio sender's remote-inbound RTCP report must refer to that exact RTP
    // stat ID (and SSRC if reported); never use a shared audio/video Rx report.
    let remote = outbound.and_then(|ob| {
        one(stats.iter().filter_map(|s| match s {
            RtcStats::RemoteInboundRtp(r)
                if r.stream.kind == "audio"
                    && !ob.rtc.id.is_empty()
                    && r.remote_inbound.local_id == ob.rtc.id
                    && (ob.outbound.remote_id.is_empty() || r.rtc.id == ob.outbound.remote_id)
                    && (r.stream.ssrc == 0
                        || ob.stream.ssrc == 0
                        || r.stream.ssrc == ob.stream.ssrc) =>
            {
                Some(&r.remote_inbound)
            }
            _ => None,
        }))
    });
    let (tx_codec, tx_fec, tx_dtx) = outbound
        .map(|ob| voice_codec(stats, &ob.stream.codec_id))
        .unwrap_or_default();
    let (rx_codec, rx_fec, rx_dtx) = inbound
        .map(|ib| voice_codec(stats, &ib.stream.codec_id))
        .unwrap_or_default();
    let positive_ms = |seconds: f64| {
        let ms = seconds * 1000.0;
        (ms.is_finite() && ms > 0.0).then_some(ms)
    };
    Some(VoiceTransportStats {
        tx_kbps: tx.kbps,
        rx_kbps: rx.kbps,
        // Zero optional RTCP fractionLost is indistinguishable from an absent
        // field in this SDK. Do not label it as measured zero packet loss.
        tx_loss_pct: remote.and_then(|r| {
            (r.fraction_lost.is_finite() && r.fraction_lost > 0.0 && r.fraction_lost <= 1.0)
                .then_some(r.fraction_lost * 100.0)
        }),
        rx_loss_pct: rx.loss_pct,
        tx_rtt_ms: remote
            .filter(|r| r.round_trip_time_measurements > 0)
            .and_then(|r| positive_ms(r.round_trip_time)),
        rx_jitter_ms: inbound
            .filter(|ib| ib.received.packets_received > 0)
            .and_then(|ib| positive_ms(ib.received.jitter)),
        rx_jitter_buffer_ms: rx.jitter_buffer_ms,
        rx_concealed_samples: rx.concealed_samples,
        tx_codec,
        rx_codec,
        tx_opus_fec_signaled: tx_fec,
        rx_opus_fec_signaled: rx_fec,
        tx_opus_dtx_signaled: tx_dtx,
        rx_opus_dtx_signaled: rx_dtx,
    })
}

/// Accept only reports scoped to the current sender in production. Prefer
/// records with real frame evidence over auxiliary RTP/RTX records.
fn video_outbound(stats: &[RtcStats]) -> Option<&OutboundRtpStats> {
    stats
        .iter()
        .filter_map(|s| match s {
            RtcStats::OutboundRtp(ob)
                if ob.stream.kind == "video"
                    && (ob.outbound.frame_width > 0
                        || !ob.outbound.media_source_id.is_empty()
                        || ob.outbound.frames_sent > 0
                        || ob.outbound.frames_encoded > 0
                        || !ob.outbound.encoder_implementation.is_empty()) =>
            {
                Some(ob)
            }
            _ => None,
        })
        .max_by_key(|ob| {
            (
                ob.outbound.active,
                ob.outbound.frames_sent > 0 || ob.outbound.frames_encoded > 0,
                outbound_video_dimensions(Some(ob)) != (0, 0),
                ob.outbound.frames_sent.max(ob.outbound.frames_encoded),
                ob.sent.bytes_sent,
            )
        })
}

fn video_inbound(stats: &[RtcStats]) -> Option<MediaVideoInboundStats> {
    let inbound = stats
        .iter()
        .filter_map(|s| match s {
            RtcStats::InboundRtp(ib) if ib.stream.kind == "video" => Some(ib),
            _ => None,
        })
        .max_by_key(|ib| ib.inbound.bytes_received)?;
    let codec = stats.iter().find_map(|s| match s {
        RtcStats::Codec(c) if c.rtc.id == inbound.stream.codec_id => Some(&c.codec),
        _ => None,
    });
    Some(MediaVideoInboundStats {
        packets_received: inbound.received.packets_received,
        bytes_received: inbound.inbound.bytes_received,
        packets_lost: inbound.received.packets_lost,
        ssrc: inbound.stream.ssrc,
        codec_mime_type: codec.map(|c| c.mime_type.clone()).filter(|v| !v.is_empty()),
        payload_type: codec.map(|c| c.payload_type),
        codec_fmtp: codec.map(|c| c.sdp_fmtp_line.clone()).filter(|v| !v.is_empty()),
        frames_received: inbound.inbound.frames_received,
        frames_decoded: inbound.inbound.frames_decoded,
        key_frames_decoded: inbound.inbound.key_frames_decoded,
        frames_rendered: inbound.inbound.frames_rendered,
        pli_count: inbound.inbound.pli_count,
        fir_count: inbound.inbound.fir_count,
    })
}

fn outbound_video_dimensions(outbound: Option<&OutboundRtpStats>) -> (u32, u32) {
    outbound
        .filter(|ob| ob.outbound.frame_width > 2 && ob.outbound.frame_height > 2)
        .map_or((0, 0), |ob| {
            (ob.outbound.frame_width, ob.outbound.frame_height)
        })
}

fn encoder_details(
    stats: &[RtcStats],
    ob: &OutboundRtpStats,
    allocation: Option<&ViewerBitrateAllocation>,
) -> MediaEncoderDetails {
    let source = stats.iter().find_map(|s| match s {
        RtcStats::MediaSource(src)
            if src.rtc.id == ob.outbound.media_source_id && src.source.kind == "video" =>
        {
            Some(&src.video)
        }
        _ => None,
    });
    let reason = match ob.outbound.quality_limitation_reason {
        QualityLimitationReason::None => EncoderLimitation::None,
        QualityLimitationReason::Cpu => EncoderLimitation::Cpu,
        QualityLimitationReason::Bandwidth => EncoderLimitation::Bandwidth,
        QualityLimitationReason::Other => EncoderLimitation::Other,
    };
    let implementation = ob.outbound.encoder_implementation.to_ascii_lowercase();
    let encoder_implementation = if implementation.contains("videotoolbox") {
        EncoderImplementationKind::VideoToolbox
    } else if implementation.contains("openh264") {
        // Software fallback can wrap a hardware name; do not label it as hardware.
        EncoderImplementationKind::OpenH264
    } else if implementation.contains("mediafoundationh264") {
        EncoderImplementationKind::MediaFoundation
    } else if implementation.is_empty() {
        EncoderImplementationKind::Unknown
    } else {
        EncoderImplementationKind::Other
    };
    // Only label the zero-copy path when WebRTC explicitly reports the
    // pass-through encoder.  A Media Foundation encoder name by itself only
    // proves that the compressed H.264 encoder is hardware-backed; it does
    // not prove that WGC supplied a GPU texture instead of a CPU I420 frame.
    // Conversely, OpenH264 is unambiguous evidence that the compatibility
    // path is active.  Keeping Media Foundation as "unverified" avoids both
    // claiming GPU success and falsely claiming a CPU readback.
    let native_input = implementation.contains("pre-encoded")
        || implementation.contains("passthrough")
        || implementation.contains("native_texture");
    let cpu_fallback = implementation.contains("openh264");
    let input_path = if native_input {
        Some("d3d11_nv12".to_owned())
    } else if cpu_fallback {
        Some("cpu_i420".to_owned())
    } else {
        None
    };
    MediaEncoderDetails {
        quality_limitation_reason: reason,
        encoder_implementation: Some(encoder_implementation),
        power_efficient_encoder: (!implementation.is_empty())
            .then_some(ob.outbound.power_efficient_encoder),
        encoder_target_kbps: positive_kbps(ob.outbound.target_bitrate),
        sender_allocation_kbps: allocation.map(|alloc| alloc.target_bitrate_kbps),
        sender_target_fps: allocation.map(|alloc| alloc.target_fps),
        sender_scale_down: allocation.map(|alloc| alloc.scale_resolution_down_by),
        source_width: source.map(|src| src.width).filter(|w| *w > 0),
        source_height: source.map(|src| src.height).filter(|h| *h > 0),
        source_fps: source
            .map(|src| src.frames_per_second)
            .filter(|fps| fps.is_finite() && *fps > 0.0)
            .map(|fps| fps.round() as u32),
        encoded_fps: None,
        mean_encode_ms: None,
        fps_below_target: None,
        input_path,
        fallback_active: if native_input || cpu_fallback {
            Some(cpu_fallback)
        } else {
            None
        },
        fallback_reason: cpu_fallback.then_some("gpu_texture_input_unavailable".to_owned()),
    }
}

fn positive_kbps(bps: f64) -> Option<u32> {
    (bps.is_finite() && bps > 0.0).then(|| (bps / 1000.0).round() as u32)
}

fn effective_video_fps(rtp_fps: u32, encoded_fps: Option<u32>) -> u32 {
    encoded_fps.filter(|fps| *fps > 0).unwrap_or(rtp_fps)
}

fn candidate_kind(candidate: Option<IceCandidateType>) -> IceCandidateKind {
    match candidate {
        Some(IceCandidateType::Host) => IceCandidateKind::Host,
        Some(IceCandidateType::Srflx) => IceCandidateKind::Srflx,
        Some(IceCandidateType::Prflx) => IceCandidateKind::Prflx,
        Some(IceCandidateType::Relay) => IceCandidateKind::Relay,
        None => IceCandidateKind::Unknown,
    }
}

/// Parse the raw address only inside the collector. No address, hostname or interface is exported.
fn address_kind(address: &str) -> IceAddressKind {
    use std::net::IpAddr;
    match address
        .split('%')
        .next()
        .unwrap_or(address)
        .parse::<IpAddr>()
    {
        Ok(IpAddr::V4(addr)) => {
            let [a, b, _, _] = addr.octets();
            if addr.is_unspecified() {
                IceAddressKind::Unknown
            } else if addr.is_loopback() {
                IceAddressKind::Loopback
            } else if a == 198 && (b == 18 || b == 19) {
                IceAddressKind::Synthetic
            } else if a == 100 && (64..=127).contains(&b) {
                IceAddressKind::CarrierNat
            } else if addr.is_private() {
                IceAddressKind::Private
            } else if addr.is_link_local() {
                IceAddressKind::LinkLocal
            } else {
                IceAddressKind::Public
            }
        }
        Ok(IpAddr::V6(addr)) => {
            if let Some(mapped) = addr.to_ipv4_mapped() {
                return address_kind(&mapped.to_string());
            }
            let segments = addr.segments();
            if addr.is_unspecified() {
                IceAddressKind::Unknown
            } else if addr.is_loopback() {
                IceAddressKind::Loopback
            } else if segments[..3] == [0x2001, 0x0002, 0] {
                IceAddressKind::Synthetic
            } else if addr.is_unique_local() {
                IceAddressKind::Private
            } else if addr.is_unicast_link_local() {
                IceAddressKind::LinkLocal
            } else {
                IceAddressKind::Public
            }
        }
        _ if address.to_ascii_lowercase().ends_with(".local") => IceAddressKind::Mdns,
        _ => IceAddressKind::Unknown,
    }
}

fn protocol_kind(protocol: &str) -> IceRouteProtocol {
    match protocol {
        "udp" => IceRouteProtocol::Udp,
        "tcp" => IceRouteProtocol::Tcp,
        "tls" => IceRouteProtocol::Tls,
        _ => IceRouteProtocol::Unknown,
    }
}

fn port_kind(port: i32) -> IcePortKind {
    match port {
        3478 => IcePortKind::StunTurn,
        5349 => IcePortKind::TlsTurn,
        443 => IcePortKind::Https,
        80 => IcePortKind::Http,
        53 => IcePortKind::Dns,
        1..=65535 => IcePortKind::Other,
        _ => IcePortKind::Unknown,
    }
}

struct SelectedIceRoute<'a> {
    connection_type: &'static str,
    rtt_ms: u32,
    pair_id: Option<&'a str>,
    details: Option<MediaIceRouteDetails>,
}

/// Follow the transport actually used by video, if known. Otherwise use the selected pair with
/// the most traffic (typically the sole BUNDLE transport). Never report a mere successful probe.
/// A transport ID and candidate-pair ID remain private to this collector.
fn selected_ice_route_details<'a>(
    stats: &'a [RtcStats],
    outbound: Option<&OutboundRtpStats>,
) -> SelectedIceRoute<'a> {
    let video_transport = outbound
        .map(|ob| ob.stream.transport_id.as_str())
        .filter(|id| !id.is_empty())
        .or_else(|| {
            stats
                .iter()
                .filter_map(|s| match s {
                    RtcStats::InboundRtp(ib)
                        if ib.stream.kind == "video" && !ib.stream.transport_id.is_empty() =>
                    {
                        Some((ib.inbound.bytes_received, ib.stream.transport_id.as_str()))
                    }
                    _ => None,
                })
                .max_by_key(|(bytes, _)| *bytes)
                .map(|(_, id)| id)
        });
    let ids: Vec<&str> = stats
        .iter()
        .filter_map(|s| match s {
            RtcStats::Transport(t)
                if !t.transport.selected_candidate_pair_id.is_empty()
                    && video_transport.is_none_or(|id| t.rtc.id == id)
                    && matches!(
                        t.transport.ice_state,
                        None | Some(IceTransportState::Connected | IceTransportState::Completed)
                    ) =>
            {
                Some(t.transport.selected_candidate_pair_id.as_str())
            }
            _ => None,
        })
        .collect();
    let pair = stats
        .iter()
        .filter_map(|s| match s {
            RtcStats::CandidatePair(p)
                if ids.contains(&p.rtc.id.as_str())
                    && p.candidate_pair.state != Some(IceCandidatePairState::Failed) =>
            {
                Some(p)
            }
            _ => None,
        })
        .max_by_key(|p| {
            (
                p.candidate_pair
                    .bytes_sent
                    .saturating_add(p.candidate_pair.bytes_received),
                p.rtc.id.as_str(),
            )
        });
    let Some(pair) = pair else {
        return SelectedIceRoute {
            connection_type: "unknown",
            rtt_ms: 0,
            pair_id: None,
            details: None,
        };
    };
    let local = stats.iter().find_map(|s| match s {
        RtcStats::LocalCandidate(c) if c.rtc.id == pair.candidate_pair.local_candidate_id => {
            Some(&c.local_candidate)
        }
        _ => None,
    });
    let remote = stats.iter().find_map(|s| match s {
        RtcStats::RemoteCandidate(c) if c.rtc.id == pair.candidate_pair.remote_candidate_id => {
            Some(&c.remote_candidate)
        }
        _ => None,
    });
    let local_type = candidate_kind(local.and_then(|c| c.candidate_type));
    let remote_type = candidate_kind(remote.and_then(|c| c.candidate_type));
    let local_address_kind = local.map_or(IceAddressKind::Unknown, |c| address_kind(&c.address));
    let remote_address_kind = remote.map_or(IceAddressKind::Unknown, |c| address_kind(&c.address));
    let connection_type = match (local_type, remote_type) {
        (IceCandidateKind::Relay, _) | (_, IceCandidateKind::Relay) => "relay",
        (IceCandidateKind::Unknown, _) | (_, IceCandidateKind::Unknown) => "unknown",
        // An apparent host/reflexive candidate on a synthetic TUN address may be
        // translated or proxied below ICE. Do not promise true P2P for that pair.
        _ if local_address_kind == IceAddressKind::Synthetic
            || remote_address_kind == IceAddressKind::Synthetic =>
        {
            "unknown"
        }
        _ => "direct",
    };
    let rtt = pair.candidate_pair.current_round_trip_time;
    let rtt_ms = if rtt.is_finite() && rtt > 0.0 {
        (rtt * 1000.0).round() as u32
    } else {
        0
    };
    let relay = local
        .and_then(|c| c.relay_protocol)
        .or_else(|| remote.and_then(|c| c.relay_protocol));
    let details = MediaIceRouteDetails {
        local_candidate_type: local_type,
        remote_candidate_type: remote_type,
        local_address_kind,
        remote_address_kind,
        protocol: local
            .or(remote)
            .map_or(IceRouteProtocol::Unknown, |c| protocol_kind(&c.protocol)),
        remote_port_kind: remote.map_or(IcePortKind::Unknown, |c| port_kind(c.port)),
        relay_protocol: match relay {
            Some(IceServerTransportProtocol::Udp) => IceRouteProtocol::Udp,
            Some(IceServerTransportProtocol::Tcp) => IceRouteProtocol::Tcp,
            Some(IceServerTransportProtocol::Tls) => IceRouteProtocol::Tls,
            None => IceRouteProtocol::Unknown,
        },
        bytes_sent: pair.candidate_pair.bytes_sent,
        bytes_received: pair.candidate_pair.bytes_received,
        tx_kbps: None,
        rx_kbps: None,
        available_outgoing_kbps: positive_kbps(pair.candidate_pair.available_outgoing_bitrate),
    };
    SelectedIceRoute {
        connection_type,
        rtt_ms,
        pair_id: Some(pair.rtc.id.as_str()),
        details: Some(details),
    }
}

#[cfg(test)]
fn selected_ice_route(stats: &[RtcStats]) -> (&'static str, u32) {
    let route = selected_ice_route_details(stats, video_outbound(stats));
    (route.connection_type, route.rtt_ms)
}

#[cfg(test)]
mod stats_tests {
    use super::*;

    fn voice_stats_fixture(second: bool) -> Vec<RtcStats> {
        serde_json::from_value(serde_json::json!([
            {"type":"codec","id":"opus-secret-fmtp","mimeType":"audio/opus","sdpFmtpLine":"minptime=10;useinbandfec=1;usedtx=0;x-private=secret-value"},
            {"type":"media-source","id":"local-voice-secret","kind":"audio","trackIdentifier":"voice"},
            {"type":"media-source","id":"local-share-secret","kind":"audio","trackIdentifier":"share-audio"},
            {"type":"outbound-rtp","id":"tx-voice-secret","kind":"audio","ssrc":42,"mid":"voice-mid-secret","codecId":"opus-secret-fmtp","mediaSourceId":"local-voice-secret","remoteId":"remote-voice-secret","bytesSent":if second {8000} else {2000}},
            {"type":"outbound-rtp","id":"tx-share","kind":"audio","ssrc":45,"mid":"share-mid","codecId":"opus-secret-fmtp","mediaSourceId":"local-share-secret","bytesSent":999999},
            {"type":"inbound-rtp","id":"rx-voice-secret","kind":"audio","ssrc":44,"mid":"remote-voice-mid-secret","codecId":"opus-secret-fmtp","trackIdentifier":"voice","bytesReceived":if second {7000} else {2000},"packetsReceived":if second {197} else {100},"packetsLost":if second {5} else {2},"jitter":0.009,"jitterBufferDelay":if second {4.0} else {2.0},"jitterBufferEmittedCount":if second {200} else {100},"totalSamplesReceived":if second {2000} else {1000},"concealedSamples":if second {120} else {20}},
            {"type":"inbound-rtp","id":"rx-share","kind":"audio","ssrc":46,"mid":"share-mid","trackIdentifier":"share-audio","bytesReceived":999999,"jitter":0.8,"packetsLost":1000},
            {"type":"remote-inbound-rtp","id":"remote-voice-secret","kind":"audio","ssrc":42,"localId":"tx-voice-secret","roundTripTime":0.025,"roundTripTimeMeasurements":1,"fractionLost":0.015},
            {"type":"remote-inbound-rtp","id":"other-remote","kind":"audio","ssrc":45,"localId":"tx-share","roundTripTime":0.6,"roundTripTimeMeasurements":1,"fractionLost":0.5},
            {"type":"outbound-rtp","id":"video","kind":"video","ssrc":45,"bytesSent":999999}
        ])).unwrap()
    }

    #[test]
    fn current_sender_report_excludes_retired_tracks_and_receiver_dummy() {
        let pc_report: Vec<RtcStats> = serde_json::from_value(serde_json::json!([
            {"type":"outbound-rtp","id":"retired","kind":"video","active":true,"frameWidth":2560,"frameHeight":1440,"bytesSent":90000000,"framesEncoded":10000},
            {"type":"inbound-rtp","id":"receiver-dummy","kind":"video","frameWidth":2,"frameHeight":2,"framesPerSecond":0}
        ])).unwrap();
        let current_report: Vec<RtcStats> = serde_json::from_value(serde_json::json!([
            {"type":"outbound-rtp","id":"current","kind":"video","active":true,"frameWidth":1920,"frameHeight":1080,"framesSent":39,"framesEncoded":39,"bytesSent":450000,"mediaSourceId":"current-source"},
            {"type":"outbound-rtp","id":"auxiliary","kind":"video","active":true,"bytesSent":9999999},
            {"type":"media-source","id":"current-source","kind":"video","width":1920,"height":1080,"framesPerSecond":60}
        ])).unwrap();
        assert_eq!(video_outbound(&pc_report).unwrap().rtc.id, "retired");
        let current = video_outbound(&current_report).unwrap();
        assert_eq!(current.rtc.id, "current");
        assert_eq!(outbound_video_dimensions(Some(current)), (1920, 1080));
        assert_eq!(
            encoder_details(&current_report, current, None).source_fps,
            Some(60)
        );
        assert_eq!(outbound_video_dimensions(video_outbound(&[])), (0, 0));
    }

    #[test]
    fn sender_without_dimensions_does_not_report_dummy_or_source_as_output() {
        let report: Vec<RtcStats> = serde_json::from_value(serde_json::json!([
            {"type":"outbound-rtp","id":"current","kind":"video","active":true,"framesSent":39,"frameWidth":2,"frameHeight":2,"mediaSourceId":"source","bytesSent":450000},
            {"type":"media-source","id":"source","kind":"video","width":1920,"height":1080,"framesPerSecond":60}
        ])).unwrap();
        let current = video_outbound(&report).unwrap();
        assert_eq!(outbound_video_dimensions(Some(current)), (0, 0));
        assert_eq!(
            encoder_details(&report, current, None).source_width,
            Some(1920)
        );
    }

    #[test]
    fn voice_stats_use_exact_audio_lane_and_interval_not_share_or_transport() {
        let t = Instant::now();
        let mut rate = VoiceRate::default();
        let mids = VoiceMids {
            tx: Some("voice-mid-secret".to_owned()),
            rx: Some(("remote-voice-mid-secret".to_owned(), "voice".to_owned())),
        };
        let first =
            voice_transport_details(&voice_stats_fixture(false), &mids, &mut rate, t).unwrap();
        assert_eq!(first.tx_kbps, None);
        assert_eq!(first.rx_kbps, None);
        assert_eq!(first.rx_loss_pct, None);
        assert_eq!(first.rx_jitter_buffer_ms, None);
        assert_eq!(first.tx_codec, Some(VoiceCodecKind::Opus));
        assert_eq!(first.rx_codec, Some(VoiceCodecKind::Opus));
        assert_eq!(first.tx_opus_fec_signaled, Some(true));
        assert_eq!(first.rx_opus_dtx_signaled, Some(false));
        let measured = voice_transport_details(
            &voice_stats_fixture(true),
            &mids,
            &mut rate,
            t + Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(measured.tx_kbps, Some(48));
        assert_eq!(measured.rx_kbps, Some(40));
        assert!((measured.tx_loss_pct.unwrap() - 1.5).abs() < 0.001);
        assert_eq!(measured.rx_loss_pct, Some(3.0));
        assert_eq!(measured.tx_rtt_ms, Some(25.0));
        assert!((measured.rx_jitter_ms.unwrap() - 9.0).abs() < 0.001);
        assert_eq!(measured.rx_jitter_buffer_ms, Some(20.0));
        assert_eq!(measured.rx_concealed_samples, Some(100));
        let serialized = serde_json::to_string(&measured).unwrap();
        assert!(
            !serialized.contains("secret"),
            "voice diagnostic leaked identifier or raw fmtp"
        );
        assert!(serialized.contains("\"txCodec\":\"opus\""));
        // A new SSRC/stat identity invalidates the interval even if bytes grow.
        let mut changed = voice_stats_fixture(true);
        if let RtcStats::OutboundRtp(ob) = &mut changed[3] {
            ob.stream.ssrc = 77;
        }
        if let RtcStats::InboundRtp(ib) = &mut changed[5] {
            ib.stream.ssrc = 78;
        }
        let reset = voice_transport_details(&changed, &mids, &mut rate, t + Duration::from_secs(2))
            .unwrap();
        assert_eq!(reset.tx_kbps, None);
        assert_eq!(reset.rx_jitter_buffer_ms, None);
        assert_eq!(reset.rx_concealed_samples, None);
        assert_eq!(reset.tx_loss_pct, None);
    }

    #[test]
    fn voice_stats_use_validated_mid_only_if_track_metadata_does_not_conflict() {
        let t = Instant::now();
        let mut rate = VoiceRate::default();
        let original: Vec<RtcStats> = serde_json::from_value(serde_json::json!([
            {"type":"outbound-rtp","id":"tx","kind":"audio","ssrc":1,"mid":"1","bytesSent":100},
            {"type":"inbound-rtp","id":"rx","kind":"audio","ssrc":2,"mid":"1"},
            {"type":"outbound-rtp","id":"other","kind":"audio","ssrc":3,"mid":"2","bytesSent":999},
            {"type":"inbound-rtp","id":"other-rx","kind":"audio","ssrc":4,"mid":"2"}
        ]))
        .unwrap();
        assert!(voice_transport_details(&original, &VoiceMids::default(), &mut rate, t).is_none());
        let mids = VoiceMids {
            tx: Some("1".to_owned()),
            rx: Some(("1".to_owned(), "remote-track".to_owned())),
        };
        let selected = voice_transport_details(&original, &mids, &mut rate, t).unwrap();
        assert_eq!(selected.tx_codec, None);
        assert_eq!(selected.rx_jitter_ms, None);
        assert_eq!(selected.rx_loss_pct, None);
        let mut contradictory = original.clone();
        if let RtcStats::OutboundRtp(ob) = &mut contradictory[0] {
            ob.outbound.media_source_id = "s".to_owned();
        }
        if let RtcStats::InboundRtp(ib) = &mut contradictory[1] {
            ib.inbound.track_identifier = "share-audio".to_owned();
        }
        contradictory.push(serde_json::from_value(serde_json::json!({"type":"media-source","id":"s","kind":"audio","trackIdentifier":"share-audio"})).unwrap());
        assert!(voice_transport_details(
            &contradictory,
            &mids,
            &mut rate,
            t + Duration::from_secs(1)
        )
        .is_none());
        // Missing/contradictory window discarded earlier samples.
        let again =
            voice_transport_details(&original, &mids, &mut rate, t + Duration::from_secs(2))
                .unwrap();
        assert_eq!(again.tx_kbps, None);
    }

    #[test]
    fn voice_rate_rejects_stale_cached_reports_and_counter_discontinuities() {
        let t = Instant::now();
        let mut lane = VoiceLaneRate::default();
        let sample = |timestamp, seconds, bytes, received, lost| VoiceCounterSample {
            id: "voice".to_owned(),
            ssrc: 1,
            timestamp,
            at: t + Duration::from_secs(seconds),
            bytes,
            received: Some((received, lost)),
            jitter_buffer: None,
            concealment: None,
        };
        assert_eq!(lane.sample(sample(10, 0, 1000, 100, 2)).kbps, None);
        assert_eq!(lane.sample(sample(11, 1, 2000, 200, 2)).kbps, Some(8));
        // Same native timestamp is cached, not a fresh 0 kbps observation.
        assert_eq!(lane.sample(sample(11, 2, 2000, 200, 2)).kbps, Some(8));
        assert_eq!(lane.sample(sample(10, 2, 1000, 100, 2)).kbps, None);
        // Late arrivals reduce cumulative RTP loss; avoid invented negative loss.
        let late = lane.sample(sample(12, 3, 4000, 400, 1));
        assert_eq!(late.kbps, Some(8));
        assert_eq!(late.loss_pct, None);
        assert_eq!(lane.sample(sample(12, 9, 4000, 400, 1)).kbps, None);
        assert_eq!(lane.sample(sample(13, 10, 5000, 500, 1)).kbps, None);
        // Counter reset on a still-identical stat must also rebaseline.
        assert_eq!(lane.sample(sample(14, 11, 50, 1, 0)).kbps, None);
    }

    #[test]
    fn ice_route_uses_selected_pair_not_succeeded_relay_probe() {
        let fixtures = serde_json::json!([
            {"type":"transport","id":"transport0","selectedCandidatePairId":"direct-pair","iceState":"connected"},
            {"type":"candidate-pair","id":"relay-pair","state":"succeeded","nominated":true,"localCandidateId":"turn","remoteCandidateId":"remote","currentRoundTripTime":0.548},
            {"type":"candidate-pair","id":"direct-pair","state":"in-progress","nominated":true,"localCandidateId":"host","remoteCandidateId":"remote","currentRoundTripTime":0.023},
            {"type":"local-candidate","id":"host","candidateType":"srflx"},
            {"type":"local-candidate","id":"turn","candidateType":"relay"},
            {"type":"remote-candidate","id":"remote","candidateType":"host"}
        ]);
        let mut stats: Vec<RtcStats> = serde_json::from_value(fixtures).unwrap();
        assert_eq!(selected_ice_route(&stats), ("direct", 23));
        // A selected relay really should be reported as relay.
        if let RtcStats::Transport(t) = &mut stats[0] {
            t.transport.selected_candidate_pair_id = "relay-pair".to_owned();
        }
        assert_eq!(selected_ice_route(&stats), ("relay", 548));
        if let RtcStats::Transport(t) = &mut stats[0] {
            t.transport.ice_state = Some(IceTransportState::Disconnected);
        }
        assert_eq!(selected_ice_route(&stats), ("unknown", 0));
        // Successful checks alone are not evidence of the selected route.
        stats.remove(0);
        assert_eq!(selected_ice_route(&stats), ("unknown", 0));
    }

    #[test]
    fn diagnostic_follows_video_transport_and_exports_only_safe_categories() {
        let fixtures = serde_json::json!([
            {"type":"transport","id":"audio","selectedCandidatePairId":"audio-pair","iceState":"connected"},
            {"type":"transport","id":"video","selectedCandidatePairId":"video-pair","iceState":"connected"},
            {"type":"candidate-pair","id":"audio-pair","state":"succeeded","localCandidateId":"local-host","remoteCandidateId":"remote-host","bytesSent":90000000,"currentRoundTripTime":0.010},
            {"type":"candidate-pair","id":"video-pair","state":"succeeded","localCandidateId":"local-turn","remoteCandidateId":"remote-host","bytesSent":32100,"bytesReceived":4300,"availableOutgoingBitrate":5000000,"currentRoundTripTime":0.031},
            {"type":"local-candidate","id":"local-host","candidateType":"host","address":"192.168.10.77","protocol":"udp"},
            {"type":"local-candidate","id":"local-turn","candidateType":"relay","address":"203.0.113.42","protocol":"udp","relayProtocol":"udp","url":"turn:private.example:3478","usernameFragment":"secret-ufrag"},
            {"type":"remote-candidate","id":"remote-host","candidateType":"srflx","address":"198.18.6.18","port":3478,"protocol":"udp","foundation":"secret-foundation"},
            {"type":"outbound-rtp","id":"old-video-track","transportId":"audio","kind":"video","active":false,"frameWidth":1920,"frameHeight":1080,"bytesSent":100000},
            {"type":"outbound-rtp","id":"video-track","transportId":"video","kind":"video","active":true,"frameWidth":1152,"frameHeight":744,"bytesSent":1000,"targetBitrate":2500000,"qualityLimitationReason":"bandwidth","encoderImplementation":"SimulcastEncoderAdapter (OpenH264)","powerEfficientEncoder":false,"mediaSourceId":"screen-source"},
            {"type":"media-source","id":"screen-source","kind":"video","width":3456,"height":2234}
        ]);
        let stats: Vec<RtcStats> = serde_json::from_value(fixtures).unwrap();
        let route = selected_ice_route_details(&stats, video_outbound(&stats));
        assert_eq!((route.connection_type, route.rtt_ms), ("relay", 31));
        let details = route.details.unwrap();
        assert_eq!(details.local_candidate_type, IceCandidateKind::Relay);
        assert_eq!(details.remote_candidate_type, IceCandidateKind::Srflx);
        assert_eq!(details.remote_address_kind, IceAddressKind::Synthetic);
        assert_eq!(details.remote_port_kind, IcePortKind::StunTurn);
        assert_eq!(details.relay_protocol, IceRouteProtocol::Udp);
        assert_eq!(details.available_outgoing_kbps, Some(5000));
        assert_eq!((details.bytes_sent, details.bytes_received), (32100, 4300));
        let raw = serde_json::to_string(&details).unwrap();
        for secret in [
            "192.168.10.77",
            "203.0.113.42",
            "198.18.6.18",
            "private.example",
            "secret-ufrag",
            "secret-foundation",
            "video-pair",
            "local-turn",
            "remote-host",
        ] {
            assert!(!raw.contains(secret), "diagnostic leaked {secret}");
        }
        let encoder = encoder_details(&stats, video_outbound(&stats).unwrap(), None);
        assert_eq!(
            encoder.quality_limitation_reason,
            EncoderLimitation::Bandwidth
        );
        assert_eq!(
            encoder.encoder_implementation,
            Some(EncoderImplementationKind::OpenH264)
        );
        assert_eq!(encoder.power_efficient_encoder, Some(false));
        assert_eq!(encoder.encoder_target_kbps, Some(2500));
        assert_eq!(
            (encoder.source_width, encoder.source_height),
            (Some(3456), Some(2234))
        );
        assert_eq!(encoder.sender_allocation_kbps, None);

        let check = |name: &str, efficient: bool| {
            let fixture = serde_json::json!([{"type":"outbound-rtp","id":"win-video","kind":"video","active":true,
                "frameWidth":3840,"frameHeight":2160,"bytesSent":1000,"encoderImplementation":name,
                "powerEfficientEncoder":efficient}]);
            let windows: Vec<RtcStats> = serde_json::from_value(fixture).unwrap();
            let d = encoder_details(&windows, video_outbound(&windows).unwrap(), None);
            assert!(!serde_json::to_string(&d)
                .unwrap()
                .contains("private-device"));
            (d.encoder_implementation, d.power_efficient_encoder)
        };
        assert_eq!(
            check(
                "SimulcastEncoderAdapter (MediaFoundationH264 private-device)",
                true
            ),
            (Some(EncoderImplementationKind::MediaFoundation), Some(true))
        );
        let mf_fixture = serde_json::json!([{"type":"outbound-rtp","id":"mf-video","kind":"video","active":true,
            "frameWidth":3840,"frameHeight":2160,"bytesSent":1000,
            "encoderImplementation":"MediaFoundationH264","powerEfficientEncoder":true}]);
        let mf_stats: Vec<RtcStats> = serde_json::from_value(mf_fixture).unwrap();
        let mf_details = encoder_details(&mf_stats, video_outbound(&mf_stats).unwrap(), None);
        assert_eq!(mf_details.input_path, None);
        assert_eq!(mf_details.fallback_active, None);
        assert_eq!(mf_details.fallback_reason, None);
        assert_eq!(
            check(
                "OpenH264 (fallback from MediaFoundationH264 private-device)",
                false
            ),
            (Some(EncoderImplementationKind::OpenH264), Some(false))
        );
        let openh264_fixture = serde_json::json!([{"type":"outbound-rtp","id":"openh264-video","kind":"video","active":true,
            "frameWidth":3840,"frameHeight":2160,"bytesSent":1000,
            "encoderImplementation":"OpenH264","powerEfficientEncoder":false}]);
        let openh264_stats: Vec<RtcStats> = serde_json::from_value(openh264_fixture).unwrap();
        let openh264_details =
            encoder_details(&openh264_stats, video_outbound(&openh264_stats).unwrap(), None);
        assert_eq!(openh264_details.input_path.as_deref(), Some("cpu_i420"));
        assert_eq!(openh264_details.fallback_active, Some(true));
        assert_eq!(
            openh264_details.fallback_reason.as_deref(),
            Some("gpu_texture_input_unavailable")
        );
        let preencoded_fixture = serde_json::json!([{"type":"outbound-rtp","id":"preencoded-video","kind":"video","active":true,
            "frameWidth":3840,"frameHeight":2160,"bytesSent":1000,
            "encoderImplementation":"LiveKit pre-encoded passthrough","powerEfficientEncoder":false}]);
        let preencoded_stats: Vec<RtcStats> = serde_json::from_value(preencoded_fixture).unwrap();
        let preencoded_details =
            encoder_details(&preencoded_stats, video_outbound(&preencoded_stats).unwrap(), None);
        assert_eq!(preencoded_details.input_path.as_deref(), Some("d3d11_nv12"));
        assert_eq!(preencoded_details.fallback_active, Some(false));
        assert_eq!(preencoded_details.fallback_reason, None);
    }

    #[test]
    fn old_media_stats_payload_preserves_compatibility() {
        let value = serde_json::json!({
            "preset":"ultra_4k60", "connectionType":"direct", "width":1152,"height":744,
            "fps":58, "bitrateKbps":44, "rttMs":31, "lossPct":0.0, "qualityState":"degraded"
        });
        let summary: MediaStatsSummary = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(summary.ice_route_details, None);
        assert_eq!(summary.encoder_details, None);
        assert_eq!(summary.voice_transport, None);
        assert_eq!(serde_json::to_value(summary).unwrap(), value);
    }

    #[test]
    fn non_relay_synthetic_candidate_is_not_proof_of_direct_path() {
        let fixtures = serde_json::json!([
            {"type":"transport","id":"transport0","selectedCandidatePairId":"pair","iceState":"connected"},
            {"type":"candidate-pair","id":"pair","state":"succeeded","localCandidateId":"local","remoteCandidateId":"remote","currentRoundTripTime":0.031},
            {"type":"local-candidate","id":"local","candidateType":"host","address":"198.18.6.18"},
            {"type":"remote-candidate","id":"remote","candidateType":"srflx","address":"203.0.113.42"}
        ]);
        let mut stats: Vec<RtcStats> = serde_json::from_value(fixtures).unwrap();
        assert_eq!(selected_ice_route(&stats), ("unknown", 31));
        if let RtcStats::LocalCandidate(c) = &mut stats[2] {
            c.local_candidate.address = "192.168.1.1".to_owned();
        }
        assert_eq!(selected_ice_route(&stats), ("direct", 31));
        if let RtcStats::RemoteCandidate(c) = &mut stats[3] {
            c.remote_candidate.address = "2001:2::1".to_owned();
        }
        assert_eq!(selected_ice_route(&stats), ("unknown", 31));
        if let RtcStats::RemoteCandidate(c) = &mut stats[3] {
            c.remote_candidate.candidate_type = Some(IceCandidateType::Relay);
        }
        assert_eq!(selected_ice_route(&stats), ("relay", 31));
    }

    #[test]
    fn distinguishes_synthetic_address_classes_without_exposing_values() {
        assert_eq!(address_kind("2001:2::1"), IceAddressKind::Synthetic);
        assert_eq!(address_kind("198.19.1.1"), IceAddressKind::Synthetic);
        assert_eq!(
            address_kind("::ffff:198.18.0.12"),
            IceAddressKind::Synthetic
        );
        assert_eq!(address_kind("100.64.1.2"), IceAddressKind::CarrierNat);
        assert_eq!(address_kind("192.168.1.1"), IceAddressKind::Private);
        assert_eq!(address_kind("fdfe:dcba::1"), IceAddressKind::Private);
        assert_eq!(address_kind("test.local"), IceAddressKind::Mdns);
    }

    #[test]
    fn encoder_rate_uses_recent_frame_and_time_deltas_and_resets() {
        let mut r = EncoderRate::default();
        let t = Instant::now();
        assert_eq!(r.sample(1, "one", t, 100, 2.0), (None, None));
        let (fps, mean) = r.sample(1, "one", t + Duration::from_secs(1), 120, 2.6);
        assert_eq!(fps, Some(20));
        assert!((mean.unwrap() - 30.0).abs() < 0.001);
        assert_eq!(
            r.sample(2, "one", t + Duration::from_secs(2), 140, 3.2),
            (None, None)
        );
        assert_eq!(
            r.sample(2, "new", t + Duration::from_secs(3), 1, 0.01),
            (None, None)
        );
        assert_eq!(
            r.sample(2, "new", t + Duration::from_secs(12), 2, 0.02),
            (None, None)
        );
    }

    #[test]
    fn selected_pair_rate_resets_when_the_pair_or_counter_changes() {
        let mut r = PairRate::default();
        let t = Instant::now();
        assert_eq!(r.sample("first", t, 1000, 1000), (None, None));
        assert_eq!(
            r.sample("first", t + Duration::from_secs(1), 126000, 26000),
            (Some(1000), Some(200))
        );
        // A diagnostic query between ticks doesn't reset the sample window.
        assert_eq!(
            r.sample("first", t + Duration::from_millis(1050), 126000, 26000),
            (Some(1000), Some(200))
        );
        assert_eq!(
            r.sample("new", t + Duration::from_secs(2), 5000000, 100),
            (None, None)
        );
        assert_eq!(
            r.sample("new", t + Duration::from_secs(3), 5000001, 200),
            (Some(0), Some(1))
        );
        assert_eq!(
            r.sample("new", t + Duration::from_secs(4), 1, 1),
            (None, None)
        );
        assert_eq!(
            r.sample("new", t + Duration::from_secs(15), 10000, 10000),
            (None, None)
        );
    }

    #[test]
    fn outbound_video_rate_uses_measured_bytes_and_resets() {
        let mut rate = SentVideoRate::default();
        let now = Instant::now();
        assert_eq!(rate.sample(0, 1, now, 10_000), 0);
        assert_eq!(
            rate.sample(0, 1, now + Duration::from_secs(1), 135_000),
            1000
        );
        assert_eq!(
            rate.sample(0, 1, now + Duration::from_millis(1050), 135_000),
            1000
        );
        assert_eq!(rate.sample(0, 1, now + Duration::from_secs(2), 135_000), 0);
        assert_eq!(rate.sample(0, 1, now + Duration::from_secs(3), 5), 0);
        assert_eq!(rate.sample(0, 2, now + Duration::from_secs(4), 500_000), 0);
        rate.reset();
        assert_eq!(
            rate.sample(0, 2, now + Duration::from_secs(5), 1_000_000),
            0
        );
        assert_eq!(
            rate.sample(1, 2, now + Duration::from_secs(5), 1_000_000),
            0
        );
        assert_eq!(
            rate.sample(1, 2, now + Duration::from_secs(6), 1_250_000),
            2000
        );
        assert_eq!(
            rate.sample(1, 2, now + Duration::from_secs(20), 9_250_000),
            0
        );
    }
}

#[cfg(test)]
mod control_backpressure_tests {
    use super::*;

    #[test]
    fn bounded_control_buffers_reserve_non_motion_capacity_and_do_not_wrap() {
        assert!(control_buffer_has_capacity(
            0,
            14,
            CTRL_MOTION_MAX_BUFFER_BYTES
        ));
        assert!(!control_buffer_has_capacity(
            CTRL_MOTION_MAX_BUFFER_BYTES,
            14,
            CTRL_MOTION_MAX_BUFFER_BYTES
        ));
        assert!(control_buffer_has_capacity(
            CTRL_MOTION_MAX_BUFFER_BYTES,
            14,
            CTRL_REALTIME_MAX_BUFFER_BYTES
        ));
        assert!(control_buffer_has_capacity(
            CTRL_RELIABLE_MAX_BUFFER_BYTES - 1,
            1,
            CTRL_RELIABLE_MAX_BUFFER_BYTES
        ));
        assert!(!control_buffer_has_capacity(
            CTRL_RELIABLE_MAX_BUFFER_BYTES,
            1,
            CTRL_RELIABLE_MAX_BUFFER_BYTES
        ));
        assert!(!control_buffer_has_capacity(
            u64::MAX,
            1,
            CTRL_REALTIME_MAX_BUFFER_BYTES
        ));
    }
}
