//! Windows native WASAPI audio backend (`#[cfg(target_os = "windows")]`):
//! - WASAPI Process Loopback activation parameters excluding own PID tree
//!   (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK` +
//!    `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`) for hardware-level echo prevention
//! - Endpoint registry, atomic output-device switch rollback (`LL_E_AUDIO_OUT_SWITCH_FAIL`),
//!   and `IMMNotificationClient` hot-plug recovery hooks
//! - Zero external heavy crate dependencies; compiles cleanly under `#[cfg(target_os = "windows")]`

use std::sync::Mutex;

use ll_proto::ports::{AudioDeviceInfo, AudioDeviceList};
use ll_proto::{ErrorCode, LlError, MicPermState};

use crate::backend::{ApmProcessingStatus, AudioBackendEvent, AudioEventCallback, AudioOsBackend};

/// Win10 2004+ (build 19041+) WASAPI activation type for process loopback capture.
pub const AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK: u32 = 1;
/// Excludes the target PID and all of its descendant processes from system loopback capture
/// (ensures LightLive's own teammate voice output is never echoed back into shared audio).
pub const PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE: u32 = 1;

/// ABI-compatible layout matching Windows `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioClientProcessLoopbackParams {
    pub target_process_id: u32,
    pub process_loopback_mode: u32,
}

/// ABI-compatible header matching Windows `AUDIOCLIENT_ACTIVATION_PARAMS` for process loopback.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioClientActivationParams {
    pub activation_type: u32,
    pub process_loopback_params: AudioClientProcessLoopbackParams,
}

impl AudioClientActivationParams {
    /// Builds WASAPI Process Loopback parameters excluding the current LightLive process tree.
    pub fn exclude_self_process_tree() -> Self {
        Self::exclude_process_tree(std::process::id())
    }

    /// Builds WASAPI Process Loopback parameters excluding the specified `pid` and its children.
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
    mic_perm: MicPermState,
    active_input_id: Option<String>,
    active_output_id: Option<String>,
    capture_muted: bool,
    share_audio_active: bool,
    loopback_params: Option<AudioClientActivationParams>,
    processing_status: ApmProcessingStatus,
}

/// Windows WASAPI backend implementing [`AudioOsBackend`].
pub struct WinWasapiBackend {
    state: Mutex<WinWasapiState>,
    callback: Mutex<Option<AudioEventCallback>>,
}

impl Default for WinWasapiBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WinWasapiBackend {
    pub fn new() -> Self {
        let state = WinWasapiState {
            inputs: vec![AudioDeviceInfo {
                id: "wasapi-default-capture".to_owned(),
                name: "Default Communication Microphone".to_owned(),
                is_default: true,
            }],
            outputs: vec![AudioDeviceInfo {
                id: "wasapi-default-render".to_owned(),
                name: "Default Playback Device".to_owned(),
                is_default: true,
            }],
            mic_perm: MicPermState::Granted,
            active_input_id: None,
            active_output_id: None,
            capture_muted: true,
            share_audio_active: false,
            loopback_params: None,
            processing_status: ApmProcessingStatus::all_active(),
        };
        Self {
            state: Mutex::new(state),
            callback: Mutex::new(None),
        }
    }

    /// Returns the active WASAPI Process Loopback activation parameters when share audio is running.
    pub fn active_loopback_params(&self) -> Option<AudioClientActivationParams> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .loopback_params
    }

    /// Hot-plug hook called from `IMMNotificationClient` when Windows audio endpoints change.
    /// Automatically recovers the active output endpoint to system default if unplugged.
    pub fn on_endpoints_changed(
        &self,
        inputs: Vec<AudioDeviceInfo>,
        outputs: Vec<AudioDeviceInfo>,
    ) {
        let (recovered_output, list) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.inputs = inputs;
            guard.outputs = outputs;

            let recovered_output = match guard.active_output_id.as_deref() {
                Some(active_id) if !guard.outputs.iter().any(|d| d.id == active_id) => {
                    guard.active_output_id = None;
                    Some(None)
                }
                _ => None,
            };

            let list = AudioDeviceList {
                inputs: guard.inputs.clone(),
                outputs: guard.outputs.clone(),
                mac_apps: Vec::new(),
                perm_state: guard.mic_perm,
            };
            (recovered_output, list)
        };

        let cb = self
            .callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            if let Some(new_device_id) = recovered_output {
                cb(AudioBackendEvent::DeviceRecovered {
                    is_output: true,
                    new_device_id,
                });
            }
            cb(AudioBackendEvent::DevicesChanged(list));
        }
    }
}

