//! Explicit microphone APM for native 48 kHz mono capture. The WebRTC source's
//! zero-buffer sink path receives PCM directly; its `AudioSourceOptions` alone
//! do not establish an acoustic echo reference. One worker owns one processor
//! and feeds the actual mixed render stream before capture. The application is
//! responsible for room/producer generation fencing and microphone consent.

use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use webrtc_sys::apm::MonoVoiceApm;

#[cfg(test)]
const SAMPLE_RATE: i32 = 48_000;
pub const VOICE_FRAME_SAMPLES: usize = 480;
// The public libwebrtc APM interface expects a delay in [0, 500] ms.
const MAX_STREAM_DELAY_MS: u32 = 500;
// A single missing 10ms reference should not make healthy telemetry flicker;
// stale references must not be reported as live forever, either.
const MAX_REFERENCE_AGE: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VoiceProcessingConfig {
    pub echo_cancellation: bool,
    pub noise_suppression: bool,
    pub automatic_gain: bool,
    /// User microphone gain, independent of the shared-application-audio gain.
    /// The processing core bounds it to 0..=200 percent.
    pub input_gain_percent: u16,
}

impl Default for VoiceProcessingConfig {
    fn default() -> Self {
        Self {
            echo_cancellation: true,
            noise_suppression: true,
            automatic_gain: true,
            input_gain_percent: 100,
        }
    }
}

/// Statistics for one capture frame, not unverified configuration intent. AEC
/// is only reported active after a successful recent render and capture call.
/// `delay_known` independently reports whether an externally measured delay
/// was accepted; AEC3 may estimate delay internally. "Active" is not proof of acoustic
/// effectiveness in the current room; that requires an actual quality test.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceProcessingResult {
    pub processed: bool,
    pub aec_active: bool,
    pub ns_active: bool,
    pub agc_active: bool,
    pub raw_rms: f32,
    pub processed_rms: f32,
    pub processing_us: u64,
    /// Number of samples hitting PCM range before or after processing.
    pub clipped_samples: u16,
    pub render_reference: bool,
    pub delay_known: bool,
    /// Age of the last successful render reference in the capture clock domain.
    #[serde(default)]
    pub reference_gap_ms: Option<u64>,
    /// Cumulative reference frames discarded by the runtime (if any).
    #[serde(default)]
    pub reference_dropped: u64,
    /// Cumulative processor resets during this microphone generation.
    #[serde(default)]
    pub processor_resets: u64,
    /// WebRTC internal estimates, not the network RTT or an acoustic lab test.
    #[serde(default)]
    pub estimated_erle_db: Option<f64>,
    #[serde(default)]
    pub estimated_echo_delay_ms: Option<u32>,
    #[serde(default)]
    pub estimated_erl_db: Option<f64>,
    /// Actual host-clock capture age at DSP entry (not only queue age).
    #[serde(default)]
    pub capture_frame_age_ms: Option<u64>,
}

pub struct VoiceProcessor {
    config: VoiceProcessingConfig,
    apm: Option<MonoVoiceApm>,
    last_render_at: Option<Instant>,
    last_non_silent_render_at: Option<Instant>,
    echo_stats: EchoMetrics,
    echo_stats_frames: u8,
}

#[derive(Default, Clone, Copy)]
struct EchoMetrics {
    erle_db: Option<f64>,
    delay_ms: Option<u32>,
    erl_db: Option<f64>,
}

impl EchoMetrics {
    fn from_native(stats: webrtc_sys::apm::ffi::EchoStatistics) -> Self {
        Self {
            erle_db: stats
                .return_loss_enhancement_db
                .is_finite()
                .then_some(stats.return_loss_enhancement_db),
            delay_ms: u32::try_from(stats.delay_ms).ok(),
            erl_db: stats
                .return_loss_db
                .is_finite()
                .then_some(stats.return_loss_db),
        }
    }
}

