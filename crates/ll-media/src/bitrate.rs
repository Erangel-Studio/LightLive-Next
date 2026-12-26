//! Multi-viewer bitrate isolation, per-viewer `viewerQualityPref` capping,
//! order-independent fair uplink budgeting, and hysteresis auto-recovery
//! (`docs/06-Detailed-Design.md` § 5.2).

use std::collections::BTreeMap;

use ll_proto::{DegradationPreference, PeerId, QualityPresetId, QualityPresetSpec};
use serde::{Deserialize, Serialize};

use crate::video::effective_viewer_preset;

/// Healthy, un-degraded delivery state.
pub const QUALITY_STATE_STABLE: &str = "stable";
/// Viewer is stepped down due to packet loss, high RTT, or severe uplink starvation.
pub const QUALITY_STATE_DEGRADED: &str = "degraded";
/// Viewer just finished recovering from degradation back to its requested preset.
pub const QUALITY_STATE_RECOVERED: &str = "recovered";

/// Maximum discrete weak-network degradation step (0 = full preset, 4 = emergency saver).
pub const MAX_DEGRADED_STEP: u8 = 4;

/// Absolute minimum video bitrate floor (kbps) even at maximum degradation (matches `Saver720p30`).
pub const ABSOLUTE_MIN_BITRATE_KBPS: u32 = 350;

/// Conservative per-peer allowance for simultaneous mono voice and share Opus
/// payloads plus packet headers, SRTP, RTCP, audio FEC and control traffic. It
/// is planning headroom, not a measured throughput guarantee.
pub const AUDIO_TRANSPORT_RESERVE_KBPS: u32 = 192;

fn video_budget_from_total(total_kbps: u32, peers: usize) -> u32 {
    let reserve = u64::from(AUDIO_TRANSPORT_RESERVE_KBPS).saturating_mul(peers as u64);
    u64::from(total_kbps).saturating_sub(reserve) as u32
}

/// Tunable congestion-detection and hysteresis recovery thresholds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BitrateControlConfig {
    /// Packet loss percentage at or above which a viewer degrades by 1 step.
    pub loss_degrade_threshold_pct: f32,
    /// Packet loss percentage at or above which a viewer degrades by 2 steps (severe loss).
    pub severe_loss_threshold_pct: f32,
    /// RTT (ms) at or above which a viewer degrades by 1 step.
    pub rtt_degrade_threshold_ms: u32,
    /// RTT (ms) at or above which a viewer degrades by 2 steps (severe latency).
    pub severe_rtt_threshold_ms: u32,
    /// Packet loss percentage strictly below which an interval counts as clean for recovery.
    pub loss_recover_threshold_pct: f32,
    /// RTT (ms) strictly below which an interval counts as clean for recovery.
    pub rtt_recover_threshold_ms: u32,
    /// Number of consecutive clean ticks required to step back up by 1 level.
    pub recover_clean_ticks: u32,
}

impl Default for BitrateControlConfig {
    fn default() -> Self {
        Self {
            loss_degrade_threshold_pct: 3.0,
            severe_loss_threshold_pct: 8.0,
            rtt_degrade_threshold_ms: 120,
            severe_rtt_threshold_ms: 250,
            loss_recover_threshold_pct: 1.0,
            rtt_recover_threshold_ms: 100,
            recover_clean_ticks: 3,
        }
    }
}

/// Snapshot of a single viewer's quality demand and network telemetry used for fair budget allocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewerBudgetInput {
    pub peer_id: PeerId,
    pub requested_preset: QualityPresetId,
    pub loss_pct: f32,
    pub rtt_ms: u32,
    pub degraded_step: u8,
}

/// Per-viewer encoder target produced by [`MultiViewerBitrateController`] and applied independently
/// to each remote `PeerConnection`'s video `RtpSender`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewerBitrateAllocation {
    pub peer_id: PeerId,
    pub target_bitrate_kbps: u32,
    pub target_fps: u32,
    pub scale_resolution_down_by: f64,
    /// One of `"stable"`, `"degraded"`, or `"recovered"`.
    pub quality_state: String,
}

#[derive(Debug, Clone, Copy)]
struct StepDemand {
    floor_kbps: u32,
    cap_kbps: u32,
    target_fps: u32,
    scale_resolution_down_by: f64,
}

