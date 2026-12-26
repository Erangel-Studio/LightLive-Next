//! Bounded bridge from the actual native playout clock to one microphone DSP
//! worker. No speaker/microphone samples are persisted or sent to diagnostics.
//! All callers must still pass the existing room/mute authorization gate.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ll_media::voice_processing::{VoiceProcessingConfig, VoiceProcessingResult, VoiceProcessor};
use ll_proto::VoiceProcessingSettings;

const SAMPLES: usize = 480;
const MAX_REFERENCE_FRAMES: usize = 20;
const MAX_REFERENCE_AGE: Duration = Duration::from_millis(200);
// An isolated 10ms gap is not a reason to relearn the acoustic path. Only
// rebuild on a substantial observed break in render continuity.
const RESET_REFERENCE_GAP: Duration = Duration::from_millis(38);
const RESET_CAPTURE_GAP: Duration = Duration::from_millis(100);
const RESET_REFERENCE_DROPS: u64 = 10;
const MAX_MIC_QUEUE_AGE: Duration = Duration::from_millis(80);
const MAX_CAPTURE_FRAME_AGE: Duration = Duration::from_millis(120);
const MAX_STATUS_AGE: Duration = Duration::from_millis(500);

type Frame = [i16; SAMPLES];

/// A render quantum contains exactly 10ms of samples. Accept only the
/// narrow 20/30ms windows as clear evidence of one/two missing quanta. Normal
/// clock jitter and genuinely ambiguous timing are never filled by guessing.
fn missing_short_render_quanta(gap: Duration) -> u64 {
    match gap.as_micros() {
        18_000..=22_000 => 1,
        28_000..=32_000 => 2,
        _ => 0,
    }
}

struct RenderFrame {
    pcm: Frame,
    at: Instant,
}

/// Separate per-output device instance. The previous callback can never write
/// into a newly selected device's reference queue; it only holds its own Arc.
pub struct RenderReference {
    queue: Mutex<VecDeque<RenderFrame>>,
    discontinuity: AtomicU64,
}

impl Default for RenderReference {
    fn default() -> Self {
        Self {
            queue: Mutex::new(VecDeque::with_capacity(MAX_REFERENCE_FRAMES)),
            discontinuity: AtomicU64::new(0),
        }
    }
}

