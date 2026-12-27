//! Wave 1 Agent C1 crate: Native screen/window capture (Win WGC / Mac SCK) & anti-mirror detection.

pub mod anti_mirror;
pub mod backend;
pub mod encoder_backend;
mod local_preview;
#[cfg(target_os = "macos")]
pub mod mac_sck;
pub mod manager;
pub mod mock;
#[cfg(any(target_os = "windows", test))]
mod staging_order;
#[cfg(target_os = "windows")]
pub mod win_wgc;

pub use anti_mirror::{intersection_area, is_window_mostly_on_display, window_overlap_ratio};
pub use backend::{
    fit_dimensions_to_preset, fit_source_dimensions_to_preset, CaptureEvent, CaptureEventCallback,
    CaptureOsBackend, CapturedRawFrame, FrameCallback, NativeCaptureDiagnostics, RawFrameFormat,
};
pub use encoder_backend::{
    EncoderBackendKind, EncoderCapabilities, EncoderDiagnostics, EncoderError, EncoderErrorKind,
    FallbackController, FallbackState, GpuEncoderBackend, GpuFrameHandle, SubmitStatus,
};
pub use ll_proto::ports::CaptureSourceInfo;
pub use ll_proto::VideoCapturePort;
pub use manager::{CaptureManager, NativeCaptureBackend};
pub use mock::MockCaptureBackend;
