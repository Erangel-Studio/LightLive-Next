//! Low-latency WebRTC tuning helpers (`docs/06-Detailed-Design.md` § 5.2):
//! - Zero-playout-delay SDP header extension injection & verification (`playout-delay=0`)
//! - Hardware/software encoder fallback chain (`HEVC HW -> H.264 HW -> H.264 SW`) with honest
//!   human-friendly Chinese user notices (zero internal jargon)
//! - Rolling P50/P95 end-to-end latency & frame-interval jitter window verifying PRD targets

use std::collections::{BTreeSet, VecDeque};

use ll_proto::QualityPresetId;
use serde::{Deserialize, Serialize};

use crate::video::PLAYOUT_DELAY_EXTMAP_URI;

/// PRD end-to-end latency P95 target for office / saver 30fps presets (ms).
pub const PRD_OFFICE_P95_TARGET_MS: f64 = 180.0;
/// PRD end-to-end latency P95 target for 60fps game / high / 4K presets (ms).
pub const PRD_GAME_P95_TARGET_MS: f64 = 100.0;
/// PRD maximum frame-interval / FPS jitter (%) allowed on a healthy viewer.
pub const PRD_MAX_HEALTHY_FPS_JITTER_PCT: f64 = 5.0;

/// Configuration governing low-latency RTP playout delay and PRD verification thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LowLatencyConfig {
    pub playout_delay_min_ms: u16,
    pub playout_delay_max_ms: u16,
    pub disable_b_frames: bool,
    pub office_p95_target_ms: f64,
    pub game_p95_target_ms: f64,
    pub max_healthy_fps_jitter_pct: f64,
}

impl Default for LowLatencyConfig {
    fn default() -> Self {
        Self {
            playout_delay_min_ms: 0,
            playout_delay_max_ms: 0,
            disable_b_frames: true,
            office_p95_target_ms: PRD_OFFICE_P95_TARGET_MS,
            game_p95_target_ms: PRD_GAME_P95_TARGET_MS,
            max_healthy_fps_jitter_pct: PRD_MAX_HEALTHY_FPS_JITTER_PCT,
        }
    }
}

impl LowLatencyConfig {
    /// Returns the PRD P95 end-to-end latency ceiling (ms) for `preset`.
    pub fn p95_target_for_preset(&self, preset: QualityPresetId) -> f64 {
        if preset.spec().fps >= 60 {
            self.game_p95_target_ms
        } else {
            self.office_p95_target_ms
        }
    }
}

/// Encodes WebRTC's 24-bit `playout-delay` RTP header extension payload (10ms granularity,
/// 12-bit min followed by 12-bit max). For zero playout delay `(0, 0)`, returns `[0, 0, 0]`.
pub fn encode_playout_delay_rtp_header_ext(min_ms: u16, max_ms: u16) -> [u8; 3] {
    let min_units = (min_ms / 10).min(0x0FFF);
    let max_units = (max_ms / 10).max(min_units).min(0x0FFF);
    [
        ((min_units >> 4) & 0xFF) as u8,
        (((min_units & 0x0F) << 4) | ((max_units >> 8) & 0x0F)) as u8,
        (max_units & 0xFF) as u8,
    ]
}

fn parse_extmap_line(line: &str) -> Option<(u16, Option<&str>, &str)> {
    let rest = line
        .trim()
        .strip_prefix("a=extmap:")
        .or_else(|| line.trim().strip_prefix("A=EXTMAP:"))?;
    let mut parts = rest.split_whitespace();
    let id_and_dir = parts.next()?;
    let uri = parts.next()?;

    let (id_str, dir) = match id_and_dir.split_once('/') {
        Some((id, d)) => (id, Some(d)),
        None => (id_and_dir, None),
    };
    let id = id_str.parse::<u16>().ok()?;
    if id == 0 {
        return None;
    }
    Some((id, dir, uri))
}

fn next_free_extmap_id(used: &BTreeSet<u16>) -> u16 {
    // Prefer 1-byte RTP header extension IDs (RFC 5285: 1..=14) for minimal overhead.
    for id in 1..=14 {
        if !used.contains(&id) {
            return id;
        }
    }
    for id in 15..=255 {
        if !used.contains(&id) {
            return id;
        }
    }
    14
}