impl RenderReference {
    /// Real-time callback: fixed-sized copy, never waits for the DSP consumer.
    pub fn push(&self, pcm: &[i16], at: Instant) {
        let Ok(pcm) = <&Frame>::try_from(pcm) else {
            return;
        };
        let Ok(mut queue) = self.queue.try_lock() else {
            self.discontinuity.fetch_add(1, Ordering::Relaxed);
            return;
        };
        // Preserve audio order even when delivery is batched. Future frames
        // must never hide an older frame behind them in the queue.
        if queue.back().is_some_and(|frame| frame.at > at) {
            self.discontinuity.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if queue.len() == MAX_REFERENCE_FRAMES {
            queue.pop_front();
            self.discontinuity.fetch_add(1, Ordering::Relaxed);
        }
        queue.push_back(RenderFrame { pcm: *pcm, at });
    }

    fn take(&self, now: Instant, pending: &mut Vec<RenderFrame>) -> u64 {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut stale = 0u64;
        while queue
            .front()
            .is_some_and(|frame| now.saturating_duration_since(frame.at) > MAX_REFERENCE_AGE)
        {
            queue.pop_front();
            stale += 1;
        }
        if stale != 0 {
            self.discontinuity.fetch_add(stale, Ordering::Relaxed);
        }
        // Future timestamps are intentionally kept for a later capture frame.
        while queue.front().is_some_and(|frame| frame.at <= now) {
            if let Some(frame) = queue.pop_front() {
                pending.push(frame);
            }
        }
        self.discontinuity.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy)]
pub enum CaptureDropReason {
    QueueFull,
    Stale,
    InvalidPcm,
    NativeSendFailed,
}

#[derive(Default)]
pub struct VoiceRuntime {
    reference: Mutex<Option<Arc<RenderReference>>>,
    latest: Mutex<Option<VoiceTelemetry>>,
    capture_dropped: AtomicU64,
    capture_queue_full: AtomicU64,
    capture_stale: AtomicU64,
    capture_invalid_pcm: AtomicU64,
    capture_native_send_failed: AtomicU64,
}

#[derive(Clone, Copy)]
pub struct VoiceTelemetry {
    pub room_generation: u64,
    pub mic_generation: u64,
    pub at: Instant,
    pub result: VoiceProcessingResult,
    pub requested: VoiceProcessingConfig,
    pub capture_dropped: u64,
    pub capture_queue_full: u64,
    pub capture_stale: u64,
    pub capture_invalid_pcm: u64,
    pub capture_native_send_failed: u64,
}

impl VoiceTelemetry {
    pub fn summary(&self) -> ll_proto::VoiceDspSummary {
        let r = &self.result;
        ll_proto::VoiceDspSummary {
            aec_active: r.aec_active,
            ns_active: r.ns_active,
            agc_active: r.agc_active,
            raw_rms: r.raw_rms,
            processed_rms: r.processed_rms,
            processing_ms: r.processing_us as f64 / 1000.0,
            clipped_samples: r.clipped_samples,
            render_reference: r.render_reference,
            delay_known: r.delay_known,
            capture_dropped: self.capture_dropped,
            capture_queue_full: self.capture_queue_full,
            capture_stale: self.capture_stale,
            capture_invalid_pcm: self.capture_invalid_pcm,
            capture_native_send_failed: self.capture_native_send_failed,
            reference_gap_ms: r.reference_gap_ms,
            reference_dropped: r.reference_dropped,
            processor_resets: r.processor_resets,
            estimated_erle_db: r.estimated_erle_db,
            estimated_echo_delay_ms: r.estimated_echo_delay_ms,
            estimated_erl_db: r.estimated_erl_db,
            capture_frame_age_ms: r.capture_frame_age_ms,
            native_capture: None,
            playout: None,
            degraded: (self.requested.echo_cancellation && !r.aec_active)
                || (self.requested.noise_suppression && !r.ns_active)
                || (self.requested.automatic_gain && !r.agc_active),
        }
    }
}

impl VoiceRuntime {
    pub fn replace_reference(&self, reference: Option<Arc<RenderReference>>) {
        *self.reference.lock().unwrap_or_else(|e| e.into_inner()) = reference;
        self.clear_status();
    }

