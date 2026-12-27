//! Backend-neutral GPU encoder contract.
//!
//! Capture must not know whether a frame is encoded by NVENC, Media Foundation,
//! AMF, oneVPL, or a software fallback.  In particular, temporary encoder
//! backpressure is not an encoder failure and must never silently trigger a
//! 4K CPU readback.

use std::fmt;

/// Encoders supported by the platform selection layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderBackendKind {
    NvencD3d11,
    MediaFoundation,
    AmfD3d11,
    OneVplD3d11,
    Cpu,
}

/// Opaque GPU frame handle passed between capture and encoder workers.
///
/// The Windows implementation will back this with an `ID3D11Texture2D` held
/// by a reusable texture slot.  Keeping the contract opaque lets the capture
/// queue remain platform-neutral and prevents the backend interface from
/// forcing a CPU pixel representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuFrameHandle {
    pub token: u64,
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
}

/// Result of submitting a frame to an encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitStatus {
    /// The backend accepted the frame for encoding.
    Accepted,
    /// The backend is temporarily full; the capture worker should drop this
    /// frame and keep running. This is not permission to CPU-read the texture.
    DroppedBackpressure,
    /// The backend cannot continue and the policy layer may select another
    /// backend or an explicit reduced-quality CPU fallback.
    Fatal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderErrorKind {
    Initialization,
    DeviceMismatch,
    Unsupported,
    Runtime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderError {
    pub kind: EncoderErrorKind,
    pub code: i64,
    pub message: String,
}

impl EncoderError {
    pub fn new(kind: EncoderErrorKind, code: i64, message: impl Into<String>) -> Self {
        Self {
            kind,
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for EncoderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} ({}): {}", self.kind, self.code, self.message)
    }
}

impl std::error::Error for EncoderError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderCapabilities {
    pub backend: EncoderBackendKind,
    pub gpu_input: bool,
    pub async_input: bool,
    pub max_width: u32,
    pub max_height: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EncoderDiagnostics {
    pub backend: EncoderBackendKind,
    pub adapter_luid: Option<u64>,
    pub queue_depth: u32,
    pub queue_capacity: u32,
    pub submitted: u64,
    pub encoded: u64,
    pub dropped_backpressure: u64,
    pub fatal_errors: u64,
    pub submit_p50_ms: Option<f64>,
    pub submit_p95_ms: Option<f64>,
    pub submit_p99_ms: Option<f64>,
    pub poll_p50_ms: Option<f64>,
    pub poll_p95_ms: Option<f64>,
    pub poll_p99_ms: Option<f64>,
    pub last_error_code: Option<i64>,
    pub fallback_reason: Option<String>,
    pub cpu_fallback_active: bool,
}

impl EncoderDiagnostics {
    pub fn new(backend: EncoderBackendKind, queue_capacity: u32) -> Self {
        Self {
            backend,
            adapter_luid: None,
            queue_depth: 0,
            queue_capacity,
            submitted: 0,
            encoded: 0,
            dropped_backpressure: 0,
            fatal_errors: 0,
            submit_p50_ms: None,
            submit_p95_ms: None,
            submit_p99_ms: None,
            poll_p50_ms: None,
            poll_p95_ms: None,
            poll_p99_ms: None,
            last_error_code: None,
            fallback_reason: None,
            cpu_fallback_active: false,
        }
    }
}

/// Common interface implemented by each platform encoder backend.
pub trait GpuEncoderBackend: Send {
    fn kind(&self) -> EncoderBackendKind;
    fn capabilities(&self) -> EncoderCapabilities;
    fn submit(&mut self, frame: GpuFrameHandle, force_keyframe: bool, bitrate_bps: u32)
        -> SubmitStatus;
    fn poll(&mut self) -> Result<u32, EncoderError>;
    fn diagnostics(&self) -> EncoderDiagnostics;
    fn shutdown(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackState {
    Native,
    DegradedGpu,
    Cpu,
}

/// Hysteresis for backend failures. Backpressure never changes state; only a
/// repeated fatal error can request a backend switch or explicit CPU fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackController {
    state: FallbackState,
    consecutive_fatal: u32,
    fatal_threshold: u32,
}

impl FallbackController {
    pub fn new(fatal_threshold: u32) -> Self {
        Self {
            state: FallbackState::Native,
            consecutive_fatal: 0,
            fatal_threshold: fatal_threshold.max(1),
        }
    }

    pub fn state(&self) -> FallbackState {
        self.state
    }

    pub fn observe(&mut self, status: SubmitStatus) -> FallbackState {
        match status {
            SubmitStatus::Accepted => {
                self.consecutive_fatal = 0;
                if self.state == FallbackState::DegradedGpu {
                    self.state = FallbackState::Native;
                }
            }
            SubmitStatus::DroppedBackpressure => {
                // Do not fall back to CPU just because the async encoder is
                // busy. The frame remains in GPU memory and is disposable.
            }
            SubmitStatus::Fatal => {
                self.consecutive_fatal = self.consecutive_fatal.saturating_add(1);
                if self.consecutive_fatal >= self.fatal_threshold {
                    self.state = FallbackState::DegradedGpu;
                }
            }
        }
        self.state
    }

    pub fn activate_cpu_fallback(&mut self) {
        self.state = FallbackState::Cpu;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backpressure_does_not_trigger_cpu_fallback() {
        let mut policy = FallbackController::new(2);
        assert_eq!(policy.observe(SubmitStatus::DroppedBackpressure), FallbackState::Native);
        assert_eq!(policy.observe(SubmitStatus::DroppedBackpressure), FallbackState::Native);
        assert_eq!(policy.state(), FallbackState::Native);
    }

    #[test]
    fn fatal_errors_require_hysteresis() {
        let mut policy = FallbackController::new(2);
        assert_eq!(policy.observe(SubmitStatus::Fatal), FallbackState::Native);
        assert_eq!(policy.observe(SubmitStatus::Fatal), FallbackState::DegradedGpu);
        assert_eq!(policy.observe(SubmitStatus::Accepted), FallbackState::Native);
    }

    #[test]
    fn cpu_fallback_is_explicit() {
        let mut policy = FallbackController::new(3);
        policy.activate_cpu_fallback();
        assert_eq!(policy.state(), FallbackState::Cpu);
    }
}