/// Ensures every `m=video` media section in `sdp` advertises the RTP header extension
/// `http://www.webrtc.org/experiments/rtp-hdrext/playout-delay`.
///
/// Idempotent: if a video section already advertises the extension, it is left untouched.
/// Preserves existing CRLF/LF line endings and all other SDP attributes (including DTLS fingerprints).
pub fn inject_playout_delay_ext(sdp: &str) -> String {
    let line_ending = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing_newline = sdp.ends_with('\n');
    let lines: Vec<&str> = sdp.lines().collect();

    // Collect globally used extmap IDs so newly allocated IDs never collide across bundled m-lines.
    let mut global_used_ids = BTreeSet::new();
    for line in &lines {
        if let Some((id, _, _)) = parse_extmap_line(line) {
            global_used_ids.insert(id);
        }
    }

    // Partition SDP into session header + per-media sections (`m=...`).
    let mut sections: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for line in lines {
        if line.starts_with("m=") && !current.is_empty() {
            sections.push(std::mem::take(&mut current));
        }
        current.push(line.to_owned());
    }
    if !current.is_empty() {
        sections.push(current);
    }

    for section in &mut sections {
        let Some(first) = section.first() else {
            continue;
        };
        if !first.starts_with("m=video ") {
            continue;
        }

        let mut has_active_playout_delay = false;
        let mut last_extmap_idx: Option<usize> = None;

        for (idx, line) in section.iter().enumerate() {
            if let Some((_id, dir, uri)) = parse_extmap_line(line) {
                last_extmap_idx = Some(idx);
                if uri.eq_ignore_ascii_case(PLAYOUT_DELAY_EXTMAP_URI)
                    && !dir.is_some_and(|d| d.eq_ignore_ascii_case("inactive"))
                {
                    has_active_playout_delay = true;
                }
            }
        }

        if !has_active_playout_delay {
            let new_id = next_free_extmap_id(&global_used_ids);
            global_used_ids.insert(new_id);
            let ext_line = format!("a=extmap:{new_id} {PLAYOUT_DELAY_EXTMAP_URI}");
            let insert_at = match last_extmap_idx {
                Some(i) => i + 1,
                None => {
                    // Insert right after `m=video` and any immediately following `c=` line.
                    if section.get(1).is_some_and(|l| l.starts_with("c=")) {
                        2
                    } else {
                        1
                    }
                }
            };
            section.insert(insert_at, ext_line);
        }
    }

    let mut out = sections
        .into_iter()
        .flatten()
        .collect::<Vec<String>>()
        .join(line_ending);
    if trailing_newline && !out.is_empty() {
        out.push_str(line_ending);
    }
    out
}

/// Verifies that `sdp` contains at least one `m=video` section and that EVERY `m=video` section
/// actively negotiates `http://www.webrtc.org/experiments/rtp-hdrext/playout-delay`.
pub fn verify_zero_playout_delay(sdp: &str) -> bool {
    let mut video_sections = 0usize;
    let mut in_video = false;
    let mut current_video_has_ext = false;

    for raw_line in sdp.lines() {
        let line = raw_line.trim();
        if line.starts_with("m=") {
            if in_video && !current_video_has_ext {
                return false;
            }
            in_video = line.starts_with("m=video ");
            if in_video {
                video_sections += 1;
                current_video_has_ext = false;
            }
            continue;
        }
        if in_video {
            if let Some((_id, dir, uri)) = parse_extmap_line(line) {
                if uri.eq_ignore_ascii_case(PLAYOUT_DELAY_EXTMAP_URI)
                    && !dir.is_some_and(|d| d.eq_ignore_ascii_case("inactive"))
                {
                    current_video_has_ext = true;
                }
            }
        }
    }

    if in_video && !current_video_has_ext {
        return false;
    }
    video_sections > 0
}

/// Supported video encoders in priority order (`HevcHardware` -> `H264Hardware` -> `H264Software`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VideoEncoderKind {
    HevcHardware,
    H264Hardware,
    H264Software,
}

impl VideoEncoderKind {
    pub const fn codec_mime(self) -> &'static str {
        match self {
            VideoEncoderKind::HevcHardware => "video/H265",
            VideoEncoderKind::H264Hardware | VideoEncoderKind::H264Software => "video/H264",
        }
    }

    pub const fn is_hardware(self) -> bool {
        matches!(
            self,
            VideoEncoderKind::HevcHardware | VideoEncoderKind::H264Hardware
        )
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            VideoEncoderKind::HevcHardware => "HEVC 硬件编码",
            VideoEncoderKind::H264Hardware => "H.264 硬件编码",
            VideoEncoderKind::H264Software => "H.264 软件编码",
        }
    }
}