    fn reference(&self) -> Option<Arc<RenderReference>> {
        self.reference
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear_status(&self) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn reset_capture_drops(&self) {
        self.capture_dropped.store(0, Ordering::Relaxed);
        self.capture_queue_full.store(0, Ordering::Relaxed);
        self.capture_stale.store(0, Ordering::Relaxed);
        self.capture_invalid_pcm.store(0, Ordering::Relaxed);
        self.capture_native_send_failed.store(0, Ordering::Relaxed);
    }

    pub fn capture_dropped(&self, reason: CaptureDropReason) {
        match reason {
            CaptureDropReason::QueueFull => &self.capture_queue_full,
            CaptureDropReason::Stale => &self.capture_stale,
            CaptureDropReason::InvalidPcm => &self.capture_invalid_pcm,
            CaptureDropReason::NativeSendFailed => &self.capture_native_send_failed,
        }
        .fetch_add(1, Ordering::Relaxed);
        self.capture_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn publish(
        &self,
        room: u64,
        mic: u64,
        requested: VoiceProcessingConfig,
        result: VoiceProcessingResult,
    ) -> VoiceTelemetry {
        let sample = VoiceTelemetry {
            room_generation: room,
            mic_generation: mic,
            at: Instant::now(),
            result,
            requested,
            capture_dropped: self.capture_dropped.load(Ordering::Relaxed),
            capture_queue_full: self.capture_queue_full.load(Ordering::Relaxed),
            capture_stale: self.capture_stale.load(Ordering::Relaxed),
            capture_invalid_pcm: self.capture_invalid_pcm.load(Ordering::Relaxed),
            capture_native_send_failed: self.capture_native_send_failed.load(Ordering::Relaxed),
        };
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(sample);
        sample
    }

    pub fn latest(&self, room: u64, mic: u64) -> Option<VoiceTelemetry> {
        (*self.latest.lock().unwrap_or_else(|e| e.into_inner())).filter(|sample| {
            sample.room_generation == room
                && sample.mic_generation == mic
                && sample.at.elapsed() <= MAX_STATUS_AGE
        })
    }
}

pub struct MicFrame {
    pub at: Instant,
    enqueued_at: Instant,
    pub pcm: Frame,
}

impl MicFrame {
    /// Capture timestamps select the correct render references; queue expiry
    /// measures worker delay separately, not native audio buffer latency.
    pub fn new_at(pcm: &[i16], captured_at: Instant) -> Option<Self> {
        let pcm = *<&Frame>::try_from(pcm).ok()?;
        let enqueued_at = Instant::now();
        Some(Self {
            at: captured_at.min(enqueued_at),
            enqueued_at,
            pcm,
        })
    }

    pub fn expired(&self) -> bool {
        self.enqueued_at.elapsed() > MAX_MIC_QUEUE_AGE || self.at.elapsed() > MAX_CAPTURE_FRAME_AGE
    }
}

pub fn voice_config(settings: VoiceProcessingSettings) -> VoiceProcessingConfig {
    VoiceProcessingConfig {
        echo_cancellation: settings.echo_cancellation,
        noise_suppression: settings.noise_suppression,
        automatic_gain: settings.automatic_gain,
        input_gain_percent: if settings.automatic_gain {
            100
        } else {
            settings.input_gain_percent.min(200)
        },
    }
}

/// One worker per microphone generation, independent of the number of peers.
/// A new output device or processing configuration rebuilds its DSP state.
pub struct VoiceWorker {
    processor: VoiceProcessor,
    config: VoiceProcessingConfig,
    reference: Option<Arc<RenderReference>>,
    discontinuity: u64,
    reference_dropped: u64,
    drops_since_render: u64,
    processor_resets: u64,
    pending: Vec<RenderFrame>,
    last_render: Option<Instant>,
    last_capture: Option<Instant>,
}

impl VoiceWorker {
    pub fn new(config: VoiceProcessingConfig) -> Self {
        Self {
            processor: VoiceProcessor::new(config),
            config,
            reference: None,
            discontinuity: 0,
            reference_dropped: 0,
            drops_since_render: 0,
            processor_resets: 0,
            pending: Vec::with_capacity(MAX_REFERENCE_FRAMES),
            last_render: None,
            last_capture: None,
        }
    }

    pub fn process(
        &mut self,
        runtime: &VoiceRuntime,
        frame: &mut MicFrame,
        config: VoiceProcessingConfig,
    ) -> VoiceProcessingResult {
        let started = Instant::now();
        let reference = runtime.reference();
        let changed = match (&self.reference, &reference) {
            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        self.pending.clear();
        let discontinuity = reference
            .as_ref()
            .map_or(0, |r| r.take(frame.at, &mut self.pending));
        let dropped = if changed {
            // A speaker may have been running while this microphone was
            // muted. Its historical queue drops predate this DSP generation.
            0
        } else {
            discontinuity.saturating_sub(self.discontinuity)
        };
        self.discontinuity = discontinuity;
        self.reference_dropped = self.reference_dropped.saturating_add(dropped);
        self.drops_since_render = self.drops_since_render.saturating_add(dropped);
        // A batched native capture can skip a substantial period (e.g. queue
        // overflow, device resume) or re-anchor its hardware clock backwards.
        // AEC3's render/capture history is sample-based: leaving that old
        // alignment intact while capture resumes can return echo until it
        // reacquires. Don't reset for an isolated missing 10ms quantum.
        let capture_discontinuity = self.last_capture.is_some_and(|last| {
            frame.at < last || frame.at.saturating_duration_since(last) >= RESET_CAPTURE_GAP
        });
        self.last_capture = Some(frame.at);
        let dsp_changed = config.echo_cancellation != self.config.echo_cancellation
            || config.noise_suppression != self.config.noise_suppression
            || config.automatic_gain != self.config.automatic_gain;
        if changed || dsp_changed || (config.echo_cancellation && capture_discontinuity) {
            self.processor = VoiceProcessor::new(config);
            self.processor_resets = self.processor_resets.saturating_add(1);
            self.last_render = None;
            self.drops_since_render = 0;
        } else if config.input_gain_percent != self.config.input_gain_percent {
            self.processor
                .set_input_gain_percent(config.input_gain_percent);
        }
        self.config = config;
        self.reference = reference;
        for render in self.pending.drain(..) {
            // Never feed retrograde references after later audio was processed.
            if self.last_render.is_some_and(|at| render.at < at) {
                self.reference_dropped = self.reference_dropped.saturating_add(1);
                self.drops_since_render = self.drops_since_render.saturating_add(1);
                continue;
            }
            // Reset on a substantial observed break, but preserve sample
            // alignment across a clear one/two-quantum gap. Calling capture
            // while silently omitting reverse calls shifts AEC3's render
            // timeline and can destroy ERLE even while AEC reports active.
            let gap = self
                .last_render
                .map(|at| render.at.saturating_duration_since(at));
            let prolonged_gap = gap.is_some_and(|gap| gap >= RESET_REFERENCE_GAP);
            let missing = gap.map_or(0, missing_short_render_quanta);
            if config.echo_cancellation {
                // Inferred native ring losses may not have reached the Rust
                // queue's discontinuity counter; account only the new losses.
                self.reference_dropped = self
                    .reference_dropped
                    .saturating_add(missing.saturating_sub(self.drops_since_render));
                let reset = prolonged_gap || self.drops_since_render >= RESET_REFERENCE_DROPS;
                let placeholder_failed = !reset
                    && (0..missing).any(|_| !self.processor.process_missing_render_quantum());
                if reset || placeholder_failed {
                    self.processor = VoiceProcessor::new(config);
                    self.processor_resets = self.processor_resets.saturating_add(1);
                    self.last_render = None;
                    self.drops_since_render = 0;
                }
            }
            if self.processor.process_render_at(&render.pcm, render.at) {
                self.last_render = Some(render.at);
                self.drops_since_render = 0;
            } else {
                self.reference_dropped = self.reference_dropped.saturating_add(1);
                self.drops_since_render = self.drops_since_render.saturating_add(1);
            }
        }
        // Device timestamps establish ordering, not physical acoustic delay.
        // AEC3 estimates the latter internally; never substitute network RTT.
        let mut result = self
            .processor
            .process_capture_at(&mut frame.pcm, None, frame.at);
        result.reference_dropped = self.reference_dropped;
        result.processor_resets = self.processor_resets;
        // Preserve the measured age even when APM rejected a reference.
        if config.echo_cancellation {
            result.reference_gap_ms = self.last_render.and_then(|at| {
                frame
                    .at
                    .checked_duration_since(at)
                    .map(|age| age.as_millis().min(u128::from(u64::MAX)) as u64)
            });
        }
        result.capture_frame_age_ms = Some(
            started
                .saturating_duration_since(frame.at)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        );
        result.processing_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_is_bounded_and_future_frames_are_not_consumed() {
        let r = RenderReference::default();
        let now = Instant::now();
        for i in 0..MAX_REFERENCE_FRAMES + 3 {
            r.push(&[i as i16; SAMPLES], now);
        }
        let mut frames = Vec::new();
        assert_eq!(r.take(now, &mut frames), 3);
        assert_eq!(frames.len(), MAX_REFERENCE_FRAMES);
        assert_eq!(frames[0].pcm[0], 3);
        r.push(&[45; SAMPLES], now + Duration::from_millis(1));
        frames.clear();
        r.take(now, &mut frames);
        assert!(frames.is_empty());
        r.take(now + Duration::from_millis(1), &mut frames);
        assert_eq!(frames[0].pcm[0], 45);
    }

    #[test]
    fn real_apm_bridge_uses_current_reference_and_rebuilds_on_device_switch() {
        let runtime = VoiceRuntime::default();
        let reference = Arc::new(RenderReference::default());
        runtime.replace_reference(Some(reference.clone()));
        let settings = VoiceProcessingSettings::default();
        let config = voice_config(settings);
        let mut worker = VoiceWorker::new(config);
        let at = Instant::now();
        reference.push(&[300; SAMPLES], at);
        let mut first = MicFrame {
            at,
            enqueued_at: at,
            pcm: [1234; SAMPLES],
        };
        let result = worker.process(&runtime, &mut first, config);
        assert!(result.aec_active && result.ns_active && result.agc_active);
        assert!(!result.delay_known);
        assert!(result.raw_rms > 0.0);
        runtime.replace_reference(Some(Arc::new(RenderReference::default())));
        let mut after = MicFrame {
            at: Instant::now(),
            enqueued_at: Instant::now(),
            pcm: [1234; SAMPLES],
        };
        let result = worker.process(&runtime, &mut after, config);
        assert!(!result.aec_active && !result.render_reference);
        assert!(result.ns_active && result.agc_active);
    }

    #[test]
    fn reference_gaps_do_not_reinitialize_apm_until_sustained_recovery() {
        let runtime = VoiceRuntime::default();
        let reference = Arc::new(RenderReference::default());
        runtime.replace_reference(Some(reference.clone()));
        let config = VoiceProcessingConfig::default();
        let mut worker = VoiceWorker::new(config);
        let start = Instant::now();
        let capture = |worker: &mut VoiceWorker, ms| {
            let at = start + Duration::from_millis(ms);
            let mut frame = MicFrame {
                at,
                enqueued_at: at,
                pcm: [1234; SAMPLES],
            };
            worker.process(&runtime, &mut frame, config)
        };
        reference.push(&[300; SAMPLES], start);
        let first = capture(&mut worker, 0);
        let initial_resets = first.processor_resets;
        assert!(first.aec_active);
        // Force a single known queue contention, then normal render recovery.
        {
            let _guard = reference.queue.lock().unwrap();
            reference.push(&[300; SAMPLES], start + Duration::from_millis(10));
        }
        let missing = capture(&mut worker, 10);
        assert_eq!(missing.reference_dropped, 1);
        assert_eq!(missing.reference_gap_ms, Some(10));
        assert_eq!(missing.processor_resets, initial_resets);
        reference.push(&[300; SAMPLES], start + Duration::from_millis(20));
        let recovered = capture(&mut worker, 20);
        assert!(recovered.aec_active);
        assert_eq!(recovered.processor_resets, initial_resets);
        assert_eq!(
            recovered.reference_dropped, 1,
            "do not double count a known queue drop"
        );
        // Long absence is marked stale; don't repeatedly reset on capture.
        for ms in (30..=180).step_by(10) {
            let stale = capture(&mut worker, ms);
            if ms > 120 {
                assert!(!stale.aec_active && !stale.render_reference);
            }
            assert_eq!(stale.reference_gap_ms, Some(ms - 20));
            assert_eq!(stale.processor_resets, initial_resets);
        }
        reference.push(&[300; SAMPLES], start + Duration::from_millis(190));
        let resumed = capture(&mut worker, 190);
        assert!(resumed.aec_active);
        assert_eq!(resumed.processor_resets, initial_resets + 1);
        reference.push(&[300; SAMPLES], start + Duration::from_millis(200));
        assert_eq!(
            capture(&mut worker, 200).processor_resets,
            resumed.processor_resets
        );
    }

    #[test]
    fn short_native_reference_gaps_preserve_aec_alignment_and_double_talk() {
        // The native speaker-ring drop is not visible to RenderReference::push.
        // Infer only an unequivocal 20/30ms timestamp gap. No fake playback
        // signal is exposed to metrics; the zero quantum is DSP-only.
        assert_eq!(missing_short_render_quanta(Duration::from_millis(13)), 0);
        assert_eq!(missing_short_render_quanta(Duration::from_millis(20)), 1);
        assert_eq!(missing_short_render_quanta(Duration::from_millis(25)), 0);
        assert_eq!(missing_short_render_quanta(Duration::from_millis(30)), 2);
        assert_eq!(missing_short_render_quanta(Duration::from_millis(40)), 0);

        fn energy(frame: &[i16]) -> f64 {
            frame.iter().map(|&s| f64::from(s).powi(2)).sum()
        }
        for strength in [0.18_f32, 0.65] {
            let runtime = VoiceRuntime::default();
            let reference = Arc::new(RenderReference::default());
            runtime.replace_reference(Some(reference.clone()));
            let config = VoiceProcessingConfig::default();
            let mut worker = VoiceWorker::new(config);
            let mut without_alignment = VoiceProcessor::new(config);
            let mut intact = VoiceProcessor::new(config);
            let mut near_only = VoiceProcessor::new(config);
            let start = Instant::now();
            let mut seed = 0x1234_abcd_u32;
            let mut previous = 0.0_f32;
            let mut near_phase = 0.0_f32;
            let mut history = [[0_i16; SAMPLES]; 4];
            let mut previous_echo = [0_i16; SAMPLES];
            let mut raw = 0.0;
            let mut aligned = 0.0;
            let mut missing = 0.0;
            let mut complete = 0.0;
            let mut near_signal = Vec::new();
            let mut aligned_signal = Vec::new();
            let mut intact_signal = Vec::new();
            let mut dropped = 0;
            let mut initial_resets = 0;
            for step in 0..900 {
                let at = start + Duration::from_millis(step as u64 * 10);
                let mut render = [0_i16; SAMPLES];
                for (i, sample) in render.iter_mut().enumerate() {
                    let t = (step * SAMPLES + i) as f32 / 48000.0;
                    let env = 0.35 + 0.65 * (t * 6.3).sin().powi(2);
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    previous = 0.65 * previous + 0.35 * (((seed >> 16) as f32 / 32768.0) - 1.0);
                    *sample = (previous * 30_000.0 * env).round() as i16;
                }
                let echo = history[step % 4];
                history[step % 4] = render;
                let gap = step % 79 == 40;
                if !gap {
                    reference.push(&render, at);
                    assert!(without_alignment.process_render_at(&render, at));
                }
                assert!(intact.process_render_at(&render, at));
                assert!(near_only.process_render_at(&[0; SAMPLES], at));

                let mut near = [0_i16; SAMPLES];
                let mut mic = [0_i16; SAMPLES];
                for i in 0..SAMPLES {
                    if step >= 700 {
                        let t = (step * SAMPLES + i) as f32 / 48000.0;
                        near_phase +=
                            std::f32::consts::TAU * (170.0 + 25.0 * (t * 7.1).sin()) / 48000.0;
                        let env = 0.25 + 0.75 * (t * 5.3).sin().powi(2);
                        near[i] = (env
                            * (near_phase.sin() * 6000.0
                                + (2.0 * near_phase).sin() * 3000.0
                                + (4.0 * near_phase).sin() * 2300.0))
                            as i16;
                    }
                    // The 1ms delayed reflection crosses 10ms frame
                    // boundaries; truncating it artificially creates a
                    // time-varying path which limits even intact AEC's ERLE.
                    let tail = if i >= 48 {
                        f32::from(echo[i - 48])
                    } else {
                        f32::from(previous_echo[SAMPLES + i - 48])
                    };
                    mic[i] =
                        (f32::from(echo[i]) * strength + tail * strength * 0.23) as i16 + near[i];
                }
                previous_echo = echo;
                let mut unaligned = mic;
                let mut ideal = mic;
                let mut frame = MicFrame {
                    at,
                    enqueued_at: at,
                    pcm: mic,
                };
                let result = worker.process(&runtime, &mut frame, config);
                if step == 0 {
                    initial_resets = result.processor_resets;
                }
                assert_eq!(
                    result.processor_resets, initial_resets,
                    "no reset for isolated gaps"
                );
                if gap {
                    dropped += 1;
                    assert_eq!(
                        result.reference_gap_ms,
                        Some(10),
                        "missing reference remains visible"
                    );
                } else {
                    assert_eq!(result.reference_dropped, dropped);
                }
                assert!(result.processed && result.aec_active);
                assert!(
                    without_alignment
                        .process_capture_at(&mut unaligned, None, at)
                        .processed
                );
                assert!(intact.process_capture_at(&mut ideal, None, at).processed);
                assert!(near_only.process_capture_at(&mut near, None, at).processed);

                if (500..700).contains(&step) {
                    raw += energy(&mic);
                    aligned += energy(&frame.pcm);
                    missing += energy(&unaligned);
                    complete += energy(&ideal);
                }
                if step >= 750 {
                    near_signal.extend_from_slice(&near);
                    aligned_signal.extend_from_slice(&frame.pcm);
                    intact_signal.extend_from_slice(&ideal);
                }
            }
            fn corr(reference: &[i16], output: &[i16]) -> f64 {
                (0..=SAMPLES)
                    .map(|lag| {
                        let (dot, a, b) = reference[..reference.len() - lag]
                            .iter()
                            .zip(&output[lag..])
                            .step_by(8)
                            .fold((0., 0., 0.), |(dot, a, b), (&x, &y)| {
                                let (x, y) = (f64::from(x), f64::from(y));
                                (dot + x * y, a + x * x, b + y * y)
                            });
                        dot / (a * b).sqrt().max(1.0)
                    })
                    .fold(0.0_f64, f64::max)
            }
            let erle = |out: f64| 10.0 * (raw / out.max(1.0)).log10();
            let (new, old, full) = (erle(aligned), erle(missing), erle(complete));
            let aligned_corr = corr(&near_signal, &aligned_signal);
            let intact_corr = corr(&near_signal, &intact_signal);
            eprintln!("short reference gaps: strength={strength} ERLE aligned={new:.2}dB unaligned={old:.2}dB intact={full:.2}dB near corr aligned={aligned_corr:.3} intact={intact_corr:.3}");
            // ERLE window (500..700) is far-end-only; double-talk starts
            // afterward. Require measurable damage from omitted reference,
            // then recover at least 70% of that same fixture's lost dB
            // while approaching its intact path. A fixed +10dB threshold
            // is not meaningful when omitted references cost <10dB.
            assert!(
                full - old > 3.0,
                "fixture must exhibit reference loss damage"
            );
            assert!(
                new - old > 3.0 && new - old >= (full - old) * 0.7,
                "alignment must recover most of the lost cancellation"
            );
            assert!(new > full - 5.0, "must approach the no-gap path");
            assert!(
                aligned_corr > intact_corr - 0.1 && aligned_corr > 0.7,
                "double-talk near-end voice must not be silenced"
            );
        }
    }

    #[test]
    fn capture_discontinuity_realigns_aec_even_with_continuous_render() {
        let runtime = VoiceRuntime::default();
        let reference = Arc::new(RenderReference::default());
        runtime.replace_reference(Some(reference.clone()));
        let config = VoiceProcessingConfig::default();
        let mut worker = VoiceWorker::new(config);
        let start = Instant::now();
        let capture = |worker: &mut VoiceWorker, ms, config| {
            let at = start + Duration::from_millis(ms);
            let mut frame = MicFrame {
                at,
                enqueued_at: at,
                pcm: [1234; SAMPLES],
            };
            worker.process(&runtime, &mut frame, config)
        };
        reference.push(&[300; SAMPLES], start);
        let initial = capture(&mut worker, 0, config).processor_resets;
        // A single missed 10ms frame doesn't restart the learned path.
        for ms in [10, 20] {
            reference.push(&[300; SAMPLES], start + Duration::from_millis(ms));
        }
        assert_eq!(capture(&mut worker, 20, config).processor_resets, initial);
        // Keep perfect 10ms render continuity, but skip microphone delivery
        // for 120ms. This is a capture gap, not a render gap.
        for ms in (30..=140).step_by(10) {
            reference.push(&[300; SAMPLES], start + Duration::from_millis(ms));
        }
        let resumed = capture(&mut worker, 140, config);
        assert!(resumed.aec_active);
        assert_eq!(resumed.processor_resets, initial + 1);
        // A manual gain change is now post-DSP and must preserve adaptation.
        let more_gain = VoiceProcessingConfig {
            automatic_gain: config.automatic_gain,
            input_gain_percent: 150,
            ..config
        };
        reference.push(&[300; SAMPLES], start + Duration::from_millis(150));
        assert_eq!(
            capture(&mut worker, 150, more_gain).processor_resets,
            initial + 1
        );
        // A retrograde mic clock cannot use the prior reference history.
        let backwards = capture(&mut worker, 40, more_gain);
        assert_eq!(backwards.processor_resets, initial + 2);
        assert!(!backwards.render_reference);
    }

    #[test]
    fn batched_references_follow_capture_timestamps_and_keep_future_frames() {
        let runtime = VoiceRuntime::default();
        let reference = Arc::new(RenderReference::default());
        runtime.replace_reference(Some(reference.clone()));
        let config = VoiceProcessingConfig::default();
        let mut worker = VoiceWorker::new(config);
        let start = Instant::now() - Duration::from_millis(100);
        for ms in [0, 10, 20, 30] {
            reference.push(&[300; SAMPLES], start + Duration::from_millis(ms));
        }
        // Captured long ago but enqueued now: this is not worker queue delay.
        let mut early =
            MicFrame::new_at(&[1234; SAMPLES], start + Duration::from_millis(15)).unwrap();
        assert!(!early.expired());
        let result = worker.process(&runtime, &mut early, config);
        assert_eq!(result.reference_gap_ms, Some(5));
        assert_eq!(reference.queue.lock().unwrap().len(), 2);
        let mut later =
            MicFrame::new_at(&[1234; SAMPLES], start + Duration::from_millis(30)).unwrap();
        let result = worker.process(&runtime, &mut later, config);
        assert!(result.aec_active);
        assert_eq!(result.reference_gap_ms, Some(0));
        assert!(reference.queue.lock().unwrap().is_empty());
        let disabled = VoiceProcessingConfig {
            echo_cancellation: false,
            ..config
        };
        let mut next =
            MicFrame::new_at(&[1234; SAMPLES], start + Duration::from_millis(40)).unwrap();
        let result = worker.process(&runtime, &mut next, disabled);
        assert!(!result.aec_active && !result.render_reference);
        assert!(result.ns_active && result.agc_active);
        assert_eq!(result.reference_gap_ms, None);
    }

    #[test]
    fn freshly_enqueued_but_old_native_capture_is_not_treated_as_fresh() {
        let stale =
            MicFrame::new_at(&[0; SAMPLES], Instant::now() - Duration::from_millis(150)).unwrap();
        assert!(stale.expired());
        let fresh =
            MicFrame::new_at(&[0; SAMPLES], Instant::now() - Duration::from_millis(30)).unwrap();
        assert!(!fresh.expired());
    }

    #[test]
    fn capture_drop_reasons_are_separate_and_reset_for_new_generation() {
        let runtime = VoiceRuntime::default();
        runtime.capture_dropped(CaptureDropReason::QueueFull);
        runtime.capture_dropped(CaptureDropReason::Stale);
        runtime.capture_dropped(CaptureDropReason::Stale);
        runtime.capture_dropped(CaptureDropReason::InvalidPcm);
        runtime.capture_dropped(CaptureDropReason::NativeSendFailed);
        let summary = runtime
            .publish(
                1,
                7,
                VoiceProcessingConfig::default(),
                VoiceProcessingResult::default(),
            )
            .summary();
        assert_eq!(summary.capture_dropped, 5);
        assert_eq!(summary.capture_queue_full, 1);
        assert_eq!(summary.capture_stale, 2);
        assert_eq!(summary.capture_invalid_pcm, 1);
        assert_eq!(summary.capture_native_send_failed, 1);
        runtime.reset_capture_drops();
        let summary = runtime
            .publish(
                1,
                8,
                VoiceProcessingConfig::default(),
                VoiceProcessingResult::default(),
            )
            .summary();
        assert_eq!(summary.capture_dropped, 0);
        assert_eq!(
            summary.capture_queue_full
                + summary.capture_stale
                + summary.capture_invalid_pcm
                + summary.capture_native_send_failed,
            0
        );
    }

    #[test]
    fn automatic_gain_does_not_stack_with_saved_manual_gain() {
        let settings = VoiceProcessingSettings {
            input_gain_percent: 40,
            ..Default::default()
        };
        assert_eq!(voice_config(settings).input_gain_percent, 100);
        assert_eq!(
            voice_config(VoiceProcessingSettings {
                automatic_gain: false,
                ..settings
            })
            .input_gain_percent,
            40
        );
    }

    #[test]
    fn telemetry_never_crosses_mic_or_room_generation() {
        let rt = VoiceRuntime::default();
        let sample = rt.publish(
            1,
            7,
            VoiceProcessingConfig::default(),
            VoiceProcessingResult::default(),
        );
        assert!(!sample.summary().aec_active);
        assert!(rt.latest(1, 7).is_some());
        assert!(rt.latest(2, 7).is_none());
        assert!(rt.latest(1, 8).is_none());
        rt.replace_reference(Some(Arc::new(RenderReference::default())));
        assert!(rt.latest(1, 7).is_none());
    }
}
