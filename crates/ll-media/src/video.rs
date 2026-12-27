//! Compressed Annex-B video tap bridge, SDP DTLS fingerprint extraction,
//! Polite Peer negotiation rule, TURN refresh scheduling, and preset bitrate math.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use libwebrtc::rtp_parameters::DegradationPreference as RtcDegradationPreference;
use ll_proto::{
    DegradationPreference, EncodedVideoCallback, QualityPresetId, QualityPresetSpec, ShareEpoch,
    VideoFramePacket, VIDEO_FLAG_CONFIG_RESET, VIDEO_FLAG_KEYFRAME,
};

/// Refresh TURN credentials 5 minutes (300,000 ms) before expiry (docs/06-Detailed-Design.md § 4.1).
pub const TURN_REFRESH_LEAD_MS: u64 = 300_000;

/// RTP header extension URI for zero playout delay (docs/06-Detailed-Design.md § 5.2).
pub const PLAYOUT_DELAY_EXTMAP_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamConfig {
    codec: u8,
    width: u16,
    height: u16,
}

/// Actual compressed frames accepted from the current authoritative source.
/// Unlike WebRTC's dummy decoded-frame metrics, these describe the media handed
/// to the app renderer. Counts include no private payloads or peer identifiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoTapStatistics {
    pub share_epoch: ShareEpoch,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub accepted_frames: u64,
    pub keyframes: u64,
    pub frames_dispatched_to_callback: u64,
    /// Native passthrough decoder counters. These distinguish RTP/codec
    /// negotiation failure (zero Decode calls) from tap routing/render issues.
    pub native_decode_invocations: u64,
    pub native_decode_keyframes: u64,
    pub native_keyframe_requests: u64,
    pub native_keyframe_request_successes: u64,
    pub native_configured_decoders: u64,
}

#[derive(Default)]
struct TapRate {
    recent: VecDeque<(Instant, usize)>,
    width: u16,
    height: u16,
    accepted: u64,
    keyframes: u64,
    dispatched: u64,
    // Native decoder counters are process-global in webrtc-sys. Keep an epoch
    // baseline so diagnostics describe this room/share epoch instead of
    // accumulating stale work from previous rooms.
    native_decode_invocations_base: u64,
    native_decode_keyframes_base: u64,
    native_keyframe_requests_base: u64,
    native_keyframe_request_successes_base: u64,
    native_configured_decoders_base: u64,
}

impl TapRate {
    fn reset_native_baselines(&mut self) {
        self.native_decode_invocations_base =
            webrtc_sys::encoded_decoder_tap::ffi::tap_decode_invocations();
        self.native_decode_keyframes_base =
            webrtc_sys::encoded_decoder_tap::ffi::tap_decode_keyframes();
        self.native_keyframe_requests_base =
            webrtc_sys::encoded_decoder_tap::ffi::tap_keyframe_requests();
        self.native_keyframe_request_successes_base =
            webrtc_sys::encoded_decoder_tap::ffi::tap_keyframe_request_successes();
        self.native_configured_decoders_base =
            webrtc_sys::encoded_decoder_tap::ffi::tap_configured_decoders();
    }

    fn prune(&mut self, now: Instant) {
        while self
            .recent
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= Duration::from_secs(1))
        {
            self.recent.pop_front();
        }
    }

    fn record(&mut self, now: Instant, width: u16, height: u16, bytes: usize, keyframe: bool) {
        self.prune(now);
        // Bound to well above every supported real frame rate even if a hostile
        // peer overruns the decoder. Never retain compressed or raw frame bytes.
        if self.recent.len() >= 240 {
            self.recent.pop_front();
        }
        self.recent.push_back((now, bytes));
        if width > 0 && height > 0 {
            self.width = width;
            self.height = height;
        }
        self.accepted = self.accepted.saturating_add(1);
        self.keyframes = self.keyframes.saturating_add(u64::from(keyframe));
    }

    fn snapshot(&mut self, epoch: ShareEpoch, now: Instant) -> VideoTapStatistics {
        self.prune(now);
        let bytes = self
            .recent
            .iter()
            .fold(0u64, |sum, (_, n)| sum.saturating_add(*n as u64));
        let active = !self.recent.is_empty();
        VideoTapStatistics {
            share_epoch: epoch,
            width: if active { u32::from(self.width) } else { 0 },
            height: if active { u32::from(self.height) } else { 0 },
            fps: self.recent.len() as u32,
            bitrate_kbps: (bytes.saturating_mul(8) / 1000).min(u64::from(u32::MAX)) as u32,
            accepted_frames: self.accepted,
            keyframes: self.keyframes,
            frames_dispatched_to_callback: self.dispatched,
            native_decode_invocations:
                webrtc_sys::encoded_decoder_tap::ffi::tap_decode_invocations()
                    .saturating_sub(self.native_decode_invocations_base),
            native_decode_keyframes: webrtc_sys::encoded_decoder_tap::ffi::tap_decode_keyframes()
                .saturating_sub(self.native_decode_keyframes_base),
            native_keyframe_requests: webrtc_sys::encoded_decoder_tap::ffi::tap_keyframe_requests()
                .saturating_sub(self.native_keyframe_requests_base),
            native_keyframe_request_successes:
                webrtc_sys::encoded_decoder_tap::ffi::tap_keyframe_request_successes()
                    .saturating_sub(self.native_keyframe_request_successes_base),
            native_configured_decoders:
                webrtc_sys::encoded_decoder_tap::ffi::tap_configured_decoders()
                    .saturating_sub(self.native_configured_decoders_base),
        }
    }
}

