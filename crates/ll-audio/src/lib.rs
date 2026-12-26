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
mod win_loopback;
#[cfg(target_os = "windows")]
pub mod win_wasapi;

pub use backend::{ApmProcessingStatus, AudioBackendEvent, AudioEventCallback, AudioOsBackend};
pub use ll_proto::ports::{AudioDeviceInfo, AudioDeviceList, MacAppAudioSource};
pub use ll_proto::AudioPipelinePort;
pub use mixer::{
    compute_rms, soft_clip, AudioFrame10ms, AudioLevelsSnapshot, AudioMixer, ChannelLayout,
    LevelMeter, MixerGainState, RenderReferenceRingBuffer, DEFAULT_RENDER_REF_CAPACITY,
    DEFAULT_SPEAKING_RMS_THRESHOLD, FRAMES_PER_10MS, FRAME_DURATION_MS, LEVEL_THROTTLE_MS,
    MAX_PEER_GAIN, MAX_SHARE_GAIN, MIN_PEER_GAIN, MIN_SHARE_GAIN, MONO_CHANNELS, MONO_SAMPLES_10MS,
    SAMPLE_RATE_HZ, STEREO_CHANNELS, STEREO_SAMPLES_10MS,
};
pub use mock::MockAudioBackend;
pub use pipeline::{AudioPipeline, NativeAudioBackend};

pub mod pcm_playout;
pub use pcm_playout::PcmPlayoutMixer;

#[cfg(target_os = "macos")]
pub mod mac_io;
#[cfg(target_os = "macos")]
pub use mac_io::MacMicCapture as NativeMicCapture;
#[cfg(target_os = "windows")]
pub use win_io::WinMicCapture as NativeMicCapture;

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub struct NativeSpeakerPlayback {
    mixer: pcm_playout::ClockedPcmOutput,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl NativeSpeakerPlayback {
    pub fn start(device_id: Option<&str>) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        let output = mac_io::MacSpeakerPlayback::start(device_id)?;
        #[cfg(target_os = "windows")]
        let output = win_io::WinSpeakerPlayback::start(device_id)?;
        let mixer = pcm_playout::ClockedPcmOutput::start(move |pcm| output.play_pcm(pcm))?;
        Ok(Self { mixer })
    }

    /// Observes final mixed, device-rendered/submitted 48 kHz mono PCM including
    /// silence, only after it reaches the actual native playback path. The
    /// callback runs on a playback worker, not a CoreAudio RT callback. It must
    /// be nonblocking (e.g. bounded `try_send`) and is stopped/joined on drop.
    /// The monotonic timestamp is source render on macOS, driver submission on
    /// Windows. Neither is an acoustic render or complete stream delay estimate.
    pub fn start_with_render_reference(
        device_id: Option<&str>,
        reference: impl FnMut(&[i16], std::time::Instant) + Send + 'static,
    ) -> Result<Self, String> {
        let reference: pcm_playout::RenderReferenceCallback = Box::new(reference);
        #[cfg(target_os = "macos")]
        let mixer = {
            let output = mac_io::MacSpeakerPlayback::start_with_render_reference(device_id)?;
            let mut reference = reference;
            pcm_playout::ClockedPcmOutput::start(move |pcm| {
                output.play_pcm(pcm);
                output.drain_render_reference(&mut reference);
            })?
        };
        #[cfg(target_os = "windows")]
        let mixer = {
            let output =
                win_io::WinSpeakerPlayback::start_with_render_reference(device_id, reference)?;
            pcm_playout::ClockedPcmOutput::start(move |pcm| output.play_pcm(pcm))?
        };
        Ok(Self { mixer })
    }
    pub fn play_peer_pcm(&self, peer_id: &str, samples: &[i16]) -> bool {
        self.mixer.push(peer_id, samples)
    }
    pub fn clear_peer(&self, peer_id: &str) {
        self.mixer.clear_source(peer_id);
    }
}
