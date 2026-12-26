//! Bounded, clocked mono PCM mixer for RTP streams. A packet's arrival is not
//! itself a playback tick: one frame per source is combined every 10 ms.
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{soft_clip, MONO_SAMPLES_10MS};

const FRAME: usize = MONO_SAMPLES_10MS;
const MAX_PENDING_FRAMES: usize = 6;
const MAX_PENDING_SAMPLES: usize = MAX_PENDING_FRAMES * FRAME;
// Target roughly one extra quantum as a drift/jitter reserve. WebRTC already
// provides packet jitter buffering; do not add a second long pre-roll.
const RESERVE_DEADBAND: usize = 24;
const RESERVE_SAMPLES: usize = FRAME + RESERVE_DEADBAND;
// Correct at most 4 source samples per 480 output samples (0.83%). This
// avoids whole-frame repetition/discard for ordinary independent clocks.
const MAX_DRIFT_CORRECTION: usize = 4;
const STABLE_TICKS: usize = 2;
const MAX_SOURCES: usize = 8; // 3-person room: voice plus independent share tracks.
const IDLE_TICKS: usize = 100;
type Frame = [i16; FRAME];

#[cfg(any(target_os = "macos", target_os = "windows", test))]
pub(crate) type RenderReferenceCallback = Box<dyn FnMut(&[i16], Instant) + Send + 'static>;

/// Deliver only complete 10 ms render frames from a native playback worker.
/// The callback must be nonblocking; panics never unwind into the audio path.
#[cfg(any(target_os = "macos", target_os = "windows", test))]
pub(crate) fn dispatch_render_reference(
    callback: &mut RenderReferenceCallback,
    pcm: &[i16],
    at: Instant,
) {
    if pcm.len() != FRAME {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(pcm, at)));
}

#[derive(Default)]
struct Source {
    samples: VecDeque<i16>,
    idle_ticks: usize,
    consecutive_ticks: usize,
}

/// Aggregate local PCM mixer counters, independent of network RTP loss.
/// Counters are cumulative for one output mixer lifetime; no PCM is exposed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PcmPlayoutStats {
    /// Transitions from active audio to starvation, not idle room ticks.
    pub underrun_events: u64,
    pub overflow_samples: u64,
    pub clock_discarded_samples: u64,
    pub stretched_samples: u64,
    pub compressed_samples: u64,
    pub skipped_clock_ticks: u64,
    pub queued_samples: usize,
}

/// A 48 kHz mono mixer that yields a single 480-sample frame per tick.
/// Each source has at most 60 ms of backlog; stale samples are evicted rather
/// than introducing indefinitely increasing latency.
#[derive(Default)]
pub struct PcmPlayoutMixer {
    sources: BTreeMap<String, Source>,
    stats: PcmPlayoutStats,
}

impl PcmPlayoutMixer {
    pub fn push(&mut self, source_id: &str, samples: &[i16]) -> bool {
        // Receive callbacks are fixed-rate frames. Reject malformed or oversized input,
        // rather than duplicating/misaligning a source or allocating unbounded memory.
        if samples.len() != FRAME || source_id.is_empty() || source_id.len() > 256 {
            return false;
        }
        if !self.sources.contains_key(source_id) && self.sources.len() >= MAX_SOURCES {
            return false;
        }
        let source = self.sources.entry(source_id.to_owned()).or_default();
        source.idle_ticks = 0;
        let overflow = (source.samples.len() + samples.len()).saturating_sub(MAX_PENDING_SAMPLES);
        source.samples.drain(..overflow);
        self.stats.overflow_samples = self.stats.overflow_samples.saturating_add(overflow as u64);
        source.samples.extend(samples.iter().copied());
        true
    }

    pub fn clear_source(&mut self, source_id: &str) {
        self.sources.remove(source_id);
    }

    pub fn stats(&self) -> PcmPlayoutStats {
        PcmPlayoutStats {
            queued_samples: self
                .sources
                .values()
                .map(|source| source.samples.len())
                .sum(),
            ..self.stats
        }
    }

    // Missed software-clock deadlines are not replayed. Keep a single ready
    // quantum plus the normal drift reserve, dropping only excess stale data.
    fn skip_clock_ticks(&mut self, ticks: u64) {
        self.stats.skipped_clock_ticks = self.stats.skipped_clock_ticks.saturating_add(ticks);
        for source in self.sources.values_mut() {
            let discard = source.samples.len().saturating_sub(FRAME + RESERVE_SAMPLES);
            source.samples.drain(..discard);
            self.stats.clock_discarded_samples = self
                .stats
                .clock_discarded_samples
                .saturating_add(discard as u64);
        }
    }

