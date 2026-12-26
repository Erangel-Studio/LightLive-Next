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
    frames: VecDeque<Frame>,
    idle_ticks: usize,
}

/// A 48 kHz mono mixer that yields a single 480-sample frame per tick.
/// Each source has at most 60 ms of backlog; stale frames are evicted rather than
/// introducing indefinitely increasing latency.
#[derive(Default)]
pub struct PcmPlayoutMixer {
    sources: BTreeMap<String, Source>,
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
        if source.frames.len() == MAX_PENDING_FRAMES {
            source.frames.pop_front();
        }
        let mut frame = [0; FRAME];
        frame.copy_from_slice(samples);
        source.frames.push_back(frame);
        true
    }

    pub fn clear_source(&mut self, source_id: &str) {
        self.sources.remove(source_id);
    }

    pub fn tick(&mut self) -> Frame {
        let mut mixed = [0.0f32; FRAME];
        self.sources.retain(|_, source| {
            if let Some(frame) = source.frames.pop_front() {
                source.idle_ticks = 0;
                for (acc, sample) in mixed.iter_mut().zip(frame) {
                    *acc += f32::from(sample) / 32768.0;
                }
            } else {
                source.idle_ticks += 1;
            }
            source.idle_ticks < IDLE_TICKS
        });
        mixed.map(|v| (soft_clip(v) * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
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
                    next += period;
                    if next <= Instant::now() {
                        next = Instant::now() + period;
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
