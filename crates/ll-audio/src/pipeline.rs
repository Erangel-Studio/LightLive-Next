//! Concrete `AudioPipeline<B: AudioOsBackend>` implementing `ll_proto::AudioPipelinePort`.
//!
//! Coordinates the 10ms [`AudioMixer`], OS backend device/permission/share-audio lifecycle,
//! atomic output-switch rollback (`LL_E_AUDIO_OUT_SWITCH_FAIL`), per-room gain preservation
//! across `stop_share_audio` -> `start_share_audio`, and hot-plug / source-loss event forwarding.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ll_proto::ports::AudioDeviceList;
use ll_proto::{AudioPipelinePort, ErrorCode, LlError, PeerId};

use crate::backend::{ApmProcessingStatus, AudioBackendEvent, AudioEventCallback, AudioOsBackend};
use crate::mixer::{
    AudioFrame10ms, AudioLevelsSnapshot, AudioMixer, ChannelLayout, MixerGainState,
};

#[cfg(target_os = "macos")]
pub type NativeAudioBackend = crate::mac_audio::MacAudioBackend;

#[cfg(target_os = "windows")]
pub type NativeAudioBackend = crate::win_wasapi::WinWasapiBackend;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub type NativeAudioBackend = crate::mock::MockAudioBackend;

#[derive(Debug)]
struct PipelineState {
    muted: bool,
    active_input_id: Option<String>,
    active_output_id: Option<String>,
    output_switched_count: u32,
    share_audio_active: bool,
    last_devices: Option<AudioDeviceList>,
    // The native speaker path is external to WebRTC's ADM. Keep a short-lived
    // render reference so the capture path can apply a conservative echo gate
    // instead of sending obvious speaker bleed back to the room.
    render_rms: f32,
    render_active_until: Option<Instant>,
}

/// Thread-safe native audio pipeline implementing [`AudioPipelinePort`].
pub struct AudioPipeline<B: AudioOsBackend> {
    backend: B,
    mixer: Mutex<AudioMixer>,
    state: Arc<Mutex<PipelineState>>,
    user_callback: Arc<Mutex<Option<AudioEventCallback>>>,
}

impl AudioPipeline<NativeAudioBackend> {
    /// Creates an [`AudioPipeline`] backed by the host OS native backend
    /// (`MacAudioBackend` on macOS, `WinWasapiBackend` on Windows).
    pub fn new_native() -> Self {
        Self::new_with_backend(NativeAudioBackend::new())
    }
}

impl<B: AudioOsBackend> AudioPipeline<B> {
    /// Creates an [`AudioPipeline`] with a caller-supplied [`AudioOsBackend`]
    /// (e.g. [`crate::MockAudioBackend`] in tests).
    pub fn new_with_backend(backend: B) -> Self {
        let initial_input = backend.active_input_device();
        let initial_output = backend.active_output_device();
        let initial_share = backend.is_share_audio_active();
        let state = Arc::new(Mutex::new(PipelineState {
            muted: true,
            active_input_id: initial_input,
            active_output_id: initial_output,
            output_switched_count: 0,
            share_audio_active: initial_share,
            last_devices: None,
            render_rms: 0.0,
            render_active_until: None,
        }));
        let user_callback: Arc<Mutex<Option<AudioEventCallback>>> = Arc::new(Mutex::new(None));

        let pipeline = Self {
            backend,
            mixer: Mutex::new(AudioMixer::new(ChannelLayout::Stereo)),
            state,
            user_callback,
        };
        pipeline.install_backend_event_bridge();
        pipeline
    }