impl VoiceProcessor {
    pub fn new(mut config: VoiceProcessingConfig) -> Self {
        config.input_gain_percent = config.input_gain_percent.min(200);
        let apm = (config.echo_cancellation || config.noise_suppression || config.automatic_gain)
            .then(|| {
                MonoVoiceApm::new(
                    config.echo_cancellation,
                    config.automatic_gain,
                    config.noise_suppression,
                )
            });
        Self {
            config,
            apm,
            last_render_at: None,
            last_non_silent_render_at: None,
            echo_stats: EchoMetrics::default(),
            echo_stats_frames: 0,
        }
    }

    pub fn config(&self) -> VoiceProcessingConfig {
        self.config
    }

    /// The gain is post-DSP, so changing only the user gain must not reset
    /// the learned acoustic path or the other APM filters.
    pub fn set_input_gain_percent(&mut self, percent: u16) {
        self.config.input_gain_percent = percent.min(200);
    }

    /// Processes a copy, never modifies samples destined for the speakers.
    /// Call once per render quantum, including real output silence, and reset
    /// the processor on device/room changes or discontinuities.
    pub fn process_render(&mut self, pcm: &[i16]) -> bool {
        self.process_render_at(pcm, Instant::now())
    }

    /// The timestamp describes this actual render frame, not the later DSP call.
    pub fn process_render_at(&mut self, pcm: &[i16], rendered_at: Instant) -> bool {
        let Ok(frame) = <&[i16; VOICE_FRAME_SAMPLES]>::try_from(pcm) else {
            self.last_render_at = None;
            return false;
        };
        if !self.config.echo_cancellation {
            self.last_render_at = None;
            return true;
        }
        let mut reference = *frame;
        let success = self
            .apm
            .as_mut()
            .is_some_and(|apm| apm.process_render(&mut reference));
        self.last_render_at = success.then_some(rendered_at);
        if success && frame.iter().any(|sample| sample.unsigned_abs() >= 100) {
            self.last_non_silent_render_at = Some(rendered_at);
        }
        success
    }

    /// Fill a *known missing* reverse-stream slot with a DSP bookkeeping
    /// quantum. It is not a recorded render frame, and may not advance
    /// real-reference freshness or non-silent render statistics.
    pub fn process_missing_render_quantum(&mut self) -> bool {
        if !self.config.echo_cancellation {
            return false;
        }
        let mut unknown = [0; VOICE_FRAME_SAMPLES];
        self.apm
            .as_mut()
            .is_some_and(|apm| apm.process_render(&mut unknown))
    }

    /// Applies user gain and the configured DSP. A malformed frame is not
    /// submitted to the underlying (length-asserting) API. On a DSP error the
    /// caller's original PCM is preserved, unless the user has set gain to 0,
    /// in which case output is hard silence. The caller must retain its own
    /// consent/mute generation gate and may explicitly degrade/drop on error.
    pub fn process_capture(
        &mut self,
        pcm: &mut [i16],
        delay_ms: Option<u32>,
    ) -> VoiceProcessingResult {
        self.process_capture_at(pcm, delay_ms, Instant::now())
    }