    pub fn tick(&mut self) -> Frame {
        let mut mixed = [0.0f32; FRAME];
        let stats = &mut self.stats;
        self.sources.retain(|_, source| {
            let available = source.samples.len();
            // The first complete frame is never delayed. Once a stream is
            // flowing, gently steer its sample occupancy toward a 10 ms
            // reserve and absorb small clock drift without losing 10 ms chunks.
            let consume = if source.consecutive_ticks >= STABLE_TICKS {
                if available < FRAME + RESERVE_SAMPLES - RESERVE_DEADBAND {
                    FRAME - MAX_DRIFT_CORRECTION
                } else if available > FRAME + RESERVE_SAMPLES + RESERVE_DEADBAND {
                    FRAME + MAX_DRIFT_CORRECTION
                } else {
                    FRAME
                }
            } else {
                FRAME
            };
            if available >= consume {
                let mut samples = [0i16; FRAME + MAX_DRIFT_CORRECTION];
                for (slot, sample) in samples.iter_mut().zip(source.samples.drain(..consume)) {
                    *slot = sample;
                }
                // Linear interpolation across this short quantum. Identity at
                // nominal rate; no discontinuous sample drop or repetition.
                for (i, acc) in mixed.iter_mut().enumerate() {
                    let pos = i * (consume - 1);
                    let index = pos / (FRAME - 1);
                    let frac = (pos % (FRAME - 1)) as f32 / (FRAME - 1) as f32;
                    let first = f32::from(samples[index]);
                    let second = f32::from(samples[(index + 1).min(consume - 1)]);
                    *acc += (first + (second - first) * frac) / 32768.0;
                }
                stats.stretched_samples = stats
                    .stretched_samples
                    .saturating_add(FRAME.saturating_sub(consume) as u64);
                stats.compressed_samples = stats
                    .compressed_samples
                    .saturating_add(consume.saturating_sub(FRAME) as u64);
                source.consecutive_ticks = source.consecutive_ticks.saturating_add(1);
                source.idle_ticks = 0;
            } else {
                // A genuinely starved source contributes what remains, then
                // fades out over at most 16 samples; never replay remote voice.
                if source.consecutive_ticks > 0 {
                    stats.underrun_events = stats.underrun_events.saturating_add(1);
                }
                let fade = available.min(16);
                for (i, (acc, sample)) in mixed.iter_mut().zip(source.samples.drain(..)).enumerate()
                {
                    let gain = if i >= available.saturating_sub(fade) && fade > 0 {
                        (available - i - 1) as f32 / fade as f32
                    } else {
                        1.0
                    };
                    *acc += f32::from(sample) / 32768.0 * gain;
                }
                source.consecutive_ticks = 0;
                source.idle_ticks += 1;
            }
            source.idle_ticks < IDLE_TICKS
        });
        mixed.map(|v| (soft_clip(v) * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
    }
}

/// Preserve the original 10 ms phase after a delayed callback: the next
/// deadline is the first grid point in the future, not 'now + period'.
fn advance_deadline(deadline: Instant, now: Instant, period: Duration) -> (Instant, u64) {
    let next = deadline + period;
    let skipped = if next > now {
        0
    } else {
        let elapsed = now.duration_since(next);
        (elapsed.as_nanos() / period.as_nanos() + 1).min(u64::MAX as u128) as u64
    };
    let offset = period.saturating_mul(skipped.min(u64::from(u32::MAX)) as u32);
    let aligned = next + offset;
    // A delayed callback must not be followed by a near-immediate catch-up
    // quantum, even if the next deadline has not yet passed. Skip one more
    // original-phase grid point when it is less than half a period away.
    if aligned.saturating_duration_since(now) < period / 2 {
        (aligned + period, skipped.saturating_add(1))
    } else {
        (aligned, skipped)
    }
}

/// A dedicated 10 ms playout clock. Never sends a catch-up burst after delay.
pub struct ClockedPcmOutput {
    mixer: Arc<Mutex<PcmPlayoutMixer>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ClockedPcmOutput {
    pub fn start(mut sink: impl FnMut(&[i16]) + Send + 'static) -> Result<Self, String> {
        let mixer = Arc::new(Mutex::new(PcmPlayoutMixer::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_mixer = mixer.clone();
        let thread_stop = stop.clone();
        let worker = thread::Builder::new()
            .name("ll-pcm-playout".into())
            .spawn(move || {
                let period = Duration::from_millis(10);
                let mut next = Instant::now() + period;
                while !thread_stop.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if next > now {
                        thread::sleep(next - now);
                    }
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let mixed = thread_mixer
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .tick();
                    sink(&mixed);
                    let (scheduled, skipped) = advance_deadline(next, Instant::now(), period);
                    next = scheduled;
                    if skipped > 0 {
                        thread_mixer
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .skip_clock_ticks(skipped);
                    }
                }
            })
            .map_err(|e| format!("start playout mixer: {e}"))?;
        Ok(Self {
            mixer,
            stop,
            worker: Some(worker),
        })
    }

    pub fn push(&self, source_id: &str, samples: &[i16]) -> bool {
        self.mixer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(source_id, samples)
    }

    pub fn stats(&self) -> PcmPlayoutStats {
        self.mixer.lock().unwrap_or_else(|e| e.into_inner()).stats()
    }

    pub fn clear_source(&self, source_id: &str) {
        self.mixer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_source(source_id);
    }
}

impl Drop for ClockedPcmOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_peers_play_in_same_quantum_with_no_serial_backlog() {
        let mut mixer = PcmPlayoutMixer::default();
        for _ in 0..50 {
            assert!(mixer.push("a", &[3000; FRAME]));
            assert!(mixer.push("b", &[4000; FRAME]));
            let mixed = mixer.tick();
            assert!(mixed.iter().all(|&s| (s - 7000).abs() <= 2));
            assert_eq!(mixer.tick(), [0; FRAME]);
        }
    }

    #[test]
    fn burst_is_bounded_and_muting_removes_pending_source() {
        let mut mixer = PcmPlayoutMixer::default();
        for i in 1..=16 {
            mixer.push("a", &[i * 1000; FRAME]);
        }
        // Only newest six frames remain; oldest 1..10 are discarded.
        assert!((mixer.tick()[0] - 11000).abs() <= 2);
        mixer.clear_source("a");
        assert_eq!(mixer.tick(), [0; FRAME]);
        assert!(!mixer.push("a", &[1; FRAME * 2]));
    }

    #[test]
    fn two_frame_bursts_do_not_cause_periodic_silence() {
        let mut mixer = PcmPlayoutMixer::default();
        for tick in 0..500 {
            if tick % 2 == 0 {
                mixer.push("voice", &[8000; FRAME]);
                mixer.push("voice", &[8000; FRAME]);
            }
            assert!(mixer
                .tick()
                .iter()
                .all(|&sample| (sample - 8000).abs() <= 2));
            assert!(mixer.stats().queued_samples <= FRAME + RESERVE_SAMPLES);
        }
        assert_eq!(mixer.stats().underrun_events, 0);
        assert_eq!(mixer.stats().overflow_samples, 0);
    }

    #[test]
    fn independent_clocks_absorb_positive_and_negative_drift_without_frame_drops() {
        for ppm in [-1000i64, 1000] {
            let mut mixer = PcmPlayoutMixer::default();
            // The first missing or extra producer quantum occurs after the
            // mixer has accumulated its bounded 10 ms drift reserve.
            let mut phase = 500_000i64;
            for _ in 0..12_000 {
                phase += 1_000_000 + ppm;
                while phase >= 1_000_000 {
                    assert!(mixer.push("voice", &[6000; FRAME]));
                    phase -= 1_000_000;
                }
                let mixed = mixer.tick();
                assert!(mixed.iter().all(|&sample| (sample - 6000).abs() <= 2));
                assert!(mixer.stats().queued_samples <= MAX_PENDING_SAMPLES);
            }
            let stats = mixer.stats();
            assert_eq!(stats.underrun_events, 0, "drift {ppm}");
            assert_eq!(stats.overflow_samples, 0, "drift {ppm}");
            assert!(stats.stretched_samples > 0);
            if ppm > 0 {
                assert!(stats.compressed_samples > 0);
            }
        }
    }

    #[test]
    fn source_starvation_and_overflow_are_distinct_from_network_loss() {
        let mut mixer = PcmPlayoutMixer::default();
        for _ in 0..MAX_PENDING_FRAMES + 2 {
            mixer.push("voice", &[6000; FRAME]);
        }
        assert_eq!(mixer.stats().overflow_samples, (2 * FRAME) as u64);
        for _ in 0..MAX_PENDING_FRAMES + 3 {
            mixer.tick();
        }
        assert_eq!(mixer.stats().underrun_events, 1);
        assert_eq!(mixer.stats().queued_samples, 0);
        assert_eq!(mixer.tick(), [0; FRAME]);
        mixer.clear_source("voice");
        assert_eq!(mixer.stats().underrun_events, 1);
    }

    #[test]
    fn delayed_clock_preserves_phase_and_bounds_backlog_without_catchup_burst() {
        let start = Instant::now();
        let period = Duration::from_millis(10);
        let (next, skipped) = advance_deadline(start, start + Duration::from_millis(4), period);
        assert_eq!(next, start + Duration::from_millis(10));
        assert_eq!(skipped, 0);
        let (next, skipped) = advance_deadline(start, start + Duration::from_millis(5), period);
        assert_eq!(next, start + Duration::from_millis(10));
        assert_eq!(skipped, 0);
        let (next, skipped) = advance_deadline(start, start + Duration::from_millis(9), period);
        assert_eq!(next, start + Duration::from_millis(20));
        assert_eq!(skipped, 1);
        let (next, skipped) = advance_deadline(start, start + Duration::from_millis(36), period);
        assert_eq!(next, start + Duration::from_millis(50));
        assert_eq!(skipped, 4);
        let (next, skipped) = advance_deadline(start, start + Duration::from_millis(34), period);
        assert_eq!(next, start + Duration::from_millis(40));
        assert_eq!(skipped, 3);
        let mut mixer = PcmPlayoutMixer::default();
        for _ in 0..MAX_PENDING_FRAMES {
            mixer.push("voice", &[5000; FRAME]);
        }
        mixer.skip_clock_ticks(skipped);
        let stats = mixer.stats();
        assert_eq!(stats.skipped_clock_ticks, 3);
        assert_eq!(stats.queued_samples, FRAME + RESERVE_SAMPLES);
        assert_eq!(
            stats.clock_discarded_samples as usize,
            MAX_PENDING_SAMPLES - stats.queued_samples
        );
    }

    #[test]
    fn clocked_sink_reference_matches_mixed_pcm_and_rendered_silence() {
        use std::sync::mpsc;
        let (tx, rx) = mpsc::sync_channel::<(Frame, Frame, Instant)>(8);
        let mut captured: Option<(Frame, Instant)> = None;
        // A synthetic device accepts complete mixed frames, just like the
        // platform workers. The reference observer records its accepted PCM.
        let (reference_tx, reference_rx) = mpsc::sync_channel::<(Frame, Instant)>(1);
        let mut reference: RenderReferenceCallback = Box::new(move |pcm, at| {
            let Ok(frame) = Frame::try_from(pcm) else {
                return;
            };
            let _ = reference_tx.try_send((frame, at));
        });
        let mut last_at = Instant::now();
        let output = ClockedPcmOutput::start(move |pcm| {
            let rendered = Frame::try_from(pcm).expect("fixed native frame size");
            // Same boundary used by native playback, not the RTP enqueue path.
            dispatch_render_reference(&mut reference, &rendered, Instant::now());
            if let Ok(value) = reference_rx.try_recv() {
                captured.replace(value);
            }
            if let Some((observed, at)) = captured.take() {
                let _ = tx.try_send((rendered, observed, at));
            }
        })
        .expect("spawn synthetic playout device");
        assert!(output.push("peer", &[9000; FRAME]));
        let mut heard_voice = false;
        let mut heard_silence_after_voice = false;
        for _ in 0..15 {
            let (rendered, observed, at) = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("render callback");
            assert_eq!(rendered, observed);
            assert!(at >= last_at);
            last_at = at;
            if rendered.iter().all(|&s| (s - 9000).abs() <= 2) {
                heard_voice = true;
            }
            if heard_voice && rendered == [0; FRAME] {
                heard_silence_after_voice = true;
                break;
            }
        }
        assert!(heard_voice);
        assert!(heard_silence_after_voice);
        drop(output);
        // Drop joins the worker, so its closure and sender are destroyed;
        // drain any already-published frames, then ensure disconnect.
        while rx.try_recv().is_ok() {}
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn peaks_are_limited_and_idle_sources_are_retired() {
        let mut mixer = PcmPlayoutMixer::default();
        mixer.push("a", &[30000; FRAME]);
        mixer.push("b", &[30000; FRAME]);
        assert!(mixer.tick()[0] > 30000);
        for _ in 0..IDLE_TICKS {
            mixer.tick();
        }
        assert!(mixer.sources.is_empty());
    }
}