struct TapRouting {
    epoch: ShareEpoch,
    owner: Option<String>,
    sources: BTreeMap<String, u64>,
    awaiting_keyframe: bool,
    rate: TapRate,
}

impl TapRouting {
    fn current_source(&self) -> Option<u64> {
        if self.epoch == 0 {
            None
        } else {
            self.owner
                .as_ref()
                .and_then(|p| self.sources.get(p).copied())
        }
    }
}

struct TapSubscriber {
    routing: Mutex<TapRouting>,
    callback: Arc<RwLock<Option<EncodedVideoCallback>>>,
    last_config: Mutex<Option<StreamConfig>>,
    last_keyframe: Mutex<Option<VideoFramePacket>>,
}

struct TapRegistry {
    subscribers: BTreeMap<u64, Arc<TapSubscriber>>,
    native_installed: bool,
}

static TAP_REGISTRY: OnceLock<Mutex<TapRegistry>> = OnceLock::new();
static NEXT_TAP_SUB_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_SOURCE_ID: AtomicU64 = AtomicU64::new(1);

fn registry() -> &'static Mutex<TapRegistry> {
    TAP_REGISTRY.get_or_init(|| {
        Mutex::new(TapRegistry {
            subscribers: BTreeMap::new(),
            native_installed: false,
        })
    })
}

fn dispatch_tapped_frame(
    source: u64,
    codec: u8,
    is_keyframe: bool,
    width: u16,
    height: u16,
    timestamp_us: u64,
    payload: &[u8],
) {
    if payload.is_empty() {
        return;
    }

    // Collect callbacks & packets under the registry lock, then invoke without holding locks.
    let deliveries: Vec<(EncodedVideoCallback, VideoFramePacket)> = {
        let Ok(reg) = registry().lock() else {
            return;
        };
        let mut out = Vec::with_capacity(reg.subscribers.len());
        let cfg = StreamConfig {
            codec,
            width,
            height,
        };

        for sub in reg.subscribers.values() {
            // One coherent snapshot binds immutable decoder factory source to
            // coordinator owner/epoch. Never re-read epoch when constructing packet.
            let Ok(mut routing) = sub.routing.lock() else {
                continue;
            };
            if source == 0 || routing.current_source() != Some(source) {
                continue;
            }
            if routing.awaiting_keyframe {
                if !is_keyframe {
                    continue;
                }
                routing.awaiting_keyframe = false;
            }
            let epoch = routing.epoch;
            routing
                .rate
                .record(Instant::now(), width, height, payload.len(), is_keyframe);
            // Only emit CONFIG_RESET on keyframes so in-flight delta frames arriving
            // after `reset_stream_config()` never force a WebCodecs reconfigure without an IDR.
            let config_changed = if is_keyframe {
                match sub.last_config.lock() {
                    Ok(mut last) => {
                        if *last != Some(cfg) {
                            *last = Some(cfg);
                            true
                        } else {
                            false
                        }
                    }
                    Err(_) => false,
                }
            } else {
                false
            };

            let mut flags = 0u8;
            if is_keyframe {
                flags |= VIDEO_FLAG_KEYFRAME;
            }
            if config_changed {
                flags |= VIDEO_FLAG_CONFIG_RESET;
            }

            let pkt = VideoFramePacket {
                codec,
                flags,
                share_epoch: epoch,
                width,
                height,
                timestamp_us,
                payload: payload.to_vec(),
            };

            if is_keyframe {
                if let Ok(mut kf_slot) = sub.last_keyframe.lock() {
                    let mut cached = pkt.clone();
                    cached.flags |= VIDEO_FLAG_CONFIG_RESET;
                    *kf_slot = Some(cached);
                }
            }

            let cb_opt = sub.callback.read().ok().and_then(|guard| guard.clone());
            if let Some(cb) = cb_opt {
                routing.rate.dispatched = routing.rate.dispatched.saturating_add(1);
                out.push((cb, pkt));
            }
        }
        out
    };

    for (cb, pkt) in deliveries {
        cb(pkt);
    }
}

