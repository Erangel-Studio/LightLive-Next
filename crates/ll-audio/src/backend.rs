//! Cross-platform OS audio backend abstraction, hot-plug/source-loss events,
//! and `libwebrtc` External ADM 3A (AEC3 / NS / AGC2) status bridge.

use std::sync::Arc;

use ll_proto::ports::AudioDeviceList;
use ll_proto::{LlError, MicPermState};

/// Asynchronous events emitted by an OS audio backend (hot-plug & share source loss).
#[derive(Debug, Clone)]
pub enum AudioBackendEvent {
    /// Audio device topology changed (e.g., Bluetooth/USB headset plugged or unplugged).
    DevicesChanged(AudioDeviceList),
    /// Active output or input device was unplugged and automatically recovered to default/fallback.
    DeviceRecovered {
        is_output: bool,
        new_device_id: Option<String>,
    },
    /// Captured macOS single-app share audio source exited while screen sharing remains active.
    /// Carries `ErrorCode::AudioShareSourceLost` (`LL_E_AUDIO_SHARE_SOURCE_LOST`).
    ShareSourceLost { pid: Option<u32>, error: LlError },
}

/// Callback invoked by an OS backend when hot-plug or share-source-loss events occur.
pub type AudioEventCallback = Arc<dyn Fn(AudioBackendEvent) + Send + Sync>;

/// Status of the `libwebrtc` External ADM 3A (AEC3, NS, AGC2) processing chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApmProcessingStatus {
    pub aec_active: bool,
    pub ns_active: bool,
    pub agc_active: bool,
    pub processing_degraded: Vec<String>,
}

impl ApmProcessingStatus {
    pub fn all_active() -> Self {
        Self {
            aec_active: true,
            ns_active: true,
            agc_active: true,
            processing_degraded: Vec::new(),
        }
    }
}

impl Default for ApmProcessingStatus {
    fn default() -> Self {
        Self::all_active()
    }
}

/// Cross-platform abstraction over macOS (CoreAudio + SCK 15.2+), Windows (WASAPI +
/// Process Loopback excluding own PID tree), and deterministic test mocks.
pub trait AudioOsBackend: Send + Sync {
    /// Lists currently available audio inputs, outputs, macOS shareable apps, and mic permission.
    fn list_devices(&self) -> Result<AudioDeviceList, LlError>;

    /// Reads current microphone permission state without triggering an OS permission prompt.
    fn mic_permission_state(&self) -> MicPermState;

    /// Requests/verifies microphone permission on first unmute.
    /// Must return `Err(LlError::new(ErrorCode::MicPermDenied))` when denied.
    fn ensure_mic_permission(&self) -> Result<MicPermState, LlError>;

    /// Currently active capture input device ID (`None` = system default).
    fn active_input_device(&self) -> Option<String>;

    /// Currently active playback output device ID (`None` = system default).
    fn active_output_device(&self) -> Option<String>;

    /// Switches capture input device (`None` = system default).
    fn set_input_device(&self, id: Option<&str>) -> Result<(), LlError>;

    /// Atomically switches playback output device (`None` = system default).
    ///
    /// **Rollback guarantee**: if switching fails for any reason, the backend MUST preserve
    /// the previously active output device and return `ErrorCode::AudioOutSwitchFail`.
    fn set_output_device(&self, id: Option<&str>) -> Result<(), LlError>;

    /// Updates hardware/ADM capture mute gate.
    fn set_capture_muted(&self, muted: bool) -> Result<(), LlError>;

    /// Starts echo-free share audio capture:
    /// - Windows: WASAPI Process Loopback excluding own PID tree (`mac_app_pid` ignored).
    /// - macOS 15.2+: ScreenCaptureKit single-app audio for `mac_app_pid`.
    /// - macOS < 15.2: MUST return `ErrorCode::AudioMacVerLimit`.
    fn start_share_audio(&self, mac_app_pid: Option<u32>) -> Result<(), LlError>;

    /// Stops share audio capture.
    fn stop_share_audio(&self) -> Result<(), LlError>;

    /// Returns whether share audio capture is currently running.
    fn is_share_audio_active(&self) -> bool;

    /// Registers (or clears) a listener for hot-plug and share-source-loss notifications.
    fn set_event_callback(&self, cb: Option<AudioEventCallback>);

    /// Reports External ADM 3A (AEC3/NS/AGC2) status for diagnostics & UI hints.
    fn processing_status(&self) -> ApmProcessingStatus {
        ApmProcessingStatus::all_active()
    }
}
