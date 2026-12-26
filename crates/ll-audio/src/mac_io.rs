//! Native macOS microphone, speaker, permission and per-application share audio.
//! Objective-C isolates framework callback ABIs. Callback tokens never point to
//! Rust data, so late OS callbacks after unregister/drop are harmless.
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ll_proto::ports::MacAppAudioSource;
use ll_proto::MicPermState;

pub type PcmCallback = Arc<dyn Fn(&[i16]) + Send + Sync>;
pub type TimedPcmCallback = Arc<dyn Fn(&[i16], Instant) + Send + Sync>;
pub type EndCallback = Arc<dyn Fn() + Send + Sync>;

type RawPcm = extern "C" fn(usize, *const i16, usize);
type RawTimedPcm = extern "C" fn(usize, *const i16, usize, i64);
type RawEnd = extern "C" fn(usize);
type RawApp = extern "C" fn(usize, u32, *const c_char);

extern "C" {
    fn ll_mac_mic_permission() -> c_int;
    fn ll_mac_request_mic_permission() -> c_int;
    fn ll_mac_mic_start(
        device: u32,
        token: usize,
        cb: RawTimedPcm,
        error: *mut c_char,
        cap: usize,
    ) -> *mut c_void;
    fn ll_mac_mic_stop(handle: *mut c_void);
    fn ll_mac_mic_stats(
        handle: *mut c_void,
        callback_count: *mut u64,
        input_frames: *mut u64,
        dropped_frames: *mut u64,
        max_callback_frames: *mut u64,
        sample_rate: *mut f64,
    );
    #[cfg(test)]
    fn ll_mac_mic_ring_self_test() -> c_int;
    fn ll_mac_spk_start(
        device: u32,
        reference_enabled: c_int,
        error: *mut c_char,
        cap: usize,
    ) -> *mut c_void;
    fn ll_mac_spk_push(handle: *mut c_void, samples: *const i16, count: usize);
    fn ll_mac_spk_pop_reference(
        handle: *mut c_void,
        samples: *mut i16,
        count: usize,
        age_ns: *mut i64,
    ) -> c_int;
    fn ll_mac_spk_stats(
        handle: *mut c_void,
        underrun: *mut u64,
        overflow: *mut u64,
        reference_drops: *mut u64,
    );
    fn ll_mac_spk_stop(handle: *mut c_void);
    fn ll_mac_running_apps(token: usize, cb: RawApp);
    fn ll_mac_share_start(
        pid: u32,
        token: usize,
        pcm: RawPcm,
        end: RawEnd,
        error: *mut c_char,
        cap: usize,
    ) -> *mut c_void;
    fn ll_mac_share_stop(handle: *mut c_void);
}

fn map_permission(raw: c_int) -> MicPermState {
    match raw {
        3 => MicPermState::Granted,
        1 => MicPermState::PermanentlyDenied, // Restricted by system policy.
        2 => MicPermState::Denied,
        _ => MicPermState::Unknown,
    }
}

pub fn mic_permission_state() -> MicPermState {
    map_permission(unsafe { ll_mac_mic_permission() })
}

/// Call only on explicit unmute, never during discovery/auto-join.
pub fn request_mic_permission() -> MicPermState {
    map_permission(unsafe { ll_mac_request_mic_permission() })
}

#[derive(Clone)]
enum CallbackPcm {
    Untimed(PcmCallback),
    Timed(TimedPcmCallback),
}
struct CallbackPair {
    pcm: CallbackPcm,
    end: Option<EndCallback>,
}
fn registry() -> &'static Mutex<BTreeMap<usize, CallbackPair>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<usize, CallbackPair>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}
pub(crate) fn next_token(counter: &AtomicUsize) -> Option<usize> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.checked_add(1)?;
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(current),
            Err(actual) => current = actual,
        }
    }
}