    fn install_backend_event_bridge(&self) {
        let state_ref = Arc::clone(&self.state);
        let cb_ref = Arc::clone(&self.user_callback);
        let bridge: AudioEventCallback = Arc::new(move |event| {
            {
                let mut guard = state_ref.lock().unwrap_or_else(|e| e.into_inner());
                match &event {
                    AudioBackendEvent::DevicesChanged(list) => {
                        guard.last_devices = Some(list.clone());
                    }
                    AudioBackendEvent::DeviceRecovered {
                        is_output,
                        new_device_id,
                    } => {
                        if *is_output {
                            guard.active_output_id = new_device_id.clone();
                        } else {
                            guard.active_input_id = new_device_id.clone();
                        }
                    }
                    AudioBackendEvent::ShareSourceLost { .. } => {
                        guard.share_audio_active = false;
                    }
                }
            }
            let cb = cb_ref.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(cb) = cb {
                cb(event);
            }
        });
        self.backend.set_event_callback(Some(bridge));
    }

    /// Accesses the underlying OS backend (e.g., to drive mock events or platform hooks).
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Registers a callback to observe hot-plug device changes and share-source-loss events.
    pub fn set_event_callback(&self, cb: Option<AudioEventCallback>) {
        let mut guard = self.user_callback.lock().unwrap_or_else(|e| e.into_inner());
        *guard = cb;
    }

    pub fn is_muted(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).muted
    }

    pub fn active_input_device(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_input_id
            .clone()
    }

    pub fn active_output_device(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_output_id
            .clone()
    }

    pub fn output_switched_count(&self) -> u32 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .output_switched_count
    }

    pub fn is_share_audio_active(&self) -> bool {
        // The native stream can asynchronously stop before notification reaches
        // the cached UI state. Query the actual backend, not a stale flag.
        self.backend.is_share_audio_active()
    }

    pub fn last_known_devices(&self) -> Option<AudioDeviceList> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_devices
            .clone()
    }

    pub fn gain_state(&self) -> MixerGainState {
        self.mixer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gains()
            .clone()
    }

    pub fn processing_status(&self) -> ApmProcessingStatus {
        self.backend.processing_status()
    }

    /// Records a far-end frame played through the native speaker path.
    ///
    /// The current Windows/macOS speaker implementation is an external PCM
    /// sink, so libwebrtc's ADM AEC cannot see its render reference. This
    /// bounded reference is intentionally conservative: it is only used to
    /// attenuate low-level mic frames that arrive while the far end is loud.
    pub fn observe_render_pcm(&self, pcm: &[i16]) {
        if pcm.is_empty() {
            return;
        }
        let rms = (pcm
            .iter()
            .map(|&sample| {
                let value = f32::from(sample) / 32768.0;
                value * value
            })
            .sum::<f32>()
            / pcm.len() as f32)
            .sqrt();
        if let Ok(mut state) = self.state.lock() {
            state.render_rms = state.render_rms * 0.35 + rms * 0.65;
            state.render_active_until = Some(Instant::now() + Duration::from_millis(140));
        }
    }

    fn apply_echo_gate(&self, frame: &mut AudioFrame10ms) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let Some(until) = state.render_active_until else {
            return;
        };
        if Instant::now() >= until {
            state.render_active_until = None;
            state.render_rms = 0.0;
            return;
        }
        let mic_rms = frame.rms();
        // Preserve clear local speech. Only attenuate mic bleed that is much
        // quieter than the currently playing far-end signal.
        if mic_rms >= 0.004 && mic_rms <= (state.render_rms * 1.35).max(0.02) {
            let gain = 0.18;
            for sample in &mut frame.samples {
                *sample *= gain;
            }
        }
    }

    /// Mixes one 10ms render frame (peers + remote share), pushes AEC3 reference, and returns it.
    pub fn mix_render_frame(
        &self,
        peer_frames: &[(&PeerId, &AudioFrame10ms)],
        remote_share: Option<&AudioFrame10ms>,
    ) -> AudioFrame10ms {
        self.mixer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mix_render_frame(peer_frames, remote_share)
    }

    /// Processes one 10ms outgoing microphone capture frame (respects mute gate & updates RMS).
    pub fn process_capture_mic(&self, mic_frame: &AudioFrame10ms) -> AudioFrame10ms {
        let mut processed = self
            .mixer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process_capture_mic(mic_frame);
        self.apply_echo_gate(&mut processed);
        processed
    }

    /// Processes one 10ms outgoing share audio frame with `send_share_gain`.
    pub fn process_send_share_frame(&self, share_frame: &AudioFrame10ms) -> AudioFrame10ms {
        self.mixer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process_send_share_frame(share_frame)
    }

    /// Pops the oldest 10ms render reference frame for `libwebrtc` External ADM AEC3.
    pub fn pop_aec_render_ref(&self) -> Option<AudioFrame10ms> {
        self.mixer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_aec_render_ref()
    }

    /// Emits throttled 15 Hz (`>= 66ms`) audio levels snapshot when due.
    pub fn poll_levels(&self, now_ms: u64) -> Option<AudioLevelsSnapshot> {
        self.mixer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .poll_levels(now_ms)
    }

    /// Returns the most recently emitted levels snapshot.
    pub fn latest_levels(&self) -> AudioLevelsSnapshot {
        self.mixer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest_levels()
    }
}

