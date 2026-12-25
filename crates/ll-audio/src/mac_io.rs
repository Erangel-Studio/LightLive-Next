//! Native macOS microphone, speaker, permission and per-application share audio.
//! Objective-C isolates framework callback ABIs. Callback tokens never point to
//! Rust data, so late OS callbacks after unregister/drop are harmless.
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use ll_proto::ports::MacAppAudioSource;
use ll_proto::MicPermState;

pub type PcmCallback = Arc<dyn Fn(&[i16]) + Send + Sync>;
pub type EndCallback = Arc<dyn Fn() + Send + Sync>;

type RawPcm = extern "C" fn(usize, *const i16, usize);
type RawEnd = extern "C" fn(usize);
type RawApp = extern "C" fn(usize, u32, *const c_char);

extern "C" {
    fn ll_mac_mic_permission() -> c_int;
    fn ll_mac_request_mic_permission() -> c_int;
    fn ll_mac_mic_start(
        device: u32,
        token: usize,
        cb: RawPcm,
        error: *mut c_char,
        cap: usize,
    ) -> *mut c_void;
    fn ll_mac_mic_stop(handle: *mut c_void);
    fn ll_mac_spk_start(device: u32, error: *mut c_char, cap: usize) -> *mut c_void;
    fn ll_mac_spk_push(handle: *mut c_void, samples: *const i16, count: usize);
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

struct CallbackPair {
    pcm: PcmCallback,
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
    fn register(pcm: PcmCallback, end: Option<EndCallback>) -> Result<Self, String> {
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
    if let Some(cb) = cb {
        // SAFETY: bridge supplies exactly 480 initialized samples until callback returns.
        let pcm = unsafe { std::slice::from_raw_parts(samples, count) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(pcm)));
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

pub struct MacMicCapture {
    handle: NonNull<c_void>,
    token: Option<CallbackToken>,
}
// SAFETY: AVAudioEngine handle is exclusively owned; callbacks resolve opaque
// tokens under registry, never dereference Rust objects via this handle.
unsafe impl Send for MacMicCapture {}
impl MacMicCapture {
    pub fn start(device_id: Option<&str>, on_frame: PcmCallback) -> Result<Self, String> {
        if mic_permission_state() != MicPermState::Granted {
            return Err("Microphone permission not granted".to_owned());
        }
        let device = crate::mac_audio::resolve_coreaudio_device(device_id, true)?;
        let token = CallbackToken::register(on_frame, None)?;
        let mut err = [0; 512];
        let raw = unsafe { ll_mac_mic_start(device, token.0, on_pcm, err.as_mut_ptr(), err.len()) };
        let handle = NonNull::new(raw).ok_or_else(|| error_text(&err))?;
        Ok(Self {
            handle,
            token: Some(token),
        })
    }
}
impl Drop for MacMicCapture {
    fn drop(&mut self) {
        self.token.take();
        unsafe { ll_mac_mic_stop(self.handle.as_ptr()) };
    }
}

pub struct MacSpeakerPlayback {
    handle: NonNull<c_void>,
}
// SAFETY: native engine handle is exclusively owned by clocked playout worker.
unsafe impl Send for MacSpeakerPlayback {}
impl MacSpeakerPlayback {
    pub fn start(device_id: Option<&str>) -> Result<Self, String> {
        let device = crate::mac_audio::resolve_coreaudio_device(device_id, false)?;
        let mut err = [0; 512];
        let raw = unsafe { ll_mac_spk_start(device, err.as_mut_ptr(), err.len()) };
        Ok(Self {
            handle: NonNull::new(raw).ok_or_else(|| error_text(&err))?,
        })
    }
    pub fn play_pcm(&self, pcm: &[i16]) {
        if pcm.len() == crate::MONO_SAMPLES_10MS {
            unsafe { ll_mac_spk_push(self.handle.as_ptr(), pcm.as_ptr(), pcm.len()) };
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
        let token = CallbackToken::register(on_frame, Some(on_stopped))?;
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
            Arc::new(move |pcm| {
                assert_eq!(pcm, &[123; 480]);
                count.fetch_add(1, Ordering::Relaxed);
            }),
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
