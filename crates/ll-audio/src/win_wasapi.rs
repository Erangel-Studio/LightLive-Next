//! Native Windows audio backend: process loopback excluding the app's own PID
//! tree, device topology recovery, and privacy-consent-aware microphone state.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
};

use ll_proto::ports::{AudioDeviceInfo, AudioDeviceList};
use ll_proto::{ErrorCode, LlError, MicPermState};

use crate::backend::{ApmProcessingStatus, AudioBackendEvent, AudioEventCallback, AudioOsBackend};
use crate::win_loopback::{PcmCallback, WinLoopbackCapture};

/// Windows build 20348+ process loopback capture activation type.
pub const AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK: u32 = 1;
/// Exclude the app's own rendering process tree; never fall back to ordinary loopback.
pub const PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE: u32 = 1;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioClientProcessLoopbackParams {
    pub target_process_id: u32,
    pub process_loopback_mode: u32,
}
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioClientActivationParams {
    pub activation_type: u32,
    pub process_loopback_params: AudioClientProcessLoopbackParams,
}
impl AudioClientActivationParams {
    pub fn exclude_self_process_tree() -> Self {
        Self::exclude_process_tree(std::process::id())
    }
    pub const fn exclude_process_tree(pid: u32) -> Self {
        Self {
            activation_type: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            process_loopback_params: AudioClientProcessLoopbackParams {
                target_process_id: pid,
                process_loopback_mode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        }
    }
}

#[derive(Debug)]
struct WinWasapiState {
    inputs: Vec<AudioDeviceInfo>,
    outputs: Vec<AudioDeviceInfo>,
    active_input_id: Option<String>,
    active_output_id: Option<String>,
    capture_muted: bool,
    share_audio_active: bool,
    share_generation: u64,
    loopback_params: Option<AudioClientActivationParams>,
}

const CONSENT: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";
const DESKTOP_CONSENT: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone\NonPackaged";
fn consent_value(root: HKEY, path: &str) -> Option<String> {
    let path: Vec<u16> = path.encode_utf16().chain([0]).collect();
    let value: Vec<u16> = "Value".encode_utf16().chain([0]).collect();
    let mut buffer = [0u16; 64];
    let mut size = (buffer.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(path.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.0 != 0 {
        return None;
    }
    let end = buffer.iter().position(|&w| w == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..end]))
}
fn permission_from_values(values: [Option<&str>; 3]) -> MicPermState {
    if values
        .iter()
        .flatten()
        .any(|value| value.eq_ignore_ascii_case("Deny"))
    {
        MicPermState::Denied
    } else if values
        .iter()
        .all(|value| value.is_some_and(|s| s.eq_ignore_ascii_case("Allow")))
    {
        MicPermState::Granted
    } else {
        // Registry consent isn't a definitive per-device access check. The
        // live capture-device open is the actual access/capability boundary.
        MicPermState::Unknown
    }
}
fn query_mic_permission() -> MicPermState {
    let machine = consent_value(HKEY_LOCAL_MACHINE, CONSENT);
    let user = consent_value(HKEY_CURRENT_USER, CONSENT);
    let desktop = consent_value(HKEY_CURRENT_USER, DESKTOP_CONSENT);
    permission_from_values([machine.as_deref(), user.as_deref(), desktop.as_deref()])
}

struct DeviceWatcher {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl Drop for DeviceWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            if worker.thread().id() != thread::current().id() {
                let _ = worker.join();
            }
        }
    }
}