fn step_demand(
    spec: QualityPresetSpec,
    degraded_step: u8,
    receiver_cap_kbps: Option<u32>,
) -> StepDemand {
    let clamped_step = degraded_step.min(MAX_DEGRADED_STEP);

    let (mut cap_kbps, mut target_fps, mut scale_down): (u32, u32, f64) = if clamped_step == 0 {
        (spec.max_bitrate_kbps, spec.fps, 1.0)
    } else {
        let pct: u64 = match clamped_step {
            1 => 60,
            2 => 35,
            3 => 20,
            _ => 12,
        };
        let scaled_kbps = ((spec.max_bitrate_kbps as u64 * pct) / 100)
            .max(ABSOLUTE_MIN_BITRATE_KBPS as u64) as u32;

        let (fps, scale) = match spec.degradation {
            // In Ultra, keep the configured pixel/frame targets while lowering the
            // bitrate budget. The native encoder may drop frames when necessary;
            // an explicit receiver cap below still takes precedence.
            DegradationPreference::MaintainFramerateAndResolution => (spec.fps, 1.0),
            DegradationPreference::MaintainFramerate => match clamped_step {
                1 => (spec.fps, 1.25),
                2 => (spec.fps.min(45), 1.5),
                3 => (spec.fps.min(30), 2.0),
                _ => (spec.fps.min(20), 2.0),
            },
            DegradationPreference::MaintainResolution => match clamped_step {
                1 => (spec.fps.min(24), 1.0),
                2 => (spec.fps.min(20), 1.25),
                3 => (spec.fps.min(15), 1.5),
                _ => (spec.fps.min(12), 2.0),
            },
            DegradationPreference::Balanced => match clamped_step {
                1 => (spec.fps.min(24), 1.25),
                2 => (spec.fps.min(20), 1.5),
                3 => (spec.fps.min(15), 1.75),
                _ => (spec.fps.min(12), 2.0),
            },
        };
        (scaled_kbps, fps, scale)
    };

    if let Some(rx_cap) = receiver_cap_kbps {
        let capped = rx_cap.max(ABSOLUTE_MIN_BITRATE_KBPS);
        if capped < cap_kbps {
            cap_kbps = capped;
            // If an explicit receiver cap forces bitrate sharply below the preset ceiling,
            // also trim framerate/resolution proportionally so the stream remains sharp & low-latency.
            let ratio = cap_kbps as f64 / spec.max_bitrate_kbps.max(1) as f64;
            if ratio <= 0.25 {
                target_fps = target_fps.min(30);
                scale_down = scale_down.max(2.0);
            } else if ratio <= 0.45 {
                target_fps = target_fps.min(45);
                scale_down = scale_down.max(1.5);
            } else if ratio <= 0.70 {
                scale_down = scale_down.max(1.25);
            }
        }
    }

    let floor_kbps = spec.min_bitrate_kbps.min(cap_kbps);
    StepDemand {
        floor_kbps,
        cap_kbps,
        target_fps,
        scale_resolution_down_by: scale_down,
    }
}

/// Pure, order-independent fair **video-only** uplink budget allocator.
/// For a total link budget, subtract [`AUDIO_TRANSPORT_RESERVE_KBPS`] per peer first.
///
/// Guarantees each viewer's `min_bitrate_kbps` floor (bounded by its degraded cap) first,
/// then water-fills any remaining uplink equally across viewers with headroom.
/// Results are returned in canonical `peer_id` order so `[A, B]` and `[B, A]` produce
/// identical allocations.
pub fn allocate_fair_uplink(
    available_uplink_kbps: u32,
    inputs: &[ViewerBudgetInput],
) -> Vec<ViewerBitrateAllocation> {
    if inputs.is_empty() {
        return Vec::new();
    }

    let mut ordered: Vec<&ViewerBudgetInput> = inputs.iter().collect();
    ordered.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));

    let demands: Vec<StepDemand> = ordered
        .iter()
        .map(|inp| step_demand(inp.requested_preset.spec(), inp.degraded_step, None))
        .collect();

    let bitrates = water_fill_uplink(available_uplink_kbps, &demands);

    ordered
        .iter()
        .enumerate()
        .map(|(idx, inp)| {
            let spec = inp.requested_preset.spec();
            let d = demands[idx];
            let target_bitrate_kbps = bitrates[idx];
            let quality_state =
                if inp.degraded_step > 0 || target_bitrate_kbps < spec.min_bitrate_kbps {
                    QUALITY_STATE_DEGRADED.to_owned()
                } else {
                    QUALITY_STATE_STABLE.to_owned()
                };
            ViewerBitrateAllocation {
                peer_id: inp.peer_id.clone(),
                target_bitrate_kbps,
                target_fps: d.target_fps,
                scale_resolution_down_by: d.scale_resolution_down_by,
                quality_state,
            }
        })
        .collect()
}

