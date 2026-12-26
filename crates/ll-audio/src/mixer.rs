//! Real-time 10ms (`480` frames @ `48kHz` mono/stereo) audio mixer,
//! knee-`tanh` soft limiter, External ADM AEC3 render-reference ring buffer,
//! and 15 Hz (`>= 66ms`) throttled RMS & speaking-state meter.

use std::collections::{BTreeMap, VecDeque};

use ll_proto::PeerId;

/// Native pipeline sample rate (48 kHz, matching Opus & `libwebrtc` External ADM).
pub const SAMPLE_RATE_HZ: u32 = 48_000;
/// Real-time audio processing quantum in milliseconds.
pub const FRAME_DURATION_MS: u32 = 10;
/// Number of PCM frames per 10ms quantum at 48 kHz (`48_000 / 100 = 480`).
pub const FRAMES_PER_10MS: usize = 480;
/// Mono channel count.
pub const MONO_CHANNELS: usize = 1;
/// Stereo channel count.
pub const STEREO_CHANNELS: usize = 2;
/// Samples per 10ms mono frame.
pub const MONO_SAMPLES_10MS: usize = FRAMES_PER_10MS * MONO_CHANNELS;
/// Interleaved samples per 10ms stereo frame.
pub const STEREO_SAMPLES_10MS: usize = FRAMES_PER_10MS * STEREO_CHANNELS;

/// Minimum allowed per-peer gain (0%).
pub const MIN_PEER_GAIN: f32 = 0.0;
/// Maximum allowed per-peer gain (200%).
pub const MAX_PEER_GAIN: f32 = 2.0;
/// Minimum allowed share audio gain (0%).
pub const MIN_SHARE_GAIN: f32 = 0.0;
/// Maximum allowed share audio gain (100%).
pub const MAX_SHARE_GAIN: f32 = 1.0;

/// Minimum interval between `AudioLevelsSnapshot` emissions (`>= 66ms`, capping at `<= 15 Hz`).
pub const LEVEL_THROTTLE_MS: u64 = 66;
/// Default linear RMS threshold (~-36.5 dBFS) to classify active speech.
pub const DEFAULT_SPEAKING_RMS_THRESHOLD: f32 = 0.015;
/// Default AEC3 render-reference ring buffer capacity (16 x 10ms = 160ms).
pub const DEFAULT_RENDER_REF_CAPACITY: usize = 16;

/// Soft-clipping knee above which `tanh` saturation gently compresses peaks into `[-1.0, 1.0]`.
const SOFT_CLIP_KNEE: f32 = 0.85;

/// Channel layout of a 10ms 48 kHz PCM frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelLayout {
    Mono,
    Stereo,
}

impl ChannelLayout {
    pub const fn channels(self) -> usize {
        match self {
            Self::Mono => MONO_CHANNELS,
            Self::Stereo => STEREO_CHANNELS,
        }
    }

    pub const fn samples_per_10ms(self) -> usize {
        match self {
            Self::Mono => MONO_SAMPLES_10MS,
            Self::Stereo => STEREO_SAMPLES_10MS,
        }
    }
}

/// Fixed 10ms (`480` frames @ `48kHz`) floating-point PCM audio frame.
///
/// Stereo frames are interleaved `[L0, R0, L1, R1, ...]`.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFrame10ms {
    pub channels: ChannelLayout,
    pub samples: Vec<f32>,
}

impl AudioFrame10ms {
    /// Creates a zero-filled 10ms frame in the requested layout.
    pub fn silence(channels: ChannelLayout) -> Self {
        Self {
            channels,
            samples: vec![0.0; channels.samples_per_10ms()],
        }
    }

    /// Creates a constant-amplitude 10ms frame (useful for deterministic DSP tests).
    pub fn constant(channels: ChannelLayout, value: f32) -> Self {
        Self {
            channels,
            samples: vec![value; channels.samples_per_10ms()],
        }
    }

    /// Builds a 10ms mono frame from a 480-sample slice.
    pub fn from_mono_slice(samples: &[f32]) -> Option<Self> {
        if samples.len() != MONO_SAMPLES_10MS {
            return None;
        }
        Some(Self {
            channels: ChannelLayout::Mono,
            samples: samples.to_vec(),
        })
    }