fn endpoint_lost(
    previous: &[AudioDeviceInfo],
    current: &[AudioDeviceInfo],
    selected: Option<&str>,
) -> bool {
    selected.is_some_and(|id| {
        let before = previous.iter().find(|device| device.id == id);
        let after = current.iter().find(|device| device.id == id);
        // winmm indices may be reassigned on hot-unplug. Same ID with a
        // different name is considered lost, not silently switched.
        after.is_none() || before.zip(after).is_some_and(|(a, b)| a.name != b.name)
    })
}
fn apply_endpoint_update(
    state: &Mutex<WinWasapiState>,
    callback: &Mutex<Option<AudioEventCallback>>,
    inputs: Vec<AudioDeviceInfo>,
    outputs: Vec<AudioDeviceInfo>,
) {
    let (recovered_input, recovered_output, list) = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.inputs == inputs && guard.outputs == outputs {
            return;
        }
        let recovered_input =
            endpoint_lost(&guard.inputs, &inputs, guard.active_input_id.as_deref());
        let recovered_output =
            endpoint_lost(&guard.outputs, &outputs, guard.active_output_id.as_deref());
        if recovered_input {
            guard.active_input_id = None;
        }
        if recovered_output {
            guard.active_output_id = None;
        }
        guard.inputs = inputs;
        guard.outputs = outputs;
        let list = AudioDeviceList {
            inputs: guard.inputs.clone(),
            outputs: guard.outputs.clone(),
            mac_apps: Vec::new(),
            perm_state: query_mic_permission(),
        };
        (recovered_input, recovered_output, list)
    };
    let cb = callback.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(cb) = cb {
        if recovered_input {
            cb(AudioBackendEvent::DeviceRecovered {
                is_output: false,
                new_device_id: None,
            });
        }
        if recovered_output {
            cb(AudioBackendEvent::DeviceRecovered {
                is_output: true,
                new_device_id: None,
            });
        }
        cb(AudioBackendEvent::DevicesChanged(list));
    }
}

pub struct WinWasapiBackend {
    state: Arc<Mutex<WinWasapiState>>,
    callback: Arc<Mutex<Option<AudioEventCallback>>>,
    watcher: Mutex<Option<DeviceWatcher>>,
    share_control: Mutex<()>,
    share_capture: Mutex<Option<WinLoopbackCapture>>,
    share_pcm_callback: Mutex<Option<PcmCallback>>,
}

impl Default for WinWasapiBackend {
    fn default() -> Self {
        Self::new()
    }
}
impl WinWasapiBackend {
    pub fn new() -> Self {
        let state = WinWasapiState {
            inputs: crate::win_io::enumerate_winmm_inputs(),
            outputs: crate::win_io::enumerate_winmm_outputs(),
            active_input_id: None,
            active_output_id: None,
            capture_muted: true,
            share_audio_active: false,
            share_generation: 0,
            loopback_params: None,
        };
        Self {
            state: Arc::new(Mutex::new(state)),
            callback: Arc::new(Mutex::new(None)),
            watcher: Mutex::new(None),
            share_control: Mutex::new(()),
            share_capture: Mutex::new(None),
            share_pcm_callback: Mutex::new(None),
        }
    }

    pub fn active_loopback_params(&self) -> Option<AudioClientActivationParams> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .loopback_params
    }

    pub fn set_share_pcm_callback(&self, cb: Option<PcmCallback>) {
        *self
            .share_pcm_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = cb;
    }

    /// Endpoint topology event, also used by the bounded native polling worker.
    pub fn on_endpoints_changed(
        &self,
        inputs: Vec<AudioDeviceInfo>,
        outputs: Vec<AudioDeviceInfo>,
    ) {
        apply_endpoint_update(&self.state, &self.callback, inputs, outputs);
    }

    fn ensure_watcher(&self) {
        let mut watcher = self.watcher.lock().unwrap_or_else(|e| e.into_inner());
        if watcher.is_some() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let state = self.state.clone();
        let callback = self.callback.clone();
        if let Ok(worker) = thread::Builder::new()
            .name("ll-win-audio-devices".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::Acquire) {
                    thread::park_timeout(Duration::from_secs(1));
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    apply_endpoint_update(
                        &state,
                        &callback,
                        crate::win_io::enumerate_winmm_inputs(),
                        crate::win_io::enumerate_winmm_outputs(),
                    );
                }
            })
        {
            *watcher = Some(DeviceWatcher {
                stop,
                worker: Some(worker),
            });
        }
    }
}