fn water_fill_uplink(available_uplink_kbps: u32, demands: &[StepDemand]) -> Vec<u32> {
    if demands.is_empty() {
        return Vec::new();
    }

    let total_cap: u64 = demands.iter().map(|d| d.cap_kbps as u64).sum();
    if available_uplink_kbps as u64 >= total_cap {
        return demands.iter().map(|d| d.cap_kbps).collect();
    }

    let total_floor: u64 = demands.iter().map(|d| d.floor_kbps as u64).sum();
    if available_uplink_kbps as u64 <= total_floor {
        if total_floor == 0 {
            return vec![0; demands.len()];
        }
        return demands
            .iter()
            .map(|d| ((available_uplink_kbps as u64 * d.floor_kbps as u64) / total_floor) as u32)
            .collect();
    }

    let mut alloc: Vec<u32> = demands.iter().map(|d| d.floor_kbps).collect();
    let mut remaining = available_uplink_kbps as u64 - total_floor;

    while remaining > 0 {
        let open: Vec<usize> = demands
            .iter()
            .enumerate()
            .filter_map(|(i, d)| (alloc[i] < d.cap_kbps).then_some(i))
            .collect();
        if open.is_empty() {
            break;
        }

        let even_share = remaining / open.len() as u64;
        if even_share > 0 {
            let mut distributed = 0u64;
            for idx in open {
                let headroom = (demands[idx].cap_kbps - alloc[idx]) as u64;
                let grant = headroom.min(even_share).min(remaining);
                alloc[idx] += grant as u32;
                remaining -= grant;
                distributed += grant;
            }
            if distributed == 0 {
                break;
            }
        } else {
            // `remaining < open.len()`: distribute 1 kbps in canonical `peer_id` order
            // so total budget is conserved while remaining 100% independent of join order.
            for idx in open {
                if remaining == 0 {
                    break;
                }
                if alloc[idx] < demands[idx].cap_kbps {
                    alloc[idx] += 1;
                    remaining -= 1;
                }
            }
        }
    }

    alloc
}

#[derive(Debug, Clone)]
struct ViewerState {
    viewer_pref: Option<QualityPresetId>,
    receiver_cap_kbps: Option<u32>,
    degraded_step: u8,
    clean_ticks: u32,
    quality_state: &'static str,
    last_loss_pct: f32,
    last_rtt_ms: u32,
    last_allocation: Option<ViewerBitrateAllocation>,
}

impl Default for ViewerState {
    fn default() -> Self {
        Self {
            viewer_pref: None,
            receiver_cap_kbps: None,
            degraded_step: 0,
            clean_ticks: 0,
            quality_state: QUALITY_STATE_STABLE,
            last_loss_pct: 0.0,
            last_rtt_ms: 0,
            last_allocation: None,
        }
    }
}

/// Stateful per-viewer bitrate isolation and fair uplink budget controller.
///
/// Tracks:
/// - The host's active [`QualityPresetId`]
/// - Each viewer's optional `viewerQualityPref` cap (`effective = min(host_preset, viewer_pref)`)
/// - Each viewer's independent congestion step (`0..=MAX_DEGRADED_STEP`) & hysteresis recovery ticks
/// - Optional per-viewer receiver bandwidth cap (e.g. from TWCC / REMB)
#[derive(Debug, Clone)]
pub struct MultiViewerBitrateController {
    config: BitrateControlConfig,
    host_preset: QualityPresetId,
    viewers: BTreeMap<PeerId, ViewerState>,
}

impl Default for MultiViewerBitrateController {
    fn default() -> Self {
        Self::new(QualityPresetId::default())
    }
}

impl MultiViewerBitrateController {
    pub fn new(host_preset: QualityPresetId) -> Self {
        Self::with_config(host_preset, BitrateControlConfig::default())
    }