struct CallbackToken(usize);
impl CallbackToken {
    fn register(pcm: CallbackPcm, end: Option<EndCallback>) -> Result<Self, String> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let token = next_token(&NEXT).ok_or_else(|| "audio callback token exhausted".to_owned())?;
        registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(token, CallbackPair { pcm, end });
        Ok(Self(token))
    }
}
impl Drop for CallbackToken {
    fn drop(&mut self) {
        registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}
extern "C" fn on_pcm(token: usize, samples: *const i16, count: usize) {
    if samples.is_null() || count != crate::MONO_SAMPLES_10MS {
        return;
    }
    let cb = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&token)
        .map(|p| p.pcm.clone());
    if let Some(CallbackPcm::Untimed(cb)) = cb {
        // SAFETY: bridge supplies exactly 480 initialized samples until callback returns.
        let pcm = unsafe { std::slice::from_raw_parts(samples, count) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(pcm)));
    }
}

// Use a signed host-clock age to map either a completed capture quantum or an
// already-scheduled future render quantum onto Rust's monotonic clock.
fn instant_from_host_age(now: Instant, age_ns: i64) -> Option<Instant> {
    let magnitude = Duration::from_nanos(age_ns.unsigned_abs());
    if age_ns < 0 {
        now.checked_add(magnitude)
    } else {
        now.checked_sub(magnitude)
    }
}

extern "C" fn on_timed_pcm(token: usize, samples: *const i16, count: usize, age_ns: i64) {
    if samples.is_null() || count != crate::MONO_SAMPLES_10MS {
        return;
    }
    let Some(at) = instant_from_host_age(Instant::now(), age_ns) else {
        return;
    };
    let cb = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&token)
        .map(|p| p.pcm.clone());
    if let Some(CallbackPcm::Timed(cb)) = cb {
        // SAFETY: bridge supplies exactly 480 initialized samples until callback returns.
        let pcm = unsafe { std::slice::from_raw_parts(samples, count) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(pcm, at)));
    }
}
extern "C" fn on_end(token: usize) {
    let cb = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&token)
        .and_then(|p| p.end.clone());
    if let Some(cb) = cb {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
    }
}
fn error_text(buf: &[c_char; 512]) -> String {
    // Bridge always uses snprintf; zero-initialized buffer remains NUL-terminated.
    let msg = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy();
    if msg.is_empty() {
        "macOS audio operation failed".to_owned()
    } else {
        msg.into_owned()
    }
}

/// Native device counters, measured in hardware sample frames, not 10ms PCM.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MacCaptureStats {
    pub callback_count: u64,
    pub input_frames: u64,
    pub dropped_frames: u64,
    pub max_callback_frames: u64,
    pub sample_rate: f64,
}

pub struct MacMicCapture {
    handle: NonNull<c_void>,
    token: Option<CallbackToken>,
}
// SAFETY: AVAudioEngine handle is exclusively owned; callbacks resolve opaque
// tokens under registry, never dereference Rust objects via this handle.
unsafe impl Send for MacMicCapture {}
impl MacMicCapture {
    pub fn start(device_id: Option<&str>, on_frame: PcmCallback) -> Result<Self, String> {
        Self::start_with_timestamps(device_id, Arc::new(move |pcm, _| on_frame(pcm)))
    }

    /// The timestamp is the estimated host-clock end of the captured 10-ms
    /// quantum, not the native IO delivery time or a measured acoustic delay.
    pub fn start_with_timestamps(
        device_id: Option<&str>,
        on_frame: TimedPcmCallback,
    ) -> Result<Self, String> {
        if mic_permission_state() != MicPermState::Granted {
            return Err("Microphone permission not granted".to_owned());
        }
        let device = crate::mac_audio::resolve_coreaudio_device(device_id, true)?;
        let token = CallbackToken::register(CallbackPcm::Timed(on_frame), None)?;
        let mut err = [0; 512];
        let raw =
            unsafe { ll_mac_mic_start(device, token.0, on_timed_pcm, err.as_mut_ptr(), err.len()) };
        let handle = NonNull::new(raw).ok_or_else(|| error_text(&err))?;
        Ok(Self {
            handle,
            token: Some(token),
        })
    }

