//! Pure protocol types, error codes, binary codecs, and cross-crate Trait ports
//! for LightLive-Next. Strictly zero OS or network runtime dependencies.

pub mod errors;
pub mod ports;
pub mod types;
pub mod wire;

pub use errors::{ErrorCode, ErrorSeverity, LlError};
pub use ports::{
    AudioPipelinePort, EncodedVideoCallback, InputInjectorPort, MediaEnginePort, UpdaterPort,
    VideoCapturePort,
};
pub use types::*;
pub use wire::*;