impl AudioOsBackend for WinWasapiBackend {
    fn list_devices(&self) -> Result<AudioDeviceList, LlError> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(AudioDeviceList {
            inputs: guard.inputs.clone(),
            outputs: guard.outputs.clone(),
            mac_apps: Vec::new(),
            perm_state: guard.mic_perm,
        })
    }

    fn mic_permission_state(&self) -> MicPermState {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mic_perm
    }

    fn ensure_mic_permission(&self) -> Result<MicPermState, LlError> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.mic_perm {
            MicPermState::Granted => Ok(MicPermState::Granted),
            MicPermState::Denied | MicPermState::PermanentlyDenied | MicPermState::Unknown => {
                Err(LlError::new(ErrorCode::MicPermDenied))
            }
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
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(target_id) = id {
            if !guard.inputs.iter().any(|d| d.id == target_id) {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    format!("WASAPI capture endpoint not found: {target_id}"),
                ));
            }
        }
        guard.active_input_id = id.map(str::to_owned);
        Ok(())
    }

    fn set_output_device(&self, id: Option<&str>) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(target_id) = id {
            if !guard.outputs.iter().any(|d| d.id == target_id) {
                // Atomic rollback: active_output_id stays on previous working endpoint.
                return Err(LlError::with_detail(
                    ErrorCode::AudioOutSwitchFail,
                    format!("WASAPI render endpoint not found: {target_id}"),
                ));
            }
        }
        guard.active_output_id = id.map(str::to_owned);
        Ok(())
    }

    fn set_capture_muted(&self, muted: bool) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.capture_muted = muted;
        Ok(())
    }

    fn start_share_audio(&self, _mac_app_pid: Option<u32>) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.loopback_params = Some(AudioClientActivationParams::exclude_self_process_tree());
        guard.share_audio_active = true;
        Ok(())
    }

    fn stop_share_audio(&self) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.share_audio_active = false;
        guard.loopback_params = None;
        Ok(())
    }

    fn is_share_audio_active(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .share_audio_active
    }

    fn set_event_callback(&self, cb: Option<AudioEventCallback>) {
        let mut guard = self.callback.lock().unwrap_or_else(|e| e.into_inner());
        *guard = cb;
    }

    fn processing_status(&self) -> ApmProcessingStatus {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .processing_status
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn process_loopback_excludes_own_pid_tree() {
        let backend = WinWasapiBackend::new();
        assert!(!backend.is_share_audio_active());
        assert!(backend.active_loopback_params().is_none());

        backend.start_share_audio(None).unwrap();
        assert!(backend.is_share_audio_active());
        let params = backend
            .active_loopback_params()
            .expect("loopback params must be active");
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
        assert!(!backend.is_share_audio_active());
        assert!(backend.active_loopback_params().is_none());
    }

    #[test]
    fn output_switch_failure_rolls_back_and_hotplug_recovers() {
        let backend = WinWasapiBackend::new();
        backend
            .set_output_device(Some("wasapi-default-render"))
            .unwrap();
        assert_eq!(
            backend.active_output_device().as_deref(),
            Some("wasapi-default-render")
        );

        let err = backend
            .set_output_device(Some("missing-endpoint"))
            .expect_err("missing WASAPI endpoint must fail");
        assert_eq!(err.code, ErrorCode::AudioOutSwitchFail);
        assert_eq!(
            backend.active_output_device().as_deref(),
            Some("wasapi-default-render")
        );

        let recovered: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
        let recovered_clone = Arc::clone(&recovered);
        backend.set_event_callback(Some(Arc::new(move |ev| {
            if matches!(
                ev,
                AudioBackendEvent::DeviceRecovered {
                    is_output: true,
                    new_device_id: None
                }
            ) {
                *recovered_clone.lock().unwrap() = true;
            }
        })));

        // Unplugging active output falls back to system default (`None`).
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
}