fn on_native_encoded_frame(
    source: u64,
    codec: u8,
    is_keyframe: bool,
    width: u16,
    height: u16,
    timestamp_us: u64,
    payload: &[u8],
) {
    dispatch_tapped_frame(
        source,
        codec,
        is_keyframe,
        width,
        height,
        timestamp_us,
        payload,
    );
}

/// RAII handle connecting one `MediaEngine` instance to the global
/// `webrtc_sys::encoded_decoder_tap` passthrough hook.
pub struct VideoTapHandle {
    id: u64,
    subscriber: Arc<TapSubscriber>,
}

impl VideoTapHandle {
    /// Registers a subscriber and guarantees the native `PassthroughTapVideoDecoder`
    /// hook is enabled before creating a `PeerConnectionFactory`.
    pub fn register(initial_share_epoch: ShareEpoch) -> Self {
        let id = NEXT_TAP_SUB_ID.fetch_add(1, Ordering::Relaxed);
        let subscriber = Arc::new(TapSubscriber {
            routing: Mutex::new(TapRouting {
                epoch: initial_share_epoch,
                owner: None,
                sources: BTreeMap::new(),
                awaiting_keyframe: initial_share_epoch != 0,
                rate: TapRate::default(),
            }),
            callback: Arc::new(RwLock::new(None)),
            last_config: Mutex::new(None),
            last_keyframe: Mutex::new(None),
        });

        if let Ok(mut routing) = subscriber.routing.lock() {
            routing.rate.reset_native_baselines();
        }
        let mut reg = registry().lock().expect("tap registry mutex poisoned");
        reg.subscribers.insert(id, Arc::clone(&subscriber));
        if !reg.native_installed
            || !webrtc_sys::encoded_decoder_tap::ffi::is_encoded_video_tap_enabled()
        {
            webrtc_sys::encoded_decoder_tap::ffi::set_bound_encoded_video_tap(
                on_native_encoded_frame,
            );
            reg.native_installed = true;
        }

        Self { id, subscriber }
    }

    pub fn set_callback(&self, cb: Option<EncodedVideoCallback>) {
        // Keep cache replay in lock order routing -> config/cache. Invoke outside locks.
        let cached = if let Ok(routing) = self.subscriber.routing.lock() {
            if let Ok(mut guard) = self.subscriber.callback.write() {
                *guard = cb.clone();
            }
            self.reset_stream_config();
            self.subscriber
                .last_keyframe
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .filter(|pkt| {
                    pkt.share_epoch == routing.epoch && routing.current_source().is_some()
                })
        } else {
            None
        };
        if let (Some(callback), Some(packet)) = (cb, cached) {
            callback(packet);
        }
    }

    pub fn set_share_owner(&self, epoch: ShareEpoch, owner: Option<&str>) {
        let Ok(mut route) = self.subscriber.routing.lock() else {
            return;
        };
        let epoch = if owner.is_some() { epoch } else { 0 };
        if route.epoch != epoch || route.owner.as_deref() != owner {
            route.epoch = epoch;
            route.owner = owner.map(str::to_owned);
            route.awaiting_keyframe = epoch != 0;
            route.rate = TapRate::default();
            route.rate.reset_native_baselines();
            self.reset_stream_config();
            if let Ok(mut cached) = self.subscriber.last_keyframe.lock() {
                *cached = None;
            }
        }
        // The receiver tap may have been waiting for its first IDR while the
        // authoritative owner/source route was being established. Request a
        // fresh keyframe now that the source is known, instead of relying on a
        // decoder-side PLI that cannot fire until the tap has seen a frame.
        let source = route.current_source();
        drop(route);
        if let Some(source) = source {
            let _ = webrtc_sys::encoded_decoder_tap::ffi::generate_tap_sender_keyframe(source);
        }
    }

    pub fn set_share_epoch(&self, epoch: ShareEpoch) {
        let Ok(mut route) = self.subscriber.routing.lock() else {
            return;
        };
        let mut request_keyframe = None;
        if route.epoch != epoch {
            route.epoch = epoch;
            if epoch == 0 {
                route.owner = None;
            }
            route.awaiting_keyframe = epoch != 0;
            route.rate = TapRate::default();
            route.rate.reset_native_baselines();
            self.reset_stream_config();
            if let Ok(mut cached) = self.subscriber.last_keyframe.lock() {
                *cached = None;
            }
            // A share restart normally keeps the same owner but changes the
            // epoch. Request an IDR for the newly authoritative stream instead
            // of waiting for a decoder-side PLI that may be fenced by the old
            // epoch and never reach the new sender.
            request_keyframe = route.current_source();
        }
        drop(route);
        if let Some(source) = request_keyframe {
            let _ = webrtc_sys::encoded_decoder_tap::ffi::generate_tap_sender_keyframe(source);
        }
    }