fn validate_finite_gain(gain: f32) -> Result<f32, LlError> {
    if !gain.is_finite() {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "audio gain must be a finite number",
        ));
    }
    Ok(gain)
}

#[async_trait]
impl<B: AudioOsBackend> AudioPipelinePort for AudioPipeline<B> {
    async fn list_devices(&self) -> Result<AudioDeviceList, LlError> {
        let list = self.backend.list_devices()?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.last_devices = Some(list.clone());
        Ok(list)
    }

    async fn set_muted(&self, muted: bool) -> Result<(), LlError> {
        if !muted {
            self.backend.ensure_mic_permission()?;
        }
        self.backend.set_capture_muted(muted)?;
        {
            let mut mixer = self.mixer.lock().unwrap_or_else(|e| e.into_inner());
            mixer.set_self_muted(muted);
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.muted = muted;
        }
        Ok(())
    }

    async fn set_input_device(&self, id: Option<String>) -> Result<(), LlError> {
        self.backend.set_input_device(id.as_deref())?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_input_id = id;
        Ok(())
    }

    async fn set_output_device(&self, id: Option<String>) -> Result<(), LlError> {
        let prev_output = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_output_id
            .clone();

        match self.backend.set_output_device(id.as_deref()) {
            Ok(()) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.active_output_id = id;
                guard.output_switched_count = guard.output_switched_count.saturating_add(1);
                Ok(())
            }
            Err(err) => {
                // Guarantee previous output device remains active on failure.
                if self.backend.active_output_device() != prev_output {
                    let _ = self.backend.set_output_device(prev_output.as_deref());
                }
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.active_output_id = prev_output;

                if err.code == ErrorCode::AudioOutSwitchFail {
                    Err(err)
                } else {
                    Err(LlError::with_detail(
                        ErrorCode::AudioOutSwitchFail,
                        err.detail.unwrap_or(err.message),
                    ))
                }
            }
        }
    }

    async fn set_peer_volume(&self, peer_id: &PeerId, gain: f32) -> Result<(), LlError> {
        let gain = validate_finite_gain(gain)?;
        let mut mixer = self.mixer.lock().unwrap_or_else(|e| e.into_inner());
        mixer.set_peer_volume(peer_id, gain);
        Ok(())
    }

    async fn set_peer_muted(&self, peer_id: &PeerId, muted: bool) -> Result<(), LlError> {
        let mut mixer = self.mixer.lock().unwrap_or_else(|e| e.into_inner());
        mixer.set_peer_muted(peer_id, muted);
        Ok(())
    }

    async fn set_send_share_gain(&self, gain: f32) -> Result<(), LlError> {
        let gain = validate_finite_gain(gain)?;
        let mut mixer = self.mixer.lock().unwrap_or_else(|e| e.into_inner());
        mixer.set_send_share_gain(gain);
        Ok(())
    }

    async fn set_recv_share_gain(&self, gain: f32) -> Result<(), LlError> {
        let gain = validate_finite_gain(gain)?;
        let mut mixer = self.mixer.lock().unwrap_or_else(|e| e.into_inner());
        mixer.set_recv_share_gain(gain);
        Ok(())
    }

    async fn start_share_audio(&self, mac_app_pid: Option<u32>) -> Result<(), LlError> {
        self.backend.start_share_audio(mac_app_pid)?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.share_audio_active = self.backend.is_share_audio_active();
        // Per-room gains are preserved. A source may already have stopped
        // during startup, so do not mark a dead stream as active.
        if guard.share_audio_active {
            Ok(())
        } else {
            Err(LlError::new(ErrorCode::AudioShareSourceLost))
        }
    }

    async fn stop_share_audio(&self) -> Result<(), LlError> {
        self.backend.stop_share_audio()?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.share_audio_active = false;
        // Per-room gains are preserved until reset_room_gains() on room exit.
        Ok(())
    }

    async fn reset_room_gains(&self) -> Result<(), LlError> {
        let mut mixer = self.mixer.lock().unwrap_or_else(|e| e.into_inner());
        mixer.reset_room_gains();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

    use ll_proto::ports::AudioDeviceInfo;
    use ll_proto::MicPermState;

    use super::*;
    use crate::mixer::{AudioFrame10ms, ChannelLayout};
    use crate::mock::MockAudioBackend;

    /// Minimal zero-dependency single-threaded executor for testing `async_trait` methods.
    fn block_on<F: Future>(fut: F) -> F::Output {
        fn noop_clone(_: *const ()) -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(noop_clone, noop, noop, noop);

        // SAFETY: Vtable functions are no-ops and do not dereference the null data pointer.
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = pin!(fut);
        loop {
            if let Poll::Ready(val) = fut.as_mut().poll(&mut cx) {
                return val;
            }
            std::thread::yield_now();
        }
    }

    #[test]
    fn output_switch_failure_preserves_old_device_and_returns_error() {
        let mock = MockAudioBackend::new();
        let pipeline = AudioPipeline::new_with_backend(mock);

        // Initial output is spk-builtin.
        assert_eq!(
            pipeline.active_output_device().as_deref(),
            Some("spk-builtin")
        );

        // Switch to hp-usb succeeds.
        block_on(pipeline.set_output_device(Some("hp-usb".to_owned()))).unwrap();
        assert_eq!(pipeline.active_output_device().as_deref(), Some("hp-usb"));
        assert_eq!(pipeline.output_switched_count(), 1);

        // Simulate failure switching to spk-builtin -> must fail with LL_E_AUDIO_OUT_SWITCH_FAIL
        // and preserve hp-usb on both pipeline and backend!
        pipeline.backend().set_fail_next_output_switch(true);
        let err = block_on(pipeline.set_output_device(Some("spk-builtin".to_owned())))
            .expect_err("simulated switch failure must return Err");
        assert_eq!(err.code, ErrorCode::AudioOutSwitchFail);
        assert_eq!(pipeline.active_output_device().as_deref(), Some("hp-usb"));
        assert_eq!(
            pipeline.backend().active_output_device().as_deref(),
            Some("hp-usb")
        );
        assert_eq!(pipeline.output_switched_count(), 1);

        // Switching to a non-existent device also rolls back cleanly.
        let err2 = block_on(pipeline.set_output_device(Some("ghost-device".to_owned())))
            .expect_err("unknown device must fail");
        assert_eq!(err2.code, ErrorCode::AudioOutSwitchFail);
        assert_eq!(pipeline.active_output_device().as_deref(), Some("hp-usb"));
    }

    #[test]
    fn macos_below_15_2_returns_honest_version_limit_error() {
        let mock = MockAudioBackend::new();
        mock.set_simulated_macos_version(Some((15, 1)));
        let pipeline = AudioPipeline::new_with_backend(mock);

        let err = block_on(pipeline.start_share_audio(Some(1001)))
            .expect_err("macOS 15.1 must reject share audio");
        assert_eq!(err.code, ErrorCode::AudioMacVerLimit);
        assert!(!pipeline.is_share_audio_active());

        // Upgrading to macOS 15.2 succeeds.
        pipeline
            .backend()
            .set_simulated_macos_version(Some((15, 2)));
        block_on(pipeline.start_share_audio(Some(1001))).unwrap();
        assert!(pipeline.is_share_audio_active());
    }

    #[test]
    fn captured_macos_app_exit_emits_share_source_lost() {
        let mock = MockAudioBackend::new();
        mock.set_simulated_macos_version(Some((15, 2)));
        let pipeline = AudioPipeline::new_with_backend(mock);

        let events: Arc<Mutex<Vec<AudioBackendEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_clone = Arc::clone(&events);
        pipeline.set_event_callback(Some(Arc::new(move |ev| {
            events_clone.lock().unwrap().push(ev);
        })));

        block_on(pipeline.start_share_audio(Some(2002))).unwrap();
        assert!(pipeline.is_share_audio_active());

        // Captured app terminates -> must stop share audio and emit LL_E_AUDIO_SHARE_SOURCE_LOST.
        pipeline.backend().simulate_captured_app_exit(2002);
        assert!(!pipeline.is_share_audio_active());

        let captured = events.lock().unwrap();
        let lost = captured.iter().find_map(|ev| match ev {
            AudioBackendEvent::ShareSourceLost { pid, error } => Some((*pid, error.code)),
            _ => None,
        });
        assert_eq!(lost, Some((Some(2002), ErrorCode::AudioShareSourceLost)));
    }

    #[test]
    fn gains_preserved_across_share_restart_and_cleared_on_reset_room_gains() {
        let pipeline = AudioPipeline::new_with_backend(MockAudioBackend::new());
        let alice = "alice".to_owned();
        let bob = "bob".to_owned();

        block_on(pipeline.set_peer_volume(&alice, 1.75)).unwrap();
        block_on(pipeline.set_peer_muted(&bob, true)).unwrap();
        block_on(pipeline.set_send_share_gain(0.35)).unwrap();
        block_on(pipeline.set_recv_share_gain(0.60)).unwrap();

        // Start -> stop -> restart share audio: all per-room gains MUST be preserved.
        block_on(pipeline.start_share_audio(None)).unwrap();
        block_on(pipeline.stop_share_audio()).unwrap();
        block_on(pipeline.start_share_audio(None)).unwrap();

        let gains = pipeline.gain_state();
        assert!((gains.peer_gain(&alice) - 1.75).abs() < 1e-6);
        assert!(gains.is_peer_muted(&bob));
        assert!((gains.send_share_gain - 0.35).abs() < 1e-6);
        assert!((gains.recv_share_gain - 0.60).abs() < 1e-6);

        // Exiting the room calls reset_room_gains() -> everything resets to defaults.
        block_on(pipeline.reset_room_gains()).unwrap();
        let reset = pipeline.gain_state();
        assert!((reset.peer_gain(&alice) - 1.0).abs() < 1e-6);
        assert!(!reset.is_peer_muted(&bob));
        assert!((reset.send_share_gain - 1.0).abs() < 1e-6);
        assert!((reset.recv_share_gain - 1.0).abs() < 1e-6);
        assert!(reset.peer_volumes.is_empty());
        assert!(reset.peer_muted.is_empty());
    }

    #[test]
    fn hotplug_refreshes_devices_and_recovers_unplugged_active_output() {
        let pipeline = AudioPipeline::new_with_backend(MockAudioBackend::new());
        let events: Arc<Mutex<Vec<AudioBackendEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_clone = Arc::clone(&events);
        pipeline.set_event_callback(Some(Arc::new(move |ev| {
            events_clone.lock().unwrap().push(ev);
        })));

        // Plug in Bluetooth AirPods.
        pipeline
            .backend()
            .simulate_hotplug_add_output(AudioDeviceInfo {
                id: "bt-airpods".to_owned(),
                name: "AirPods Pro".to_owned(),
                is_default: false,
            });

        let list = block_on(pipeline.list_devices()).unwrap();
        assert!(list.outputs.iter().any(|d| d.id == "bt-airpods"));

        // Switch active output to AirPods, then unplug them.
        block_on(pipeline.set_output_device(Some("bt-airpods".to_owned()))).unwrap();
        assert_eq!(
            pipeline.active_output_device().as_deref(),
            Some("bt-airpods")
        );

        pipeline
            .backend()
            .simulate_hotplug_remove_output("bt-airpods");

        // Pipeline must have automatically recovered to default output spk-builtin.
        assert_eq!(
            pipeline.active_output_device().as_deref(),
            Some("spk-builtin")
        );
        let refreshed = block_on(pipeline.list_devices()).unwrap();
        assert!(!refreshed.outputs.iter().any(|d| d.id == "bt-airpods"));

        let captured = events.lock().unwrap();
        assert!(captured.iter().any(|ev| matches!(
            ev,
            AudioBackendEvent::DeviceRecovered {
                is_output: true,
                new_device_id: Some(id)
            } if id == "spk-builtin"
        )));
    }

    #[test]
    fn on_demand_mic_permission_blocks_unmute_when_denied() {
        let mock = MockAudioBackend::new();
        mock.set_mic_permission(MicPermState::Unknown, MicPermState::Denied);
        let pipeline = AudioPipeline::new_with_backend(mock);

        // Default is muted; listing devices must NOT trigger permission prompt.
        assert!(pipeline.is_muted());
        let list = block_on(pipeline.list_devices()).unwrap();
        assert_eq!(list.perm_state, MicPermState::Unknown);

        // Unmuting triggers permission check -> denied -> stays muted.
        let err = block_on(pipeline.set_muted(false)).expect_err("denied mic must fail unmute");
        assert_eq!(err.code, ErrorCode::MicPermDenied);
        assert!(pipeline.is_muted());

        // Granting permission allows unmuting and passes mic frames through.
        pipeline
            .backend()
            .set_mic_permission(MicPermState::Granted, MicPermState::Granted);
        block_on(pipeline.set_muted(false)).unwrap();
        assert!(!pipeline.is_muted());

        let mic_out =
            pipeline.process_capture_mic(&AudioFrame10ms::constant(ChannelLayout::Mono, 0.3));
        assert!((mic_out.samples[0] - 0.3).abs() < 1e-6);
        let levels = pipeline.poll_levels(500).expect("initial level emit");
        assert!(levels.self_speaking);
    }

    #[test]
    fn render_reference_echo_gate_attenuates_quiet_mic_bleed() {
        let pipeline = AudioPipeline::new_with_backend(MockAudioBackend::new());
        block_on(pipeline.set_muted(false)).unwrap();
        pipeline.observe_render_pcm(&vec![16_000_i16; 480]);

        let mic = AudioFrame10ms::constant(ChannelLayout::Mono, 0.05);
        let filtered = pipeline.process_capture_mic(&mic);

        assert!(filtered.rms() < mic.rms() * 0.3);
    }

    #[test]
    fn non_finite_gains_are_rejected() {
        let pipeline = AudioPipeline::new_with_backend(MockAudioBackend::new());
        let p = "alice".to_owned();
        assert!(block_on(pipeline.set_peer_volume(&p, f32::NAN)).is_err());
        assert!(block_on(pipeline.set_send_share_gain(f32::INFINITY)).is_err());
        assert!(block_on(pipeline.set_recv_share_gain(f32::NEG_INFINITY)).is_err());
    }
}