    pub fn with_config(host_preset: QualityPresetId, config: BitrateControlConfig) -> Self {
        Self {
            config,
            host_preset,
            viewers: BTreeMap::new(),
        }
    }

    pub fn config(&self) -> BitrateControlConfig {
        self.config
    }

    pub fn host_preset(&self) -> QualityPresetId {
        self.host_preset
    }

    pub fn set_host_preset(&mut self, preset: QualityPresetId) {
        self.host_preset = preset;
    }

    /// Registers a viewer if not already tracked (idempotent).
    pub fn register_viewer(&mut self, peer_id: PeerId) {
        self.viewers.entry(peer_id).or_default();
    }

    /// Removes a viewer when its peer session disconnects.
    pub fn remove_viewer(&mut self, peer_id: &PeerId) {
        self.viewers.remove(peer_id);
    }

    /// Clears all tracked viewers (e.g. on room shutdown).
    pub fn clear(&mut self) {
        self.viewers.clear();
    }

    /// Sets a viewer's requested maximum preset (`viewerQualityPref`) and returns its new
    /// effective preset (`min(host_preset, viewer_pref)`).
    pub fn set_viewer_quality_pref(
        &mut self,
        peer_id: &PeerId,
        max_preset: QualityPresetId,
    ) -> QualityPresetId {
        let entry = self.viewers.entry(peer_id.clone()).or_default();
        entry.viewer_pref = Some(max_preset);
        effective_viewer_preset(self.host_preset, entry.viewer_pref)
    }

    /// Clears a viewer's explicit quality cap so it follows the host preset again.
    pub fn clear_viewer_quality_pref(&mut self, peer_id: &PeerId) {
        if let Some(entry) = self.viewers.get_mut(peer_id) {
            entry.viewer_pref = None;
        }
    }

    /// Sets or clears an explicit receiver-side bandwidth cap (kbps) for a single viewer
    /// (for example from REMB/TWCC or synthetic weak-network throttling).
    pub fn set_viewer_receiver_cap_kbps(&mut self, peer_id: &PeerId, cap_kbps: Option<u32>) {
        let entry = self.viewers.entry(peer_id.clone()).or_default();
        entry.receiver_cap_kbps = cap_kbps;
    }

    /// Returns the effective preset (`min(host_preset, viewer_pref)`) for `peer_id`.
    pub fn effective_preset_for(&self, peer_id: &PeerId) -> QualityPresetId {
        let pref = self.viewers.get(peer_id).and_then(|v| v.viewer_pref);
        effective_viewer_preset(self.host_preset, pref)
    }

    /// Returns the current degradation step (`0..=MAX_DEGRADED_STEP`) for `peer_id`.
    pub fn degraded_step_for(&self, peer_id: &PeerId) -> u8 {
        self.viewers
            .get(peer_id)
            .map(|v| v.degraded_step)
            .unwrap_or(0)
    }

    /// Returns the most recently computed [`ViewerBitrateAllocation`] for `peer_id`.
    pub fn last_allocation(&self, peer_id: &PeerId) -> Option<ViewerBitrateAllocation> {
        self.viewers
            .get(peer_id)
            .and_then(|v| v.last_allocation.clone())
    }

    /// Computes a single viewer's immediate allocation assuming ample uplink (used when
    /// `viewerQualityPref` changes between telemetry ticks).
    pub fn allocation_for_viewer(&mut self, peer_id: &PeerId) -> ViewerBitrateAllocation {
        let entry = self.viewers.entry(peer_id.clone()).or_default();
        let eff_preset = effective_viewer_preset(self.host_preset, entry.viewer_pref);
        let spec = eff_preset.spec();
        let d = step_demand(spec, entry.degraded_step, entry.receiver_cap_kbps);
        let state = if entry.degraded_step > 0 || d.cap_kbps < spec.min_bitrate_kbps {
            QUALITY_STATE_DEGRADED
        } else {
            entry.quality_state
        };
        let alloc = ViewerBitrateAllocation {
            peer_id: peer_id.clone(),
            target_bitrate_kbps: d.cap_kbps,
            target_fps: d.target_fps,
            scale_resolution_down_by: d.scale_resolution_down_by,
            quality_state: state.to_owned(),
        };
        entry.last_allocation = Some(alloc.clone());
        alloc
    }

