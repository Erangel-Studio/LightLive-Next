//! Explicit, local-only microphone meter. No PCM is queued, recorded, or sent
//! to the room. The caller must enforce hard mute/permission before starting.
//!
//! The native capture is owned here, not by the media engine. A cancellable
//! watchdog closes it even when the UI disappears or stops polling. Generations
//! fence late hardware callbacks and old watchdogs across repeated tests.
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ll_proto::{ErrorCode, LlError};
use serde::Serialize;

const MAX_TEST_DURATION: Duration = Duration::from_secs(15);
const FRAME_SAMPLES: usize = ll_audio::MONO_SAMPLES_10MS;
type FrameCallback = Arc<dyn Fn(&[i16]) + Send + Sync>;

#[cfg(any(target_os = "macos", target_os = "windows"))]
type Capture = ll_audio::NativeMicCapture;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
type Capture = ();

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicTestSnapshot {
    pub running: bool,
    pub rms: f32,
    pub peak: f32,
    pub samples: u64,
}

#[derive(Default)]
struct Meter {
    rms: f32,
    peak: f32,
    samples: u64,
}

impl Meter {
    /// A fast-attack/slower-release meter avoids missing brief peaks between UI
    /// polls. A frame's RMS and peak are normalized to [0, 1].
    fn observe(&mut self, pcm: &[i16]) {
        if pcm.len() != FRAME_SAMPLES {
            return;
        }
        let mut squares = 0.0f32;
        let mut peak = 0.0f32;
        for &sample in pcm {
            let x = f32::from(sample) / 32768.0;
            squares += x * x;
            peak = peak.max(x.abs());
        }
        // 10 ms frames; the 0.92 release retains recent activity long enough
        // for typical 5Hz UI polling without indefinitely latching peaks.
        self.rms = (squares / FRAME_SAMPLES as f32).sqrt().max(self.rms * 0.92);
        self.peak = peak.max(self.peak * 0.92);
        self.samples = self.samples.saturating_add(FRAME_SAMPLES as u64);
    }
}

struct Session<C> {
    generation: u64,
    active: bool,
    capture: Option<C>,
    meter: Meter,
}

impl<C> Session<C> {
    fn observe(&mut self, generation: u64, pcm: &[i16]) {
        if self.active && self.generation == generation {
            self.meter.observe(pcm);
        }
    }
}

impl<C> Default for Session<C> {
    fn default() -> Self {
        Self {
            generation: 0,
            active: false,
            capture: None,
            meter: Meter::default(),
        }
    }
}

struct TestCore<C> {
    // Serializes native creation/destruction. Do not hold the meter lock while
    // starting/stopping an OS device, which may call back into this core.
    operation: Mutex<()>,
    session: Mutex<Session<C>>,
    changed: Condvar,
}

impl<C> Default for TestCore<C> {
    fn default() -> Self {
        Self {
            operation: Mutex::new(()),
            session: Mutex::new(Session::default()),
            changed: Condvar::new(),
        }
    }
}