    pub(crate) fn register_source(&self, peer_id: &str) -> u64 {
        // Keep a stable decoder source tag while a peer reconnects. A
        // PeerConnection can still deliver a few frames from its old decoder
        // after the signaling layer starts the replacement connection. If we
        // allocate a new tag on every reconnect, those in-flight frames no
        // longer match current_source() and are silently filtered, leaving
        // decodeInvocations high but dispatchedFrames at zero. Reusing the
        // peer's tag keeps old and new decoder instances on the same routing
        // lane until the peer is actually unregistered.
        if let Ok(route) = self.subscriber.routing.lock() {
            if let Some(existing) = route.sources.get(peer_id).copied() {
                drop(route);
                let _ = webrtc_sys::encoded_decoder_tap::ffi::generate_tap_sender_keyframe(existing);
                return existing;
            }
        }
        let tag = NEXT_SOURCE_ID.fetch_add(1, Ordering::Relaxed);
        let mut request_keyframe = None;
        if let Ok(mut route) = self.subscriber.routing.lock() {
            let previous = route.current_source();
            let old = route.sources.insert(peer_id.to_owned(), tag);
            if previous != route.current_source() {
                route.awaiting_keyframe = route.epoch != 0;
                route.rate = TapRate::default();
                self.reset_stream_config();
                if let Ok(mut cached) = self.subscriber.last_keyframe.lock() {
                    *cached = None;
                }
                // Room reconciliation may set the owner before this peer's
                // source is registered. Once registration makes the route
                // authoritative, request an IDR immediately so a receiver
                // cannot remain blocked on a keyframe that already passed.
                request_keyframe = route.current_source();
            }
            drop(route);
            if let Some(old) = old {
                webrtc_sys::encoded_decoder_tap::ffi::forget_decoder_source(old);
            }
        }
        if let Some(source) = request_keyframe {
            let _ = webrtc_sys::encoded_decoder_tap::ffi::generate_tap_sender_keyframe(source);
        }
        tag
    }

    pub(crate) fn unregister_source(&self, peer_id: &str) {
        if let Ok(mut route) = self.subscriber.routing.lock() {
            let previous = route.current_source();
            let old = route.sources.remove(peer_id);
            if previous != route.current_source() {
                route.awaiting_keyframe = route.epoch != 0;
                route.rate = TapRate::default();
                self.reset_stream_config();
                if let Ok(mut cached) = self.subscriber.last_keyframe.lock() {
                    *cached = None;
                }
            }
            drop(route);
            if let Some(tag) = old {
                webrtc_sys::encoded_decoder_tap::ffi::forget_decoder_source(tag);
            }
        }
    }

    pub(crate) fn request_remote_keyframe(&self) -> bool {
        let Some(tag) = self
            .subscriber
            .routing
            .lock()
            .ok()
            .and_then(|route| route.current_source())
        else {
            return false;
        };
        webrtc_sys::encoded_decoder_tap::ffi::request_decoder_keyframe(tag);
        true
    }

    pub fn share_epoch(&self) -> ShareEpoch {
        self.subscriber.routing.lock().map(|r| r.epoch).unwrap_or(0)
    }

    pub fn statistics(&self) -> VideoTapStatistics {
        let Ok(mut route) = self.subscriber.routing.lock() else {
            return VideoTapStatistics::default();
        };
        let epoch = route.epoch;
        route.rate.snapshot(epoch, Instant::now())
    }

    pub fn reset_stream_config(&self) {
        if let Ok(mut guard) = self.subscriber.last_config.lock() {
            *guard = None;
        }
    }
}

impl Drop for VideoTapHandle {
    fn drop(&mut self) {
        if let Ok(mut reg) = registry().lock() {
            reg.subscribers.remove(&self.id);
            if reg.subscribers.is_empty() && reg.native_installed {
                webrtc_sys::encoded_decoder_tap::ffi::clear_encoded_video_tap();
                reg.native_installed = false;
            }
        }
    }
}