    /// Builds a 10ms stereo interleaved frame from a 960-sample slice.
    pub fn from_stereo_slice(samples: &[f32]) -> Option<Self> {
        if samples.len() != STEREO_SAMPLES_10MS {
            return None;
        }
        Some(Self {
            channels: ChannelLayout::Stereo,
            samples: samples.to_vec(),
        })
    }

    /// Converts 16-bit signed PCM (from `libwebrtc` External ADM) into normalized `f32` samples.
    pub fn from_i16_pcm(channels: ChannelLayout, pcm: &[i16]) -> Option<Self> {
        if pcm.len() != channels.samples_per_10ms() {
            return None;
        }
        let samples = pcm
            .iter()
            .map(|&s| (f32::from(s) / 32768.0).clamp(-1.0, 1.0))
            .collect();
        Some(Self { channels, samples })
    }

    /// Quantizes normalized `f32` samples to 16-bit signed PCM for `libwebrtc` External ADM.
    pub fn to_i16_pcm(&self) -> Vec<i16> {
        self.samples
            .iter()
            .map(|&s| {
                let clamped = soft_clip(s);
                if clamped >= 1.0 {
                    i16::MAX
                } else if clamped <= -1.0 {
                    i16::MIN
                } else {
                    (clamped * 32767.0).round() as i16
                }
            })
            .collect()
    }

    /// Number of audio frames (always 480 for a valid 10ms frame).
    pub fn frame_count(&self) -> usize {
        self.samples.len() / self.channels.channels()
    }

    /// Computes linear RMS amplitude clamped to `[0.0, 1.0]`.
    pub fn rms(&self) -> f32 {
        compute_rms(&self.samples)
    }

    /// Returns a mono downmix (average of L/R if stereo, cloned if mono).
    pub fn to_mono(&self) -> Self {
        match self.channels {
            ChannelLayout::Mono => self.clone(),
            ChannelLayout::Stereo => {
                let mut out = Vec::with_capacity(MONO_SAMPLES_10MS);
                for &[l, r] in self.samples.as_chunks::<2>().0 {
                    out.push(0.5 * (l + r));
                }
                Self {
                    channels: ChannelLayout::Mono,
                    samples: out,
                }
            }
        }
    }

    /// Returns a stereo frame (duplicated mono into L/R if mono, cloned if stereo).
    pub fn to_stereo(&self) -> Self {
        match self.channels {
            ChannelLayout::Stereo => self.clone(),
            ChannelLayout::Mono => {
                let mut out = Vec::with_capacity(STEREO_SAMPLES_10MS);
                for &s in &self.samples {
                    out.push(s);
                    out.push(s);
                }
                Self {
                    channels: ChannelLayout::Stereo,
                    samples: out,
                }
            }
        }
    }
}

/// Knee-`tanh` soft clipper / limiter strictly bounding output into `[-1.0, 1.0]`.
///
/// Signals within `[-0.85, 0.85]` pass through with exact unity gain (zero harmonic
/// distortion at normal speaking levels), while boosted peaks (e.g., 200% peer boost
/// or summed multi-peer + share audio) saturate smoothly via `tanh`.
#[inline]
pub fn soft_clip(sample: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    let abs = sample.abs();
    if abs <= SOFT_CLIP_KNEE {
        return sample;
    }
    let headroom = 1.0 - SOFT_CLIP_KNEE;
    let excess = (abs - SOFT_CLIP_KNEE) / headroom;
    let limited = SOFT_CLIP_KNEE + headroom * excess.tanh();
    sample.signum() * limited.min(1.0)
}

/// Computes root-mean-square amplitude for a PCM slice, clamped into `[0.0, 1.0]`.
pub fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = if s.is_finite() { f64::from(s) } else { 0.0 };
            v * v
        })
        .sum();
    let mean_sq = sum_sq / (samples.len() as f64);
    (mean_sq.sqrt() as f32).clamp(0.0, 1.0)
}

/// Per-room volatile gain & local mute state (never persisted to `settings.json`).
#[derive(Debug, Clone, PartialEq)]
pub struct MixerGainState {
    pub peer_volumes: BTreeMap<PeerId, f32>,
    pub peer_muted: BTreeMap<PeerId, bool>,
    pub send_share_gain: f32,
    pub recv_share_gain: f32,
}

impl Default for MixerGainState {
    fn default() -> Self {
        Self {
            peer_volumes: BTreeMap::new(),
            peer_muted: BTreeMap::new(),
            send_share_gain: 1.0,
            recv_share_gain: 1.0,
        }
    }
}