impl<C: Send + 'static> TestCore<C> {
    fn observe(&self, generation: u64, pcm: &[i16]) {
        // A hardware audio callback must not wait on a lock held by UI polling
        // or lifecycle code. Dropping one meter observation is harmless.
        if let Ok(mut session) = self.session.try_lock() {
            session.observe(generation, pcm);
        }
    }

    fn start_with(
        self: &Arc<Self>,
        timeout: Duration,
        start_capture: impl FnOnce(FrameCallback) -> Result<C, LlError>,
    ) -> Result<(), LlError> {
        let _operation = self
            .operation
            .lock()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let generation = {
            let mut session = self
                .session
                .lock()
                .map_err(|_| LlError::new(ErrorCode::Internal))?;
            if session.active {
                // Repeated clicks cannot silently extend the test lifetime.
                return Ok(());
            }
            session.generation = session
                .generation
                .checked_add(1)
                .ok_or_else(|| LlError::new(ErrorCode::Internal))?;
            session.active = true;
            session.meter = Meter::default();
            session.generation
        };
        let deadline = Instant::now() + timeout;
        let weak = Arc::downgrade(self);
        let callback: FrameCallback = Arc::new(move |pcm| {
            if let Some(core) = weak.upgrade() {
                core.observe(generation, pcm);
            }
        });
        let capture = match start_capture(callback) {
            Ok(capture) => capture,
            Err(err) => {
                self.stop_locked(Some(generation));
                self.session.lock().unwrap_or_else(|e| e.into_inner()).meter = Meter::default();
                return Err(err);
            }
        };
        {
            let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
            session.capture = Some(capture);
        }

        let weak = Arc::downgrade(self);
        if std::thread::Builder::new()
            .name("ll-mic-test-expiry".to_owned())
            .spawn(move || {
                if let Some(core) = weak.upgrade() {
                    core.wait_for_expiry(generation, deadline);
                }
            })
            .is_err()
        {
            // No watchdog means no safe test. Close the device synchronously.
            self.stop_locked(Some(generation));
            return Err(LlError::new(ErrorCode::Internal));
        }
        Ok(())
    }

    fn wait_for_expiry(&self, generation: u64, deadline: Instant) {
        let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let (session, _) = self
            .changed
            .wait_timeout_while(
                session,
                deadline.saturating_duration_since(Instant::now()),
                |s| s.active && s.generation == generation,
            )
            .unwrap_or_else(|e| e.into_inner());
        let expired = session.active && session.generation == generation;
        drop(session);
        if expired {
            self.stop_if(Some(generation));
        }
    }

    fn stop_if(&self, expected: Option<u64>) {
        let _operation = self.operation.lock().unwrap_or_else(|e| e.into_inner());
        self.stop_locked(expected);
    }

    /// Call while holding `operation`: invalidate the callback before closing
    /// hardware and never allow a new test to overlap hardware teardown.
    fn stop_locked(&self, expected: Option<u64>) {
        let capture = {
            let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
            if expected.is_some_and(|generation| generation != session.generation) {
                return;
            }
            session.active = false;
            session.meter.rms = 0.0;
            session.meter.peak = 0.0;
            session.capture.take()
        };
        self.changed.notify_all();
        drop(capture);
    }

    fn snapshot(&self) -> MicTestSnapshot {
        let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        MicTestSnapshot {
            running: session.active && session.capture.is_some(),
            rms: if session.capture.is_some() {
                session.meter.rms
            } else {
                0.0
            },
            peak: if session.capture.is_some() {
                session.meter.peak
            } else {
                0.0
            },
            samples: session.meter.samples,
        }
    }
}

#[derive(Default)]
pub struct MicTestState {
    core: Arc<TestCore<Capture>>,
}

impl MicTestState {
    /// The caller must already have validated permission and hard mute while
    /// serializing the room operation. No permission prompt is initiated here.
    pub fn start(&self, device_id: Option<&str>) -> Result<(), LlError> {
        self.core.start_with(MAX_TEST_DURATION, |callback| {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            {
                Capture::start(device_id, callback).map_err(|_| {
                    // Permission may have been revoked after the caller's
                    // first check. Query status without prompting again.
                    #[cfg(target_os = "macos")]
                    if ll_audio::mac_io::mic_permission_state() != ll_proto::MicPermState::Granted {
                        return LlError::new(ErrorCode::MicPermDenied);
                    }
                    LlError::new(ErrorCode::Internal)
                })
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                let _ = (device_id, callback);
                Err(LlError::new(ErrorCode::InvalidState))
            }
        })
    }

    /// Native capture is closed before returning. Call before opening the live
    /// microphone, changing devices, leaving/reconnecting, or shutting down.
    pub fn stop(&self) {
        self.core.stop_if(None);
    }

    pub fn snapshot(&self) -> MicTestSnapshot {
        self.core.snapshot()
    }
}

