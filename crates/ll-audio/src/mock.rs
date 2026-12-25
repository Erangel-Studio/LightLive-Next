//! Full deterministic `MockAudioBackend` for testing `AudioPipeline` and `ll-audio`
//! without real audio hardware:
//! - Device hot-plug (add/remove/default change + automatic recovery of unplugged active output)
//! - Output switch failure rollback preserving the previous output device
//! - macOS < 15.2 version limit returning `LL_E_AUDIO_MAC_VER_LIMIT`
//! - Captured macOS app termination emitting `LL_E_AUDIO_SHARE_SOURCE_LOST`

use std::sync::Mutex;

use ll_proto::ports::{AudioDeviceInfo, AudioDeviceList, MacAppAudioSource};
use ll_proto::{ErrorCode, LlError, MicPermState};

use crate::backend::{ApmProcessingStatus, AudioBackendEvent, AudioEventCallback, AudioOsBackend};

/// Minimum macOS version supporting ScreenCaptureKit single-app audio capture.
pub const MIN_MACOS_SCK_AUDIO_VERSION: (u32, u32) = (15, 2);

#[derive(Debug)]
struct MockState {
    inputs: Vec<AudioDeviceInfo>,
    outputs: Vec<AudioDeviceInfo>,
    mac_apps: Vec<MacAppAudioSource>,
    mic_perm: MicPermState,
    perm_on_request: MicPermState,
    active_input: Option<String>,
    active_output: Option<String>,
    capture_muted: bool,
    share_audio_active: bool,
    active_share_app_pid: Option<u32>,
    simulated_macos_version: Option<(u32, u32)>,
    fail_output_switch_for: Option<String>,
    fail_next_output_switch: bool,
    processing_status: ApmProcessingStatus,
    output_switch_attempts: u32,
    share_start_count: u32,
    share_stop_count: u32,
}

/// Deterministic in-memory implementation of [`AudioOsBackend`].
pub struct MockAudioBackend {
    state: Mutex<MockState>,
    callback: Mutex<Option<AudioEventCallback>>,
}

impl Default for MockAudioBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MockAudioBackend {
    /// Creates a mock backend pre-populated with realistic default input/output devices
    /// and two macOS shareable apps.
    pub fn new() -> Self {
        let state = MockState {
            inputs: vec![
                AudioDeviceInfo {
                    id: "mic-builtin".to_owned(),
                    name: "Built-in Microphone".to_owned(),
                    is_default: true,
                },
                AudioDeviceInfo {
                    id: "mic-usb".to_owned(),
                    name: "USB Condenser Mic".to_owned(),
                    is_default: false,
                },
            ],
            outputs: vec![
                AudioDeviceInfo {
                    id: "spk-builtin".to_owned(),
                    name: "Built-in Speakers".to_owned(),
                    is_default: true,
                },
                AudioDeviceInfo {
                    id: "hp-usb".to_owned(),
                    name: "USB Gaming Headset".to_owned(),
                    is_default: false,
                },
            ],
            mac_apps: vec![
                MacAppAudioSource {
                    pid: 1001,
                    name: "Spotify".to_owned(),
                },
                MacAppAudioSource {
                    pid: 2002,
                    name: "Steam Game".to_owned(),
                },
            ],
            mic_perm: MicPermState::Unknown,
            perm_on_request: MicPermState::Granted,
            active_input: None,
            active_output: Some("spk-builtin".to_owned()),
            capture_muted: true,
            share_audio_active: false,
            active_share_app_pid: None,
            simulated_macos_version: None,
            fail_output_switch_for: None,
            fail_next_output_switch: false,
            processing_status: ApmProcessingStatus::all_active(),
            output_switch_attempts: 0,
            share_start_count: 0,
            share_stop_count: 0,
        };
        Self {
            state: Mutex::new(state),
            callback: Mutex::new(None),
        }
    }