impl MixerGainState {
    pub fn peer_gain(&self, peer_id: &str) -> f32 {
        self.peer_volumes.get(peer_id).copied().unwrap_or(1.0)
    }

    pub fn is_peer_muted(&self, peer_id: &str) -> bool {
        self.peer_muted.get(peer_id).copied().unwrap_or(false)
    }

    pub fn set_peer_volume(&mut self, peer_id: &PeerId, gain: f32) -> f32 {
        let clamped = gain.clamp(MIN_PEER_GAIN, MAX_PEER_GAIN);
        self.peer_volumes.insert(peer_id.clone(), clamped);
        clamped
    }

    pub fn set_peer_muted(&mut self, peer_id: &PeerId, muted: bool) {
        self.peer_muted.insert(peer_id.clone(), muted);
    }

    pub fn set_send_share_gain(&mut self, gain: f32) -> f32 {
        let clamped = gain.clamp(MIN_SHARE_GAIN, MAX_SHARE_GAIN);
        self.send_share_gain = clamped;
        clamped
    }

    pub fn set_recv_share_gain(&mut self, gain: f32) -> f32 {
        let clamped = gain.clamp(MIN_SHARE_GAIN, MAX_SHARE_GAIN);
        self.recv_share_gain = clamped;
        clamped
    }

    /// Resets all per-room gains and local mutes back to defaults (called on room exit).
    pub fn reset(&mut self) {
        self.peer_volumes.clear();
        self.peer_muted.clear();
        self.send_share_gain = 1.0;
        self.recv_share_gain = 1.0;
    }
}

/// Bounded ring buffer delivering final mixed 10ms render frames to `libwebrtc`
/// External ADM AEC3 as far-end echo reference.
#[derive(Debug, Clone)]
pub struct RenderReferenceRingBuffer {
    capacity: usize,
    queue: VecDeque<AudioFrame10ms>,
    overrun_count: u64,
    underrun_count: u64,
}

impl Default for RenderReferenceRingBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_RENDER_REF_CAPACITY)
    }
}

impl RenderReferenceRingBuffer {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            queue: VecDeque::with_capacity(cap),
            overrun_count: 0,
            underrun_count: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn overrun_count(&self) -> u64 {
        self.overrun_count
    }

    pub fn underrun_count(&self) -> u64 {
        self.underrun_count
    }

    /// Pushes a 10ms mixed render frame, dropping the oldest frame if full
    /// so real-time playback never blocks or grows latency unboundedly.
    pub fn push_frame(&mut self, frame: AudioFrame10ms) {
        if self.queue.len() >= self.capacity {
            self.queue.pop_front();
            self.overrun_count += 1;
        }
        self.queue.push_back(frame);
    }

    /// Pops the oldest 10ms render reference frame for AEC3 consumption.
    pub fn pop_frame(&mut self) -> Option<AudioFrame10ms> {
        let item = self.queue.pop_front();
        if item.is_none() {
            self.underrun_count += 1;
        }
        item
    }

    /// Pops a 10ms mono 16-bit PCM render reference directly into a fixed ADM buffer.
    pub fn pop_mono_i16(&mut self, out: &mut [i16; MONO_SAMPLES_10MS]) -> bool {
        match self.pop_frame() {
            Some(frame) => {
                let mono = frame.to_mono();
                let pcm = mono.to_i16_pcm();
                out.copy_from_slice(&pcm[..MONO_SAMPLES_10MS]);
                true
            }
            None => {
                out.fill(0);
                false
            }
        }
    }

    /// Pops a 10ms stereo interleaved 16-bit PCM render reference directly into a fixed ADM buffer.
    pub fn pop_stereo_i16(&mut self, out: &mut [i16; STEREO_SAMPLES_10MS]) -> bool {
        match self.pop_frame() {
            Some(frame) => {
                let stereo = frame.to_stereo();
                let pcm = stereo.to_i16_pcm();
                out.copy_from_slice(&pcm[..STEREO_SAMPLES_10MS]);
                true
            }
            None => {
                out.fill(0);
                false
            }
        }
    }

    pub fn clear(&mut self) {
        self.queue.clear();
    }
}

/// Throttled (`<= 15 Hz`) audio level & speaking-state payload driving UI speaking rings.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioLevelsSnapshot {
    pub self_rms: f32,
    pub self_speaking: bool,
    pub peer_speaking: BTreeMap<PeerId, bool>,
}

