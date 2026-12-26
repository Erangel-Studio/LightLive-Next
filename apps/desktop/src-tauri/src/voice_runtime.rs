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
const MAX_MIC_QUEUE_AGE: Duration = Duration::from_millis(80);
const MAX_STATUS_AGE: Duration = Duration::from_millis(500);

type Frame = [i16; SAMPLES];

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
        if queue.len() == MAX_REFERENCE_FRAMES {
            queue.pop_front();
            self.discontinuity.fetch_add(1, Ordering::Relaxed);
        }
        queue.push_back(RenderFrame { pcm: *pcm, at });
    }

    fn take(&self, now: Instant, pending: &mut Vec<RenderFrame>) -> u64 {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut stale = false;
        while queue
            .front()
            .is_some_and(|frame| now.saturating_duration_since(frame.at) > MAX_REFERENCE_AGE)
        {
            queue.pop_front();
            stale = true;
        }
        if stale {
            self.discontinuity.fetch_add(1, Ordering::Relaxed);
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

#[derive(Default)]
pub struct VoiceRuntime {
    reference: Mutex<Option<Arc<RenderReference>>>,
    latest: Mutex<Option<VoiceTelemetry>>,
    capture_dropped: AtomicU64,
}

#[derive(Clone, Copy)]
pub struct VoiceTelemetry {
    pub room_generation: u64,
    pub mic_generation: u64,
    pub at: Instant,
    pub result: VoiceProcessingResult,
    pub requested: VoiceProcessingConfig,
    pub capture_dropped: u64,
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
    }

    pub fn capture_dropped(&self) {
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
    pub pcm: Frame,
}

impl MicFrame {
    pub fn new(pcm: &[i16]) -> Option<Self> {
        let pcm = *<&Frame>::try_from(pcm).ok()?;
        Some(Self {
            at: Instant::now(),
            pcm,
        })
    }

    pub fn expired(&self) -> bool {
        self.at.elapsed() > MAX_MIC_QUEUE_AGE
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
    pending: Vec<RenderFrame>,
    last_render: Option<Instant>,
}

impl VoiceWorker {
    pub fn new(config: VoiceProcessingConfig) -> Self {
        Self {
            processor: VoiceProcessor::new(config),
            config,
            reference: None,
            discontinuity: 0,
            pending: Vec::with_capacity(MAX_REFERENCE_FRAMES),
            last_render: None,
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
        if changed || config != self.config || discontinuity != self.discontinuity {
            self.processor = VoiceProcessor::new(config);
            self.config = config;
            self.reference = reference;
            self.discontinuity = discontinuity;
            self.last_render = None;
        }
        for render in self.pending.drain(..) {
            if self.processor.process_render(&render.pcm) {
                self.last_render = Some(render.at);
            }
        }
        // Local callback time alone cannot establish acoustic/OS I/O delay.
        // Use the AEC3 internal estimator; expose delayKnown=false honestly.
        let mut result = self.processor.process_capture(&mut frame.pcm, None);
        if !self
            .last_render
            .is_some_and(|at| frame.at.saturating_duration_since(at) <= MAX_REFERENCE_AGE)
        {
            result.aec_active = false;
            result.render_reference = false;
        }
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
            pcm: [1234; SAMPLES],
        };
        let result = worker.process(&runtime, &mut first, config);
        assert!(result.aec_active && result.ns_active && result.agc_active);
        assert!(!result.delay_known);
        assert!(result.raw_rms > 0.0);
        runtime.replace_reference(Some(Arc::new(RenderReference::default())));
        let mut after = MicFrame {
            at: Instant::now(),
            pcm: [1234; SAMPLES],
        };
        let result = worker.process(&runtime, &mut after, config);
        assert!(!result.aec_active && !result.render_reference);
        assert!(result.ns_active && result.agc_active);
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