impl Drop for MicTestState {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Synthetic hardware seam: tracks lifetime without opening a microphone.
    struct FakeCapture(Arc<AtomicUsize>);
    impl Drop for FakeCapture {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn normalizes_meter_and_detects_minimum_i16_clipping() {
        let mut meter = Meter::default();
        meter.observe(&[16384; FRAME_SAMPLES]);
        assert_eq!(meter.rms, 0.5);
        assert_eq!(meter.peak, 0.5);
        meter.observe(&[i16::MIN; FRAME_SAMPLES]);
        assert_eq!(meter.rms, 1.0);
        assert_eq!(meter.peak, 1.0);
        meter.observe(&[0; FRAME_SAMPLES - 1]);
        assert_eq!(meter.samples, (2 * FRAME_SAMPLES) as u64);
        for _ in 0..100 {
            meter.observe(&[0; FRAME_SAMPLES]);
        }
        assert!(meter.rms < 0.001 && meter.peak < 0.001);
    }

    #[test]
    fn repeated_start_does_not_replace_and_late_callbacks_are_rejected() {
        let core = Arc::new(TestCore::<FakeCapture>::default());
        let dropped = Arc::new(AtomicUsize::new(0));
        let mut first = None;
        core.start_with(Duration::from_secs(2), |cb| {
            first = Some(cb);
            Ok(FakeCapture(Arc::clone(&dropped)))
        })
        .unwrap();
        let first = first.unwrap();
        core.start_with(Duration::from_secs(2), |_| panic!("duplicate capture"))
            .unwrap();
        // The hardware callback uses try_lock; allow watchdog startup to
        // finish contending for the meter mutex before checking the first
        // successfully observed frame.
        let until = Instant::now() + Duration::from_secs(1);
        while core.snapshot().samples == 0 && Instant::now() < until {
            first(&[16384; FRAME_SAMPLES]);
            std::thread::yield_now();
        }
        assert_eq!(core.snapshot().samples, FRAME_SAMPLES as u64);
        core.stop_if(None);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(!core.snapshot().running);
        assert_eq!(core.snapshot().peak, 0.0);
        first(&[i16::MIN; FRAME_SAMPLES]);
        assert_eq!(core.snapshot().samples, FRAME_SAMPLES as u64);

        let mut second = None;
        core.start_with(Duration::from_secs(2), |cb| {
            second = Some(cb);
            Ok(FakeCapture(Arc::clone(&dropped)))
        })
        .unwrap();
        first(&[i16::MIN; FRAME_SAMPLES]);
        // Deterministic check at the common callback acceptance seam, with no
        // possible contention to mask a generation-fencing regression.
        core.session
            .lock()
            .unwrap()
            .observe(1, &[i16::MIN; FRAME_SAMPLES]);
        assert_eq!(core.snapshot().samples, 0);
        // A stale timer must not stop the newer test.
        core.stop_if(Some(1));
        assert!(core.snapshot().running);
        let second = second.unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        while core.snapshot().samples == 0 && Instant::now() < until {
            second(&[8192; FRAME_SAMPLES]);
            std::thread::yield_now();
        }
        assert_eq!(core.snapshot().peak, 0.25);
        core.stop_if(None);
        assert_eq!(dropped.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn watchdog_drops_hardware_without_ui_polling() {
        let core = Arc::new(TestCore::<FakeCapture>::default());
        let dropped = Arc::new(AtomicUsize::new(0));
        core.start_with(Duration::from_millis(20), |_| {
            Ok(FakeCapture(Arc::clone(&dropped)))
        })
        .unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while dropped.load(Ordering::SeqCst) == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(!core.snapshot().running);
    }

    #[test]
    fn failed_open_clears_session_and_can_retry() {
        let core = Arc::new(TestCore::<FakeCapture>::default());
        let dropped = Arc::new(AtomicUsize::new(0));
        assert!(core
            .start_with(Duration::from_secs(2), |callback| {
                callback(&[i16::MIN; FRAME_SAMPLES]);
                Err(LlError::new(ErrorCode::MicPermDenied))
            })
            .is_err());
        assert!(!core.snapshot().running);
        assert_eq!(core.snapshot().peak, 0.0);
        assert_eq!(core.snapshot().samples, 0);
        core.start_with(Duration::from_secs(2), |_| {
            Ok(FakeCapture(Arc::clone(&dropped)))
        })
        .unwrap();
        assert!(core.snapshot().running);
        assert_eq!(core.snapshot().samples, 0);
        core.stop_if(None);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}