/// Deterministic 15 Hz (`>= 66ms`) throttled RMS & speaking-state calculator.
#[derive(Debug, Clone)]
pub struct LevelMeter {
    throttle_ms: u64,
    speaking_threshold: f32,
    last_emit_ms: Option<u64>,
    window_self_peak_rms: f32,
    window_peer_peak_rms: BTreeMap<PeerId, f32>,
    latest: AudioLevelsSnapshot,
}

impl Default for LevelMeter {
    fn default() -> Self {
        Self::new(LEVEL_THROTTLE_MS, DEFAULT_SPEAKING_RMS_THRESHOLD)
    }
}

impl LevelMeter {
    pub fn new(throttle_ms: u64, speaking_threshold: f32) -> Self {
        Self {
            throttle_ms: throttle_ms.max(1),
            speaking_threshold: speaking_threshold.clamp(0.0, 1.0),
            last_emit_ms: None,
            window_self_peak_rms: 0.0,
            window_peer_peak_rms: BTreeMap::new(),
            latest: AudioLevelsSnapshot {
                self_rms: 0.0,
                self_speaking: false,
                peer_speaking: BTreeMap::new(),
            },
        }
    }

    /// Feeds one 10ms self-mic RMS observation into the current throttle window.
    pub fn observe_self_rms(&mut self, rms: f32) {
        let v = if rms.is_finite() {
            rms.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if v > self.window_self_peak_rms {
            self.window_self_peak_rms = v;
        }
    }

    /// Forces self RMS to zero (used when mic is muted).
    pub fn reset_self_silent(&mut self) {
        self.window_self_peak_rms = 0.0;
        self.latest.self_rms = 0.0;
        self.latest.self_speaking = false;
    }

    /// Feeds one 10ms peer RMS observation into the current throttle window.
    pub fn observe_peer_rms(&mut self, peer_id: &PeerId, rms: f32) {
        let v = if rms.is_finite() {
            rms.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let entry = self
            .window_peer_peak_rms
            .entry(peer_id.clone())
            .or_insert(0.0);
        if v > *entry {
            *entry = v;
        }
    }

    /// Removes a peer from level tracking (e.g. peer left room).
    pub fn remove_peer(&mut self, peer_id: &str) {
        self.window_peer_peak_rms.remove(peer_id);
        self.latest.peer_speaking.remove(peer_id);
    }

    /// Clears all tracked peer levels (e.g. room reset).
    pub fn clear_peers(&mut self) {
        self.window_peer_peak_rms.clear();
        self.latest.peer_speaking.clear();
    }

    /// Emits a new `AudioLevelsSnapshot` if at least `throttle_ms` (`66ms`) has elapsed
    /// since the previous emission; otherwise returns `None`.
    pub fn maybe_emit(&mut self, now_ms: u64) -> Option<AudioLevelsSnapshot> {
        if let Some(last) = self.last_emit_ms {
            if now_ms.saturating_sub(last) < self.throttle_ms {
                return None;
            }
        }
        self.last_emit_ms = Some(now_ms);

        let self_rms = self.window_self_peak_rms;
        let self_speaking = self_rms >= self.speaking_threshold;
        let peer_speaking: BTreeMap<PeerId, bool> = self
            .window_peer_peak_rms
            .iter()
            .map(|(peer_id, &peak)| (peer_id.clone(), peak >= self.speaking_threshold))
            .collect();

        self.window_self_peak_rms = 0.0;
        for peak in self.window_peer_peak_rms.values_mut() {
            *peak = 0.0;
        }

        let snapshot = AudioLevelsSnapshot {
            self_rms,
            self_speaking,
            peer_speaking,
        };
        self.latest = snapshot.clone();
        Some(snapshot)
    }

    /// Returns the most recently emitted snapshot without advancing the throttle timer.
    pub fn latest_snapshot(&self) -> AudioLevelsSnapshot {
        self.latest.clone()
    }
}

/// Real-time 10ms audio mixer orchestrating:
/// - Per-peer gain (`0.0..=2.0`) & local mute isolation
/// - Independent `send_share_gain` (`0.0..=1.0`) and `recv_share_gain` (`0.0..=1.0`)
/// - Knee-`tanh` soft-clipping to prevent distortion at up to 200% boost
/// - Render-reference ring buffer feeding `libwebrtc` External ADM AEC3
/// - Throttled 15 Hz RMS & speaking-state calculation
#[derive(Debug, Clone)]
pub struct AudioMixer {
    output_layout: ChannelLayout,
    self_muted: bool,
    gains: MixerGainState,
    render_ref: RenderReferenceRingBuffer,
    level_meter: LevelMeter,
}

impl Default for AudioMixer {
    fn default() -> Self {
        Self::new(ChannelLayout::Stereo)
    }
}

impl AudioMixer {
    pub fn new(output_layout: ChannelLayout) -> Self {
        Self {
            output_layout,
            self_muted: true,
            gains: MixerGainState::default(),
            render_ref: RenderReferenceRingBuffer::default(),
            level_meter: LevelMeter::default(),
        }
    }

    pub fn with_render_ref_capacity(mut self, capacity: usize) -> Self {
        self.render_ref = RenderReferenceRingBuffer::new(capacity);
        self
    }

    pub fn output_layout(&self) -> ChannelLayout {
        self.output_layout
    }

    pub fn is_self_muted(&self) -> bool {
        self.self_muted
    }

    pub fn set_self_muted(&mut self, muted: bool) {
        self.self_muted = muted;
        if muted {
            self.level_meter.reset_self_silent();
        }
    }

    pub fn gains(&self) -> &MixerGainState {
        &self.gains
    }

    pub fn set_peer_volume(&mut self, peer_id: &PeerId, gain: f32) -> f32 {
        self.gains.set_peer_volume(peer_id, gain)
    }

    pub fn set_peer_muted(&mut self, peer_id: &PeerId, muted: bool) {
        self.gains.set_peer_muted(peer_id, muted);
    }

    pub fn set_send_share_gain(&mut self, gain: f32) -> f32 {
        self.gains.set_send_share_gain(gain)
    }

    pub fn set_recv_share_gain(&mut self, gain: f32) -> f32 {
        self.gains.set_recv_share_gain(gain)
    }

    pub fn reset_room_gains(&mut self) {
        self.gains.reset();
        self.level_meter.clear_peers();
    }

    pub fn remove_peer(&mut self, peer_id: &str) {
        self.level_meter.remove_peer(peer_id);
    }

    /// Processes an outgoing 10ms local microphone frame:
    /// - Enforces hard silence gate when `self_muted == true`
    /// - Updates self RMS meter
    /// - Soft-clips to `[-1.0, 1.0]`
    pub fn process_capture_mic(&mut self, mic_frame: &AudioFrame10ms) -> AudioFrame10ms {
        if self.self_muted {
            self.level_meter.reset_self_silent();
            return AudioFrame10ms::silence(mic_frame.channels);
        }
        let samples: Vec<f32> = mic_frame.samples.iter().map(|&s| soft_clip(s)).collect();
        let rms = compute_rms(&samples);
        self.level_meter.observe_self_rms(rms);
        AudioFrame10ms {
            channels: mic_frame.channels,
            samples,
        }
    }

    /// Processes an outgoing 10ms shared application/system audio frame with
    /// independent `send_share_gain` (`0.0..=1.0`), unaffected by microphone mute.
    pub fn process_send_share_frame(&self, share_frame: &AudioFrame10ms) -> AudioFrame10ms {
        let gain = self.gains.send_share_gain;
        if gain == 0.0 {
            return AudioFrame10ms::silence(share_frame.channels);
        }
        let samples = share_frame
            .samples
            .iter()
            .map(|&s| soft_clip(s * gain))
            .collect();
        AudioFrame10ms {
            channels: share_frame.channels,
            samples,
        }
    }

    /// Mixes all incoming peer voice frames (applying per-peer `0.0..=2.0` gain and
    /// local mute isolation) with optional incoming remote share audio (applying
    /// `recv_share_gain` `0.0..=1.0`), applies soft-clipping, updates per-peer RMS,
    /// and pushes the final mixed frame into the AEC3 render-reference ring buffer.
    pub fn mix_render_frame(
        &mut self,
        peer_frames: &[(&PeerId, &AudioFrame10ms)],
        remote_share: Option<&AudioFrame10ms>,
    ) -> AudioFrame10ms {
        let out_len = self.output_layout.samples_per_10ms();
        let mut accum = vec![0.0f32; out_len];

        for &(peer_id, frame) in peer_frames {
            if self.gains.is_peer_muted(peer_id) {
                self.level_meter.observe_peer_rms(peer_id, 0.0);
                continue;
            }
            let gain = self.gains.peer_gain(peer_id);
            let effective_rms = (frame.rms() * gain).min(1.0);
            self.level_meter.observe_peer_rms(peer_id, effective_rms);
            if gain == 0.0 {
                continue;
            }
            accumulate_frame(&mut accum, self.output_layout, frame, gain);
        }

        if let Some(share) = remote_share {
            let gain = self.gains.recv_share_gain;
            if gain > 0.0 {
                accumulate_frame(&mut accum, self.output_layout, share, gain);
            }
        }

        for sample in &mut accum {
            *sample = soft_clip(*sample);
        }

        let mixed = AudioFrame10ms {
            channels: self.output_layout,
            samples: accum,
        };
        self.render_ref.push_frame(mixed.clone());
        mixed
    }

    /// Pops the next 10ms mixed render frame for `libwebrtc` External ADM AEC3.
    pub fn pop_aec_render_ref(&mut self) -> Option<AudioFrame10ms> {
        self.render_ref.pop_frame()
    }

    /// Read-only access to the AEC3 render-reference ring buffer.
    pub fn render_ref_buffer(&self) -> &RenderReferenceRingBuffer {
        &self.render_ref
    }

    /// Mutable access to the AEC3 render-reference ring buffer (e.g. `pop_mono_i16`).
    pub fn render_ref_buffer_mut(&mut self) -> &mut RenderReferenceRingBuffer {
        &mut self.render_ref
    }

    /// Emits throttled (`>= 66ms`, `<= 15 Hz`) RMS & speaking-state snapshot.
    pub fn poll_levels(&mut self, now_ms: u64) -> Option<AudioLevelsSnapshot> {
        self.level_meter.maybe_emit(now_ms)
    }

    /// Latest emitted snapshot without advancing the throttle timer.
    pub fn latest_levels(&self) -> AudioLevelsSnapshot {
        self.level_meter.latest_snapshot()
    }
}

fn accumulate_frame(
    accum: &mut [f32],
    target_layout: ChannelLayout,
    src: &AudioFrame10ms,
    gain: f32,
) {
    match (target_layout, src.channels) {
        (ChannelLayout::Mono, ChannelLayout::Mono)
        | (ChannelLayout::Stereo, ChannelLayout::Stereo) => {
            for (dst, &s) in accum.iter_mut().zip(src.samples.iter()) {
                if s.is_finite() {
                    *dst += s * gain;
                }
            }
        }
        (ChannelLayout::Stereo, ChannelLayout::Mono) => {
            for (dst_pair, &s) in accum
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(src.samples.iter())
            {
                if s.is_finite() {
                    let scaled = s * gain;
                    dst_pair[0] += scaled;
                    dst_pair[1] += scaled;
                }
            }
        }
        (ChannelLayout::Mono, ChannelLayout::Stereo) => {
            for (dst, &[src_l, src_r]) in
                accum.iter_mut().zip(src.samples.as_chunks::<2>().0.iter())
            {
                let l = if src_l.is_finite() { src_l } else { 0.0 };
                let r = if src_r.is_finite() { src_r } else { 0.0 };
                *dst += 0.5 * (l + r) * gain;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str) -> PeerId {
        id.to_owned()
    }

    #[test]
    fn frame_sizes_match_10ms_at_48khz() {
        let mono = AudioFrame10ms::silence(ChannelLayout::Mono);
        assert_eq!(mono.samples.len(), 480);
        assert_eq!(mono.frame_count(), FRAMES_PER_10MS);

        let stereo = AudioFrame10ms::silence(ChannelLayout::Stereo);
        assert_eq!(stereo.samples.len(), 960);
        assert_eq!(stereo.frame_count(), FRAMES_PER_10MS);
    }

    #[test]
    fn peer_200_percent_boost_and_soft_clipping_prevent_distortion() {
        let mut mixer = AudioMixer::new(ChannelLayout::Stereo);
        let p1 = peer("peer-quiet");
        let p2 = peer("peer-loud");

        // Boost quiet peer to 200% (2.0), clamp over-range to 2.0.
        assert!((mixer.set_peer_volume(&p1, 2.5) - 2.0).abs() < 1e-6);
        assert!((mixer.set_peer_volume(&p2, 2.0) - 2.0).abs() < 1e-6);

        // Quiet peer within linear knee: 0.20 * 2.0 = 0.40 exact.
        let quiet_frame = AudioFrame10ms::constant(ChannelLayout::Mono, 0.20);
        let out_quiet = mixer.mix_render_frame(&[(&p1, &quiet_frame)], None);
        assert_eq!(out_quiet.samples.len(), STEREO_SAMPLES_10MS);
        for &s in &out_quiet.samples {
            assert!((s - 0.40).abs() < 1e-6, "expected 0.40, got {s}");
        }

        // Loud peer boosted 200% (0.80 * 2.0 = 1.60) + another peer (0.50 * 2.0 = 1.00) -> 2.60 raw.
        // Soft-clipper must keep all samples strictly within [-1.0, 1.0] and preserve monotonicity.
        let loud_a = AudioFrame10ms::constant(ChannelLayout::Mono, 0.60); // 1.20 boosted
        let loud_b = AudioFrame10ms::constant(ChannelLayout::Mono, 0.80); // 1.60 boosted
        let out_a = mixer.mix_render_frame(&[(&p2, &loud_a)], None);
        let out_b = mixer.mix_render_frame(&[(&p2, &loud_b)], None);
        let out_neg = mixer.mix_render_frame(
            &[(&p2, &AudioFrame10ms::constant(ChannelLayout::Mono, -0.80))],
            None,
        );

        let sa = out_a.samples[0];
        let sb = out_b.samples[0];
        let sneg = out_neg.samples[0];
        assert!(sa > 0.85 && sa <= 1.0, "sa out of soft-clip range: {sa}");
        assert!(
            sb > sa && sb <= 1.0,
            "expected strict monotonicity: {sa} < {sb} <= 1.0"
        );
        assert!((sneg + sb).abs() < 1e-6, "soft_clip must be odd-symmetric");
        assert_eq!(soft_clip(f32::NAN), 0.0);
        assert_eq!(soft_clip(f32::INFINITY), 0.0);
    }

    #[test]
    fn per_peer_local_mute_isolates_only_muted_peer() {
        let mut mixer = AudioMixer::new(ChannelLayout::Stereo);
        let alice = peer("alice");
        let bob = peer("bob");

        mixer.set_peer_muted(&alice, true);
        mixer.set_peer_volume(&alice, 2.0);
        mixer.set_peer_volume(&bob, 1.5);

        let alice_frame = AudioFrame10ms::constant(ChannelLayout::Mono, 0.4);
        let bob_frame = AudioFrame10ms::constant(ChannelLayout::Mono, 0.2);

        let mixed = mixer.mix_render_frame(&[(&alice, &alice_frame), (&bob, &bob_frame)], None);
        // Expected: only Bob contributes (0.2 * 1.5 = 0.3), Alice is completely silenced.
        for &s in &mixed.samples {
            assert!((s - 0.3).abs() < 1e-6, "Alice leaked into mix: {s}");
        }

        // Levels reflect Bob speaking and Alice silent.
        let levels = mixer.poll_levels(100).expect("first poll must emit");
        assert_eq!(levels.peer_speaking.get(&alice), Some(&false));
        assert_eq!(levels.peer_speaking.get(&bob), Some(&true));

        // Unmuting Alice restores her contribution without affecting Bob.
        mixer.set_peer_muted(&alice, false);
        let mixed_both =
            mixer.mix_render_frame(&[(&alice, &alice_frame), (&bob, &bob_frame)], None);
        // Raw sum = 0.4 * 2.0 + 0.2 * 1.5 = 1.1 -> soft_clip(1.1) > 0.85.
        assert!((mixed_both.samples[0] - soft_clip(1.1)).abs() < 1e-6);
    }

    #[test]
    fn independent_send_and_recv_share_gains() {
        let mut mixer = AudioMixer::new(ChannelLayout::Stereo);
        let bob = peer("bob");

        // Mute self mic and lower send_share_gain to 0.0 -> share send silenced, then 0.5 -> half.
        mixer.set_self_muted(true);
        mixer.set_send_share_gain(0.5);
        let share_out =
            mixer.process_send_share_frame(&AudioFrame10ms::constant(ChannelLayout::Stereo, 0.4));
        assert!((share_out.samples[0] - 0.2).abs() < 1e-6);

        // Mic remains hard-gated to 0.0 even when send_share_gain > 0.
        let mic_out =
            mixer.process_capture_mic(&AudioFrame10ms::constant(ChannelLayout::Mono, 0.5));
        assert!(mic_out.samples.iter().all(|&s| s == 0.0));

        // Recv share gain 0.25 applies only to remote share, leaving Bob at 1.0 untouched.
        mixer.set_recv_share_gain(0.25);
        let bob_frame = AudioFrame10ms::constant(ChannelLayout::Mono, 0.2);
        let remote_share = AudioFrame10ms::constant(ChannelLayout::Stereo, 0.4);
        let mixed = mixer.mix_render_frame(&[(&bob, &bob_frame)], Some(&remote_share));
        // 0.2 * 1.0 + 0.4 * 0.25 = 0.30
        assert!((mixed.samples[0] - 0.30).abs() < 1e-6);
    }

    #[test]
    fn render_reference_ring_buffer_feeds_aec3_and_handles_overrun() {
        let mut mixer = AudioMixer::new(ChannelLayout::Stereo).with_render_ref_capacity(2);
        let bob = peer("bob");

        let f1 = AudioFrame10ms::constant(ChannelLayout::Mono, 0.1);
        let f2 = AudioFrame10ms::constant(ChannelLayout::Mono, 0.2);
        let f3 = AudioFrame10ms::constant(ChannelLayout::Mono, 0.3);

        mixer.mix_render_frame(&[(&bob, &f1)], None);
        mixer.mix_render_frame(&[(&bob, &f2)], None);
        // Capacity is 2, pushing f3 drops f1 and increments overrun_count.
        mixer.mix_render_frame(&[(&bob, &f3)], None);

        assert_eq!(mixer.render_ref_buffer().len(), 2);
        assert_eq!(mixer.render_ref_buffer().overrun_count(), 1);

        let ref_a = mixer.pop_aec_render_ref().expect("expected f2");
        assert!((ref_a.samples[0] - 0.2).abs() < 1e-6);

        let mut mono_i16 = [0i16; MONO_SAMPLES_10MS];
        assert!(mixer.render_ref_buffer_mut().pop_mono_i16(&mut mono_i16));
        assert!(mono_i16[0] > 9000 && mono_i16[0] < 10500);

        // Next pop is empty -> underrun_count increments.
        assert!(mixer.pop_aec_render_ref().is_none());
        assert_eq!(mixer.render_ref_buffer().underrun_count(), 1);
    }

    #[test]
    fn level_meter_throttles_to_15hz_min_66ms_interval() {
        let mut mixer = AudioMixer::new(ChannelLayout::Stereo);
        let bob = peer("bob");
        mixer.set_self_muted(false);

        let _ = mixer.process_capture_mic(&AudioFrame10ms::constant(ChannelLayout::Mono, 0.25));
        let _ = mixer.mix_render_frame(
            &[(&bob, &AudioFrame10ms::constant(ChannelLayout::Mono, 0.10))],
            None,
        );

        // First poll at t=1000ms emits immediately.
        let snap1 = mixer.poll_levels(1000).expect("initial emit");
        assert!((snap1.self_rms - 0.25).abs() < 1e-5);
        assert!(snap1.self_speaking);
        assert_eq!(snap1.peer_speaking.get(&bob), Some(&true));

        // Observe more audio within the 66ms window: must NOT emit at 1010..=1065ms.
        let _ = mixer.process_capture_mic(&AudioFrame10ms::constant(ChannelLayout::Mono, 0.50));
        assert!(mixer.poll_levels(1010).is_none());
        assert!(mixer.poll_levels(1050).is_none());
        assert!(mixer.poll_levels(1065).is_none());

        // At t=1066ms (exactly 66ms later), emits peak RMS observed during the window.
        let snap2 = mixer.poll_levels(1066).expect("emit at 66ms boundary");
        assert!((snap2.self_rms - 0.50).abs() < 1e-5);
        assert!(snap2.self_speaking);

        // No audio observed in next window -> emits silent at t=1132ms.
        let snap3 = mixer.poll_levels(1132).expect("emit at next 66ms boundary");
        assert_eq!(snap3.self_rms, 0.0);
        assert!(!snap3.self_speaking);
        assert_eq!(snap3.peer_speaking.get(&bob), Some(&false));
    }
}