impl AudioOsBackend for WinWasapiBackend {
    fn list_devices(&self) -> Result<AudioDeviceList, LlError> {
        Ok(AudioDeviceList {
            inputs: crate::win_io::enumerate_winmm_inputs(),
            outputs: crate::win_io::enumerate_winmm_outputs(),
            mac_apps: Vec::new(),
            perm_state: query_mic_permission(),
        })
    }

    fn mic_permission_state(&self) -> MicPermState {
        query_mic_permission()
    }

    fn ensure_mic_permission(&self) -> Result<MicPermState, LlError> {
        match self.mic_permission_state() {
            MicPermState::Denied | MicPermState::PermanentlyDenied => {
                Err(LlError::new(ErrorCode::MicPermDenied))
            }
            // For a Win32 desktop app the live capture-device open may be the
            // only authoritative check. Unknown is not fabricated as Granted.
            state => Ok(state),
        }
    }

    fn active_input_device(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_input_id
            .clone()
    }
    fn active_output_device(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_output_id
            .clone()
    }

    fn set_input_device(&self, id: Option<&str>) -> Result<(), LlError> {
        if let Some(target) = id {
            if !crate::win_io::enumerate_winmm_inputs()
                .iter()
                .any(|d| d.id == target)
            {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "WASAPI capture endpoint not found",
                ));
            }
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_input_id = id.map(str::to_owned);
        Ok(())
    }
    fn set_output_device(&self, id: Option<&str>) -> Result<(), LlError> {
        if let Some(target) = id {
            if !crate::win_io::enumerate_winmm_outputs()
                .iter()
                .any(|d| d.id == target)
            {
                return Err(LlError::with_detail(
                    ErrorCode::AudioOutSwitchFail,
                    "WASAPI render endpoint not found",
                ));
            }
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_output_id = id.map(str::to_owned);
        Ok(())
    }
    fn set_capture_muted(&self, muted: bool) -> Result<(), LlError> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capture_muted = muted;
        Ok(())
    }
    fn start_share_audio(&self, _mac_app_pid: Option<u32>) -> Result<(), LlError> {
        let _control = self.share_control.lock().unwrap_or_else(|e| e.into_inner());
        let generation = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .share_generation
            .checked_add(1)
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let sink = self
            .share_pcm_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                LlError::with_detail(
                    ErrorCode::InvalidState,
                    "Share audio transport is not connected",
                )
            })?;
        let state = self.state.clone();
        let frame_callback: PcmCallback = Arc::new(move |pcm| {
            let active = {
                let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.share_audio_active && guard.share_generation == generation
            };
            if active {
                sink(pcm);
            }
        });
        let state = self.state.clone();
        let callback = self.callback.clone();
        let ended = Arc::new(AtomicBool::new(false));
        let ended_clone = ended.clone();
        let on_stopped = Arc::new(move || {
            ended_clone.store(true, Ordering::Release);
            let lost = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.share_generation == generation && guard.share_audio_active {
                    guard.share_audio_active = false;
                    guard.loopback_params = None;
                    true
                } else {
                    false
                }
            };
            if lost {
                let cb = callback.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(cb) = cb {
                    cb(AudioBackendEvent::ShareSourceLost {
                        pid: None,
                        error: LlError::new(ErrorCode::AudioShareSourceLost),
                    });
                }
            }
        });
        let candidate = WinLoopbackCapture::start(frame_callback, on_stopped)
            .map_err(|detail| LlError::with_detail(ErrorCode::AudioShareSourceLost, detail))?;
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if ended.load(Ordering::Acquire) {
                return Err(LlError::new(ErrorCode::AudioShareSourceLost));
            }
            guard.share_generation = generation;
            guard.loopback_params = Some(AudioClientActivationParams::exclude_self_process_tree());
            guard.share_audio_active = true;
        }
        *self.share_capture.lock().unwrap_or_else(|e| e.into_inner()) = Some(candidate);
        Ok(())
    }
    fn stop_share_audio(&self) -> Result<(), LlError> {
        let _control = self.share_control.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.share_audio_active = false;
            guard.loopback_params = None;
        }
        self.share_capture
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        Ok(())
    }
    fn is_share_audio_active(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .share_audio_active
    }
    fn set_event_callback(&self, cb: Option<AudioEventCallback>) {
        let has_callback = cb.is_some();
        *self.callback.lock().unwrap_or_else(|e| e.into_inner()) = cb;
        if has_callback {
            self.ensure_watcher();
        } else {
            // Drop outside mutex so a callback already in flight cannot deadlock.
            let watcher = self
                .watcher
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            drop(watcher);
        }
    }
    fn processing_status(&self) -> ApmProcessingStatus {
        ApmProcessingStatus {
            aec_active: false,
            ns_active: false,
            agc_active: false,
            processing_degraded: vec!["External audio processing not verified".to_owned()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn process_loopback_excludes_own_pid_tree_and_needs_transport() {
        let backend = WinWasapiBackend::new();
        assert_eq!(
            backend.start_share_audio(None).unwrap_err().code,
            ErrorCode::InvalidState
        );
        assert!(!backend.is_share_audio_active());
        let params = AudioClientActivationParams::exclude_self_process_tree();
        assert_eq!(
            params.activation_type,
            AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK
        );
        assert_eq!(
            params.process_loopback_params.target_process_id,
            std::process::id()
        );
        assert_eq!(
            params.process_loopback_params.process_loopback_mode,
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
        );
        backend.stop_share_audio().unwrap();
        assert!(backend.active_loopback_params().is_none());
    }
    #[test]
    fn permissions_fail_closed_on_deny_and_do_not_fake_grant() {
        assert_eq!(
            permission_from_values([Some("Deny"), Some("Allow"), None]),
            MicPermState::Denied
        );
        assert_eq!(
            permission_from_values([Some("Allow"), Some("Allow"), None]),
            MicPermState::Unknown
        );
        assert_eq!(
            permission_from_values([Some("Allow"); 3]),
            MicPermState::Granted
        );
        assert_eq!(permission_from_values([None; 3]), MicPermState::Unknown);
    }
    #[test]
    fn output_switch_failure_rolls_back_and_hotplug_recovers() {
        let backend = WinWasapiBackend::new();
        backend
            .set_output_device(Some("wasapi-default-render"))
            .unwrap();
        let err = backend
            .set_output_device(Some("missing-endpoint"))
            .expect_err("missing device");
        assert_eq!(err.code, ErrorCode::AudioOutSwitchFail);
        assert_eq!(
            backend.active_output_device().as_deref(),
            Some("wasapi-default-render")
        );

        let recovered = Arc::new(Mutex::new(false));
        let recovered_clone = recovered.clone();
        // Install callback directly: unit test controls topology events, no
        // asynchronous native polling worker should interfere with the fixture.
        *backend.callback.lock().unwrap() = Some(Arc::new(move |event| {
            if matches!(
                event,
                AudioBackendEvent::DeviceRecovered {
                    is_output: true,
                    new_device_id: None
                }
            ) {
                *recovered_clone.lock().unwrap() = true;
            }
        }));
        backend.on_endpoints_changed(
            vec![],
            vec![AudioDeviceInfo {
                id: "wasapi-speakers-2".to_owned(),
                name: "USB Speakers".to_owned(),
                is_default: true,
            }],
        );
        assert_eq!(backend.active_output_device(), None);
        assert!(*recovered.lock().unwrap());
    }
    #[test]
    fn winmm_index_reuse_is_detected_as_endpoint_loss() {
        let before = [AudioDeviceInfo {
            id: "winmm-in-0".into(),
            name: "Selected mic".into(),
            is_default: false,
        }];
        let after = [AudioDeviceInfo {
            id: "winmm-in-0".into(),
            name: "Different mic".into(),
            is_default: false,
        }];
        assert!(endpoint_lost(&before, &after, Some("winmm-in-0")));
        assert!(!endpoint_lost(&before, &before, Some("winmm-in-0")));
    }
}