    pub fn stats(&self) -> MacCaptureStats {
        let mut stats = MacCaptureStats::default();
        // SAFETY: immutable handle belongs to this live capture; native
        // counters are atomic and the sample rate is fixed by the input device.
        unsafe {
            ll_mac_mic_stats(
                self.handle.as_ptr(),
                &mut stats.callback_count,
                &mut stats.input_frames,
                &mut stats.dropped_frames,
                &mut stats.max_callback_frames,
                &mut stats.sample_rate,
            )
        };
        stats
    }
}
impl Drop for MacMicCapture {
    fn drop(&mut self) {
        self.token.take();
        unsafe { ll_mac_mic_stop(self.handle.as_ptr()) };
    }
}

/// Local device drop counters (not RTP packet-loss statistics).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MacPlayoutStats {
    pub underrun_samples: u64,
    pub overflow_samples: u64,
    pub reference_drops: u64,
}

pub struct MacSpeakerPlayback {
    handle: NonNull<c_void>,
}
// SAFETY: native engine handle is exclusively owned by clocked playout worker.
unsafe impl Send for MacSpeakerPlayback {}
impl MacSpeakerPlayback {
    pub fn start(device_id: Option<&str>) -> Result<Self, String> {
        Self::start_inner(device_id, false)
    }
    pub(crate) fn start_with_render_reference(device_id: Option<&str>) -> Result<Self, String> {
        Self::start_inner(device_id, true)
    }
    fn start_inner(device_id: Option<&str>, reference_enabled: bool) -> Result<Self, String> {
        let device = crate::mac_audio::resolve_coreaudio_device(device_id, false)?;
        let mut err = [0; 512];
        let raw = unsafe {
            ll_mac_spk_start(
                device,
                c_int::from(reference_enabled),
                err.as_mut_ptr(),
                err.len(),
            )
        };
        Ok(Self {
            handle: NonNull::new(raw).ok_or_else(|| error_text(&err))?,
        })
    }
    pub fn play_pcm(&self, pcm: &[i16]) {
        if pcm.len() == crate::MONO_SAMPLES_10MS {
            unsafe { ll_mac_spk_push(self.handle.as_ptr(), pcm.as_ptr(), pcm.len()) };
        }
    }
    pub fn stats(&self) -> MacPlayoutStats {
        let mut stats = MacPlayoutStats::default();
        unsafe {
            ll_mac_spk_stats(
                self.handle.as_ptr(),
                &mut stats.underrun_samples,
                &mut stats.overflow_samples,
                &mut stats.reference_drops,
            )
        };
        stats
    }

    /// Drain the bounded native source-render ring on the non-RT mixer worker.
    /// The timestamp marks source render, not the physical speaker's sound.
    pub(crate) fn drain_render_reference(
        &self,
        callback: &mut crate::pcm_playout::RenderReferenceCallback,
    ) {
        let mut pcm = [0; crate::MONO_SAMPLES_10MS];
        // Native ring has at most sixteen frames; do not drain forever if a
        // render callback arrives during collection.
        for _ in 0..16 {
            let mut age_ns = 0;
            let ok = unsafe {
                ll_mac_spk_pop_reference(
                    self.handle.as_ptr(),
                    pcm.as_mut_ptr(),
                    pcm.len(),
                    &mut age_ns,
                )
            };
            if ok == 0 {
                break;
            }
            // SAFETY: native function initialized all samples and returns a
            // locally measured age using a monotonic uptime clock.
            let now = Instant::now();
            if let Some(rendered_at) = instant_from_host_age(now, age_ns) {
                crate::pcm_playout::dispatch_render_reference(callback, &pcm, rendered_at);
            }
        }
    }
}
impl Drop for MacSpeakerPlayback {
    fn drop(&mut self) {
        unsafe { ll_mac_spk_stop(self.handle.as_ptr()) };
    }
}

