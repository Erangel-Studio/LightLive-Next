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