/// Extracts and normalizes the DTLS certificate fingerprint from an SDP string
/// (RFC 4572 `a=fingerprint:<hash-func> <hex>`).
///
/// Returns `None` if no fingerprint is present, if any fingerprint attribute is malformed,
/// or if multiple `a=fingerprint:` lines disagree (blocks split-fingerprint SDP injection).
pub fn extract_sdp_dtls_fingerprint(sdp: &str) -> Option<String> {
    let mut found: Option<String> = None;

    for raw_line in sdp.lines() {
        let line = raw_line.trim();
        let Some(rest) = line
            .strip_prefix("a=fingerprint:")
            .or_else(|| line.strip_prefix("A=FINGERPRINT:"))
        else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let alg = parts.next()?;
        let fp = parts.next()?;
        if parts.next().is_some() || alg.is_empty() || fp.is_empty() {
            return None;
        }
        let normalized = format!("{} {}", alg.to_ascii_lowercase(), fp.to_ascii_lowercase());
        match &found {
            Some(prev) if prev != &normalized => return None,
            Some(_) => {}
            None => found = Some(normalized),
        }
    }

    found
}

/// Perfect Negotiation Polite Peer rule (docs/06-Detailed-Design.md § 5.1):
/// `self_id < remote_id` is Impolite / initial Offerer; `self_id > remote_id` is Polite.
pub fn is_polite_peer(self_id: &str, remote_id: &str) -> bool {
    self_id > remote_id
}

/// Returns `true` when TURN credentials should be proactively refreshed
/// (5 minutes before `expires_at_ms`, per docs/06-Detailed-Design.md § 4.1).
pub fn needs_turn_refresh(now_ms: u64, expires_at_ms: u64) -> bool {
    now_ms >= expires_at_ms.saturating_sub(TURN_REFRESH_LEAD_MS)
}

/// Maps `ll_proto::DegradationPreference` to `libwebrtc`'s `DegradationPreference`.
pub fn map_degradation_preference(pref: DegradationPreference) -> RtcDegradationPreference {
    match pref {
        DegradationPreference::MaintainFramerateAndResolution => {
            RtcDegradationPreference::MaintainFramerateAndResolution
        }
        DegradationPreference::MaintainResolution => RtcDegradationPreference::MaintainResolution,
        DegradationPreference::MaintainFramerate => RtcDegradationPreference::MaintainFramerate,
        DegradationPreference::Balanced => RtcDegradationPreference::Balanced,
    }
}

/// Computes the effective preset for a viewer capped by an optional per-viewer `max_preset`.
pub fn effective_viewer_preset(
    share_preset: QualityPresetId,
    viewer_max: Option<QualityPresetId>,
) -> QualityPresetId {
    let Some(cap) = viewer_max else {
        return share_preset;
    };
    let s = share_preset.spec();
    let c = cap.spec();
    if c.max_bitrate_kbps < s.max_bitrate_kbps
        || (c.max_bitrate_kbps == s.max_bitrate_kbps && c.width * c.height < s.width * s.height)
    {
        cap
    } else {
        share_preset
    }
}

/// Allocates available uplink bandwidth fairly across 1–2 viewers (docs/06-Detailed-Design.md § 5.2):
/// each viewer receives its `min_bitrate_kbps` floor (scaled proportionally if uplink is below sum of floors),
/// then remaining uplink is split evenly up to each viewer's `max_bitrate_kbps` cap, independent of join order.
pub fn compute_fair_viewer_bitrates(
    available_uplink_kbps: u32,
    specs: &[QualityPresetSpec],
) -> Vec<u32> {
    if specs.is_empty() {
        return Vec::new();
    }
    let total_max: u64 = specs.iter().map(|s| s.max_bitrate_kbps as u64).sum();
    if available_uplink_kbps as u64 >= total_max {
        return specs.iter().map(|s| s.max_bitrate_kbps).collect();
    }

    let total_min: u64 = specs.iter().map(|s| s.min_bitrate_kbps as u64).sum();
    if available_uplink_kbps as u64 <= total_min {
        if total_min == 0 {
            return vec![0; specs.len()];
        }
        return specs
            .iter()
            .map(|s| {
                ((available_uplink_kbps as u64 * s.min_bitrate_kbps as u64) / total_min) as u32
            })
            .collect();
    }

    let mut alloc: Vec<u32> = specs.iter().map(|s| s.min_bitrate_kbps).collect();
    let mut remaining = available_uplink_kbps as u64 - total_min;

    // Water-filling across viewers that still have headroom below max_bitrate_kbps.
    while remaining > 0 {
        let open: Vec<usize> = specs
            .iter()
            .enumerate()
            .filter_map(|(i, s)| (alloc[i] < s.max_bitrate_kbps).then_some(i))
            .collect();
        if open.is_empty() {
            break;
        }
        let share = (remaining / open.len() as u64).max(1);
        let mut distributed = 0u64;
        for idx in open {
            if remaining == 0 {
                break;
            }
            let headroom = (specs[idx].max_bitrate_kbps - alloc[idx]) as u64;
            let grant = headroom.min(share).min(remaining);
            alloc[idx] += grant as u32;
            remaining -= grant;
            distributed += grant;
        }
        if distributed == 0 {
            break;
        }
    }

    alloc
}

