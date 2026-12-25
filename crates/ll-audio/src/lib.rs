//! Wave 1 Agent B crate: Native echo-free audio capture, 10ms mixer, and 3A bridge.

pub mod backend;
#[cfg(target_os = "macos")]
pub mod mac_audio;
pub mod mixer;
pub mod mock;
pub mod pipeline;
#[cfg(target_os = "windows")]
pub mod win_io;
#[cfg(target_os = "windows")]
pub mod win_wasapi;

pub use backend::{ApmProcessingStatus, AudioBackendEvent, AudioEventCallback, AudioOsBackend};
pub use ll_proto::ports::{AudioDeviceInfo, AudioDeviceList, MacAppAudioSource};
pub use ll_proto::AudioPipelinePort;
pub use mixer::{
    compute_rms, soft_clip, AudioFrame10ms, AudioLevelsSnapshot, AudioMixer, ChannelLayout,
    LevelMeter, MixerGainState, RenderReferenceRingBuffer, DEFAULT_RENDER_REF_CAPACITY,
    DEFAULT_SPEAKING_RMS_THRESHOLD, FRAMES_PER_10MS, FRAME_DURATION_MS, LEVEL_THROTTLE_MS,
    MAX_PEER_GAIN, MAX_SHARE_GAIN, MIN_PEER_GAIN, MIN_SHARE_GAIN, MONO_CHANNELS,
    MONO_SAMPLES_10MS, SAMPLE_RATE_HZ, STEREO_CHANNELS, STEREO_SAMPLES_10MS,
};
pub use mock::MockAudioBackend;
pub use pipeline::{AudioPipeline, NativeAudioBackend};