    /// Advances per-viewer weak-network isolation & hysteresis recovery for one telemetry tick
    /// and allocates the video portion of `estimated_uplink_kbps` fairly across all tracked
    /// viewers regardless of join order, reserving audio/transport headroom per peer.
    ///
    /// `peer_net` supplies `(peer_id, loss_pct, rtt_ms)` samples observed in this interval.
    pub fn evaluate(
        &mut self,
        estimated_uplink_kbps: u32,
        peer_net: &[(PeerId, f32, u32)],
    ) -> Vec<ViewerBitrateAllocation> {
        for (peer_id, loss_pct, rtt_ms) in peer_net {
            let entry = self.viewers.entry(peer_id.clone()).or_default();
            entry.last_loss_pct = loss_pct.max(0.0);
            entry.last_rtt_ms = *rtt_ms;
            Self::update_viewer_hysteresis(entry, &self.config, entry.last_loss_pct, *rtt_ms);
        }

        if self.viewers.is_empty() {
            return Vec::new();
        }

        // `BTreeMap` iterates in deterministic `peer_id` order -> strictly join-order independent.
        let keys: Vec<PeerId> = self.viewers.keys().cloned().collect();
        let mut demands = Vec::with_capacity(keys.len());
        let mut specs = Vec::with_capacity(keys.len());

        for peer_id in &keys {
            let entry = &self.viewers[peer_id];
            let eff_preset = effective_viewer_preset(self.host_preset, entry.viewer_pref);
            let spec = eff_preset.spec();
            let d = step_demand(spec, entry.degraded_step, entry.receiver_cap_kbps);
            specs.push(spec);
            demands.push(d);
        }

        let bitrates = water_fill_uplink(
            video_budget_from_total(estimated_uplink_kbps, keys.len()),
            &demands,
        );
        let mut allocations = Vec::with_capacity(keys.len());

        for (idx, peer_id) in keys.into_iter().enumerate() {
            let entry = self.viewers.get_mut(&peer_id).expect("key exists");
            let d = demands[idx];
            let spec = specs[idx];
            let target_bitrate_kbps = bitrates[idx];

            let cap_forced_degraded = entry
                .receiver_cap_kbps
                .is_some_and(|cap| cap < spec.max_bitrate_kbps);
            let quality_state = if entry.degraded_step > 0
                || cap_forced_degraded
                || target_bitrate_kbps < spec.min_bitrate_kbps
            {
                QUALITY_STATE_DEGRADED
            } else {
                entry.quality_state
            };

            let alloc = ViewerBitrateAllocation {
                peer_id,
                target_bitrate_kbps,
                target_fps: d.target_fps,
                scale_resolution_down_by: d.scale_resolution_down_by,
                quality_state: quality_state.to_owned(),
            };
            entry.last_allocation = Some(alloc.clone());
            allocations.push(alloc);
        }

        allocations
    }

    /// Exports current [`ViewerBudgetInput`] snapshots for all tracked viewers in canonical order.
    pub fn snapshot_inputs(&self) -> Vec<ViewerBudgetInput> {
        self.viewers
            .iter()
            .map(|(peer_id, state)| ViewerBudgetInput {
                peer_id: peer_id.clone(),
                requested_preset: effective_viewer_preset(self.host_preset, state.viewer_pref),
                loss_pct: state.last_loss_pct,
                rtt_ms: state.last_rtt_ms,
                degraded_step: state.degraded_step,
            })
            .collect()
    }