    /// Used for captured PCM delivered in batches; reference freshness is based
    /// on the audio timeline rather than the worker's scheduling time.
    pub fn process_capture_at(
        &mut self,
        pcm: &mut [i16],
        delay_ms: Option<u32>,
        captured_at: Instant,
    ) -> VoiceProcessingResult {
        let Ok(frame) = <&mut [i16; VOICE_FRAME_SAMPLES]>::try_from(pcm) else {
            return VoiceProcessingResult::default();
        };
        let start = Instant::now();
        let raw_rms = rms(frame);
        let reference_age = self
            .last_render_at
            .and_then(|at| captured_at.checked_duration_since(at));
        let render_reference = reference_age.is_some_and(|age| age <= MAX_REFERENCE_AGE);
        let valid_delay = delay_ms.filter(|delay| *delay <= MAX_STREAM_DELAY_MS);
        let mut clipping = frame.map(|sample| sample == i16::MIN || sample == i16::MAX);
        let mut processed = *frame;

        // Feed AEC3 the unmodified microphone signal. In particular, applying
        // a manual boost before AEC can clip an otherwise linear speaker echo
        // into distortion the acoustic filter cannot model. Apply the user's
        // outgoing mic gain after echo/noise cancellation instead.

        let mut delay_known = false;
        let success = match self.apm.as_mut() {
            Some(apm) => {
                if self.config.echo_cancellation {
                    // The internal delay estimator still runs when no physical
                    // capture/playout measurement is available. Never invent
                    // a 0ms device delay or substitute network RTT.
                    if let Some(delay) = valid_delay {
                        delay_known = apm.set_stream_delay_ms(delay as i32);
                    }
                }
                apm.process_capture(&mut processed)
            }
            None => true,
        };
        // APM statistics have their own one-second aggregation window. Sample
        // once per second of successful capture with real non-silent render
        // activity; don't make silence, missing references, or stale samples
        // look like proof that cancellation is effective.
        let echo_active = success
            && self.config.echo_cancellation
            && render_reference
            && self
                .last_non_silent_render_at
                .and_then(|at| captured_at.checked_duration_since(at))
                .is_some_and(|age| age <= Duration::from_secs(1));
        if echo_active {
            self.echo_stats_frames += 1;
            if self.echo_stats_frames >= 100 {
                self.echo_stats_frames = 0;
                if let Some(apm) = self.apm.as_mut() {
                    self.echo_stats = EchoMetrics::from_native(apm.echo_statistics());
                }
            }
        } else {
            self.echo_stats = EchoMetrics::default();
            self.echo_stats_frames = 0;
        }
        if self.config.input_gain_percent == 0 {
            // APM still learns the real acoustic path, but its tails must not
            // generate outgoing audio after the user sets gain to zero.
            frame.fill(0);
        } else if success {
            for ((output, sample), clipped) in
                frame.iter_mut().zip(processed).zip(clipping.iter_mut())
            {
                let scaled = i32::from(sample) * i32::from(self.config.input_gain_percent) / 100;
                *clipped |= sample == i16::MIN
                    || sample == i16::MAX
                    || scaled <= i32::from(i16::MIN)
                    || scaled >= i32::from(i16::MAX);
                *output = scaled.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            }
        }
        let clipped_samples = clipping.iter().filter(|clipped| **clipped).count() as u16;
        VoiceProcessingResult {
            processed: success,
            aec_active: success && self.config.echo_cancellation && render_reference,
            ns_active: success && self.config.noise_suppression,
            agc_active: success && self.config.automatic_gain,
            raw_rms,
            processed_rms: rms(frame),
            processing_us: start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
            clipped_samples,
            render_reference,
            delay_known,
            reference_gap_ms: reference_age
                .map(|age| age.as_millis().min(u128::from(u64::MAX)) as u64),
            estimated_erle_db: self.echo_stats.erle_db,
            estimated_echo_delay_ms: self.echo_stats.delay_ms,
            estimated_erl_db: self.echo_stats.erl_db,
            ..Default::default()
        }
    }
}