/// Codec/hardware capabilities detected on local host and remote viewer(s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncoderCapabilities {
    pub local_hevc_hw: bool,
    pub remote_can_decode_hevc: bool,
    pub local_h264_hw: bool,
}

/// Machine-readable reason why an encoder fallback occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EncoderFallbackReason {
    RemoteNoHevcDecode,
    LocalHevcHwUnavailable,
    HevcHardwareFailed,
    H264HardwareUnavailable,
    H264HardwareFailed,
}

/// Honest, human-friendly Chinese degradation notice emitted when falling back from HEVC or hardware encoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncoderFallbackNotice {
    pub from: VideoEncoderKind,
    pub to: VideoEncoderKind,
    pub reason: EncoderFallbackReason,
    pub message_zh: String,
}

/// Result of evaluating [`EncoderFallbackChain`] for a given preset and capability profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncoderSelection {
    pub encoder: VideoEncoderKind,
    pub notice: Option<EncoderFallbackNotice>,
}

/// Returns `true` when `preset` qualifies for HEVC negotiation (`>= 1440p60` per § 5.2).
pub const fn preset_allows_hevc(preset: QualityPresetId) -> bool {
    matches!(
        preset,
        QualityPresetId::High1440p60 | QualityPresetId::Ultra4k60
    )
}

/// Selects the best available video encoder in priority order:
/// 1. `HevcHardware` (when both ends support HEVC and `preset >= 1440p60`)
/// 2. `H264Hardware`
/// 3. `H264Software`
///
/// Produces honest Chinese fallback notices whenever HEVC or hardware encoding is unavailable
/// or fails at runtime.
#[derive(Debug, Clone)]
pub struct EncoderFallbackChain {
    preset: QualityPresetId,
    capabilities: EncoderCapabilities,
    current: VideoEncoderKind,
    failed_hevc_hw: bool,
    failed_h264_hw: bool,
    notices: Vec<EncoderFallbackNotice>,
}

impl EncoderFallbackChain {
    /// Initializes the fallback chain and selects the best available encoder for `preset`.
    pub fn select(preset: QualityPresetId, capabilities: EncoderCapabilities) -> Self {
        let mut chain = Self {
            preset,
            capabilities,
            current: VideoEncoderKind::H264Software,
            failed_hevc_hw: false,
            failed_h264_hw: false,
            notices: Vec::new(),
        };
        let sel = chain.compute_selection(None);
        chain.current = sel.encoder;
        if let Some(n) = sel.notice {
            chain.notices.push(n);
        }
        chain
    }

    pub fn current(&self) -> VideoEncoderKind {
        self.current
    }