    /// Configures current mic permission state and the result of on-demand permission prompt.
    pub fn set_mic_permission(&self, current: MicPermState, on_request: MicPermState) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.mic_perm = current;
        guard.perm_on_request = on_request;
    }

    /// Simulates a specific macOS `(major, minor)` version (`< (15, 2)` rejects share audio
    /// with `LL_E_AUDIO_MAC_VER_LIMIT`). Pass `None` to disable the macOS version check.
    pub fn set_simulated_macos_version(&self, version: Option<(u32, u32)>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.simulated_macos_version = version;
    }

    /// Configures the next `set_output_device` call to fail with `LL_E_AUDIO_OUT_SWITCH_FAIL`.
    pub fn set_fail_next_output_switch(&self, fail: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.fail_next_output_switch = fail;
    }

    /// Configures `set_output_device` to fail specifically when targeting `device_id`.
    pub fn set_fail_output_switch_for(&self, device_id: Option<String>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.fail_output_switch_for = device_id;
    }

    /// Simulates plugging in a new output device and dispatches `DevicesChanged`.
    pub fn simulate_hotplug_add_output(&self, device: AudioDeviceInfo) {
        let list = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if device.is_default {
                for existing in &mut guard.outputs {
                    existing.is_default = false;
                }
            }
            guard.outputs.retain(|d| d.id != device.id);
            guard.outputs.push(device);
            snapshot_devices(&guard)
        };
        self.emit(AudioBackendEvent::DevicesChanged(list));
    }

    /// Simulates plugging in a new input device and dispatches `DevicesChanged`.
    pub fn simulate_hotplug_add_input(&self, device: AudioDeviceInfo) {
        let list = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if device.is_default {
                for existing in &mut guard.inputs {
                    existing.is_default = false;
                }
            }
            guard.inputs.retain(|d| d.id != device.id);
            guard.inputs.push(device);
            snapshot_devices(&guard)
        };
        self.emit(AudioBackendEvent::DevicesChanged(list));
    }

    /// Simulates unplugging an output device. If it was currently active, falls back
    /// to the default output device and emits `DeviceRecovered` + `DevicesChanged`.
    pub fn simulate_hotplug_remove_output(&self, device_id: &str) {
        let (recovered, list) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.outputs.retain(|d| d.id != device_id);
            if !guard.outputs.iter().any(|d| d.is_default) {
                if let Some(first) = guard.outputs.first_mut() {
                    first.is_default = true;
                }
            }
            let recovered = if guard.active_output.as_deref() == Some(device_id) {
                let fallback = guard
                    .outputs
                    .iter()
                    .find(|d| d.is_default)
                    .map(|d| d.id.clone());
                guard.active_output = fallback.clone();
                Some(fallback)
            } else {
                None
            };
            (recovered, snapshot_devices(&guard))
        };

        if let Some(new_device_id) = recovered {
            self.emit(AudioBackendEvent::DeviceRecovered {
                is_output: true,
                new_device_id,
            });
        }
        self.emit(AudioBackendEvent::DevicesChanged(list));
    }

    /// Simulates unplugging an input device. If it was currently active, falls back to default.
    pub fn simulate_hotplug_remove_input(&self, device_id: &str) {
        let (recovered, list) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.inputs.retain(|d| d.id != device_id);
            if !guard.inputs.iter().any(|d| d.is_default) {
                if let Some(first) = guard.inputs.first_mut() {
                    first.is_default = true;
                }
            }
            let recovered = if guard.active_input.as_deref() == Some(device_id) {
                let fallback = guard
                    .inputs
                    .iter()
                    .find(|d| d.is_default)
                    .map(|d| d.id.clone());
                guard.active_input = fallback.clone();
                Some(fallback)
            } else {
                None
            };
            (recovered, snapshot_devices(&guard))
        };

        if let Some(new_device_id) = recovered {
            self.emit(AudioBackendEvent::DeviceRecovered {
                is_output: false,
                new_device_id,
            });
        }
        self.emit(AudioBackendEvent::DevicesChanged(list));
    }

    /// Simulates termination of a captured macOS app: removes it from `mac_apps`,
    /// stops share audio if it was capturing `pid`, and emits `LL_E_AUDIO_SHARE_SOURCE_LOST`.
    pub fn simulate_captured_app_exit(&self, pid: u32) {
        let (was_capturing, list) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.mac_apps.retain(|a| a.pid != pid);
            let was_capturing =
                guard.share_audio_active && guard.active_share_app_pid == Some(pid);
            if was_capturing {
                guard.share_audio_active = false;
                guard.active_share_app_pid = None;
            }
            (was_capturing, snapshot_devices(&guard))
        };

        if was_capturing {
            self.emit(AudioBackendEvent::ShareSourceLost {
                pid: Some(pid),
                error: LlError::with_detail(
                    ErrorCode::AudioShareSourceLost,
                    format!("captured app pid {pid} exited"),
                ),
            });
        }
        self.emit(AudioBackendEvent::DevicesChanged(list));
    }

    pub fn active_share_app_pid(&self) -> Option<u32> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_share_app_pid
    }

    pub fn capture_muted(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capture_muted
    }

    pub fn output_switch_attempts(&self) -> u32 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .output_switch_attempts
    }

    pub fn share_start_count(&self) -> u32 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .share_start_count
    }

    pub fn share_stop_count(&self) -> u32 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .share_stop_count
    }

    fn emit(&self, event: AudioBackendEvent) {
        let cb = self
            .callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb(event);
        }
    }
}