/// Lists H.264 NAL unit types found in an Annex-B bitstream (`00 00 01` or `00 00 00 01`).
pub fn list_h264_nal_types(annex_b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 3 < annex_b.len() {
        let start_len = if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            3
        } else if i + 4 < annex_b.len()
            && annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        let nal_start = i + start_len;
        if nal_start < annex_b.len() {
            out.push(annex_b[nal_start] & 0x1F);
        }
        i = nal_start;
    }
    out
}

/// Parses RFC 6381 `avc1.PPCCLL` codec string from the first H.264 SPS (NAL type 7) in Annex-B bytes.
pub fn parse_h264_sps_codec_string(annex_b: &[u8]) -> Option<String> {
    let mut i = 0usize;
    while i + 4 < annex_b.len() {
        let start_len = if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            3
        } else if i + 5 < annex_b.len()
            && annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        let nal_start = i + start_len;
        if nal_start + 4 <= annex_b.len() && (annex_b[nal_start] & 0x1F) == 7 {
            let profile_idc = annex_b[nal_start + 1];
            let constraint = annex_b[nal_start + 2];
            let level_idc = annex_b[nal_start + 3];
            return Some(format!(
                "avc1.{profile_idc:02x}{constraint:02x}{level_idc:02x}"
            ));
        }
        i = nal_start;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ll_proto::{VIDEO_CODEC_H264_ANNEXB, VIDEO_CODEC_HEVC_ANNEXB};

    #[test]
    fn ultra_preserves_resolution_and_frame_rate_while_other_presets_keep_adaptation() {
        assert_eq!(
            map_degradation_preference(QualityPresetId::Ultra4k60.spec().degradation),
            RtcDegradationPreference::MaintainFramerateAndResolution
        );
        assert_eq!(
            map_degradation_preference(QualityPresetId::High1440p60.spec().degradation),
            RtcDegradationPreference::MaintainFramerate
        );
        assert_eq!(
            map_degradation_preference(QualityPresetId::Office1080p30.spec().degradation),
            RtcDegradationPreference::MaintainResolution
        );
    }

    #[test]
    fn extract_sdp_dtls_fingerprint_handles_valid_and_split_sdp() {
        let sdp = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\na=fingerprint:sha-256 AA:BB:CC:DD:EE\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=fingerprint:SHA-256 aa:bb:cc:dd:ee\r\n";
        assert_eq!(
            extract_sdp_dtls_fingerprint(sdp).as_deref(),
            Some("sha-256 aa:bb:cc:dd:ee")
        );

        // Missing fingerprint -> None
        assert_eq!(extract_sdp_dtls_fingerprint("v=0\r\nm=audio 9\r\n"), None);

        // Conflicting fingerprints across m-sections -> None (anti-MITM)
        let split = "v=0\r\na=fingerprint:sha-256 AA:BB\r\na=fingerprint:sha-256 CC:DD\r\n";
        assert_eq!(extract_sdp_dtls_fingerprint(split), None);
    }

    #[test]
    fn polite_peer_and_turn_refresh_rules() {
        assert!(is_polite_peer("peer_b", "peer_a"));
        assert!(!is_polite_peer("peer_a", "peer_b"));
        assert!(!is_polite_peer("peer_a", "peer_a"));

        let expires = 3_600_000u64;
        assert!(!needs_turn_refresh(3_299_999, expires));
        assert!(needs_turn_refresh(3_300_000, expires));
        assert!(needs_turn_refresh(4_000_000, expires));
        assert!(needs_turn_refresh(0, 100_000));
    }

    #[test]
    fn reconnect_reuses_decoder_source_tag_for_same_peer() {
        let handle = VideoTapHandle::register(0);
        let first = handle.register_source("peer-a");
        let second = handle.register_source("peer-a");
        assert_eq!(first, second);
    }

    #[test]
    fn tap_statistics_measure_only_authorized_fresh_encoded_media() {
        let handle = VideoTapHandle::register(0);
        let old = handle.register_source("old");
        let new = handle.register_source("new");
        handle.set_share_owner(1, Some("old"));
        let bytes = [0u8; 1000];
        dispatch_tapped_frame(new, VIDEO_CODEC_H264_ANNEXB, true, 640, 432, 1, &bytes);
        assert_eq!(handle.statistics().accepted_frames, 0);
        dispatch_tapped_frame(old, VIDEO_CODEC_H264_ANNEXB, true, 640, 432, 2, &bytes);
        let stats = handle.statistics();
        assert_eq!(
            (stats.width, stats.height, stats.fps, stats.bitrate_kbps),
            (640, 432, 1, 8)
        );
        assert_eq!(
            (
                stats.accepted_frames,
                stats.keyframes,
                stats.frames_dispatched_to_callback
            ),
            (1, 1, 0)
        );
        handle.set_callback(Some(Arc::new(|_| {})));
        dispatch_tapped_frame(old, VIDEO_CODEC_H264_ANNEXB, false, 640, 432, 3, &bytes);
        assert_eq!(handle.statistics().frames_dispatched_to_callback, 1);
        handle.set_share_owner(2, Some("new"));
        dispatch_tapped_frame(old, VIDEO_CODEC_H264_ANNEXB, true, 640, 432, 4, &bytes);
        let stats = handle.statistics();
        assert_eq!(
            (
                stats.share_epoch,
                stats.accepted_frames,
                stats.width,
                stats.fps
            ),
            (2, 0, 0, 0)
        );
        let now = Instant::now();
        let mut rate = TapRate::default();
        rate.record(now, 640, 432, 1000, true);
        let expired = rate.snapshot(1, now + Duration::from_secs(2));
        assert_eq!(
            (
                expired.width,
                expired.height,
                expired.fps,
                expired.bitrate_kbps,
                expired.accepted_frames
            ),
            (0, 0, 0, 0, 1)
        );
    }

    #[test]
    fn tap_does_not_relabel_previous_owner_as_current() {
        let handle = VideoTapHandle::register(0);
        let old = handle.register_source("old");
        let new = handle.register_source("new");
        let received = Arc::new(Mutex::new(Vec::<VideoFramePacket>::new()));
        let target = Arc::clone(&received);
        handle.set_callback(Some(Arc::new(move |pkt| target.lock().unwrap().push(pkt))));
        handle.set_share_owner(1, Some("old"));
        dispatch_tapped_frame(old, VIDEO_CODEC_H264_ANNEXB, true, 10, 10, 1, &[1]);
        handle.set_share_owner(2, Some("new"));
        dispatch_tapped_frame(old, VIDEO_CODEC_H264_ANNEXB, true, 10, 10, 2, &[2]);
        dispatch_tapped_frame(new, VIDEO_CODEC_H264_ANNEXB, true, 10, 10, 3, &[3]);
        let frames = received.lock().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(
            (frames[0].share_epoch, frames[0].payload.as_slice()),
            (1, &[1u8][..])
        );
        assert_eq!(
            (frames[1].share_epoch, frames[1].payload.as_slice()),
            (2, &[3u8][..])
        );
    }

    #[test]
    fn epoch_switch_drops_deltas_until_a_fresh_keyframe() {
        let handle = VideoTapHandle::register(0);
        let source = handle.register_source("peer-a");
        let received = Arc::new(Mutex::new(Vec::<VideoFramePacket>::new()));
        let target = Arc::clone(&received);
        handle.set_callback(Some(Arc::new(move |pkt| target.lock().unwrap().push(pkt))));

        handle.set_share_owner(1, Some("peer-a"));
        dispatch_tapped_frame(source, VIDEO_CODEC_H264_ANNEXB, true, 10, 10, 1, &[1]);
        dispatch_tapped_frame(source, VIDEO_CODEC_H264_ANNEXB, false, 10, 10, 2, &[2]);

        // Same owner, new epoch: the old decoder may still emit deltas, but
        // they are not safe to relabel as the new stream.
        handle.set_share_owner(2, Some("peer-a"));
        dispatch_tapped_frame(source, VIDEO_CODEC_H264_ANNEXB, false, 10, 10, 3, &[3]);
        dispatch_tapped_frame(source, VIDEO_CODEC_H264_ANNEXB, true, 10, 10, 4, &[4]);
        dispatch_tapped_frame(source, VIDEO_CODEC_H264_ANNEXB, false, 10, 10, 5, &[5]);

        let frames = received.lock().unwrap();
        assert_eq!(frames.len(), 4);
        assert_eq!(frames[2].share_epoch, 2);
        assert_eq!(frames[2].flags, VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_CONFIG_RESET);
        assert_eq!(frames[3].payload.as_slice(), &[5]);
    }

    #[test]
    fn video_tap_sets_keyframe_and_config_reset_on_change() {
        let handle = VideoTapHandle::register(7);
        let source = handle.register_source("peer-a");
        handle.set_share_owner(7, Some("peer-a"));
        let received = Arc::new(Mutex::new(Vec::<VideoFramePacket>::new()));
        let rx_clone = Arc::clone(&received);
        handle.set_callback(Some(Arc::new(move |pkt| {
            rx_clone.lock().unwrap().push(pkt);
        })));

        dispatch_tapped_frame(
            source + 1000000,
            VIDEO_CODEC_H264_ANNEXB,
            true,
            1280,
            720,
            1,
            &[0, 0, 0, 1, 0x65],
        );
        // Frame 1: initial keyframe -> KEYFRAME | CONFIG_RESET
        dispatch_tapped_frame(
            source,
            VIDEO_CODEC_H264_ANNEXB,
            true,
            1280,
            720,
            1000,
            &[0, 0, 0, 1, 0x65],
        );
        // Frame 2: same config delta -> flags == 0
        dispatch_tapped_frame(
            source,
            VIDEO_CODEC_H264_ANNEXB,
            false,
            1280,
            720,
            2000,
            &[0, 0, 0, 1, 0x41],
        );
        // Frame 3: resolution change -> CONFIG_RESET
        dispatch_tapped_frame(
            source,
            VIDEO_CODEC_H264_ANNEXB,
            true,
            1920,
            1080,
            3000,
            &[0, 0, 0, 1, 0x65],
        );
        // Frame 4: codec change -> CONFIG_RESET
        dispatch_tapped_frame(
            source,
            VIDEO_CODEC_HEVC_ANNEXB,
            true,
            1920,
            1080,
            4000,
            &[0, 0, 0, 1, 0x40],
        );

        let frames = received.lock().unwrap();
        assert_eq!(frames.len(), 4);
        assert_eq!(frames[0].share_epoch, 7);
        assert_eq!(
            frames[0].flags,
            VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_CONFIG_RESET
        );
        assert_eq!(frames[1].flags, 0);
        assert_eq!(
            frames[2].flags,
            VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_CONFIG_RESET
        );
        assert_eq!(frames[2].width, 1920);
        assert_eq!(frames[3].codec, VIDEO_CODEC_HEVC_ANNEXB);
        assert_eq!(
            frames[3].flags,
            VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_CONFIG_RESET
        );

        // Verify 24B wire header roundtrip
        let wire = frames[0].encode();
        assert_eq!(VideoFramePacket::decode(&wire), Some(frames[0].clone()));
    }

    #[test]
    fn reset_stream_config_only_marks_next_keyframe_not_inflight_deltas() {
        let handle = VideoTapHandle::register(9);
        let source = handle.register_source("peer-a");
        handle.set_share_owner(9, Some("peer-a"));
        let received = Arc::new(Mutex::new(Vec::<VideoFramePacket>::new()));
        let rx_clone = Arc::clone(&received);
        handle.set_callback(Some(Arc::new(move |pkt| {
            rx_clone.lock().unwrap().push(pkt);
        })));

        dispatch_tapped_frame(
            source,
            VIDEO_CODEC_H264_ANNEXB,
            true,
            1920,
            1080,
            1000,
            &[0, 0, 0, 1, 0x65],
        );
        handle.reset_stream_config();
        // In-flight delta arriving after reset_stream_config() must NOT get CONFIG_RESET.
        dispatch_tapped_frame(
            source,
            VIDEO_CODEC_H264_ANNEXB,
            false,
            1920,
            1080,
            2000,
            &[0, 0, 0, 1, 0x41],
        );
        // Subsequent keyframe gets KEYFRAME | CONFIG_RESET.
        dispatch_tapped_frame(
            source,
            VIDEO_CODEC_H264_ANNEXB,
            true,
            1920,
            1080,
            3000,
            &[0, 0, 0, 1, 0x65],
        );

        let frames = received.lock().unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[1].flags, 0);
        assert_eq!(
            frames[2].flags,
            VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_CONFIG_RESET
        );
    }

    #[test]
    fn fair_viewer_bitrate_allocation_is_order_independent() {
        let a = QualityPresetId::High1440p60.spec(); // min 2000, max 10000
        let b = QualityPresetId::Saver720p30.spec(); // min 350, max 1200

        // Plenty of uplink -> both get max
        assert_eq!(
            compute_fair_viewer_bitrates(20_000, &[a, b]),
            vec![10_000, 1_200]
        );

        // Constrained uplink 6000 kbps:
        // floors = 2000 + 350 = 2350, remaining = 3650
        // b only needs +850 to reach 1200, a gets remaining +2800 -> 4800
        let alloc_ab = compute_fair_viewer_bitrates(6_000, &[a, b]);
        let alloc_ba = compute_fair_viewer_bitrates(6_000, &[b, a]);
        assert_eq!(alloc_ab, vec![4_800, 1_200]);
        assert_eq!(alloc_ba, vec![1_200, 4_800]);
    }
}