fn rms(frame: &[i16]) -> f32 {
    (frame
        .iter()
        .map(|&sample| (f64::from(sample) / 32768.0).powi(2))
        .sum::<f64>()
        / frame.len() as f64)
        .sqrt() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(aec: bool, ns: bool, agc: bool, gain: u16) -> VoiceProcessingConfig {
        VoiceProcessingConfig {
            echo_cancellation: aec,
            noise_suppression: ns,
            automatic_gain: agc,
            input_gain_percent: gain,
        }
    }

    // Fixed seed and low-pass shaped excitation produce reproducible broadband
    // speech-like energy; no microphone, audio file, or OS device interaction.
    fn excitation(seed: &mut u32, prev: &mut f32, amp: f32) -> i16 {
        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let white = ((*seed >> 16) as f32 / 32768.0) - 1.0;
        *prev = 0.65 * *prev + 0.35 * white;
        (*prev * amp).round() as i16
    }

    fn energy(samples: &[i16]) -> f64 {
        samples
            .iter()
            .map(|&sample| f64::from(sample).powi(2))
            .sum()
    }

    fn attenuation_db(before: f64, after: f64) -> f64 {
        10.0 * (before / after.max(1.0)).log10()
    }

    #[test]
    fn legacy_defaults_and_bounded_pcm_gain_without_dsp() {
        let defaults: VoiceProcessingConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults, VoiceProcessingConfig::default());
        let mut processor = VoiceProcessor::new(config(false, false, false, 500));
        assert_eq!(processor.config().input_gain_percent, 200);
        let mut pcm = [20_000_i16; VOICE_FRAME_SAMPLES];
        let metrics = processor.process_capture(&mut pcm, None);
        assert!(metrics.processed);
        assert!(!metrics.aec_active && !metrics.ns_active && !metrics.agc_active);
        assert_eq!(metrics.clipped_samples, 480);
        assert_eq!(pcm, [i16::MAX; VOICE_FRAME_SAMPLES]);
        assert!((metrics.raw_rms - 20_000.0 / 32768.0).abs() < 1e-5);
        assert!(metrics.processed_rms > 0.999);
    }

    #[test]
    fn malformed_capture_and_render_are_rejected_without_panics_or_mutation() {
        let mut processor = VoiceProcessor::new(VoiceProcessingConfig::default());
        let mut short = [12_i16; 479];
        assert!(!processor.process_capture(&mut short, Some(40)).processed);
        assert!(!processor.process_render(&short));
        assert_eq!(short, [12; 479]);
        assert!(!processor.process_render(&[]));
        assert!(!processor.process_capture(&mut [], None).processed);
    }

    #[test]
    fn active_flags_report_observed_calls_and_known_reference_delay() {
        let mut processor = VoiceProcessor::new(VoiceProcessingConfig::default());
        let mut pcm = [0; VOICE_FRAME_SAMPLES];
        assert!(processor.process_render(&pcm));
        let unknown = processor.process_capture(&mut pcm, None);
        assert!(unknown.processed && unknown.ns_active && unknown.agc_active);
        assert!(unknown.render_reference);
        assert!(!unknown.delay_known && unknown.aec_active);
        assert!(processor.process_render(&pcm));
        let measured = processor.process_capture(&mut pcm, Some(40));
        assert!(measured.processed && measured.render_reference && measured.delay_known);
        assert!(measured.aec_active);
        assert!(!processor.process_render(&[]));
        let missing = processor.process_capture(&mut pcm, Some(999));
        assert!(!missing.render_reference && !missing.delay_known && !missing.aec_active);
        let mut zero_gain = VoiceProcessor::new(config(true, true, true, 0));
        let mut input = [22_000; VOICE_FRAME_SAMPLES];
        assert!(zero_gain.process_render(&input));
        zero_gain.process_capture(&mut input, Some(40));
        assert_eq!(input, [0; VOICE_FRAME_SAMPLES]);
    }

    fn measure_aec(delay_ms: Option<u32>) -> (f64, f64, f64, u128, u128) {
        // 40ms speaker-to-mic FIR echo, then independent near-end excitation.
        let mut apm = VoiceProcessor::new(config(true, false, false, 100));
        let mut near_only = VoiceProcessor::new(config(true, false, false, 100));
        let mut far_seed = 0x1234_abcd;
        let mut far_prev = 0.0;
        let mut near_phase = 0.0_f32;
        let mut history = vec![0_i16; VOICE_FRAME_SAMPLES * 5];
        let mut echo_raw = 0.0;
        let mut echo_processed = 0.0;
        let mut near_raw = 0.0;
        let mut double_output = 0.0;
        let mut near_signal = Vec::new();
        let mut output_signal = Vec::new();
        let mut times = Vec::new();
        let frames = 800;
        for frame_idx in 0..frames {
            history.rotate_left(VOICE_FRAME_SAMPLES);
            let mut reference = [0; VOICE_FRAME_SAMPLES];
            for sample in &mut reference {
                *sample = excitation(&mut far_seed, &mut far_prev, 15_000.0);
            }
            history[VOICE_FRAME_SAMPLES * 4..].copy_from_slice(&reference);
            let t0 = Instant::now();
            assert!(apm.process_render(&reference));
            let render_elapsed = t0.elapsed();
            let double_talk = frame_idx >= 600;
            let mut near = [0; VOICE_FRAME_SAMPLES];
            let mut mic = [0; VOICE_FRAME_SAMPLES];
            for i in 0..VOICE_FRAME_SAMPLES {
                if double_talk {
                    // Independent voiced formant-like signal with syllabic
                    // modulation and drifting pitch, not just another noise.
                    let t = (frame_idx * VOICE_FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                    let hz = 170.0 + 25.0 * (t * 7.1).sin();
                    near_phase += 2.0 * std::f32::consts::PI * hz / SAMPLE_RATE as f32;
                    let envelope = 0.25 + 0.75 * (t * 5.3).sin().powi(2);
                    near[i] = (envelope
                        * (near_phase.sin() * 6000.0
                            + (2.0 * near_phase).sin() * 3000.0
                            + (4.0 * near_phase).sin() * 2300.0
                            + (7.0 * near_phase).sin() * 1000.0))
                        as i16;
                }
                // Acoustic tail 1ms after the main path, both comfortably in
                // int16 range; independent near-end signal only in last 2s.
                let tail = if i >= 48 { history[i - 48] } else { 0 };
                mic[i] = ((f32::from(history[i]) * 0.65) + f32::from(tail) * 0.15).round() as i16
                    + near[i];
            }
            let raw = energy(&mic);
            let capture_start = Instant::now();
            let result = apm.process_capture(&mut mic, delay_ms);
            assert!(result.processed && result.aec_active);
            times.push((render_elapsed + capture_start.elapsed()).as_micros());
            if (400..600).contains(&frame_idx) {
                echo_raw += raw;
                echo_processed += energy(&mic);
            }
            let raw_near = energy(&near);
            // Counterfactual APM capture with the same near signal but silent
            // render removes common high-pass/block phase response from the
            // comparison. This distinguishes near-end loss from the ordinary
            // APM signal-path transform (not necessarily bit-perfect PCM).
            assert!(near_only.process_render(&[0; VOICE_FRAME_SAMPLES]));
            assert!(near_only.process_capture(&mut near, delay_ms).processed);
            if frame_idx >= 650 {
                near_raw += raw_near;
                double_output += energy(&mic);
                near_signal.extend_from_slice(&near);
                output_signal.extend_from_slice(&mic);
            }
        }
        times.sort_unstable();
        let p95 = times[times.len() * 95 / 100];
        let p99 = times[times.len() * 99 / 100];
        let erle = attenuation_db(echo_raw, echo_processed);
        let near_output_db = attenuation_db(double_output, near_raw);
        // Find the best coherent projection onto the known independent near
        // signal after the same phase-altering DSP in a silent far-end path.
        // Residual far echo can add energy but cannot pass this check as near
        // speech.
        let near_correlation = (0..=VOICE_FRAME_SAMPLES)
            .map(|lag| {
                let (dot, near_sum, out_sum) = near_signal[..near_signal.len() - lag]
                    .iter()
                    .zip(&output_signal[lag..])
                    .step_by(8)
                    .fold(
                        (0.0, 0.0, 0.0),
                        |(dot, near_sum, out_sum), (&near, &out)| {
                            let (near, out) = (f64::from(near), f64::from(out));
                            (
                                dot + near * out,
                                near_sum + near * near,
                                out_sum + out * out,
                            )
                        },
                    );
                dot / (near_sum * out_sum).sqrt().max(1.0)
            })
            .fold(0.0_f64, f64::max);
        (erle, near_output_db, near_correlation, p95, p99)
    }

    #[test]
    fn deterministic_aec_echo_reduction_and_double_talk() {
        for delay in [Some(40), None] {
            let (erle, near_output_db, near_correlation, p95, p99) = measure_aec(delay);
            eprintln!("AEC synthetic delay={delay:?} raw→processed ERLE={erle:.2}dB, double-talk output/near={near_output_db:.2}dB, near-only DSP correlation={near_correlation:.3}, render+capture p95={p95}us p99={p99}us");
            assert!(
                erle >= 15.0,
                "AEC must substantially reduce settled far-end echo: {erle:.2} dB"
            );
            assert!(
                near_output_db > -3.0 && near_correlation >= 0.7,
                "independent near-end voiced signal must be preserved: {near_output_db:.2} dB, correlation={near_correlation:.3}"
            );
        }
    }

    #[test]
    fn loud_linear_echo_is_cancelled_before_manual_microphone_boost() {
        // Use the same loud, unclipped echo path in two independent AEC3
        // instances. A manual 200% boost must alter the cancelled output, not
        // introduce clipping before acoustic path estimation.
        let mut normal = VoiceProcessor::new(config(true, false, false, 100));
        let mut boosted = VoiceProcessor::new(config(true, false, false, 200));
        let mut seed = 0x7d39_29a1u32;
        let mut history = [[0_i16; VOICE_FRAME_SAMPLES]; 4];
        let mut normal_energy = 0.0;
        let mut boosted_energy = 0.0;
        let mut raw_energy = 0.0;
        let mut pre_gain_would_clip = 0;
        for step in 0..800 {
            let mut reference = [0; VOICE_FRAME_SAMPLES];
            for sample in &mut reference {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *sample = ((seed >> 16) as i32 - 32768) as i16;
            }
            // 40ms linear echo at high volume, no ADC clipping.
            let raw =
                history[step % history.len()].map(|sample| (i32::from(sample) * 3 / 4) as i16);
            history[step % history.len()] = reference;
            let mut a = raw;
            let mut b = raw;
            assert!(normal.process_render(&reference));
            assert!(boosted.process_render(&reference));
            assert!(normal.process_capture(&mut a, Some(40)).processed);
            assert!(boosted.process_capture(&mut b, Some(40)).processed);
            if step >= 500 {
                pre_gain_would_clip += raw.iter().filter(|s| s.unsigned_abs() > 16384).count();
                raw_energy += energy(&raw);
                normal_energy += energy(&a);
                boosted_energy += energy(&b);
                // The two DSP paths receive identical raw PCM and the boost
                // is applied only afterward, including saturating output.
                assert!(a.iter().zip(b).all(|(&sample, boosted)| {
                    (i32::from(boosted)
                        - (i32::from(sample) * 2).clamp(i32::from(i16::MIN), i32::from(i16::MAX)))
                    .abs()
                        <= 2
                }));
            }
        }
        assert!(
            pre_gain_would_clip > 10_000,
            "fixture must exercise pre-AEC clipping"
        );
        assert!(attenuation_db(raw_energy, normal_energy) > 15.0);
        assert!(attenuation_db(raw_energy, boosted_energy) > 8.0);
    }

    #[test]
    fn native_echo_statistics_are_optional_and_expire_without_render() {
        let mut processor = VoiceProcessor::new(config(true, false, false, 100));
        let start = Instant::now();
        let mut seed = 0x9843_72fau32;
        let mut prev = 0.0;
        let mut history = [[0_i16; VOICE_FRAME_SAMPLES]; 4];
        let mut measured = VoiceProcessingResult::default();
        for step in 0..800 {
            let at = start + Duration::from_millis(step as u64 * 10);
            let mut reference = [0; VOICE_FRAME_SAMPLES];
            for sample in &mut reference {
                *sample = excitation(&mut seed, &mut prev, 15_000.0);
            }
            let mut mic = history[step % 4].map(|s| s / 2);
            history[step % 4] = reference;
            assert!(processor.process_render_at(&reference, at));
            measured = processor.process_capture_at(&mut mic, Some(40), at);
            if step < 99 {
                assert!(measured.estimated_erle_db.is_none());
            }
        }
        let erle = measured
            .estimated_erle_db
            .expect("AEC reports actual native ERLE");
        assert!(erle.is_finite());
        assert!(measured.estimated_echo_delay_ms.is_some());
        assert!(measured.estimated_erl_db.is_some_and(f64::is_finite));
        eprintln!(
            "WebRTC internal ERLE={erle:.2}dB delay={:?}ms ERL={:?}dB",
            measured.estimated_echo_delay_ms, measured.estimated_erl_db
        );
        let mut silent = [0; VOICE_FRAME_SAMPLES];
        let stale =
            processor.process_capture_at(&mut silent, None, start + Duration::from_secs(10));
        assert!(stale.estimated_erle_db.is_none());
        assert!(stale.estimated_echo_delay_ms.is_none());
        assert!(stale.estimated_erl_db.is_none());
    }

    #[test]
    fn deterministic_noise_suppression_reduces_stationary_noise() {
        let mut apm = VoiceProcessor::new(config(false, true, false, 100));
        let mut seed = 0x8765_4321;
        let mut prev = 0.0;
        let mut before = 0.0;
        let mut after = 0.0;
        for n in 0..500 {
            let mut pcm = [0; VOICE_FRAME_SAMPLES];
            for sample in &mut pcm {
                *sample = excitation(&mut seed, &mut prev, 1600.0);
            }
            let raw = energy(&pcm);
            let result = apm.process_capture(&mut pcm, None);
            assert!(result.processed && result.ns_active);
            if n >= 400 {
                before += raw;
                after += energy(&pcm);
            }
        }
        let reduction = attenuation_db(before, after);
        eprintln!("NS synthetic stationary noise reduction={reduction:.2}dB");
        assert!(
            reduction >= 3.0,
            "NS must reduce learned stationary noise: {reduction:.2} dB"
        );
    }

    #[test]
    fn agc_dsp_accepts_low_level_signal_without_saturation() {
        let mut apm = VoiceProcessor::new(config(false, false, true, 100));
        let mut before = 0.0;
        let mut after = 0.0;
        let mut phase = 0.0_f32;
        for frame_idx in 0..1500 {
            let mut pcm = [0; VOICE_FRAME_SAMPLES];
            for (i, sample) in pcm.iter_mut().enumerate() {
                let t = (frame_idx * VOICE_FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                let hz = 170.0 + 25.0 * (t * 7.1).sin();
                phase += 2.0 * std::f32::consts::PI * hz / SAMPLE_RATE as f32;
                let envelope = 0.25 + 0.75 * (t * 5.3).sin().powi(2);
                *sample = (envelope
                    * (phase.sin() * 600.0
                        + (2.0 * phase).sin() * 300.0
                        + (4.0 * phase).sin() * 230.0
                        + (7.0 * phase).sin() * 100.0)) as i16;
            }
            let raw = energy(&pcm);
            let result = apm.process_capture(&mut pcm, None);
            assert!(result.processed && result.agc_active);
            assert_eq!(result.clipped_samples, 0);
            if frame_idx >= 1300 {
                before += raw;
                after += energy(&pcm);
            }
        }
        let gain_db = attenuation_db(after, before);
        eprintln!("AGC synthetic low-level voiced signal settled gain={gain_db:.2}dB");
        // Voice-adaptive gain relies on an internal speech detector; a tonal
        // fixture is not human speech. Prove valid continuous output and no
        // saturation, report observed gain without a false speech claim.
        assert!(after > 0.0);
    }

    #[test]
    fn all_three_processors_run_in_one_realtime_budget() {
        let mut apm = VoiceProcessor::new(VoiceProcessingConfig::default());
        let (mut seed, mut previous) = (0x1234_abcd, 0.0);
        let mut times = Vec::new();
        for _ in 0..500 {
            let mut reference = [0; VOICE_FRAME_SAMPLES];
            let mut pcm = [0; VOICE_FRAME_SAMPLES];
            for (far, near) in reference.iter_mut().zip(pcm.iter_mut()) {
                *far = excitation(&mut seed, &mut previous, 6000.0);
                *near = *far / 2 + excitation(&mut seed, &mut previous, 900.0);
            }
            let start = Instant::now();
            assert!(apm.process_render(&reference));
            let result = apm.process_capture(&mut pcm, None);
            times.push(start.elapsed().as_micros());
            assert!(result.processed && result.aec_active && result.ns_active && result.agc_active);
            assert_eq!(result.clipped_samples, 0);
        }
        times.sort_unstable();
        eprintln!("All 3A synthetic render+capture timing p95={}us p99={}us (not a device latency measurement)", times[times.len()*95/100], times[times.len()*99/100]);
    }
}