fn snapshot_devices(state: &MockState) -> AudioDeviceList {
    AudioDeviceList {
        inputs: state.inputs.clone(),
        outputs: state.outputs.clone(),
        mac_apps: state.mac_apps.clone(),
        perm_state: state.mic_perm,
    }
}

impl AudioOsBackend for MockAudioBackend {
    fn list_devices(&self) -> Result<AudioDeviceList, LlError> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(snapshot_devices(&guard))
    }

    fn mic_permission_state(&self) -> MicPermState {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mic_perm
    }

    fn ensure_mic_permission(&self) -> Result<MicPermState, LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.mic_perm == MicPermState::Unknown {
            guard.mic_perm = guard.perm_on_request;
        }
        match guard.mic_perm {
            MicPermState::Granted => Ok(MicPermState::Granted),
            MicPermState::Denied | MicPermState::PermanentlyDenied => {
                Err(LlError::new(ErrorCode::MicPermDenied))
            }
            MicPermState::Unknown => Err(LlError::new(ErrorCode::MicPermDenied)),
        }
    }

    fn active_input_device(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_input
            .clone()
    }

    fn active_output_device(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_output
            .clone()
    }

    fn set_input_device(&self, id: Option<&str>) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(target_id) = id {
            if !guard.inputs.iter().any(|d| d.id == target_id) {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    format!("input device not found: {target_id}"),
                ));
            }
        }
        guard.active_input = id.map(str::to_owned);
        Ok(())
    }

    fn set_output_device(&self, id: Option<&str>) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.output_switch_attempts += 1;

        if guard.fail_next_output_switch {
            guard.fail_next_output_switch = false;
            return Err(LlError::with_detail(
                ErrorCode::AudioOutSwitchFail,
                "simulated output switch failure; previous output preserved",
            ));
        }

        if let Some(target_id) = id {
            if guard.fail_output_switch_for.as_deref() == Some(target_id) {
                return Err(LlError::with_detail(
                    ErrorCode::AudioOutSwitchFail,
                    format!("output switch rejected for device {target_id}"),
                ));
            }
            if !guard.outputs.iter().any(|d| d.id == target_id) {
                return Err(LlError::with_detail(
                    ErrorCode::AudioOutSwitchFail,
                    format!("output device not found: {target_id}"),
                ));
            }
        }

        // Atomic commit: only mutates active_output after all checks succeed.
        guard.active_output = id.map(str::to_owned);
        Ok(())
    }

    fn set_capture_muted(&self, muted: bool) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.capture_muted = muted;
        Ok(())
    }

    fn start_share_audio(&self, mac_app_pid: Option<u32>) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ver) = guard.simulated_macos_version {
            if ver < MIN_MACOS_SCK_AUDIO_VERSION {
                return Err(LlError::with_detail(
                    ErrorCode::AudioMacVerLimit,
                    format!("macOS {}.{} < 15.2", ver.0, ver.1),
                ));
            }
            if let Some(pid) = mac_app_pid {
                if !guard.mac_apps.iter().any(|a| a.pid == pid) {
                    return Err(LlError::with_detail(
                        ErrorCode::AudioShareSourceLost,
                        format!("macOS app pid {pid} is not running"),
                    ));
                }
            }
        }
        guard.share_audio_active = true;
        guard.active_share_app_pid = mac_app_pid;
        guard.share_start_count += 1;
        Ok(())
    }

    fn stop_share_audio(&self) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.share_audio_active = false;
        guard.active_share_app_pid = None;
        guard.share_stop_count += 1;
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