    pub fn preferred_codec_mime(&self) -> &'static str {
        self.current.codec_mime()
    }

    pub fn latest_notice(&self) -> Option<&EncoderFallbackNotice> {
        self.notices.last()
    }

    pub fn notices(&self) -> &[EncoderFallbackNotice] {
        &self.notices
    }

    pub fn selection(&self) -> EncoderSelection {
        EncoderSelection {
            encoder: self.current,
            notice: self.notices.last().cloned(),
        }
    }

    /// Re-evaluates the encoder chain after switching share preset (e.g. `1080p30 -> 1440p60`).
    pub fn update_preset(&mut self, preset: QualityPresetId) -> EncoderSelection {
        self.preset = preset;
        let sel = self.compute_selection(None);
        self.current = sel.encoder;
        if let Some(ref n) = sel.notice {
            self.notices.push(n.clone());
        }
        sel
    }

    /// Reports a runtime encoder initialization/frame failure and steps down the fallback chain.
    ///
    /// Returns the newly generated Chinese [`EncoderFallbackNotice`], or `None` if already on
    /// `H264Software` (the terminal fallback).
    pub fn report_runtime_failure(
        &mut self,
        failed: VideoEncoderKind,
    ) -> Option<EncoderFallbackNotice> {
        match failed {
            VideoEncoderKind::HevcHardware => self.failed_hevc_hw = true,
            VideoEncoderKind::H264Hardware => self.failed_h264_hw = true,
            VideoEncoderKind::H264Software => return None,
        }

        let prev = self.current;
        let sel = self.compute_selection(Some(failed));
        self.current = sel.encoder;

        if self.current == prev {
            return None;
        }
        if let Some(notice) = sel.notice {
            self.notices.push(notice.clone());
            return Some(notice);
        }
        None
    }

    fn compute_selection(&self, runtime_failed: Option<VideoEncoderKind>) -> EncoderSelection {
        let wants_hevc = preset_allows_hevc(self.preset);
        let hevc_ok = wants_hevc
            && self.capabilities.local_hevc_hw
            && self.capabilities.remote_can_decode_hevc
            && !self.failed_hevc_hw;

        if hevc_ok {
            return EncoderSelection {
                encoder: VideoEncoderKind::HevcHardware,
                notice: None,
            };
        }

        let h264_hw_ok = self.capabilities.local_h264_hw && !self.failed_h264_hw;
        if h264_hw_ok {
            let notice = if wants_hevc {
                let (reason, msg) = if runtime_failed == Some(VideoEncoderKind::HevcHardware)
                    || self.failed_hevc_hw
                {
                    (
                        EncoderFallbackReason::HevcHardwareFailed,
                        "HEVC 硬件编码运行异常，已自动切换为 H.264 硬件编码以保持画面稳定",
                    )
                } else if !self.capabilities.remote_can_decode_hevc {
                    (
                        EncoderFallbackReason::RemoteNoHevcDecode,
                        "对方设备暂不支持 HEVC 解码，已自动切换为 H.264 硬件编码",
                    )
                } else {
                    (
                        EncoderFallbackReason::LocalHevcHwUnavailable,
                        "当前设备不支持 HEVC 硬件编码，已自动切换为 H.264 硬件编码",
                    )
                };
                Some(EncoderFallbackNotice {
                    from: VideoEncoderKind::HevcHardware,
                    to: VideoEncoderKind::H264Hardware,
                    reason,
                    message_zh: msg.to_owned(),
                })
            } else {
                None
            };
            return EncoderSelection {
                encoder: VideoEncoderKind::H264Hardware,
                notice,
            };
        }

        // Terminal fallback: H.264 software encoding.
        let (from, reason, msg) =
            if runtime_failed == Some(VideoEncoderKind::H264Hardware) || self.failed_h264_hw {
                (
                    VideoEncoderKind::H264Hardware,
                    EncoderFallbackReason::H264HardwareFailed,
                    "H.264 硬件编码运行受限，已自动回退为软件编码，CPU 占用可能略有升高",
                )
            } else if runtime_failed == Some(VideoEncoderKind::HevcHardware) {
                (
                    VideoEncoderKind::HevcHardware,
                    EncoderFallbackReason::HevcHardwareFailed,
                    "硬件编码不可用，已自动回退为 H.264 软件编码，CPU 占用可能略有升高",
                )
            } else if wants_hevc {
                (
                    VideoEncoderKind::HevcHardware,
                    EncoderFallbackReason::H264HardwareUnavailable,
                    "当前设备暂不支持硬件编码，已自动回退为 H.264 软件编码以保障画面正常传输",
                )
            } else {
                (
                    VideoEncoderKind::H264Hardware,
                    EncoderFallbackReason::H264HardwareUnavailable,
                    "当前设备硬件编码不可用，已自动回退为 H.264 软件编码，CPU 占用可能略有升高",
                )
            };

        EncoderSelection {
            encoder: VideoEncoderKind::H264Software,
            notice: Some(EncoderFallbackNotice {
                from,
                to: VideoEncoderKind::H264Software,
                reason,
                message_zh: msg.to_owned(),
            }),
        }
    }
}

/// Summary snapshot produced by [`LatencyMetricsWindow`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyWindowSummary {
    pub latency_samples: usize,
    pub frame_interval_samples: usize,
    pub p50_latency_ms: Option<f64>,
    pub p95_latency_ms: Option<f64>,
    pub mean_fps: Option<f64>,
    pub fps_jitter_pct: Option<f64>,
    pub meets_latency_target: bool,
    pub meets_jitter_target: bool,
}

/// Rolling P50/P95 end-to-end latency and frame-interval jitter tracker.
#[derive(Debug, Clone)]
pub struct LatencyMetricsWindow {
    capacity: usize,
    config: LowLatencyConfig,
    latencies_ms: VecDeque<f64>,
    frame_intervals_ms: VecDeque<f64>,
    last_frame_ts_ms: Option<f64>,
}

impl Default for LatencyMetricsWindow {
    fn default() -> Self {
        Self::new(120)
    }
}