pub struct MacShareCapture {
    handle: NonNull<c_void>,
    token: Option<CallbackToken>,
}
// SAFETY: opaque stream is retained in ObjC until asynchronous stop has completed;
// Rust callback token is dropped first, rejecting all later callbacks.
unsafe impl Send for MacShareCapture {}
impl MacShareCapture {
    pub fn start(pid: u32, on_frame: PcmCallback, on_stopped: EndCallback) -> Result<Self, String> {
        let token = CallbackToken::register(CallbackPcm::Untimed(on_frame), Some(on_stopped))?;
        let mut err = [0; 512];
        let raw = unsafe {
            ll_mac_share_start(pid, token.0, on_pcm, on_end, err.as_mut_ptr(), err.len())
        };
        let handle = NonNull::new(raw).ok_or_else(|| error_text(&err))?;
        Ok(Self {
            handle,
            token: Some(token),
        })
    }
}
impl Drop for MacShareCapture {
    fn drop(&mut self) {
        self.token.take();
        unsafe { ll_mac_share_stop(self.handle.as_ptr()) };
    }
}

pub fn list_running_apps() -> Vec<MacAppAudioSource> {
    extern "C" fn collect(ctx: usize, pid: u32, name: *const c_char) {
        if name.is_null() || ctx == 0 {
            return;
        }
        // SAFETY: ll_mac_running_apps invokes callback synchronously and never
        // retains ctx; name is a NUL-terminated NSString view for this call.
        let result = unsafe { &mut *(ctx as *mut Vec<MacAppAudioSource>) };
        let name = unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned();
        if !name.is_empty() {
            result.push(MacAppAudioSource { pid, name });
        }
    }
    let mut result = Vec::new();
    unsafe {
        ll_mac_running_apps(
            (&mut result as *mut Vec<MacAppAudioSource>) as usize,
            collect,
        )
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn native_sink_ring_bounds_large_callbacks_and_preserves_fifo() {
        // SAFETY: synthetic PCM fixture only; no OS capture/playout is opened.
        assert_eq!(unsafe { ll_mac_mic_ring_self_test() }, 0);
    }

    #[test]
    fn native_permission_status_maps_without_fake_grant() {
        assert_eq!(map_permission(0), MicPermState::Unknown);
        assert_eq!(map_permission(1), MicPermState::PermanentlyDenied);
        assert_eq!(map_permission(2), MicPermState::Denied);
        assert_eq!(map_permission(3), MicPermState::Granted);
        assert_eq!(map_permission(99), MicPermState::Unknown);
    }

    #[test]
    fn callbacks_accept_only_live_token_and_fixed_pcm_frames() {
        let called = Arc::new(AtomicUsize::new(0));
        let count = called.clone();
        let token = CallbackToken::register(
            CallbackPcm::Untimed(Arc::new(move |pcm| {
                assert_eq!(pcm, &[123; 480]);
                count.fetch_add(1, Ordering::Relaxed);
            })),
            None,
        )
        .unwrap();
        let id = token.0;
        let pcm = [123; 480];
        on_pcm(id, pcm.as_ptr(), 479);
        on_pcm(id, pcm.as_ptr(), 480);
        drop(token);
        on_pcm(id, pcm.as_ptr(), 480);
        assert_eq!(called.load(Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
mod host_timestamp_tests {
    use super::*;

    #[test]
    fn signed_host_age_retains_future_render_and_past_capture() {
        let now = Instant::now();
        let quantum = Duration::from_millis(10);
        let first = instant_from_host_age(now, 30_000_000).unwrap();
        let second = instant_from_host_age(now, 20_000_000).unwrap();
        let third = instant_from_host_age(now, 10_000_000).unwrap();
        assert_eq!(second.duration_since(first), quantum);
        assert_eq!(third.duration_since(second), quantum);
        assert_eq!(
            instant_from_host_age(now, -10_000_000)
                .unwrap()
                .duration_since(now),
            quantum
        );
    }
}