    fn update_viewer_hysteresis(
        state: &mut ViewerState,
        cfg: &BitrateControlConfig,
        loss_pct: f32,
        rtt_ms: u32,
    ) {
        let severe =
            loss_pct >= cfg.severe_loss_threshold_pct || rtt_ms >= cfg.severe_rtt_threshold_ms;
        let congested =
            loss_pct >= cfg.loss_degrade_threshold_pct || rtt_ms >= cfg.rtt_degrade_threshold_ms;
        let clean =
            loss_pct < cfg.loss_recover_threshold_pct && rtt_ms < cfg.rtt_recover_threshold_ms;

        if severe {
            state.clean_ticks = 0;
            state.degraded_step = state.degraded_step.saturating_add(2).min(MAX_DEGRADED_STEP);
            state.quality_state = QUALITY_STATE_DEGRADED;
        } else if congested {
            state.clean_ticks = 0;
            state.degraded_step = state.degraded_step.saturating_add(1).min(MAX_DEGRADED_STEP);
            state.quality_state = QUALITY_STATE_DEGRADED;
        } else if clean {
            if state.degraded_step > 0 {
                state.clean_ticks = state.clean_ticks.saturating_add(1);
                if state.clean_ticks >= cfg.recover_clean_ticks.max(1) {
                    state.clean_ticks = 0;
                    state.degraded_step -= 1;
                    if state.degraded_step == 0 {
                        state.quality_state = QUALITY_STATE_RECOVERED;
                    } else {
                        state.quality_state = QUALITY_STATE_DEGRADED;
                    }
                }
            } else {
                state.clean_ticks = 0;
                // Transition "recovered" -> "stable" on the following clean interval.
                state.quality_state = QUALITY_STATE_STABLE;
            }
        } else {
            // Hysteresis dead-band (e.g. 1.0% <= loss < 3.0%): hold current step without flapping.
            state.clean_ticks = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ultra_keeps_pixel_and_fps_targets_without_overallocating_uplink() {
        let input = ViewerBudgetInput {
            peer_id: "viewer".to_owned(),
            requested_preset: QualityPresetId::Ultra4k60,
            loss_pct: 0.1,
            rtt_ms: 150,
            degraded_step: 1,
        };
        let alloc = allocate_fair_uplink(6_000, &[input]);
        assert_eq!(alloc[0].target_bitrate_kbps, 6_000);
        assert_eq!(alloc[0].target_fps, 60);
        assert_eq!(alloc[0].scale_resolution_down_by, 1.0);
        assert_eq!(alloc[0].quality_state, QUALITY_STATE_DEGRADED);

        let cap = step_demand(QualityPresetId::Ultra4k60.spec(), 0, Some(2_000));
        assert_eq!(cap.cap_kbps, 2_000);
        assert_eq!(cap.target_fps, 30);
        assert_eq!(cap.scale_resolution_down_by, 2.0);
    }

    #[test]
    fn order_independent_fair_uplink_allocation_ab_vs_ba() {
        let input_a = ViewerBudgetInput {
            peer_id: "viewer_a".to_owned(),
            requested_preset: QualityPresetId::High1440p60, // min 2000, max 10000
            loss_pct: 0.0,
            rtt_ms: 20,
            degraded_step: 0,
        };
        let input_b = ViewerBudgetInput {
            peer_id: "viewer_b".to_owned(),
            requested_preset: QualityPresetId::Game1080p60, // min 1500, max 8000
            loss_pct: 0.0,
            rtt_ms: 25,
            degraded_step: 0,
        };

        // Constrained uplink: 10,000 kbps
        // Floors: 2000 + 1500 = 3500; remaining = 6500 -> +3250 each => A=5250, B=4750
        let alloc_ab = allocate_fair_uplink(10_000, &[input_a.clone(), input_b.clone()]);
        let alloc_ba = allocate_fair_uplink(10_000, &[input_b.clone(), input_a.clone()]);
        assert_eq!(alloc_ab, alloc_ba);
        assert_eq!(alloc_ab[0].peer_id, "viewer_a");
        assert_eq!(alloc_ab[0].target_bitrate_kbps, 5_250);
        assert_eq!(alloc_ab[1].peer_id, "viewer_b");
        assert_eq!(alloc_ab[1].target_bitrate_kbps, 4_750);

        // Odd uplink budget (10,001 kbps) must ALSO remain strictly order-independent!
        let odd_ab = allocate_fair_uplink(10_001, &[input_a.clone(), input_b.clone()]);
        let odd_ba = allocate_fair_uplink(10_001, &[input_b, input_a]);
        assert_eq!(odd_ab, odd_ba);
        assert_eq!(
            odd_ab.iter().map(|a| a.target_bitrate_kbps).sum::<u32>(),
            10_001
        );

        // Stateful controller join-order independence: [A, B] vs [B, A]
        let mut ctrl_ab = MultiViewerBitrateController::new(QualityPresetId::High1440p60);
        ctrl_ab.register_viewer("viewer_a".to_owned());
        ctrl_ab.register_viewer("viewer_b".to_owned());
        ctrl_ab.set_viewer_quality_pref(&"viewer_b".to_owned(), QualityPresetId::Saver720p30);

        let mut ctrl_ba = MultiViewerBitrateController::new(QualityPresetId::High1440p60);
        ctrl_ba.register_viewer("viewer_b".to_owned());
        ctrl_ba.register_viewer("viewer_a".to_owned());
        ctrl_ba.set_viewer_quality_pref(&"viewer_b".to_owned(), QualityPresetId::Saver720p30);

        let res_ab = ctrl_ab.evaluate(
            6_000 + 2 * AUDIO_TRANSPORT_RESERVE_KBPS,
            &[
                ("viewer_a".to_owned(), 0.1, 18),
                ("viewer_b".to_owned(), 0.2, 22),
            ],
        );
        let res_ba = ctrl_ba.evaluate(
            6_000 + 2 * AUDIO_TRANSPORT_RESERVE_KBPS,
            &[
                ("viewer_b".to_owned(), 0.2, 22),
                ("viewer_a".to_owned(), 0.1, 18),
            ],
        );
        assert_eq!(res_ab, res_ba);
        assert_eq!(res_ab[0].target_bitrate_kbps, 4_800);
        assert_eq!(res_ab[1].target_bitrate_kbps, 1_200);
    }

    #[test]
    fn weak_network_viewer_b_8pct_loss_and_2mbps_cap_isolates_b_while_a_stays_locked_and_recovers()
    {
        let mut ctrl = MultiViewerBitrateController::new(QualityPresetId::High1440p60);
        let peer_a = "viewer_a".to_owned();
        let peer_b = "viewer_b".to_owned();
        ctrl.register_viewer(peer_a.clone());
        ctrl.register_viewer(peer_b.clone());

        // Phase 1: Both healthy with 20 Mbps video budget plus audio headroom.
        let healthy = ctrl.evaluate(
            20_000 + 2 * AUDIO_TRANSPORT_RESERVE_KBPS,
            &[(peer_a.clone(), 0.0, 18), (peer_b.clone(), 0.1, 20)],
        );
        assert_eq!(healthy[0].target_bitrate_kbps, 10_000);
        assert_eq!(healthy[0].target_fps, 60);
        assert_eq!(healthy[0].scale_resolution_down_by, 1.0);
        assert_eq!(healthy[0].quality_state, QUALITY_STATE_STABLE);
        assert_eq!(healthy[1].target_bitrate_kbps, 10_000);
        assert_eq!(healthy[1].quality_state, QUALITY_STATE_STABLE);

        // Phase 2: Viewer B suffers 8% packet loss + 2 Mbps receiver cap.
        ctrl.set_viewer_receiver_cap_kbps(&peer_b, Some(2_000));
        let mut last_b = None;
        for _ in 0..3 {
            let allocs = ctrl.evaluate(
                20_000 + 2 * AUDIO_TRANSPORT_RESERVE_KBPS,
                &[(peer_a.clone(), 0.1, 19), (peer_b.clone(), 8.0, 165)],
            );
            let a = &allocs[0];
            let b = &allocs[1];

            // Viewer A MUST remain completely untouched (0% degradation)!
            assert_eq!(a.peer_id, peer_a);
            assert_eq!(a.target_bitrate_kbps, 10_000);
            assert_eq!(a.target_fps, 60);
            assert_eq!(a.scale_resolution_down_by, 1.0);
            assert_eq!(a.quality_state, QUALITY_STATE_STABLE);

            // Viewer B is isolated & stepped down cleanly within its 2 Mbps cap
            assert_eq!(b.peer_id, peer_b);
            assert!(b.target_bitrate_kbps <= 2_000);
            assert!(b.target_fps <= 30);
            assert!(b.scale_resolution_down_by >= 2.0);
            assert_eq!(b.quality_state, QUALITY_STATE_DEGRADED);
            last_b = Some(b.clone());
        }
        assert!(last_b.unwrap().target_bitrate_kbps <= 2_000);
        assert_eq!(ctrl.degraded_step_for(&peer_a), 0);
        assert_eq!(ctrl.degraded_step_for(&peer_b), MAX_DEGRADED_STEP);

        // Phase 3: Hysteresis dead-band (1.5% loss, 70ms RTT) -> must NOT flap upward prematurely
        for _ in 0..4 {
            let allocs = ctrl.evaluate(
                20_000 + 2 * AUDIO_TRANSPORT_RESERVE_KBPS,
                &[(peer_a.clone(), 0.1, 19), (peer_b.clone(), 1.5, 70)],
            );
            assert_eq!(allocs[0].target_bitrate_kbps, 10_000);
            assert_eq!(ctrl.degraded_step_for(&peer_b), MAX_DEGRADED_STEP);
            assert_eq!(allocs[1].quality_state, QUALITY_STATE_DEGRADED);
        }

        // Phase 4: Loss & cap clear -> smooth hysteresis recovery back to 10 Mbps ("recovered" -> "stable")
        ctrl.set_viewer_receiver_cap_kbps(&peer_b, None);
        let mut saw_recovered = false;
        let mut prev_b_bitrate = 0u32;
        for _ in 0..16 {
            let allocs = ctrl.evaluate(
                20_000 + 2 * AUDIO_TRANSPORT_RESERVE_KBPS,
                &[(peer_a.clone(), 0.0, 18), (peer_b.clone(), 0.2, 22)],
            );
            // Viewer A remains rock-solid throughout recovery
            assert_eq!(allocs[0].target_bitrate_kbps, 10_000);
            assert_eq!(allocs[0].target_fps, 60);
            assert_eq!(allocs[0].quality_state, QUALITY_STATE_STABLE);

            // Viewer B monotonically climbs back up
            assert!(allocs[1].target_bitrate_kbps >= prev_b_bitrate);
            prev_b_bitrate = allocs[1].target_bitrate_kbps;
            if allocs[1].quality_state == QUALITY_STATE_RECOVERED {
                saw_recovered = true;
                assert_eq!(allocs[1].target_bitrate_kbps, 10_000);
                assert_eq!(allocs[1].target_fps, 60);
                assert_eq!(allocs[1].scale_resolution_down_by, 1.0);
            }
        }
        assert!(
            saw_recovered,
            "expected viewer B to pass through 'recovered' state"
        );

        // Next clean tick settles cleanly into "stable"
        let final_allocs = ctrl.evaluate(
            20_000 + 2 * AUDIO_TRANSPORT_RESERVE_KBPS,
            &[(peer_a.clone(), 0.0, 18), (peer_b.clone(), 0.0, 20)],
        );
        assert_eq!(final_allocs[1].target_bitrate_kbps, 10_000);
        assert_eq!(final_allocs[1].target_fps, 60);
        assert_eq!(final_allocs[1].scale_resolution_down_by, 1.0);
        assert_eq!(final_allocs[1].quality_state, QUALITY_STATE_STABLE);
    }

    #[test]
    fn total_budget_reserves_audio_first_even_on_starved_links() {
        let mut ctrl = MultiViewerBitrateController::new(QualityPresetId::High1440p60);
        ctrl.register_viewer("a".into());
        ctrl.register_viewer("b".into());
        let reserve = 2 * AUDIO_TRANSPORT_RESERVE_KBPS;
        for total in [0, reserve - 1, reserve, reserve + 250, 10_000] {
            let video: u32 = ctrl
                .evaluate(total, &[])
                .iter()
                .map(|a| a.target_bitrate_kbps)
                .sum();
            assert!(video <= total.saturating_sub(reserve));
            if total <= reserve {
                assert_eq!(video, 0);
            }
        }
    }

    #[test]
    fn viewer_quality_pref_caps_effective_preset_without_upscaling() {
        let mut ctrl = MultiViewerBitrateController::new(QualityPresetId::Game1080p60);
        let peer_a = "peer_a".to_owned();
        let peer_b = "peer_b".to_owned();

        // Requesting higher preset than host (4K60 > 1080p60) stays capped at host preset
        assert_eq!(
            ctrl.set_viewer_quality_pref(&peer_a, QualityPresetId::Ultra4k60),
            QualityPresetId::Game1080p60
        );
        // Requesting lower preset (720p30 < 1080p60) caps only viewer B
        assert_eq!(
            ctrl.set_viewer_quality_pref(&peer_b, QualityPresetId::Saver720p30),
            QualityPresetId::Saver720p30
        );
        assert_eq!(
            ctrl.effective_preset_for(&peer_a),
            QualityPresetId::Game1080p60
        );
        assert_eq!(
            ctrl.effective_preset_for(&peer_b),
            QualityPresetId::Saver720p30
        );
    }
}