impl LatencyMetricsWindow {
    pub fn new(capacity: usize) -> Self {
        Self::with_config(capacity, LowLatencyConfig::default())
    }

    pub fn with_config(capacity: usize, config: LowLatencyConfig) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            config,
            latencies_ms: VecDeque::with_capacity(cap),
            frame_intervals_ms: VecDeque::with_capacity(cap),
            last_frame_ts_ms: None,
        }
    }

    pub fn clear(&mut self) {
        self.latencies_ms.clear();
        self.frame_intervals_ms.clear();
        self.last_frame_ts_ms = None;
    }

    /// Records one end-to-end latency sample in milliseconds.
    pub fn record_e2e_latency_ms(&mut self, latency_ms: f64) {
        if !latency_ms.is_finite() || latency_ms < 0.0 {
            return;
        }
        if self.latencies_ms.len() == self.capacity {
            self.latencies_ms.pop_front();
        }
        self.latencies_ms.push_back(latency_ms);
    }

    /// Records a monotonic frame render/arrival timestamp (ms) and tracks its inter-frame interval.
    pub fn record_frame_timestamp_ms(&mut self, ts_ms: f64) {
        if !ts_ms.is_finite() || ts_ms < 0.0 {
            return;
        }
        if let Some(prev) = self.last_frame_ts_ms {
            let delta = ts_ms - prev;
            if delta > 0.0 {
                self.record_frame_interval_ms(delta);
            }
        }
        self.last_frame_ts_ms = Some(ts_ms);
    }

    /// Records one inter-frame interval (ms) directly.
    pub fn record_frame_interval_ms(&mut self, interval_ms: f64) {
        if !interval_ms.is_finite() || interval_ms <= 0.0 {
            return;
        }
        if self.frame_intervals_ms.len() == self.capacity {
            self.frame_intervals_ms.pop_front();
        }
        self.frame_intervals_ms.push_back(interval_ms);
    }

    /// Computes the nearest-rank percentile (`0.0..=100.0`) of recorded end-to-end latencies.
    pub fn percentile_latency_ms(&self, pct: f64) -> Option<f64> {
        if self.latencies_ms.is_empty() {
            return None;
        }
        let mut sorted: Vec<f64> = self.latencies_ms.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let p = pct.clamp(0.0, 100.0);
        if p == 0.0 {
            return Some(sorted[0]);
        }
        let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
        let idx = rank.saturating_sub(1).min(sorted.len() - 1);
        Some(sorted[idx])
    }

    pub fn p50_latency_ms(&self) -> Option<f64> {
        self.percentile_latency_ms(50.0)
    }

    pub fn p95_latency_ms(&self) -> Option<f64> {
        self.percentile_latency_ms(95.0)
    }

    /// Average observed FPS over the rolling frame-interval window.
    pub fn mean_fps(&self) -> Option<f64> {
        if self.frame_intervals_ms.is_empty() {
            return None;
        }
        let sum: f64 = self.frame_intervals_ms.iter().sum();
        let mean_ms = sum / self.frame_intervals_ms.len() as f64;
        if mean_ms <= 0.0 {
            return None;
        }
        Some(1000.0 / mean_ms)
    }

    /// Relative frame-interval jitter percentage (coefficient of variation: `std_dev / mean * 100`).
    /// Healthy streams satisfy `< 5.0%`.
    pub fn fps_jitter_pct(&self) -> Option<f64> {
        if self.frame_intervals_ms.is_empty() {
            return None;
        }
        let n = self.frame_intervals_ms.len() as f64;
        let mean = self.frame_intervals_ms.iter().sum::<f64>() / n;
        if mean <= 0.0 {
            return None;
        }
        let variance = self
            .frame_intervals_ms
            .iter()
            .map(|x| {
                let diff = *x - mean;
                diff * diff
            })
            .sum::<f64>()
            / n;
        Some((variance.sqrt() / mean) * 100.0)
    }

    /// Percentage deviation of observed mean FPS from `target_fps`.
    pub fn fps_deviation_from_target_pct(&self, target_fps: f64) -> Option<f64> {
        if target_fps <= 0.0 {
            return None;
        }
        let mean = self.mean_fps()?;
        Some(((mean - target_fps).abs() / target_fps) * 100.0)
    }

    /// Checks whether P95 end-to-end latency satisfies the PRD target for `preset`
    /// (`office P95 <= 180 ms`, `game/60fps P95 <= 100 ms`).
    pub fn meets_prd_latency_target(&self, preset: QualityPresetId) -> bool {
        let Some(p95) = self.p95_latency_ms() else {
            return false;
        };
        p95 <= self.config.p95_target_for_preset(preset)
    }

    /// Checks whether frame-interval jitter stays strictly below `5%` for a healthy viewer.
    pub fn meets_healthy_jitter_target(&self) -> bool {
        let Some(jitter) = self.fps_jitter_pct() else {
            return false;
        };
        jitter < self.config.max_healthy_fps_jitter_pct
    }

    pub fn summary(&self, preset: QualityPresetId) -> LatencyWindowSummary {
        LatencyWindowSummary {
            latency_samples: self.latencies_ms.len(),
            frame_interval_samples: self.frame_intervals_ms.len(),
            p50_latency_ms: self.p50_latency_ms(),
            p95_latency_ms: self.p95_latency_ms(),
            mean_fps: self.mean_fps(),
            fps_jitter_pct: self.fps_jitter_pct(),
            meets_latency_target: self.meets_prd_latency_target(preset),
            meets_jitter_target: self.meets_healthy_jitter_target(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SDP_NO_PLAYOUT_DELAY: &str = "\
v=0\r\n\
o=- 12345 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD\r\n\
a=extmap:2 urn:ietf:params:rtp-hdrext:toffset\r\n\
a=extmap:3 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\r\n\
a=rtpmap:96 H264/90000\r\n";

    #[test]
    fn inject_and_verify_zero_playout_delay_ext_is_idempotent_and_safe() {
        assert!(!verify_zero_playout_delay(SAMPLE_SDP_NO_PLAYOUT_DELAY));

        let munged = inject_playout_delay_ext(SAMPLE_SDP_NO_PLAYOUT_DELAY);
        assert!(verify_zero_playout_delay(&munged));
        // Must pick unused extmap ID 4 (since 1, 2, 3 are used globally)
        assert!(munged.contains(&format!("a=extmap:4 {PLAYOUT_DELAY_EXTMAP_URI}")));
        // Must NOT touch DTLS fingerprint or audio section
        assert!(munged.contains("a=fingerprint:sha-256 AA:BB:CC:DD"));
        assert_eq!(
            munged.matches(PLAYOUT_DELAY_EXTMAP_URI).count(),
            1,
            "should inject playout-delay only into m=video"
        );

        // Idempotent on second call
        let munged_twice = inject_playout_delay_ext(&munged);
        assert_eq!(munged, munged_twice);

        // Inactive playout-delay extmap must fail verification
        let inactive = munged.replace("a=extmap:4 ", "a=extmap:4/inactive ");
        assert!(!verify_zero_playout_delay(&inactive));

        // Audio-only SDP has no video section -> false
        assert!(!verify_zero_playout_delay(
            "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"
        ));

        // Zero playout delay wire payload is [0, 0, 0]
        assert_eq!(encode_playout_delay_rtp_header_ext(0, 0), [0, 0, 0]);
        assert_eq!(
            encode_playout_delay_rtp_header_ext(10, 100),
            [0x00, 0x10, 0x0A]
        );
    }

    #[test]
    fn encoder_fallback_chain_hevc_to_h264_hw_to_h264_sw_with_chinese_notices() {
        // 1. Both ends support HEVC + preset >= 1440p60 -> selects HevcHardware without notice
        let caps_full = EncoderCapabilities {
            local_hevc_hw: true,
            remote_can_decode_hevc: true,
            local_h264_hw: true,
        };
        let mut chain = EncoderFallbackChain::select(QualityPresetId::High1440p60, caps_full);
        assert_eq!(chain.current(), VideoEncoderKind::HevcHardware);
        assert_eq!(chain.preferred_codec_mime(), "video/H265");
        assert!(chain.latest_notice().is_none());

        // 2. Runtime HEVC HW failure -> falls back to H264Hardware with honest Chinese notice
        let notice_1 = chain
            .report_runtime_failure(VideoEncoderKind::HevcHardware)
            .expect("must emit HEVC -> H264 HW notice");
        assert_eq!(chain.current(), VideoEncoderKind::H264Hardware);
        assert_eq!(notice_1.from, VideoEncoderKind::HevcHardware);
        assert_eq!(notice_1.to, VideoEncoderKind::H264Hardware);
        assert_eq!(notice_1.reason, EncoderFallbackReason::HevcHardwareFailed);
        assert!(notice_1.message_zh.contains("H.264 硬件编码"));

        // 3. Runtime H264 HW failure -> falls back to H264Software with honest Chinese notice
        let notice_2 = chain
            .report_runtime_failure(VideoEncoderKind::H264Hardware)
            .expect("must emit H264 HW -> H264 SW notice");
        assert_eq!(chain.current(), VideoEncoderKind::H264Software);
        assert_eq!(notice_2.from, VideoEncoderKind::H264Hardware);
        assert_eq!(notice_2.to, VideoEncoderKind::H264Software);
        assert_eq!(notice_2.reason, EncoderFallbackReason::H264HardwareFailed);
        assert!(notice_2.message_zh.contains("软件编码"));

        // 4. Already on terminal software fallback -> no further fallback
        assert!(chain
            .report_runtime_failure(VideoEncoderKind::H264Software)
            .is_none());
        assert_eq!(chain.notices().len(), 2);

        // 5. Remote cannot decode HEVC on 4K60 -> immediately selects H264Hardware with notice
        let chain_no_remote_hevc = EncoderFallbackChain::select(
            QualityPresetId::Ultra4k60,
            EncoderCapabilities {
                local_hevc_hw: true,
                remote_can_decode_hevc: false,
                local_h264_hw: true,
            },
        );
        assert_eq!(
            chain_no_remote_hevc.current(),
            VideoEncoderKind::H264Hardware
        );
        let n = chain_no_remote_hevc
            .latest_notice()
            .expect("fallback notice");
        assert_eq!(n.reason, EncoderFallbackReason::RemoteNoHevcDecode);
        assert!(n.message_zh.contains("HEVC"));

        // 6. On 1080p60 (below 1440p60 threshold), H264Hardware is normal default with NO notice
        let chain_1080 = EncoderFallbackChain::select(QualityPresetId::Game1080p60, caps_full);
        assert_eq!(chain_1080.current(), VideoEncoderKind::H264Hardware);
        assert!(chain_1080.latest_notice().is_none());
    }

    #[test]
    fn latency_metrics_window_verifies_p50_p95_and_healthy_fps_jitter() {
        let mut win = LatencyMetricsWindow::new(100);
        // 100 samples: 1..=100 ms (scaled to realistic game latencies: 42..=96 ms)
        for i in 1..=100 {
            let lat = if i <= 95 {
                45.0 + (i as f64) * 0.45
            } else {
                95.0
            };
            win.record_e2e_latency_ms(lat);
        }

        // Steady 60 fps frames (~16.67 ms +/- 0.25 ms -> jitter ~1%)
        let mut ts = 0.0;
        for i in 0..60 {
            let delta = 16.6667 + if i % 2 == 0 { 0.25 } else { -0.25 };
            win.record_frame_timestamp_ms(ts);
            ts += delta;
        }

        let summary = win.summary(QualityPresetId::High1440p60);
        assert_eq!(summary.latency_samples, 100);
        assert!(summary.p50_latency_ms.unwrap() > 60.0 && summary.p50_latency_ms.unwrap() < 75.0);
        assert!(summary.p95_latency_ms.unwrap() <= PRD_GAME_P95_TARGET_MS);
        assert!(summary.meets_latency_target);
        assert!(summary.fps_jitter_pct.unwrap() < PRD_MAX_HEALTHY_FPS_JITTER_PCT);
        assert!(summary.meets_jitter_target);
        assert!((summary.mean_fps.unwrap() - 60.0).abs() < 0.5);

        // Office target is 180 ms; a 150 ms P95 passes office but fails game target
        let mut office_win = LatencyMetricsWindow::new(20);
        for _ in 0..19 {
            office_win.record_e2e_latency_ms(110.0);
        }
        office_win.record_e2e_latency_ms(150.0);
        assert!(office_win.meets_prd_latency_target(QualityPresetId::Office1080p30));
        assert!(!office_win.meets_prd_latency_target(QualityPresetId::Game1080p60));

        // Choppy stream (alternating 16.67ms and 45ms) fails healthy <5% jitter check
        let mut choppy = LatencyMetricsWindow::new(20);
        for i in 0..20 {
            choppy.record_frame_interval_ms(if i % 2 == 0 { 16.67 } else { 45.0 });
        }
        assert!(choppy.fps_jitter_pct().unwrap() > 25.0);
        assert!(!choppy.meets_healthy_jitter_target());
    }
}
