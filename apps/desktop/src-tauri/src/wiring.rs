//! Dependency-injected `AppRuntime` holding `RoomSession`, `LocalSettings`,
//! cross-crate Trait ports (`AudioPipelinePort`, `VideoCapturePort`, `MediaEnginePort`,
//! `UpdaterPort`), and OS wake-lock management.
//!
//! Wave 1-Merge (`W1-M1`) swaps `MockAudioPipeline` / `MockVideoCapture` / `MockMediaEngine`
//! for the real `ll-audio` / `ll-capture` / `ll-media` backends in [`AppRuntime::new_with_defaults`].

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy)]
enum PcmGateKind {
    Share,
    Mic,
}

/// Native WebRTC sources use zero-sized queues. A pending future is dropped;
/// never retain an old PCM operation beyond its authorization critical section.
fn poll_native_once<F: Future>(future: F) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(value) => Some(value),
        Poll::Pending => None,
    }
}

use async_trait::async_trait;
use ll_audio::AudioPipeline;
use ll_capture::{CaptureManager, NativeCaptureBackend, RawFrameFormat};
use ll_input::{create_native_injector, GamepadSlotManager, GamepadWatchdog, MockInputInjector};
use ll_media::{
    InboundMediaEvent, MediaEngine, MediaEngineConfig, OutboundSignal, SignalingHandle,
    DEFAULT_SIGNALING_BASE_URL,
};
use ll_proto::ports::{
    AudioDeviceInfo, AudioDeviceList, CaptureSourceInfo, EncodedVideoCallback, MacAppAudioSource,
};
use ll_proto::{
    AppUiSnapshot, AudioPipelinePort, CtrlRealtimePacket, CtrlReliableMsg, DiagTimelineEntry,
    DiagnosticReport, DisplayBounds, DisplayCoordSpace, ErrorCode, InputInjectorPort, LlError,
    LocalSettings, MediaEnginePort, MediaStatsSummary, MicPermState, PeerId, Platform,
    QualityPresetId, RoomPhase, ShareCoordStatus, ShareSourceKind, UpdateManifest, UpdaterPort,
    VideoCapturePort,
};
use ll_room::{audit_and_redact, GuardAction, RoomSession, SensitiveSecrets};
use ll_updater::{CrashReportStore, R2Updater, R2UpdaterConfig, DEFAULT_R2_PUBLIC_BASE_URL};
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use zeroize::Zeroizing;

use crate::commands::EVENT_STATE_SNAPSHOT;
use crate::protocols::generate_session_nonce;
use crate::settings::load_settings;

fn build_commit_id() -> &'static str {
    option_env!("LL_GIT_COMMIT").unwrap_or("unknown")
}

pub const EVENT_AUDIO_LEVELS: &str = "ll://audio_levels";
pub const EVENT_MEDIA_STATS: &str = "ll://media_stats";

pub type SharedOutboundSignalRx = Arc<AsyncMutex<mpsc::UnboundedReceiver<OutboundSignal>>>;
pub type SharedInboundMediaRx = Arc<AsyncMutex<Option<ll_media::inbound::InboundMediaReceiver>>>;

/// OS resource and logical state are transitioned under the same lock. A
/// release cannot overtake an in-flight acquisition or leave an orphan.
trait WakeBackend: Send {
    fn acquire(&mut self) -> bool;
    fn release(&mut self);
}
struct WakeState {
    active: bool,
    backend: Box<dyn WakeBackend>,
}
pub struct WakeLockGuard {
    state: Mutex<WakeState>,
}

impl WakeLockGuard {
    pub fn new(enable_os_hooks: bool) -> Self {
        let backend: Box<dyn WakeBackend> = if enable_os_hooks {
            Box::new(NativeWakeBackend::default())
        } else {
            Box::new(SimulatedWakeBackend)
        };
        Self::with_backend(backend)
    }

    fn with_backend(backend: Box<dyn WakeBackend>) -> Self {
        Self {
            state: Mutex::new(WakeState {
                active: false,
                backend,
            }),
        }
    }

    pub fn is_active(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active
    }

    pub fn set_needed(&self, needed: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.active == needed {
            return;
        }
        if needed {
            state.active = state.backend.acquire();
            if !state.active {
                tracing::warn!("Unable to acquire OS wake assertion");
            }
        } else {
            state.backend.release();
            state.active = false;
        }
    }
}

impl Drop for WakeLockGuard {
    fn drop(&mut self) {
        // Always release the owned resource, even if a failed acquisition
        // left no logical assertion. Backend release is idempotent.
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        state.backend.release();
        state.active = false;
    }
}

struct SimulatedWakeBackend;
impl WakeBackend for SimulatedWakeBackend {
    fn acquire(&mut self) -> bool {
        true
    }
    fn release(&mut self) {}
}

#[derive(Default)]
struct NativeWakeBackend {
    #[cfg(target_os = "macos")]
    child: Option<std::process::Child>,
    #[cfg(target_os = "windows")]
    assertion: Option<ThreadWakeAssertion>,
}

#[cfg(target_os = "macos")]
impl WakeBackend for NativeWakeBackend {
    fn acquire(&mut self) -> bool {
        let pid = std::process::id().to_string();
        match std::process::Command::new("/usr/bin/caffeinate")
            .args(["-d", "-i", "-w", &pid])
            .spawn()
        {
            Ok(child) => {
                self.release();
                self.child = Some(child);
                true
            }
            Err(_) => false,
        }
    }

    fn release(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Windows execution-state assertions are per-thread, not per-process.
/// Own a dedicated worker from acquisition to release rather than executing
/// the two calls on unrelated async executor threads.
#[cfg(any(target_os = "windows", test))]
struct ThreadWakeAssertion {
    stop: std::sync::mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(target_os = "windows", test))]
impl ThreadWakeAssertion {
    fn start(set_state: impl Fn(bool) -> bool + Send + 'static) -> Option<Self> {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
        let (stop, stop_rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("ll-wake-assertion".into())
            .spawn(move || {
                let acquired = set_state(true);
                let caller_alive = ready_tx.send(acquired).is_ok();
                if acquired {
                    if caller_alive {
                        let _ = stop_rx.recv();
                    }
                    // Restore state on the same thread that acquired it, even
                    // if the caller disappeared during startup.
                    let _ = set_state(false);
                }
            })
            .ok()?;
        if ready_rx.recv().ok() == Some(true) {
            Some(Self {
                stop,
                thread: Some(thread),
            })
        } else {
            let _ = thread.join();
            None
        }
    }
}

#[cfg(any(target_os = "windows", test))]
impl Drop for ThreadWakeAssertion {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(target_os = "windows")]
impl WakeBackend for NativeWakeBackend {
    fn acquire(&mut self) -> bool {
        const ES_CONTINUOUS: u32 = 0x8000_0000;
        const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
        const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
        #[link(name = "kernel32")]
        extern "system" {
            fn SetThreadExecutionState(es_flags: u32) -> u32;
        }
        self.assertion = ThreadWakeAssertion::start(|needed| unsafe {
            let flags = ES_CONTINUOUS
                | if needed {
                    ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
                } else {
                    0
                };
            SetThreadExecutionState(flags) != 0
        });
        self.assertion.is_some()
    }

    fn release(&mut self) {
        drop(self.assertion.take());
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl WakeBackend for NativeWakeBackend {
    fn acquire(&mut self) -> bool {
        false
    }
    fn release(&mut self) {}
}

/// Clean default mock audio pipeline ready for Wave 1-Merge replacement by `ll-audio`.
#[derive(Default)]
pub struct MockAudioPipeline {
    muted: AtomicBool,
}

#[async_trait]
impl AudioPipelinePort for MockAudioPipeline {
    async fn list_devices(&self) -> Result<AudioDeviceList, LlError> {
        Ok(AudioDeviceList {
            inputs: vec![AudioDeviceInfo {
                id: "default-mic".into(),
                name: "系统默认麦克风".into(),
                is_default: true,
            }],
            outputs: vec![AudioDeviceInfo {
                id: "default-speaker".into(),
                name: "系统默认扬声器".into(),
                is_default: true,
            }],
            mac_apps: if cfg!(target_os = "macos") {
                vec![MacAppAudioSource {
                    pid: 1001,
                    name: "示例应用".into(),
                }]
            } else {
                Vec::new()
            },
            perm_state: MicPermState::Granted,
        })
    }

    async fn set_muted(&self, muted: bool) -> Result<(), LlError> {
        self.muted.store(muted, Ordering::SeqCst);
        Ok(())
    }

    async fn set_input_device(&self, _id: Option<String>) -> Result<(), LlError> {
        Ok(())
    }

    async fn set_output_device(&self, _id: Option<String>) -> Result<(), LlError> {
        Ok(())
    }

    async fn set_peer_volume(&self, _peer_id: &PeerId, _gain: f32) -> Result<(), LlError> {
        Ok(())
    }

    async fn set_peer_muted(&self, _peer_id: &PeerId, _muted: bool) -> Result<(), LlError> {
        Ok(())
    }

    async fn set_send_share_gain(&self, _gain: f32) -> Result<(), LlError> {
        Ok(())
    }

    async fn set_recv_share_gain(&self, _gain: f32) -> Result<(), LlError> {
        Ok(())
    }

    async fn start_share_audio(&self, _mac_app_pid: Option<u32>) -> Result<(), LlError> {
        Ok(())
    }

    async fn stop_share_audio(&self) -> Result<(), LlError> {
        Ok(())
    }

    async fn reset_room_gains(&self) -> Result<(), LlError> {
        Ok(())
    }
}

/// Clean default mock video capture ready for Wave 1-Merge replacement by `ll-capture`.
#[derive(Default)]
pub struct MockVideoCapture {
    capturing: AtomicBool,
    active_source: Mutex<Option<CaptureSourceInfo>>,
}

impl MockVideoCapture {
    fn default_primary_display() -> CaptureSourceInfo {
        let coord_space = if cfg!(target_os = "windows") {
            DisplayCoordSpace::WinVirtualPx
        } else {
            DisplayCoordSpace::MacGlobalPt
        };
        CaptureSourceInfo {
            id: "display-1".into(),
            name: "主显示器".into(),
            kind: ShareSourceKind::Display,
            is_primary: true,
            bounds: DisplayBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                coord_space,
            },
            scale_factor_pct: 100,
            thumb_data_url: None,
        }
    }
}

#[async_trait]
impl VideoCapturePort for MockVideoCapture {
    fn active_capture_source(&self) -> Option<CaptureSourceInfo> {
        self.active_source.lock().ok().and_then(|s| s.clone())
    }

    async fn list_sources(&self) -> Result<Vec<CaptureSourceInfo>, LlError> {
        Ok(vec![Self::default_primary_display()])
    }

    async fn start_capture(
        &self,
        source_kind: ShareSourceKind,
        source_id: &str,
        _preset: QualityPresetId,
    ) -> Result<CaptureSourceInfo, LlError> {
        self.capturing.store(true, Ordering::SeqCst);
        let mut src = Self::default_primary_display();
        src.kind = source_kind;
        src.id = source_id.to_owned();
        if let Ok(mut active) = self.active_source.lock() {
            *active = Some(src.clone());
        }
        Ok(src)
    }

    async fn stop_capture(&self) -> Result<(), LlError> {
        self.capturing.store(false, Ordering::SeqCst);
        if let Ok(mut active) = self.active_source.lock() {
            *active = None;
        }
        Ok(())
    }

    fn is_self_window_on_display(&self, display_id: &str) -> bool {
        display_id == "display-1"
    }
}

/// Clean default mock media engine ready for Wave 1-Merge replacement by `ll-media`.
#[derive(Default)]
pub struct MockMediaEngine {
    video_cb: Mutex<Option<EncodedVideoCallback>>,
    keyframe_requests: AtomicU32,
}

#[async_trait]
impl MediaEnginePort for MockMediaEngine {
    fn set_encoded_video_callback(&self, cb: Option<EncodedVideoCallback>) {
        if let Ok(mut guard) = self.video_cb.lock() {
            *guard = cb;
        }
    }

    async fn connect_peer(&self, _peer_id: &PeerId, _polite: bool) -> Result<(), LlError> {
        Ok(())
    }

    async fn disconnect_peer(&self, _peer_id: &PeerId) -> Result<(), LlError> {
        Ok(())
    }

    async fn set_share_preset(&self, _preset: QualityPresetId) -> Result<(), LlError> {
        Ok(())
    }

    fn set_video_encoder_preference(&self, _preference: ll_proto::VideoEncoderPreference) {}

    async fn set_viewer_preset(
        &self,
        _viewer_peer_id: &PeerId,
        _max_preset: QualityPresetId,
    ) -> Result<(), LlError> {
        Ok(())
    }

    async fn request_keyframe(&self) -> Result<(), LlError> {
        self.keyframe_requests.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn send_chat_text(
        &self,
        _peer_ids: &[PeerId],
        _msg_id: &str,
        _text: &str,
    ) -> Result<(), LlError> {
        Ok(())
    }

    async fn send_chat_image(
        &self,
        _peer_ids: &[PeerId],
        _msg_id: &str,
        _mime: &str,
        _bytes: &[u8],
    ) -> Result<(), LlError> {
        Ok(())
    }

    async fn send_ctrl_reliable(
        &self,
        _peer_id: &PeerId,
        _msg: &CtrlReliableMsg,
    ) -> Result<(), LlError> {
        Ok(())
    }

    async fn send_ctrl_realtime(
        &self,
        _peer_id: &PeerId,
        _pkt: &CtrlRealtimePacket,
    ) -> Result<(), LlError> {
        Ok(())
    }

    async fn collect_stats(&self) -> Option<MediaStatsSummary> {
        None
    }

    async fn shutdown_all(&self) {
        self.set_encoded_video_callback(None);
    }
}

type SharePcmFrame = (u64, u64, Vec<i16>);

/// Core runtime state managed by Tauri (`tauri::State<Arc<AppRuntime>>`).
pub struct AppRuntime {
    pub app_version: String,
    pub session: RwLock<RoomSession>,
    pub settings: RwLock<LocalSettings>,
    pub settings_path: PathBuf,
    pub active_nonce: RwLock<Option<String>>,
    pub raw_room_key: RwLock<Option<Zeroizing<String>>>,
    pub derived_room_id: RwLock<Option<String>>,
    pub audio: Arc<dyn AudioPipelinePort>,
    pub native_audio: Option<Arc<AudioPipeline<ll_audio::NativeAudioBackend>>>,
    pub capture: Arc<dyn VideoCapturePort>,
    pub real_capture: Option<Arc<CaptureManager<NativeCaptureBackend>>>,
    pub share_audio_pid: Mutex<Option<u32>>,
    pub selected_share_audio_pid: Mutex<Option<u32>>,
    pub share_audio_generation: AtomicU64,
    pub share_pcm_sender: Mutex<Option<mpsc::Sender<SharePcmFrame>>>,
    pub mic_generation: AtomicU64,
    pub mic_test: crate::mic_test::MicTestState,
    pub mic_test_request_generation: AtomicU64,
    pub audio_playout_generation: AtomicU64,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    voice_runtime: crate::voice_runtime::VoiceRuntime,

    pub media: Arc<dyn MediaEnginePort>,
    pub real_media: Option<Arc<MediaEngine>>,
    pub outbound_signal_rx: Option<SharedOutboundSignalRx>,
    pub inbound_media_rx: Option<SharedInboundMediaRx>,
    pub signaling_base_url: Option<String>,
    pub signaling: RwLock<Option<Arc<SignalingHandle>>>,
    pub room_op: AsyncMutex<()>,
    room_sync_gate: Mutex<()>,
    // Serializes native sender authorization and room/capture cancellation.
    local_sender_gate: Mutex<(u64, bool, usize)>,
    pub room_generation: tokio::sync::watch::Sender<u64>,
    pub room_reset: tokio::sync::Notify,
    pub room_reset_generation: AtomicU64,
    room_reset_transport: AtomicU64,
    pub video_channel_op: Mutex<()>,
    pub video_channel_generation: AtomicU32,
    pub video_channel_sent: AtomicU64,
    pub video_channel_failed: AtomicU64,
    pub video_ipc_flow: Mutex<crate::commands::VideoIpcFlow>,
    pub app_handle: RwLock<Option<AppHandle>>,
    pub mic_muted: Arc<AtomicBool>,
    pub peer_speaking_until_ms: Arc<Mutex<BTreeMap<PeerId, u64>>>,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub native_mic: Mutex<Option<ll_audio::NativeMicCapture>>,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub native_speaker: Arc<Mutex<Option<ll_audio::NativeSpeakerPlayback>>>,
    pub input: Arc<dyn InputInjectorPort>,
    pub power_monitor: Mutex<Option<ll_input::SessionPowerMonitor>>,
    pub pending_local_grant: Mutex<Option<(u64, crate::remote_safety::LocalGrantConsent)>>,
    pub grant_generation: AtomicU64,
    pub active_grant_generation: AtomicU64,
    pub pill_ready: AtomicBool,
    #[cfg(target_os = "windows")]
    native_pill: RwLock<Option<(u64, crate::remote_pill::WindowsMiniPillIdentity)>>,
    pub(crate) host_input_latency: crate::remote_safety::HostInputLatency,

    pub updater: Arc<dyn UpdaterPort>,
    pub update_op: AsyncMutex<()>,
    pub ctrl_input_seq: AtomicU32,
    pub(crate) control_latency: Mutex<crate::control_latency::ControlLatency>,
    pub(crate) controller_focus: crate::controller_focus::ControllerFocus,
    pub r2_updater: Option<Arc<R2Updater>>,
    pub wake_lock: Arc<WakeLockGuard>,
    pub timeline: RwLock<Vec<DiagTimelineEntry>>,
    pub started_at: Instant,
    pub output_switched_count: AtomicU32,
    reconnect: Mutex<ReconnectStats>,
    /// Most recent sanitized local diagnostic used to answer a peer's one-shot
    /// diagnostics request without touching UI state from a WebRTC callback.
    pub diagnostic_cache: Arc<RwLock<Option<String>>>,
    pub diagnostic_cache_at_ms: AtomicU64,
    pub latest_manifest: RwLock<Option<UpdateManifest>>,
    pub downloaded_installer_path: RwLock<Option<String>>,
    pub key_reveal_generation: AtomicU64,
    // Wave 3 subsystems
    pub gamepad_slots: Mutex<GamepadSlotManager>,
    pub gamepad_watchdog: Mutex<GamepadWatchdog>,
    pub v3: Mutex<crate::v3::Session>,
    pub v3_picker: tokio::sync::Semaphore,
    pub crash_store: CrashReportStore,
    pub crash_io: Mutex<()>,
}

/// Retains the share-only stop barrier while waiting for serialized cleanup.
/// A cancelled/finished stop cannot clear another room's barrier.
pub struct UserShareStop<'a> {
    runtime: &'a AppRuntime,
    room_generation: u64,
}
impl UserShareStop<'_> {
    pub fn is_current(&self) -> bool {
        *self.runtime.room_generation.borrow() == self.room_generation
    }
}
impl Drop for UserShareStop<'_> {
    fn drop(&mut self) {
        let mut gate = self
            .runtime
            .local_sender_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.is_current() {
            gate.2 = gate.2.saturating_sub(1);
        }
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReconnectStats {
    episodes: u64,
    attempts: u64,
    successes: u64,
    failures: u64,
    consecutive_failures: u64,
    active: bool,
    last_cause: Option<&'static str>,
    last_failure_code: Option<ErrorCode>,
    last_started_offset_ms: Option<u64>,
    last_success_offset_ms: Option<u64>,
    last_failure_offset_ms: Option<u64>,
    last_duration_ms: Option<u64>,
    total_downtime_ms: u64,
    #[serde(skip)]
    recent: std::collections::VecDeque<u64>,
}

impl ReconnectStats {
    fn finish(&mut self, now: u64) {
        if self.active {
            self.active = false;
            let duration = now.saturating_sub(self.last_started_offset_ms.unwrap_or(now));
            self.last_duration_ms = Some(duration);
            self.total_downtime_ms += duration;
        }
    }
}

impl AppRuntime {
    pub fn new_with_defaults(
        settings_path: PathBuf,
        download_dir: PathBuf,
        enable_os_hooks: bool,
    ) -> Self {
        let settings = load_settings(&settings_path);
        let update_base = option_env!("LL_UPDATE_BASE_URL")
            .map(str::to_owned)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                if enable_os_hooks {
                    Some(DEFAULT_R2_PUBLIC_BASE_URL.to_owned())
                } else {
                    None
                }
            });
        let mut upd_cfg =
            R2UpdaterConfig::new(update_base, env!("CARGO_PKG_VERSION"), download_dir);
        upd_cfg.skipped_version = settings.updater.skipped_version.clone();
        upd_cfg.snooze_until_ms = settings.updater.snooze_until_ms;

        let r2 = Arc::new(R2Updater::new(upd_cfg).expect("R2Updater rustls client initialization"));
        let updater_port: Arc<dyn UpdaterPort> = r2.clone();

        let native_audio = enable_os_hooks.then(|| Arc::new(AudioPipeline::new_native()));
        let audio: Arc<dyn AudioPipelinePort> = native_audio
            .as_ref()
            .map(|p| p.clone() as Arc<dyn AudioPipelinePort>)
            .unwrap_or_else(|| Arc::new(MockAudioPipeline::default()));

        let (capture, real_capture): (
            Arc<dyn VideoCapturePort>,
            Option<Arc<CaptureManager<NativeCaptureBackend>>>,
        ) = if enable_os_hooks {
            let mgr = Arc::new(CaptureManager::new_native());
            let port: Arc<dyn VideoCapturePort> = mgr.clone();
            (port, Some(mgr))
        } else {
            (Arc::new(MockVideoCapture::default()), None)
        };
        let diagnostic_cache = Arc::new(RwLock::new(None));
        let (media, real_media, outbound_signal_rx, inbound_media_rx) = if enable_os_hooks {
            let engine = Arc::new(MediaEngine::new(MediaEngineConfig::default()));
            let provider_cache = Arc::clone(&diagnostic_cache);
            engine.set_diagnostic_provider(Arc::new(move || {
                provider_cache.read().ok().and_then(|guard| guard.clone())
            }));
            engine.set_video_encoder_preference(settings.advanced.video_encoder);
            let out_rx = engine
                .take_outbound_signals()
                .map(|rx| Arc::new(AsyncMutex::new(rx)));
            let in_rx = engine
                .take_inbound_events()
                .map(|rx| Arc::new(AsyncMutex::new(Some(rx))));
            let port: Arc<dyn MediaEnginePort> = engine.clone();
            (port, Some(engine), out_rx, in_rx)
        } else {
            let port: Arc<dyn MediaEnginePort> = Arc::new(MockMediaEngine::default());
            (port, None, None, None)
        };
        if let (Some(cap_mgr), Some(engine)) = (&real_capture, &real_media) {
            let engine_for_frames = Arc::clone(engine);
            cap_mgr.set_frame_callback(Some(Arc::new(move |frame| {
                if frame.format == RawFrameFormat::Bgra {
                    let _ = engine_for_frames.push_bgra_video_frame(
                        frame.width,
                        frame.height,
                        &frame.i420_or_bgra,
                        frame.timestamp_us,
                    );
                }
            })));
            let engine_for_encoded = Arc::clone(&engine);
            cap_mgr.set_encoded_frame_callback(Some(Arc::new(move |frame| {
                // Windows selects the PreEncoded sender before SetTrack/offer
                // creation. Do not reattach the track for every encoded frame:
                // that would reset the encoder and can prevent RTP output.
                let _ = engine_for_encoded.push_encoded_h264_frame(
                    frame.width,
                    frame.height,
                    &frame.annex_b,
                    frame.timestamp_us,
                    frame.keyframe,
                );
            })));
            let engine_for_feedback = Arc::clone(engine);
            cap_mgr.set_encode_feedback_callback(Some(Arc::new(move || {
                engine_for_feedback.take_native_encode_feedback()
            })));
        }
        let signaling_base_url = if enable_os_hooks {
            Some(
                option_env!("LL_SIGNALING_BASE_URL")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(DEFAULT_SIGNALING_BASE_URL)
                    .to_owned(),
            )
        } else {
            None
        };
        let input: Arc<dyn InputInjectorPort> = if enable_os_hooks {
            create_native_injector().into()
        } else {
            Arc::new(MockInputInjector::new(Self::current_platform()))
        };

        let mut rt = Self::with_ports(
            env!("CARGO_PKG_VERSION").to_owned(),
            settings_path,
            settings,
            audio,
            capture,
            media,
            updater_port,
            Some(r2),
            enable_os_hooks,
        );
        rt.native_audio = native_audio;
        rt.real_capture = real_capture;
        rt.real_media = real_media;
        rt.outbound_signal_rx = outbound_signal_rx;
        rt.inbound_media_rx = inbound_media_rx;
        rt.diagnostic_cache = diagnostic_cache;
        rt.signaling_base_url = signaling_base_url;
        rt.input = input;
        rt
    }

    /// Dependency injection constructor used by tests and `Wave 1-Merge` (`W1-M1`).
    #[allow(clippy::too_many_arguments)]
    pub fn with_ports(
        app_version: String,
        settings_path: PathBuf,
        settings: LocalSettings,
        audio: Arc<dyn AudioPipelinePort>,
        capture: Arc<dyn VideoCapturePort>,
        media: Arc<dyn MediaEnginePort>,
        updater: Arc<dyn UpdaterPort>,
        r2_updater: Option<Arc<R2Updater>>,
        enable_os_hooks: bool,
    ) -> Self {
        Self {
            app_version,
            session: RwLock::new(RoomSession::new()),
            settings: RwLock::new(settings),
            crash_io: Mutex::new(()),
            crash_store: CrashReportStore::new(
                settings_path
                    .parent()
                    .map(|p| p.join("crash-reports.json"))
                    .unwrap_or_else(|| PathBuf::from("crash-reports.json")),
            ),
            settings_path,
            active_nonce: RwLock::new(None),
            raw_room_key: RwLock::new(None),
            derived_room_id: RwLock::new(None),
            audio,
            native_audio: None,
            capture,
            real_capture: None,
            share_audio_pid: Mutex::new(None),
            selected_share_audio_pid: Mutex::new(None),
            share_audio_generation: AtomicU64::new(0),
            share_pcm_sender: Mutex::new(None),
            mic_generation: AtomicU64::new(0),
            mic_test: crate::mic_test::MicTestState::default(),
            mic_test_request_generation: AtomicU64::new(0),
            audio_playout_generation: AtomicU64::new(0),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            voice_runtime: crate::voice_runtime::VoiceRuntime::default(),

            media,
            real_media: None,
            outbound_signal_rx: None,
            inbound_media_rx: None,
            signaling_base_url: None,
            signaling: RwLock::new(None),
            room_op: AsyncMutex::new(()),
            room_sync_gate: Mutex::new(()),
            local_sender_gate: Mutex::new((0, false, 0)),
            room_generation: tokio::sync::watch::channel(0).0,
            room_reset: tokio::sync::Notify::new(),
            room_reset_generation: AtomicU64::new(0),
            room_reset_transport: AtomicU64::new(0),
            video_channel_op: Mutex::new(()),
            video_channel_generation: AtomicU32::new(0),
            video_channel_sent: AtomicU64::new(0),
            video_channel_failed: AtomicU64::new(0),
            video_ipc_flow: Mutex::new(crate::commands::VideoIpcFlow::default()),
            app_handle: RwLock::new(None),
            mic_muted: Arc::new(AtomicBool::new(true)),
            peer_speaking_until_ms: Arc::new(Mutex::new(BTreeMap::new())),
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            native_mic: Mutex::new(None),
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            native_speaker: Arc::new(Mutex::new(None)),
            input: Arc::new(MockInputInjector::new(Self::current_platform())),
            power_monitor: Mutex::new(None),
            pending_local_grant: Mutex::new(None),
            grant_generation: AtomicU64::new(1),
            active_grant_generation: AtomicU64::new(0),
            pill_ready: AtomicBool::new(false),
            #[cfg(target_os = "windows")]
            native_pill: RwLock::new(None),
            host_input_latency: crate::remote_safety::HostInputLatency::default(),
            updater,
            update_op: AsyncMutex::new(()),
            ctrl_input_seq: AtomicU32::new(1),
            control_latency: Mutex::new(crate::control_latency::ControlLatency::default()),
            controller_focus: crate::controller_focus::ControllerFocus::default(),
            r2_updater,
            wake_lock: Arc::new(WakeLockGuard::new(enable_os_hooks)),
            timeline: RwLock::new(Vec::new()),
            started_at: Instant::now(),
            output_switched_count: AtomicU32::new(0),
            reconnect: Mutex::default(),
            diagnostic_cache: Arc::new(RwLock::new(None)),
            diagnostic_cache_at_ms: AtomicU64::new(0),
            latest_manifest: RwLock::new(None),
            downloaded_installer_path: RwLock::new(None),
            key_reveal_generation: AtomicU64::new(0),
            gamepad_slots: Mutex::new(GamepadSlotManager::new()),
            gamepad_watchdog: Mutex::new(GamepadWatchdog::new()),
            v3: Mutex::new(crate::v3::Session::default()),
            v3_picker: tokio::sync::Semaphore::new(1),
        }
    }

    pub fn current_platform() -> Platform {
        #[cfg(target_os = "windows")]
        {
            Platform::Windows
        }
        #[cfg(not(target_os = "windows"))]
        {
            Platform::Macos
        }
    }

    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Remote-control watchdog time must not depend on wall-clock adjustments.
    pub(crate) fn control_now_ms(&self) -> u64 {
        self.started_at
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    pub fn rotate_nonce(&self) -> String {
        let nonce = generate_session_nonce();
        if let Ok(mut guard) = self.active_nonce.write() {
            *guard = Some(nonce.clone());
        }
        nonce
    }

    pub fn clear_nonce(&self) {
        if let Ok(mut guard) = self.active_nonce.write() {
            *guard = None;
        }
    }

    pub fn record_event(&self, level: &str, event: &str, code: Option<ErrorCode>) {
        if let Ok(mut tl) = self.timeline.write() {
            if tl.len() >= 256 {
                tl.remove(0);
            }
            let code_str = code.and_then(|c| {
                serde_json::to_value(c)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
            });
            tl.push(DiagTimelineEntry {
                ts_offset_ms: self.started_at.elapsed().as_millis() as u64,
                level: level.to_owned(),
                event: event.to_owned(),
                code: code_str,
            });
        }
    }

    fn reconnect_stats(&self) -> std::sync::MutexGuard<'_, ReconnectStats> {
        self.reconnect.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Driver updates run under with_current_room_sync. Never export raw WebSocket errors.
    pub fn reconnect_started(&self, reason: &str) {
        let cause = match reason {
            "local reset" => "local_reset",
            "driver ended" => "driver_ended",
            "ws stream closed" => "stream_closed",
            s if s.starts_with("ws heartbeat failed:") => "heartbeat_write",
            s if s.starts_with("ws error:") => "socket_error",
            s if s.starts_with("ws send failed:")
                || s.starts_with("ws rtc_signal send failed:") =>
            {
                "socket_write"
            }
            s if s.starts_with("closed (") || s == "closed by remote" => "remote_close",
            _ => "unknown",
        };
        let mut stats = self.reconnect_stats();
        let now = self.control_now_ms();
        stats.episodes += 1;
        stats.active = true;
        stats.last_cause = Some(cause);
        stats.last_started_offset_ms = Some(now);
        stats.recent.retain(|t| now.saturating_sub(*t) < 300_000);
        stats.recent.push_back(now);
        self.record_event("warn", &format!("signaling.disconnected.{cause}"), None);
    }

    pub fn reconnect_attempt_started(&self) {
        self.reconnect_stats().attempts += 1;
        self.record_event("info", "signaling.reconnect_attempt", None);
    }

    pub fn reconnect_attempt_failed(&self, code: ErrorCode) {
        let mut stats = self.reconnect_stats();
        stats.failures += 1;
        stats.consecutive_failures += 1;
        stats.last_failure_offset_ms = Some(self.control_now_ms());
        stats.last_failure_code = Some(code);
        self.record_event("warn", "signaling.reconnect_failed", Some(code));
    }

    pub fn reconnect_succeeded(&self) {
        let mut stats = self.reconnect_stats();
        let now = self.control_now_ms();
        stats.successes += 1;
        stats.consecutive_failures = 0;
        stats.last_success_offset_ms = Some(now);
        stats.finish(now);
        self.record_event("info", "signaling.reconnected", None);
    }

    fn reconnect_diagnostics(&self) -> Value {
        let stats = self.reconnect_stats();
        let now = self.control_now_ms();
        let mut report = json!(&*stats);
        let elapsed = if stats.active {
            now.saturating_sub(stats.last_started_offset_ms.unwrap_or(now))
        } else {
            0
        };
        report["currentDowntimeMs"] = json!(elapsed);
        report["totalDowntimeMs"] = json!(stats.total_downtime_ms + elapsed);
        report["episodesLast5Min"] = json!(stats
            .recent
            .iter()
            .filter(|&&t| now.saturating_sub(t) < 300_000)
            .count());
        report
    }

    pub fn refresh_wake_lock(&self) {
        if let Ok(session) = self.session.read() {
            // Keep the session read lock until resource transition completes:
            // a delayed active snapshot cannot reacquire after room teardown.
            let in_room = matches!(session.phase, RoomPhase::Active | RoomPhase::Reconnecting);
            let mic_open = !session.local_voice.muted;
            let sharing = session
                .coord
                .as_ref()
                .is_some_and(|c| c.share.status == ShareCoordStatus::Active);
            self.wake_lock.set_needed(in_room && (mic_open || sharing));
        } else {
            self.wake_lock.set_needed(false);
        }
    }

    pub fn ui_snapshot(&self) -> AppUiSnapshot {
        self.session
            .read()
            .map(|s| s.ui_snapshot())
            .unwrap_or_default()
    }

    pub fn validate_video_epoch(&self, share_epoch: ll_proto::ShareEpoch) -> Result<(), LlError> {
        let session = self
            .session
            .read()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if share_epoch == 0
            || session.phase != RoomPhase::Active
            || !session.coord.as_ref().is_some_and(|c| {
                c.share.status == ShareCoordStatus::Active
                    && c.share.share_epoch == share_epoch
                    && c.share.sharer_peer_id.is_some()
            })
        {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "video share epoch is not active",
            ));
        }
        Ok(())
    }

    /// Return only local pixels while the exact share authority is still live.
    pub fn local_preview_packet(&self, epoch: u32) -> Option<Vec<u8>> {
        let gate = self.local_sender_gate.lock().ok()?;
        if gate.1 || gate.2 != 0 || epoch == 0 {
            return None;
        }
        let session = self.session.read().ok()?;
        if session.phase != RoomPhase::Active
            || !session.coord.as_ref().is_some_and(|c| {
                c.share.status == ShareCoordStatus::Active
                    && c.share.share_epoch == epoch
                    && session.self_peer_id.is_some()
                    && c.share.sharer_peer_id == session.self_peer_id
            })
        {
            return None;
        }
        self.real_capture.as_ref()?.local_preview_packet(epoch)
    }

    pub fn detach_video_channel(&self, expected: Option<u32>) {
        let Ok(_lock) = self.video_channel_op.lock() else {
            return;
        };
        let generation = self.video_channel_generation.load(Ordering::Acquire);
        if expected.is_some_and(|id| id != generation) {
            return;
        }
        self.video_channel_generation.fetch_add(1, Ordering::AcqRel);
        self.media.set_encoded_video_callback(None);
    }

    pub fn set_app_handle(&self, handle: AppHandle) {
        if let Ok(mut guard) = self.app_handle.write() {
            *guard = Some(handle);
        }
    }

    pub fn emit_current_snapshot(&self) {
        let snap = self.ui_snapshot();
        if let Ok(guard) = self.app_handle.read() {
            if let Some(app) = guard.as_ref() {
                let _ = app.emit(EVENT_STATE_SNAPSHOT, &snap);
            }
        }
    }

    pub fn emit_custom_event<S: Serialize + Clone>(&self, event: &str, payload: S) {
        if let Ok(guard) = self.app_handle.read() {
            if let Some(app) = guard.as_ref() {
                if event == EVENT_MEDIA_STATS || event == EVENT_AUDIO_LEVELS {
                    if let Ok(mut value) = serde_json::to_value(payload) {
                        if let Some(obj) = value.as_object_mut() {
                            obj.entry("roomSessionId".to_owned())
                                .or_insert_with(|| json!(self.ui_snapshot().img_base_url));
                        }
                        let _ = app.emit(event, value);
                    }
                } else {
                    let _ = app.emit(event, payload);
                }
            }
        }
    }

    pub fn effective_signaling_base_url(&self) -> Option<String> {
        let custom = self
            .settings
            .read()
            .ok()
            .and_then(|s| s.advanced.custom_signaling_url.clone())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        custom.or_else(|| self.signaling_base_url.clone())
    }

    pub fn has_live_signaling(&self) -> bool {
        self.signaling.read().map(|g| g.is_some()).unwrap_or(false)
    }

    pub fn send_signaling(&self, msg_type: &str, payload: Value) -> bool {
        let handle = self.signaling.read().ok().and_then(|g| g.clone());
        match handle {
            Some(h) => h.send_envelope(msg_type, payload).is_ok(),
            None => false,
        }
    }

    pub fn send_signaling_checked(
        &self,
        msg_type: &str,
        payload: serde_json::Value,
    ) -> Result<(), LlError> {
        if self.send_signaling(msg_type, payload) {
            Ok(())
        } else {
            Err(LlError::new(ErrorCode::SignalingTimeout))
        }
    }

    pub fn begin_room_operation(&self) -> u64 {
        self.controller_focus.invalidate(false);
        self.stop_mic_test();
        let _sync = self
            .room_sync_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut gate = self
            .local_sender_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        gate.1 = false;
        gate.2 = 0;
        gate.0 = gate.0.wrapping_add(1);
        if let Some(capture) = &self.real_capture {
            capture.clear_local_preview();
        }
        *self.reconnect_stats() = ReconnectStats::default();
        let mut generation = 0;
        self.room_generation.send_modify(|g| {
            *g = g.wrapping_add(1);
            generation = *g;
        });
        if let Some(media) = &self.real_media {
            media.set_inbound_host_generation(generation);
        }
        generation
    }

    pub fn invalidate_room_operation(&self) {
        self.controller_focus.invalidate(false);
        self.stop_mic_test();
        let _sync = self
            .room_sync_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut gate = self
            .local_sender_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.reconnect_stats().finish(self.control_now_ms());
        gate.1 = true;
        gate.0 = gate.0.wrapping_add(1);
        self.room_generation.send_modify(|g| *g = g.wrapping_add(1));
        if let Some(media) = &self.real_media {
            media.set_inbound_host_generation(*self.room_generation.borrow());
        }
        self.close_local_sender_locked();
        self.mic_generation.fetch_add(1, Ordering::SeqCst);
        self.mic_muted.store(true, Ordering::Release);
    }

    /// Synchronously fence old signaling events against cancellation/new join.
    pub fn with_current_room_sync<T>(
        &self,
        generation: u64,
        apply: impl FnOnce() -> T,
    ) -> Option<T> {
        let _sync = self.room_sync_gate.lock().ok()?;
        if *self.room_generation.borrow() != generation {
            return None;
        }
        Some(apply())
    }

    /// Reconnect only the room whose current transport failed. A stale Notify
    /// permit from a departed room must not reset a newly joined room.
    pub fn request_room_reset(&self, generation: u64) -> bool {
        self.request_room_reset_impl(generation, 0, false, || true)
    }

    fn request_room_reset_impl(
        &self,
        generation: u64,
        transport: u64,
        allow_pending: bool,
        still_current: impl FnOnce() -> bool,
    ) -> bool {
        self.with_current_room_sync(generation, || {
            let phase = self.ui_snapshot().phase;
            if !still_current()
                || !(phase == RoomPhase::Active
                    || (allow_pending
                        && matches!(phase, RoomPhase::Connecting | RoomPhase::Reconnecting)))
            {
                return false;
            }
            self.room_reset_generation
                .store(generation, Ordering::Release);
            self.room_reset_transport
                .store(transport, Ordering::Release);
            // Notify retains a permit even if the signaling driver has not been installed.
            self.room_reset.notify_one();
            true
        })
        .unwrap_or(false)
    }

    fn request_overload_reset(&self, stamp: &ll_media::inbound::InboundStamp) -> bool {
        self.request_room_reset_impl(
            stamp.host_generation(),
            stamp.transport_generation(),
            true,
            || stamp.is_current(),
        )
    }

    /// Driver consumes only a reset for its exact room and (for ingress overloads)
    /// its current transport. A normal/manual reset is not transport-specific.
    pub fn room_reset_matches(&self, generation: u64) -> bool {
        self.with_current_room_sync(generation, || {
            if self.room_reset_generation.load(Ordering::Acquire) != generation {
                return false;
            }
            let transport = self.room_reset_transport.load(Ordering::Acquire);
            transport == 0
                || self
                    .real_media
                    .as_ref()
                    .is_some_and(|media| media.inbound_transport_generation() == transport)
        })
        .unwrap_or(false)
    }

    pub fn close_signaling(&self) {
        if let Ok(mut guard) = self.signaling.write() {
            if let Some(handle) = guard.take() {
                handle.close();
            }
        }
    }

    /// Deliberate user leave/window close is distinct from a reconnectable
    /// transport shutdown. The server may immediately remove this member.
    pub fn leave_signaling(&self) {
        if let Ok(mut guard) = self.signaling.write() {
            if let Some(handle) = guard.take() {
                handle.leave();
            }
        }
    }

    /// Peer capabilities describe implemented protocol support. Runtime
    /// permission gates are checked independently and are never advertised as
    /// a grant, since OS permission may change while a room is active.
    pub fn supports_native_control(&self) -> bool {
        cfg!(any(target_os = "macos", target_os = "windows")) && self.real_media.is_some()
    }

    /// The same fail-closed readiness used on authorization and input
    /// injection, with an actionable diagnostic for local permission failures.
    pub fn host_control_blocker(&self) -> Option<ErrorCode> {
        self.host_control_blocker_timed(&mut crate::remote_safety::HostInputTiming::default())
    }

    fn host_control_blocker_timed(
        &self,
        timing: &mut crate::remote_safety::HostInputTiming,
    ) -> Option<ErrorCode> {
        if !self.supports_native_control() {
            return Some(ErrorCode::CtrlHotkeyConflict);
        }
        let started = Instant::now();
        let screen = self
            .real_capture
            .as_ref()
            .is_some_and(|c| c.has_screen_capture_permission());
        if !screen {
            timing.permission_check_us = Some(crate::remote_safety::elapsed_us(started));
            return Some(ErrorCode::ScreenPermDenied);
        }
        #[cfg(target_os = "macos")]
        if !ll_input::mac_inject::is_accessibility_trusted() {
            timing.permission_check_us = Some(crate::remote_safety::elapsed_us(started));
            return Some(ErrorCode::CtrlAccessibilityDenied);
        }
        timing.permission_check_us = Some(crate::remote_safety::elapsed_us(started));
        let registered = self
            .session
            .read()
            .map(|s| s.guard.host_hotkey_registered && s.pending_remote_releases.is_empty())
            .unwrap_or(false);
        let monitor = self
            .power_monitor
            .lock()
            .map(|m| m.is_some())
            .unwrap_or(false);
        if !registered || !monitor || !self.pill_ready.load(Ordering::Acquire) {
            return Some(ErrorCode::CtrlHotkeyConflict);
        }
        None
    }

    pub fn can_host_control(&self) -> bool {
        self.host_control_blocker().is_none()
    }

    fn can_accept_native_input_timed(
        &self,
        timing: &mut crate::remote_safety::HostInputTiming,
    ) -> bool {
        let generation = self.grant_generation.load(Ordering::Acquire);
        if self.host_control_blocker_timed(timing).is_some()
            || self.active_grant_generation.load(Ordering::Acquire) != generation
        {
            return false;
        }
        let active = self
            .session
            .read()
            .map(|s| {
                s.guard.status == ll_room::GuardStatus::Active
                    && s.local_control.mini_pill_visible
                    && s.guard.pill_rect.is_some()
            })
            .unwrap_or(false);
        if !active {
            return false;
        }
        // Preserve the live visibility gate. A cached atomic is not a proof
        // that the safety UI is still visible; Tauri has no hide event here.
        let started = Instant::now();
        #[cfg(target_os = "windows")]
        let visible = self.native_pill_visible_for(generation);
        #[cfg(not(target_os = "windows"))]
        let visible = self
            .app_handle
            .read()
            .ok()
            .and_then(|g| g.clone())
            .and_then(|app| {
                use tauri::Manager;
                app.get_webview_window(crate::remote_pill::MINI_PILL_LABEL)
            })
            .is_some_and(|w| w.is_visible().unwrap_or(false));
        timing.window_visibility_us = Some(crate::remote_safety::elapsed_us(started));
        // The generation may have been invalidated while the OS query ran.
        visible && self.grant_generation.load(Ordering::Acquire) == generation
    }

    #[cfg(target_os = "windows")]
    fn native_pill_visible_for(&self, generation: u64) -> bool {
        self.native_pill.read().is_ok_and(|pill| {
            pill.as_ref().is_some_and(|(bound_generation, identity)| {
                *bound_generation == generation && identity.is_live_visible()
            })
        })
    }

    pub fn hide_control_pill(&self) {
        #[cfg(target_os = "windows")]
        if let Ok(mut pill) = self.native_pill.write() {
            // Drop removes only this identity's cookie; no OS visibility is
            // accepted when the slot is absent. Release before the UI dispatch.
            drop(pill.take());
        }
        if let Ok(handle) = self.app_handle.read() {
            if let Some(app) = handle.as_ref() {
                crate::remote_pill::hide_mini_pill(app);
            }
        }
        if let Ok(mut session) = self.session.write() {
            session.guard.update_pill_rect(None);
            session.local_control.mini_pill_visible = false;
        }
    }

    pub fn clear_local_grant(&self) {
        self.grant_generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut pending) = self.pending_local_grant.lock() {
            *pending = None;
        }
        self.hide_control_pill();
    }

    pub async fn prepare_control_grant(
        &self,
        controller: PeerId,
        scope: ll_proto::ControlScopeMask,
        display_id: &str,
        share_epoch: u32,
        expected_epoch: u32,
    ) -> Result<(), LlError> {
        let generation = self.grant_generation.load(Ordering::Acquire);
        if scope != ll_proto::SCOPE_KM {
            return Err(LlError::new(ErrorCode::CtrlPrivilegeEscalation));
        }
        if let Some(blocker) = self.host_control_blocker() {
            return Err(LlError::new(blocker));
        }
        let source = self
            .capture
            .list_sources()
            .await?
            .into_iter()
            .find(|source| source.id == display_id && source.kind == ShareSourceKind::Display)
            .ok_or_else(|| LlError::new(ErrorCode::CtrlWindowOnlyDeny))?;
        let handle = self
            .app_handle
            .read()
            .map_err(|_| LlError::new(ErrorCode::Internal))?
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::Internal))?;
        // All three callers (approve, direct grant, resume) hold room_op for
        // this whole preparation. A failed preparation can clean up its shown
        // pill without racing another local grant preparation.
        let pill = match crate::remote_pill::show_mini_pill_on_display(&handle, source.bounds).await
        {
            Ok(Some(pill)) => pill,
            Ok(None) => {
                self.hide_control_pill();
                return Err(LlError::new(ErrorCode::CtrlHotkeyConflict));
            }
            Err(err) => {
                self.hide_control_pill();
                return Err(LlError::with_detail(
                    ErrorCode::CtrlHotkeyConflict,
                    err.to_string(),
                ));
            }
        };
        let result = (|| {
            let mut pending = self
                .pending_local_grant
                .lock()
                .map_err(|_| LlError::new(ErrorCode::Internal))?;
            if self.grant_generation.load(Ordering::Acquire) != generation {
                return Err(LlError::new(ErrorCode::InvalidState));
            }
            let mut session = self
                .session
                .write()
                .map_err(|_| LlError::new(ErrorCode::Internal))?;
            let host = session
                .self_peer_id
                .clone()
                .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
            #[cfg(target_os = "windows")]
            {
                let mut native = self
                    .native_pill
                    .write()
                    .map_err(|_| LlError::new(ErrorCode::Internal))?;
                *native = Some((generation, pill.native_identity));
            }
            session.guard.update_pill_rect(Some(pill.bounds));
            session.local_control.mini_pill_visible = true;
            *pending = Some((
                generation,
                crate::remote_safety::LocalGrantConsent {
                    host_peer_id: host,
                    controller_peer_id: controller,
                    granted_scope: scope,
                    locked_display: source.bounds,
                    source_display_id: display_id.to_owned(),
                    share_epoch,
                    expected_epoch,
                },
            ));
            Ok(())
        })();
        if result.is_err() {
            self.hide_control_pill();
        }
        result
    }

    pub fn has_pending_local_grant(&self, expected_epoch: u32) -> bool {
        self.pending_local_grant
            .lock()
            .map(|p| {
                p.as_ref().is_some_and(|(generation, p)| {
                    *generation == self.grant_generation.load(Ordering::Acquire)
                        && p.expected_epoch == expected_epoch
                })
            })
            .unwrap_or(false)
    }

    pub fn on_control_pill_rect(&self, rect: Option<DisplayBounds>) {
        let pending_display = self
            .pending_local_grant
            .lock()
            .ok()
            .and_then(|p| p.as_ref().map(|(_, p)| p.locked_display));
        let mut revoked = false;
        let mut invalid_pending = false;
        let mut epoch = 0;
        {
            if let Ok(mut session) = self.session.write() {
                let display = session.guard.locked_display.or(pending_display);
                let valid = display.zip(rect).is_some_and(|(outer, inner)| {
                    inner.coord_space == outer.coord_space
                        && inner.width > 0
                        && inner.height > 0
                        && inner
                            .x
                            .checked_add(inner.width - 1)
                            .zip(inner.y.checked_add(inner.height - 1))
                            .is_some_and(|(x, y)| {
                                outer.contains(inner.x, inner.y) && outer.contains(x, y)
                            })
                });
                if display.is_some() {
                    if !valid {
                        invalid_pending = pending_display.is_some();
                        self.grant_generation.fetch_add(1, Ordering::SeqCst);
                        session.guard.update_pill_rect(None);
                        session.local_control.mini_pill_visible = false;
                        if session.guard.status != ll_room::GuardStatus::Idle {
                            epoch = session
                                .coord
                                .as_ref()
                                .map(|c| c.control.control_epoch)
                                .unwrap_or(0);
                            let _ = crate::remote_safety::revoke_locked(
                                &mut session,
                                self.input.as_ref(),
                                ll_room::RevokeReason::EmergencyHotkey,
                            );
                            revoked = true;
                        }
                    } else {
                        session.guard.update_pill_rect(rect);
                    }
                }
            }
        }
        if invalid_pending || revoked {
            self.clear_local_grant();
            if revoked {
                self.notify_remote_revoked(epoch, "pill_invalid");
            }
        }
    }

    /// Apply only an exact locally approved grant, and withdraw native rights on every incompatible coordinator transition.
    pub fn apply_authoritative_snapshot(&self, snapshot: ll_proto::RoomCoordSnapshot) {
        use ll_proto::ControlCoordStatus;
        let mut revoke = false;
        let mut hide = false;
        let mut error = None;
        let mut reset_controller_cursor = false;
        let eligible = self.can_host_control();
        let mut pending_slot = self.pending_local_grant.lock().ok();
        let pending = pending_slot.as_mut().and_then(|slot| {
            if slot
                .as_ref()
                .is_some_and(|(_, p)| snapshot.control.control_epoch >= p.expected_epoch)
            {
                slot.take()
            } else {
                None
            }
        });
        let epoch = snapshot.control.control_epoch;
        if let Ok(mut session) = self.session.write() {
            let local_host = snapshot.control.host_peer_id.is_some()
                && snapshot.control.host_peer_id == session.self_peer_id;
            if let Some((generation, consent)) = pending {
                #[cfg(target_os = "windows")]
                let eligible = eligible && self.native_pill_visible_for(generation);
                let result =
                    if eligible && self.grant_generation.load(Ordering::Acquire) == generation {
                        crate::remote_safety::activate_confirmed_grant(
                            &mut session,
                            self.input.as_ref(),
                            consent,
                            &snapshot,
                            self.control_now_ms(),
                        )
                    } else {
                        Err(LlError::new(ErrorCode::CtrlHotkeyConflict))
                    };
                if let Err(err) = result {
                    error = Some(err);
                    revoke = local_host;
                    hide = true;
                } else {
                    self.active_grant_generation
                        .store(generation, Ordering::Release);
                }
            } else {
                match crate::remote_safety::reconcile_authoritative_control(
                    &mut session,
                    self.input.as_ref(),
                    &snapshot,
                ) {
                    Ok(changed) => hide = changed,
                    Err(err) => {
                        error = Some(err);
                        hide = true;
                        revoke = local_host;
                    }
                }
                let pause_ack_pending = session.guard.status == ll_room::GuardStatus::Paused
                    && snapshot.control.control_epoch.checked_add(1)
                        == Some(session.guard.control_epoch)
                    && snapshot.control.controller_peer_id == session.guard.controller_peer_id
                    && !hide;
                if local_host
                    && snapshot.control.status == ControlCoordStatus::Active
                    && session.guard.status != ll_room::GuardStatus::Active
                    && !pause_ack_pending
                {
                    revoke = true;
                    hide = true;
                }
            }
            let binding_changed = session.coord.as_ref().is_none_or(|old| {
                old.control.control_epoch != snapshot.control.control_epoch
                    || old.control.status != snapshot.control.status
                    || old.control.controller_peer_id != snapshot.control.controller_peer_id
                    || old.control.host_peer_id != snapshot.control.host_peer_id
                    || old.share.share_epoch != snapshot.share.share_epoch
                    || old.share.sharer_peer_id != snapshot.share.sharer_peer_id
            });
            if binding_changed {
                let next_controller = snapshot.control.status == ControlCoordStatus::Active
                    && snapshot.control.controller_peer_id.is_some()
                    && snapshot.control.controller_peer_id == session.self_peer_id
                    && snapshot.share.status == ShareCoordStatus::Active
                    && snapshot.control.host_peer_id == snapshot.share.sharer_peer_id;
                let new_grant = session.coord.as_ref().is_none_or(|old| {
                    old.control.control_epoch != snapshot.control.control_epoch
                        || old.control.status != ControlCoordStatus::Active
                        || old.control.controller_peer_id != snapshot.control.controller_peer_id
                });
                let token = self
                    .controller_focus
                    .invalidate(next_controller && new_grant);
                let _ = session.set_control_focus(false, false);
                session.local_control.focus_generation = token;
                reset_controller_cursor = true;
            }
            session.apply_coord_snapshot(snapshot);
            if session.guard.status == ll_room::GuardStatus::Paused {
                session.local_control.view_mode = ll_proto::ControlViewMode::HostPaused;
            }
            if revoke {
                session.local_control.view_mode = ll_proto::ControlViewMode::None;
            }
        }
        drop(pending_slot);
        if reset_controller_cursor {
            if let Ok(handle) = self.app_handle.read() {
                if let Some(app) = handle.as_ref() {
                    use tauri::Manager;
                    if let Some(win) = app.get_webview_window("main") {
                        let _ = win.set_cursor_grab(false);
                        let _ = win.set_cursor_visible(true);
                    }
                }
            }
        }
        if hide {
            self.hide_control_pill();
        }
        if let Some(err) = error {
            self.emit_custom_event("ll://signaling_error", err);
        }
        if revoke {
            let _ = self.send_signaling_checked(
                "ctrl_revoke",
                json!({"controlEpoch":epoch,"reason":"local_safety_gate","nextLevel":"L2"}),
            );
        }
    }

    pub fn controller_blur(self: &Arc<Self>) {
        if !self.controller_focused()
            && !self.controller_focus.pending_focus()
            && self.controller_focus.ready()
        {
            return;
        }
        let target = self.controller_target();
        if target.is_none() {
            return;
        }
        let token = self.begin_controller_transition();
        self.emit_current_snapshot();
        if let Some(target) = target {
            let rt = Arc::clone(self);
            tauri::async_runtime::spawn(async move {
                if let Err(err) = rt
                    .controller_focus_request(target, token, false, None)
                    .await
                {
                    // A newer transition can supersede this blur; don't emit a
                    // stale error or change the newer lease.
                    if rt.controller_focus.is_current(token) {
                        rt.emit_custom_event("ll://signaling_error", err);
                    }
                }
            });
        }
    }

    pub fn emergency_remote_stop(&self) {
        self.grant_generation.fetch_add(1, Ordering::SeqCst);
        let pending = self
            .pending_local_grant
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .is_some();
        let snapshot = self.ui_snapshot();
        let host = snapshot.coord.as_ref().is_some_and(|c| {
            c.control.host_peer_id.is_some() && c.control.host_peer_id == snapshot.self_peer_id
        });
        let guard_active = self
            .session
            .read()
            .map(|s| s.guard.status != ll_room::GuardStatus::Idle)
            .unwrap_or(false);
        if !host && !guard_active {
            if pending {
                self.hide_control_pill();
            }
            return;
        }
        let epoch = snapshot
            .coord
            .as_ref()
            .map(|c| c.control.control_epoch)
            .unwrap_or(0);
        if let Err(err) = crate::remote_safety::emergency_stop(&self.session, self.input.as_ref()) {
            self.emit_custom_event("ll://signaling_error", err);
        }
        self.notify_remote_revoked(epoch, "emergency_hotkey");
    }

    fn notify_remote_revoked(&self, epoch: u32, reason: &str) {
        let _ = self.send_signaling_checked(
            "ctrl_revoke",
            json!({
                "controlEpoch": epoch, "reason":reason, "nextLevel":"L2"
            }),
        );
        self.clear_local_grant();
        self.emit_current_snapshot();
    }

    pub fn start_power_monitor(self: &Arc<Self>) {
        if self.real_media.is_none() {
            return;
        }
        let weak = Arc::downgrade(self);
        let monitor = ll_input::SessionPowerMonitor::start(Arc::new(move |_| {
            let Some(rt) = weak.upgrade() else {
                return;
            };
            let generation = {
                let mut gate = rt
                    .local_sender_gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                gate.0 = gate.0.wrapping_add(1);
                gate.1 = true;
                rt.close_local_sender_locked();
                *rt.room_generation.borrow()
            };
            rt.emergency_remote_stop();
            tauri::async_runtime::spawn(async move {
                let _op = rt.room_op.lock().await;
                if *rt.room_generation.borrow() != generation {
                    return;
                }
                let snap = rt.ui_snapshot();
                rt.stop_local_share().await;
                if let Some(coord) = snap.coord.filter(|c| {
                    c.share.status == ShareCoordStatus::Active
                        && c.share.sharer_peer_id == snap.self_peer_id
                }) {
                    let _ = rt.send_signaling_checked(
                        "share_stop",
                        json!({"shareEpoch":coord.share.share_epoch,"reason":"host_lock_sleep"}),
                    );
                }
                {
                    let mut gate = rt
                        .local_sender_gate
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if *rt.room_generation.borrow() == generation {
                        gate.1 = false;
                    }
                }
                rt.emit_current_snapshot();
            });
        }));
        match monitor {
            Ok(monitor) => {
                if let Ok(mut slot) = self.power_monitor.lock() {
                    *slot = Some(monitor);
                }
            }
            Err(err) => {
                if let Ok(mut session) = self.session.write() {
                    session.guard.set_hotkey_registered(false);
                }
                self.emit_custom_event("ll://signaling_error", err);
            }
        }
    }

    pub fn start_remote_watchdog(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tauri::async_runtime::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_error_ms: Option<u64> = None;
            loop {
                tick.tick().await;
                let Some(rt) = weak.upgrade() else {
                    break;
                };
                // Only the epoch is needed; do not clone peers/chat/voice/share
                // 20 times/sec under the shared room read lock.
                let epoch = rt
                    .session
                    .read()
                    .ok()
                    .and_then(|session| session.coord.as_ref().map(|c| c.control.control_epoch))
                    .unwrap_or(0);
                match crate::remote_safety::watchdog_tick(
                    &rt.session,
                    rt.input.as_ref(),
                    rt.control_now_ms(),
                ) {
                    Ok(true) => rt.notify_remote_revoked(epoch, "heartbeat_timeout"),
                    Ok(false) => {}
                    Err(err) => {
                        let now = rt.control_now_ms();
                        if last_error_ms.is_none_or(|last| now.saturating_sub(last) >= 1000) {
                            last_error_ms = Some(now);
                            rt.emit_custom_event("ll://signaling_error", err);
                            rt.emergency_remote_stop();
                        }
                    }
                }
            }
        });
        let weak = Arc::downgrade(self);
        tauri::async_runtime::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(300));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let Some(rt) = weak.upgrade() else {
                    break;
                };
                if !rt.controller_focus.ready() {
                    continue;
                }
                let Some(target) = rt.controller_target() else {
                    continue;
                };
                let focused = rt.controller_focused();
                let packet = CtrlRealtimePacket {
                    flags: if focused { 0x02 } else { 0 },
                    control_epoch: target.control_epoch,
                    seq: rt.ctrl_input_seq.fetch_add(1, Ordering::Relaxed),
                    payload: ll_proto::CtrlRealtimePayload::Ping {
                        sent_ts_ms: rt.control_now_ms() as u32,
                    },
                };
                // No network wait on the host watchdog. If a blur is pending,
                // ready is false, and standby pings cannot renew a focused lease.
                if rt.controller_focus.ready() && rt.controller_target_is_current(&target) {
                    rt.track_control_ping(&target, &packet);
                    let sent = tokio::time::timeout(
                        Duration::from_millis(200),
                        rt.media.send_ctrl_realtime(&target.host, &packet),
                    )
                    .await
                    .is_ok_and(|r| r.is_ok());
                    if !sent {
                        rt.track_control_ping_failure(&target, packet.seq);
                    }
                    if !sent
                        && focused
                        && rt.controller_focused()
                        && rt.controller_target_is_current(&target)
                    {
                        rt.controller_blur();
                    }
                }
            }
        });
    }

    pub fn cut_local_sender(&self) {
        let _ = self.cut_local_sender_for_cleanup();
    }

    /// The returned exact cutoff token identifies the pipeline awaiting teardown.
    pub fn cut_local_sender_for_cleanup(&self) -> (u64, u64) {
        let mut gate = self
            .local_sender_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        gate.0 = gate.0.wrapping_add(1);
        self.close_local_sender_locked();
        (*self.room_generation.borrow(), gate.0)
    }

    fn close_local_sender_locked(&self) {
        if let Some(capture) = &self.real_capture {
            capture.clear_local_preview();
        }
        self.share_audio_generation.fetch_add(1, Ordering::SeqCst);
        if let Some(engine) = &self.real_media {
            engine.set_local_share_allowed(false);
            engine.set_share_audio_active(false);
        }
    }

    pub fn begin_user_share_stop(&self) -> Result<UserShareStop<'_>, LlError> {
        let mut gate = self
            .local_sender_gate
            .lock()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if gate.1
            || !self
                .session
                .read()
                .is_ok_and(|s| s.phase == RoomPhase::Active)
        {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        let room_generation = *self.room_generation.borrow();
        gate.2 = gate.2.saturating_add(1);
        gate.0 = gate.0.wrapping_add(1);
        self.close_local_sender_locked();
        Ok(UserShareStop {
            runtime: self,
            room_generation,
        })
    }

    pub fn begin_share_transition(&self) -> Result<(u64, u64), LlError> {
        let mut gate = self
            .local_sender_gate
            .lock()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if gate.1
            || gate.2 != 0
            || !self
                .session
                .read()
                .is_ok_and(|s| s.phase == RoomPhase::Active)
        {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        gate.0 = gate.0.wrapping_add(1);
        self.close_local_sender_locked();
        Ok((*self.room_generation.borrow(), gate.0))
    }

    pub fn reset_share_pipeline(&self, token: (u64, u64)) -> Result<(), LlError> {
        let gate = self
            .local_sender_gate
            .lock()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if gate.1 || gate.2 != 0 || gate.0 != token.1 || *self.room_generation.borrow() != token.0 {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        self.close_local_sender_locked();
        Ok(())
    }

    pub fn share_transition_current(&self, token: (u64, u64)) -> bool {
        self.local_sender_gate.lock().is_ok_and(|gate| {
            !gate.1 && gate.2 == 0 && gate.0 == token.1 && *self.room_generation.borrow() == token.0
        })
    }

    // Only this function may open the sender. Cancellation and exact authority
    // are checked in the same synchronous critical section as opening it.
    #[allow(clippy::too_many_arguments)]
    pub fn open_share_if_current(
        &self,
        token: (u64, u64),
        epoch: u32,
        min_state_epoch: u32,
        kind: ShareSourceKind,
        source_id: &str,
        width: u32,
        height: u32,
        with_audio: bool,
    ) -> bool {
        let Ok(gate) = self.local_sender_gate.lock() else {
            return false;
        };
        if gate.1 || gate.2 != 0 || gate.0 != token.1 || *self.room_generation.borrow() != token.0 {
            return false;
        }
        let Ok(session) = self.session.read() else {
            return false;
        };
        let Some(coord) = session.coord.as_ref() else {
            return false;
        };
        if session.phase != RoomPhase::Active
            || coord.state_epoch < min_state_epoch
            || coord.share.share_epoch != epoch
            || coord.share.status != ShareCoordStatus::Active
            || coord.share.sharer_peer_id != session.self_peer_id
            || coord.share.source_kind != Some(kind)
            || coord.share.source_display_id.as_deref()
                != if kind == ShareSourceKind::Display {
                    Some(source_id)
                } else {
                    None
                }
            || coord.share.display_width != width
            || coord.share.display_height != height
            || coord.share.has_audio != with_audio
            || self.real_capture.as_ref().is_some_and(|capture| {
                !capture
                    .active_source()
                    .is_some_and(|source| source.kind == kind && source.id == source_id)
            })
            || (with_audio
                && self
                    .native_audio
                    .as_ref()
                    .is_some_and(|p| !p.is_share_audio_active()))
        {
            return false;
        }
        let allowed = self
            .real_media
            .as_ref()
            .is_none_or(|m| m.set_local_share_allowed_at_epoch(epoch));
        if allowed {
            if let Some(capture) = &self.real_capture {
                capture.enable_local_preview(epoch, kind, source_id);
            }
            // A quality/source switch replaces the native sender while the
            // local gate is closed. The first IDR request can race the new
            // offer/answer and be lost, leaving the receiver with only deltas
            // (or no decodable frame at all). Request again after the gate
            // opens, with bounded retries covering the negotiation window.
            if let Some(engine) = self.real_media.as_ref().map(Arc::clone) {
                let expected_epoch = epoch;
                let expected_room_generation = token.0;
                let room_generation = self.room_generation.clone();
                tauri::async_runtime::spawn(async move {
                    for delay in [0_u64, 100, 300, 750, 1_500] {
                        if delay != 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                        }
                        if engine.share_epoch() != expected_epoch
                            || *room_generation.borrow() != expected_room_generation
                        {
                            break;
                        }
                        let _ = engine.request_keyframe().await;
                    }
                });
            }
        }
        allowed
    }

    pub async fn stop_local_share(&self) {
        self.cut_local_sender();
        self.grant_generation.fetch_add(1, Ordering::SeqCst);
        {
            let result = self.session.write().map(|mut sess| {
                sess.local_share.hide_local_mirror = false;
                if sess.guard.status != ll_room::GuardStatus::Idle {
                    crate::remote_safety::revoke_locked(
                        &mut sess,
                        self.input.as_ref(),
                        ll_room::RevokeReason::StopShare,
                    )
                } else {
                    Ok(())
                }
            });
            if let Ok(Err(err)) = result {
                self.emit_custom_event("ll://signaling_error", err);
            }
        }

        self.clear_local_grant();
        if let Some(engine) = &self.real_media {
            engine.set_share_audio_active(false);
        }
        if let Ok(mut slot) = self.share_audio_pid.lock() {
            *slot = None;
        }
        let _ = self.capture.stop_capture().await;
        let _ = self.audio.stop_share_audio().await;
        if let Some(engine) = &self.real_media {
            let _ = engine.stop_screen_video().await;
        }
    }

    pub fn prepare_share_audio_pcm(&self) -> Result<(), LlError> {
        if let Some(pipeline) = &self.native_audio {
            let tx = self
                .share_pcm_sender
                .lock()
                .map_err(|_| LlError::new(ErrorCode::Internal))?
                .clone()
                .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
            let room = *self.room_generation.borrow();
            let audio = self.share_audio_generation.load(Ordering::Acquire);
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            pipeline
                .backend()
                .set_share_pcm_callback(Some(Arc::new(move |pcm| {
                    let _ = tx.try_send((room, audio, pcm.to_vec()));
                })));
        }
        Ok(())
    }

    pub fn clear_playout_for_peer(&self, peer: &str) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if let Ok(guard) = self.native_speaker.lock() {
            if let Some(spk) = guard.as_ref() {
                spk.clear_peer(peer);
            }
        }
    }

    /// Deliver only within the same local authorization critical section as
    /// queue validation. Err means a stale producer (mic worker exits); None
    /// means a current but muted/inactive producer (worker can keep waiting).
    fn with_current_pcm_gate<T>(
        &self,
        room: u64,
        producer: u64,
        kind: PcmGateKind,
        deliver: impl FnOnce(f32) -> T,
    ) -> Result<Option<T>, ()> {
        let gate = self.local_sender_gate.lock().map_err(|_| ())?;
        let current_producer = match kind {
            PcmGateKind::Share => self.share_audio_generation.load(Ordering::Acquire),
            PcmGateKind::Mic => self.mic_generation.load(Ordering::Acquire),
        };
        if gate.1 || *self.room_generation.borrow() != room || current_producer != producer {
            return Err(());
        }
        let gain = match kind {
            PcmGateKind::Share => {
                let snapshot = self.ui_snapshot();
                if snapshot.phase != RoomPhase::Active {
                    return Ok(None);
                }
                snapshot.local_voice.send_share_gain
            }
            PcmGateKind::Mic => {
                if self.mic_muted.load(Ordering::Acquire) {
                    return Ok(None);
                }
                1.0
            }
        };
        let result = deliver(gain);
        drop(gate);
        Ok(Some(result))
    }

    pub fn bind_share_audio(self: &Arc<Self>) {
        if let (Some(pipeline), Some(engine)) = (&self.native_audio, &self.real_media) {
            let weak = Arc::downgrade(self);
            let (tx, mut rx) = mpsc::channel::<(u64, u64, Vec<i16>)>(8);
            if let Ok(mut slot) = self.share_pcm_sender.lock() {
                *slot = Some(tx);
            }
            let media = engine.clone();
            tauri::async_runtime::spawn(async move {
                while let Some((generation, audio_generation, pcm)) = rx.recv().await {
                    let Some(rt) = weak.upgrade() else {
                        break;
                    };
                    let _ = rt.with_current_pcm_gate(
                        generation,
                        audio_generation,
                        PcmGateKind::Share,
                        |gain| {
                            let pcm: Vec<i16> = pcm
                                .iter()
                                .map(|s| (f32::from(*s) * gain).clamp(-32768.0, 32767.0) as i16)
                                .collect();
                            poll_native_once(media.push_share_audio_frame(&pcm))
                        },
                    );
                }
            });
            let weak = Arc::downgrade(self);
            pipeline.set_event_callback(Some(Arc::new(move |event| {
                let Some(rt) = weak.upgrade() else { return; };
                match event {
                    ll_audio::AudioBackendEvent::ShareSourceLost { error, .. } => {
                        if let Some(media) = &rt.real_media { media.set_share_audio_active(false); }
                        rt.emit_custom_event("ll://signaling_error", error);
                        let snapshot=rt.ui_snapshot();
                        if snapshot.coord.as_ref().is_some_and(|c| c.share.sharer_peer_id == snapshot.self_peer_id) {
                            let generation=*rt.room_generation.borrow();
                            tauri::async_runtime::spawn(async move {
                                let _op=rt.room_op.lock().await;
                                if *rt.room_generation.borrow()!=generation{return;}
                                let snap=rt.ui_snapshot();
                                let Some(coord)=snap.coord.as_ref().filter(|c|c.share.sharer_peer_id==snap.self_peer_id && c.share.has_audio) else{return;};
                                let Some(source)=rt.real_capture.as_ref().and_then(|capture|capture.active_source()) else{return;};
                                let Ok(token)=rt.begin_share_transition() else{return;};
                                let _=rt.audio.stop_share_audio().await;
                                let sent=rt.send_signaling_checked("share_source_change",json!({
                                    "sourceKind":source.kind,"sourceDisplayId":if source.kind==ShareSourceKind::Display {Some(source.id.clone())}else{None},
                                    "displayWidth":coord.share.display_width,"displayHeight":coord.share.display_height,"hasAudio":false
                                })).is_ok();
                                let accepted=sent && crate::commands::wait_for_share_ack(&rt,token,coord.share.share_epoch.saturating_add(1),
                                    coord.state_epoch,source.kind,&source.id,coord.share.display_width,coord.share.display_height,false).await;
                                if accepted {
                                    if let Ok(mut pid)=rt.share_audio_pid.lock(){*pid=None;}
                                    rt.emit_current_snapshot();
                                } else {
                                    rt.stop_local_share().await;
                                    let epoch=rt.ui_snapshot().coord.map(|c|c.share.share_epoch).unwrap_or(coord.share.share_epoch);
                                    let _=rt.send_signaling_checked("share_stop",json!({"shareEpoch":epoch,"reason":"source_closed"}));
                                }
                            });
                        }
                    }
                    ll_audio::AudioBackendEvent::DevicesChanged(devices) => {
                        rt.stop_mic_test();
                        rt.emit_custom_event("ll://audio_devices", devices);
                    }
                    ll_audio::AudioBackendEvent::DeviceRecovered { is_output, new_device_id } => {
                        let generation = *rt.room_generation.borrow();
                        tauri::async_runtime::spawn(async move {
                            let _op = rt.room_op.lock().await;
                            if *rt.room_generation.borrow() != generation || rt.ui_snapshot().phase != RoomPhase::Active { return; }
                            rt.stop_mic_test();
                            let result = if is_output { rt.restart_live_audio_output(new_device_id.as_deref()) }
                                else if !rt.mic_muted.load(Ordering::Acquire) { rt.restart_live_audio_input(new_device_id.as_deref()) }
                                else { Ok(()) };
                            if let Err(err) = result {
                                if !is_output && *rt.room_generation.borrow() == generation {
                                    rt.stop_live_mic();
                                    let _ = rt.audio.set_muted(true).await;
                                    if let Ok(mut session) = rt.session.write() { let _ = session.set_muted(true); }
                                    let _ = rt.send_signaling_checked("voice_state", json!({"muted":true}));
                                    rt.emit_current_snapshot();
                                }
                                rt.emit_custom_event("ll://signaling_error", err);
                            }
                        });

                    }
                }
            })));
        }
    }

    pub fn bind_updater_progress(self: &Arc<Self>) {
        if let Some(updater) = &self.r2_updater {
            let weak = Arc::downgrade(self);
            updater.set_progress_callback(Some(Arc::new(move |progress| {
                let Some(rt) = weak.upgrade() else { return };
                if let Ok(mut session) = rt.session.write() {
                    if session.updater.status == ll_proto::UpdaterStatusKind::Downloading {
                        session.updater.download_pct = Some(progress.percent);
                        session.updater.size_bytes = Some(progress.total_bytes);
                    }
                }
                rt.emit_current_snapshot();
            })));
        }
    }

    pub fn bind_capture_events(self: &Arc<Self>) {
        if let Some(manager) = &self.real_capture {
            let weak = Arc::downgrade(self);
            manager.set_event_callback(Some(Arc::new(move |capture_generation, _event| {
                let Some(rt) = weak.upgrade() else { return };
                let generation = *rt.room_generation.borrow();
                tauri::async_runtime::spawn(async move {
                    let _operation = rt.room_op.lock().await;
                    if *rt.room_generation.borrow() != generation {
                        return;
                    }
                    // A rollback may recreate the same OS source ID. Only the exact
                    // capture generation that closed can end the current share.
                    if !rt.real_capture.as_ref().is_some_and(|capture| {
                        capture.is_current_closed_generation(capture_generation)
                    }) {
                        return;
                    }
                    let snapshot = rt.ui_snapshot();
                    if snapshot
                        .coord
                        .as_ref()
                        .is_some_and(|c| c.share.sharer_peer_id == snapshot.self_peer_id)
                    {
                        let epoch = snapshot
                            .coord
                            .as_ref()
                            .map(|c| c.share.share_epoch)
                            .unwrap_or(0);
                        rt.stop_local_share().await;
                        rt.send_signaling(
                            "share_stop",
                            json!({"shareEpoch":epoch,"reason":"source_closed"}),
                        );
                        rt.emit_current_snapshot();
                    }
                });
            })));
        }
    }

    /// True only for a live member of the exact current room. Call under room_sync_gate
    /// alongside the media transport stamp, rather than trusting a queued peer ID alone.
    fn current_inbound_member(
        s: &ll_room::RoomSession,
        stamp: &ll_media::inbound::InboundStamp,
    ) -> bool {
        stamp.is_current()
            && s.phase == RoomPhase::Active
            && s.self_peer_id.as_deref() != Some(stamp.peer_id())
            && s.coord
                .as_ref()
                .is_some_and(|coord| coord.peers.iter().any(|p| p.peer_id == stamp.peer_id()))
    }

    /// Dedicated bounded control, chat and file consumers. Awaiting a file-channel
    /// reply never delays an input release; a saturated peer is revoked/reconnected.
    pub fn start_inbound_media_pump(self: &Arc<Self>) {
        let Some(rx_arc) = self.inbound_media_rx.clone() else {
            return;
        };
        let rt = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let Some(rx) = rx_arc.lock().await.take() else {
                return;
            };
            let (mut control, mut chat, mut file) = rx.split();
            let chat_rt = Arc::clone(&rt);
            tauri::async_runtime::spawn(async move {
                while let Some(envelope) = chat.recv().await {
                    let (stamp, event, _permit, receipt) = envelope.into_parts();
                    // Copy image bytes outside the room/control critical section.
                    // Membership/room generation are still checked before commit.
                    let thumb = match &event {
                        InboundMediaEvent::ChatImage(img) => Some(img.bytes.clone()),
                        _ => None,
                    };
                    let accepted = chat_rt
                        .with_current_room_sync(stamp.host_generation(), || {
                            let Ok(mut session) = chat_rt.session.write() else {
                                return None;
                            };
                            if !Self::current_inbound_member(&session, &stamp) {
                                return None;
                            }
                            match event {
                                InboundMediaEvent::ChatText {
                                    peer_id,
                                    msg_id,
                                    sent_at_ms,
                                    body,
                                } => session
                                    .chat
                                    .push_text(msg_id, peer_id, sent_at_ms, body, &[], false)
                                    .ok(),
                                InboundMediaEvent::ChatImage(img) => {
                                    let thumb = thumb?;
                                    session
                                        .chat
                                        .push_image(
                                            img.msg_id,
                                            img.peer_id,
                                            img.sent_at_ms,
                                            img.mime,
                                            img.width,
                                            img.height,
                                            thumb,
                                            img.bytes,
                                            &[],
                                            false,
                                        )
                                        .ok()
                                }
                                InboundMediaEvent::ChatAck {
                                    peer_id,
                                    msg_id,
                                    ok,
                                } => {
                                    if ok {
                                        session.chat.ack_from_peer(&msg_id, &peer_id);
                                    }
                                    Some(ok)
                                }
                                _ => None,
                            }
                        })
                        .flatten();
                    if let Some(receipt) = receipt {
                        receipt.finish(accepted.is_some());
                    }
                    if accepted == Some(true) {
                        chat_rt.emit_current_snapshot();
                    }
                }
            });
            let file_rt = Arc::clone(&rt);
            tauri::async_runtime::spawn(async move {
                while let Some(envelope) = file.recv().await {
                    let (stamp, event, _permit, _receipt) = envelope.into_parts();
                    if let InboundMediaEvent::FileChunk { peer_id, bytes } = event {
                        let epoch = file_rt
                            .with_current_room_sync(stamp.host_generation(), || {
                                let valid = file_rt
                                    .session
                                    .read()
                                    .is_ok_and(|s| Self::current_inbound_member(&s, &stamp));
                                if !valid {
                                    return None;
                                }
                                crate::v3::inbound_epoch(&file_rt, &peer_id).ok()
                            })
                            .flatten();
                        if let Some(epoch) = epoch {
                            if crate::v3::receive_at_epoch(&file_rt, &peer_id, &bytes, epoch)
                                .await
                                .is_err()
                            {
                                file_rt.record_event(
                                    "warn",
                                    "v3.invalid_or_unconsented_frame",
                                    None,
                                );
                            }
                        }
                    }
                }
            });
            let (pong_tx, mut pong_rx) =
                mpsc::channel::<(ll_media::inbound::InboundStamp, PeerId, CtrlRealtimePacket)>(16);
            let pong_rt = Arc::clone(&rt);
            tauri::async_runtime::spawn(async move {
                while let Some((stamp, peer, packet)) = pong_rx.recv().await {
                    if stamp.is_current()
                        && *pong_rt.room_generation.borrow() == stamp.host_generation()
                    {
                        let _ = pong_rt.media.send_ctrl_realtime(&peer, &packet).await;
                    }
                }
            });
            let (ack_tx, mut ack_rx) =
                mpsc::channel::<(ll_media::inbound::InboundStamp, PeerId, CtrlReliableMsg)>(16);
            let ack_rt = Arc::clone(&rt);
            tauri::async_runtime::spawn(async move {
                while let Some((stamp, peer, msg)) = ack_rx.recv().await {
                    if !stamp.is_current()
                        || *ack_rt.room_generation.borrow() != stamp.host_generation()
                    {
                        continue;
                    }
                    let CtrlReliableMsg::FocusAck { control_epoch, .. } = &msg else {
                        continue;
                    };
                    let sent = tokio::time::timeout(
                        Duration::from_millis(600),
                        ack_rt.media.send_ctrl_reliable(&peer, &msg),
                    )
                    .await
                    .is_ok_and(|r| r.is_ok());
                    if !sent
                        && stamp.is_current()
                        && *ack_rt.room_generation.borrow() == stamp.host_generation()
                        && ack_rt.session.read().is_ok_and(|s| {
                            s.guard.control_epoch == *control_epoch
                                && s.guard.controller_peer_id.as_ref() == Some(&peer)
                        })
                    {
                        ack_rt.emergency_remote_stop();
                    }
                }
            });
            while let Some(envelope) = control.recv().await {
                use crate::remote_safety::{elapsed_us, HostInputTiming};
                let dequeued = Instant::now();
                let mut timing = HostInputTiming {
                    ingress_queue_us: Some(elapsed_us(envelope.queued_at())),
                    ..Default::default()
                };
                let (stamp, event, _permit, _receipt) = envelope.into_parts();
                let generation = stamp.host_generation();
                let kind = match &event {
                    InboundMediaEvent::CtrlReliable { msg, .. } => match msg {
                        CtrlReliableMsg::Key { .. } => Some("key"),
                        CtrlReliableMsg::MouseBtn { .. } => Some("mouseButton"),
                        CtrlReliableMsg::Wheel { .. } => Some("wheel"),
                        CtrlReliableMsg::ImeCommit { .. } => Some("ime"),
                        CtrlReliableMsg::FocusRequest { .. }
                        | CtrlReliableMsg::FocusState { .. } => Some("focus"),
                        _ => None,
                    },
                    InboundMediaEvent::CtrlRealtime { packet, .. } => match packet.payload {
                        ll_proto::CtrlRealtimePayload::AbsMove { .. } => Some("mouseMove"),
                        ll_proto::CtrlRealtimePayload::RelDelta { .. } => Some("relativeMove"),
                        ll_proto::CtrlRealtimePayload::Ping { .. } => Some("heartbeat"),
                        ll_proto::CtrlRealtimePayload::Gamepad { .. } => Some("gamepad"),
                        ll_proto::CtrlRealtimePayload::Pong { .. } => None,
                    },
                    _ => None,
                };
                // No async operation under the generation fence. Native input, including
                // release, must apply while the exact room generation is held.
                let mut pong = None;
                let mut ack = None;
                let mut reset = false;
                let mut host_measurement_candidate = false;
                let waiting = Instant::now();
                let _=rt.with_current_room_sync(generation,|| {
                    timing.room_lock_wait_us = Some(elapsed_us(waiting));
                    // Faults originate from an authenticated native peer instance, possibly
                    // before its welcome/StateSync is applied. Never lose that one-shot fault
                    // because the desktop snapshot has not exposed the peer yet.
                    if let InboundMediaEvent::QueueOverload{peer_id}= &event {
                        if !stamp.is_current() || rt.ui_snapshot().phase==RoomPhase::Lobby {return;}
                        rt.emergency_remote_stop();
                        crate::v3::departed(&rt,peer_id);
                        rt.record_event("warn","rtc.inbound_overload",None);
                        rt.emit_custom_event("ll://signaling_error",LlError::with_detail(ErrorCode::SignalingTimeout,"Inbound media queue overloaded; reconnecting safely. Unacknowledged messages can be retried."));
                        reset=true;
                        return;
                    }
                    let valid=rt.session.read().is_ok_and(|s| {
                        let valid = Self::current_inbound_member(&s,&stamp);
                        // Non-controller peers cannot contaminate the host's performance samples.
                        host_measurement_candidate = valid && s.guard.controller_peer_id.as_deref() == Some(stamp.peer_id());
                        valid
                    });
                    if !valid{return;}
                    match event {
                        InboundMediaEvent::CtrlReliable{peer_id,msg}=>{
                            // Viewer quality is applied once at the authenticated native channel.
                            if matches!(msg,CtrlReliableMsg::ViewerQualityPref{..}){return;}
                            if let CtrlReliableMsg::FocusAck{control_epoch,focus_generation,focused}=&msg {
                                rt.receive_focus_ack(&peer_id,*control_epoch,*focus_generation,*focused);
                                return;
                            }
                            if rt.real_media.is_some() && !rt.can_accept_native_input_timed(&mut timing){if rt.session.read().is_ok_and(|s|s.guard.status==ll_room::GuardStatus::Active){timing.failed=true;rt.emergency_remote_stop();}return;}
                            let started = Instant::now();
                            let result=if rt.real_media.is_some(){crate::remote_safety::handle_native_reliable_timed(&rt.session,rt.input.as_ref(),&peer_id,&msg,rt.control_now_ms(),&mut timing)}
                                else{crate::remote_safety::handle_reliable_locked(&rt.session,rt.input.as_ref(),&peer_id,&msg,rt.control_now_ms()).map(|_|None)};
                            timing.guard_and_inject_us = Some(elapsed_us(started));
                            timing.failed = result.is_err();
                            match result {
                                Ok(Some(response))=>{ack=Some((peer_id,response));}
                                Ok(None)=>{},
                                Err(err)=>{rt.emit_custom_event("ll://signaling_error",err);rt.emergency_remote_stop();}
                            }
                        }
                        InboundMediaEvent::CtrlRealtime{peer_id,packet}=>{
                            if rt.record_control_pong(&stamp,&peer_id,&packet) { return; }
                            if rt.real_media.is_some() && !rt.can_accept_native_input_timed(&mut timing){if rt.session.read().is_ok_and(|s|s.guard.status==ll_room::GuardStatus::Active){timing.failed=true;rt.emergency_remote_stop();}return;}
                            let started = Instant::now();
                            let result=if rt.real_media.is_some(){crate::remote_safety::handle_native_realtime_timed(&rt.session,rt.input.as_ref(),&peer_id,&packet,rt.control_now_ms(),&mut timing)}
                                else{crate::remote_safety::handle_realtime_locked(&rt.session,rt.input.as_ref(),&peer_id,&packet,rt.control_now_ms())};
                            timing.guard_and_inject_us = Some(elapsed_us(started));
                            timing.failed = result.is_err();
                            match result {
                                Ok(Some(GuardAction::Pong{control_epoch,seq,sent_ts_ms}))=>{pong=Some((peer_id,CtrlRealtimePacket{flags:0,control_epoch,seq,payload:ll_proto::CtrlRealtimePayload::Pong{sent_ts_ms}}));}
                                Ok(_)=>{},
                                Err(err)=>{rt.emit_custom_event("ll://signaling_error",err);rt.emergency_remote_stop();}
                            }
                        }
                        InboundMediaEvent::PeerConnectionStateChanged{peer_id,state}=>{
                            eprintln!("[LightLive] WebRTC peer={peer_id} state={state}");
                            rt.record_event("info",&format!("rtc.{peer_id}.{state}"),None);
                        }
                        _=>{}
                    }
                });
                // Report only aggregate stage timings for the exact current room.
                // No payload/cursor coordinates/identity or keyboard data is retained.
                if let Some(kind) = kind.filter(|_| {
                    host_measurement_candidate
                        && rt.real_media.is_some()
                        && stamp.is_current()
                        && *rt.room_generation.borrow() == generation
                }) {
                    timing.dequeue_to_done_us = Some(elapsed_us(dequeued));
                    rt.host_input_latency.record(generation, kind, timing);
                }
                if reset {
                    rt.request_overload_reset(&stamp);
                }
                if let Some((peer, msg)) = ack {
                    if ack_tx.try_send((stamp.clone(), peer, msg)).is_err() {
                        rt.emergency_remote_stop();
                    }
                }
                if let Some((peer, packet)) = pong {
                    // A pong must never hold the release worker across an await.
                    // Probe replies are explicitly unreliable; dropping a pong on
                    // saturation is counted as RTT packet loss, never as reliable input.
                    let _ = pong_tx.try_send((stamp, peer, packet));
                }
            }
        });
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn compute_pcm_i16_rms(samples: &[i16]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        (samples
            .iter()
            .map(|&s| (f32::from(s) / 32768.0).powi(2))
            .sum::<f32>()
            / samples.len() as f32)
            .sqrt()
    }

    /// Open speaker only on room entry; mic is opened lazily after explicit unmute.
    pub fn start_live_audio_io(self: &Arc<Self>) -> Result<(), LlError> {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            let Some(engine) = self.real_media.clone() else {
                return Ok(());
            };
            let generation = *self.room_generation.borrow();
            let output = self
                .settings
                .read()
                .ok()
                .and_then(|s| s.audio.preferred_output_id.clone());
            self.restart_live_audio_output_for_room(output.as_deref(), generation)?;
            self.with_current_room_sync(generation, || {
                let audio_generation = self
                    .audio_playout_generation
                    .fetch_add(1, Ordering::AcqRel)
                    .wrapping_add(1);
                let weak = Arc::downgrade(self);
                engine.set_remote_audio_callback(Some(Arc::new(
                    move |peer_id, samples, _sr, _ch| {
                        let Some(rt) = weak.upgrade() else {
                            return;
                        };
                        if *rt.room_generation.borrow() != generation
                            || rt.audio_playout_generation.load(Ordering::Acquire)
                                != audio_generation
                        {
                            return;
                        }
                        let (gain, muted) = rt
                            .session
                            .read()
                            .ok()
                            .map(|s| {
                                (
                                    s.local_voice
                                        .peer_volumes
                                        .get(peer_id)
                                        .copied()
                                        .unwrap_or(1.0),
                                    s.local_voice
                                        .peer_muted
                                        .get(peer_id)
                                        .copied()
                                        .unwrap_or(false),
                                )
                            })
                            .unwrap_or((1.0, false));
                        if muted || gain <= 0.001 {
                            return;
                        }
                        let scaled: Vec<i16> = samples
                            .iter()
                            .map(|&s| {
                                (ll_audio::soft_clip((f32::from(s) / 32768.0) * gain) * 32767.0)
                                    .round() as i16
                            })
                            .collect();
                        if Self::compute_pcm_i16_rms(&scaled) >= 0.015 {
                            if let Ok(mut map) = rt.peer_speaking_until_ms.lock() {
                                map.insert(peer_id.clone(), Self::now_ms().saturating_add(300));
                            }
                        }
                        if let Ok(guard) = rt.native_speaker.lock() {
                            if *rt.room_generation.borrow() != generation
                                || rt.audio_playout_generation.load(Ordering::Acquire)
                                    != audio_generation
                            {
                                return;
                            }
                            if let Some(spk) = guard.as_ref() {
                                if spk.play_peer_pcm(peer_id, &scaled)
                                    && Self::compute_pcm_i16_rms(&scaled) >= 0.015
                                {
                                    if let Ok(mut map) = rt.peer_speaking_until_ms.lock() {
                                        map.insert(
                                            peer_id.clone(),
                                            Self::now_ms().saturating_add(300),
                                        );
                                    }
                                }
                            }
                        };
                    },
                )));
                let weak = Arc::downgrade(self);
                engine.set_remote_share_audio_callback(Some(Arc::new(
                    move |peer_id, samples, _sr, _ch| {
                        let Some(rt) = weak.upgrade() else {
                            return;
                        };
                        if *rt.room_generation.borrow() != generation
                            || rt.audio_playout_generation.load(Ordering::Acquire)
                                != audio_generation
                        {
                            return;
                        }
                        let gain = rt
                            .session
                            .read()
                            .map(|s| s.local_voice.recv_share_gain)
                            .unwrap_or(0.0);
                        if gain <= 0.001 {
                            return;
                        }
                        let scaled: Vec<i16> = samples
                            .iter()
                            .map(|s| (f32::from(*s) * gain).clamp(-32768.0, 32767.0) as i16)
                            .collect();
                        if let Ok(guard) = rt.native_speaker.lock() {
                            if *rt.room_generation.borrow() != generation
                                || rt.audio_playout_generation.load(Ordering::Acquire)
                                    != audio_generation
                            {
                                return;
                            }
                            if let Some(spk) = guard.as_ref() {
                                spk.play_peer_pcm(&format!("screen:{peer_id}"), &scaled);
                            }
                        };
                    },
                )));
            })
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        }
        Ok(())
    }

    pub fn restart_live_audio_input(
        self: &Arc<Self>,
        device_id: Option<&str>,
    ) -> Result<(), LlError> {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            let Some(engine) = self.real_media.clone() else {
                return Ok(());
            };
            use crate::voice_runtime::{voice_config, CaptureDropReason, MicFrame, VoiceWorker};
            let (mic_tx, mut mic_rx) = mpsc::channel::<MicFrame>(8);
            let generation = *self.room_generation.borrow();
            let identity = self.ui_snapshot().img_base_url;
            let mic_generation = self.mic_generation.load(Ordering::Acquire).wrapping_add(1);
            let weak = Arc::downgrade(self);
            let weak_send = weak.clone();
            let initial_config = voice_config(
                self.settings
                    .read()
                    .map(|s| s.audio.voice_processing)
                    .unwrap_or_default(),
            );
            tauri::async_runtime::spawn(async move {
                let mut worker = VoiceWorker::new(initial_config);
                let mut last_emit_ms = 0u64;
                while let Some(mut frame) = mic_rx.recv().await {
                    let Some(rt) = weak_send.upgrade() else {
                        break;
                    };
                    if frame.expired() {
                        rt.voice_runtime.capture_dropped(CaptureDropReason::Stale);
                        continue;
                    }
                    // DSP work is outside the sender authorization lock. Validate
                    // again at the actual send point after processing completes.
                    match rt.with_current_pcm_gate(
                        generation,
                        mic_generation,
                        PcmGateKind::Mic,
                        |_| (),
                    ) {
                        Err(()) => break,
                        Ok(None) => continue,
                        Ok(Some(())) => {}
                    }
                    let config = voice_config(
                        rt.settings
                            .read()
                            .map(|s| s.audio.voice_processing)
                            .unwrap_or_default(),
                    );
                    let result = worker.process(&rt.voice_runtime, &mut frame, config);
                    // VoiceWorker is the only microphone DSP path. The
                    // generation/consent gate below still enforces hard mute.
                    let telemetry = match rt.with_current_pcm_gate(
                        generation,
                        mic_generation,
                        PcmGateKind::Mic,
                        |_| {
                            let delivered =
                                poll_native_once(engine.push_mic_audio_frame(&frame.pcm));
                            if delivered != Some(true) {
                                rt.voice_runtime
                                    .capture_dropped(CaptureDropReason::NativeSendFailed);
                            }
                            rt.voice_runtime
                                .publish(generation, mic_generation, config, result)
                        },
                    ) {
                        Err(()) => break,
                        Ok(None) => continue,
                        Ok(Some(sample)) => sample,
                    };
                    let now = Self::now_ms();
                    if now.saturating_sub(last_emit_ms) >= 66
                        && *rt.room_generation.borrow() == generation
                        && rt.mic_generation.load(Ordering::Acquire) == mic_generation
                        && !rt.mic_muted.load(Ordering::Acquire)
                    {
                        last_emit_ms = now;
                        let rms = result.processed_rms;
                        let peers: BTreeMap<String, bool> = rt
                            .peer_speaking_until_ms
                            .lock()
                            .ok()
                            .map(|m| {
                                m.iter()
                                    .map(|(k, until)| (k.clone(), *until >= now))
                                    .collect()
                            })
                            .unwrap_or_default();
                        rt.emit_custom_event(EVENT_AUDIO_LEVELS, json!({"roomSessionId":identity,"selfRms":rms,"selfSpeaking":rms>=0.004,"peerSpeaking":peers,"voiceProcessing":rt.voice_summary(&telemetry)}));
                    }
                }
            });
            let cap = ll_audio::NativeMicCapture::start_with_timestamps(
                device_id,
                Arc::new(move |pcm, captured_at| {
                    let Some(rt) = weak.upgrade() else {
                        return;
                    };
                    if *rt.room_generation.borrow() != generation
                        || rt.mic_generation.load(Ordering::Acquire) != mic_generation
                        || rt.mic_muted.load(Ordering::Acquire)
                    {
                        return;
                    }
                    if let Some(frame) = MicFrame::new_at(pcm, captured_at) {
                        match mic_tx.try_send(frame) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                rt.voice_runtime
                                    .capture_dropped(CaptureDropReason::QueueFull);
                            }
                            // The old DSP receiver has ended: this is lifecycle,
                            // not a saturated live capture queue.
                            Err(mpsc::error::TrySendError::Closed(_)) => {}
                        }
                    } else {
                        rt.voice_runtime
                            .capture_dropped(CaptureDropReason::InvalidPcm);
                    }
                }),
            )
            .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("mic start: {e}")))?;
            let previous = {
                let gate = self
                    .local_sender_gate
                    .lock()
                    .map_err(|_| LlError::new(ErrorCode::Internal))?;
                if gate.1
                    || *self.room_generation.borrow() != generation
                    || self.mic_generation.load(Ordering::Acquire).wrapping_add(1) != mic_generation
                {
                    return Err(LlError::new(ErrorCode::InvalidState));
                }
                let mut slot = self
                    .native_mic
                    .lock()
                    .map_err(|_| LlError::new(ErrorCode::Internal))?;
                self.mic_generation.store(mic_generation, Ordering::Release);
                self.voice_runtime.clear_status();
                self.voice_runtime.reset_capture_drops();
                slot.replace(cap)
            };
            drop(previous);
        }
        Ok(())
    }

    pub fn restart_live_audio_output(&self, device_id: Option<&str>) -> Result<(), LlError> {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            let generation = *self.room_generation.borrow();
            self.restart_live_audio_output_for_room(device_id, generation)
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = device_id;
            Ok(())
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn restart_live_audio_output_for_room(
        &self,
        device_id: Option<&str>,
        generation: u64,
    ) -> Result<(), LlError> {
        if self.real_media.is_none() {
            return Ok(());
        }
        if *self.room_generation.borrow() != generation {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        let reference = Arc::new(crate::voice_runtime::RenderReference::default());
        let callback_ref = Arc::clone(&reference);
        let playback = ll_audio::NativeSpeakerPlayback::start_with_render_reference(
            device_id,
            move |pcm, at| callback_ref.push(pcm, at),
        )
        .map_err(|e| {
            LlError::with_detail(ErrorCode::AudioOutSwitchFail, format!("speaker start: {e}"))
        })?;
        let previous = self
            .with_current_room_sync(generation, || {
                let mut slot = self
                    .native_speaker
                    .lock()
                    .map_err(|_| LlError::new(ErrorCode::Internal))?;
                let old = slot.replace(playback);
                self.voice_runtime.replace_reference(Some(reference));
                Ok::<_, LlError>(old)
            })
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))??;
        drop(previous);
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn voice_summary(
        &self,
        sample: &crate::voice_runtime::VoiceTelemetry,
    ) -> ll_proto::VoiceDspSummary {
        let mut summary = sample.summary();
        #[cfg(target_os = "macos")]
        {
            summary.native_capture = self.native_mic.try_lock().ok().and_then(|mic| {
                mic.as_ref().map(|mic| {
                    let stats = mic.stats();
                    ll_proto::VoiceNativeCaptureSummary {
                        callback_count: stats.callback_count,
                        input_sample_frames: stats.input_frames,
                        dropped_sample_frames: stats.dropped_frames,
                        max_callback_sample_frames: stats.max_callback_frames,
                        sample_rate: stats.sample_rate,
                    }
                })
            });
        }
        // Avoid waiting for device replacement and never fabricate zero counts.
        // The next telemetry tick can sample again.
        summary.playout = self.native_speaker.try_lock().ok().and_then(|speaker| {
            speaker.as_ref().map(|speaker| {
                let stats = speaker.stats();
                ll_proto::VoicePlayoutSummary {
                    mixer_underrun_events: stats.mixer.underrun_events,
                    mixer_overflow_samples: stats.mixer.overflow_samples,
                    mixer_clock_discarded_samples: stats.mixer.clock_discarded_samples,
                    skipped_clock_ticks: stats.mixer.skipped_clock_ticks,
                    device_underrun_samples: stats.device_underrun_samples,
                    device_overflow_samples: stats.device_overflow_samples,
                    native_reference_drops: stats.native_reference_drops,
                }
            })
        });
        summary
    }

    pub fn stop_mic_test(&self) {
        self.mic_test_request_generation
            .fetch_add(1, Ordering::SeqCst);
        self.mic_test.stop();
    }

    pub fn stop_live_mic(&self) {
        {
            let _gate = self
                .local_sender_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.mic_generation.fetch_add(1, Ordering::SeqCst);
            self.mic_muted.store(true, Ordering::Release);
        }
        self.stop_mic_test();
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            self.voice_runtime.clear_status();
            if let Ok(mut slot) = self.native_mic.lock() {
                *slot = None;
            }
        }
    }

    pub fn stop_live_audio_io(&self) {
        self.audio_playout_generation.fetch_add(1, Ordering::AcqRel);
        self.stop_live_mic();
        if let Some(engine) = &self.real_media {
            engine.set_remote_audio_callback(None);
            engine.set_remote_share_audio_callback(None);
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            if let Ok(mut slot) = self.native_speaker.lock() {
                *slot = None;
            }
            self.voice_runtime.replace_reference(None);
        }
        if let Ok(mut peers) = self.peer_speaking_until_ms.lock() {
            peers.clear();
        }
    }

    /// Emits `ll://media_stats` at 1 Hz while in an active room.
    pub fn start_stats_emitter(self: &Arc<Self>) {
        if self.real_media.is_none() {
            return;
        }
        let rt = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let in_room = rt
                    .session
                    .read()
                    .map(|s| s.phase == RoomPhase::Active || s.phase == RoomPhase::Reconnecting)
                    .unwrap_or(false);
                if !in_room {
                    continue;
                }
                // Keep a fresh sanitized snapshot available for a peer's
                // authenticated diagnostic request. This avoids doing async
                // work inside a libwebrtc DataChannel callback.
                if Self::now_ms().saturating_sub(rt.diagnostic_cache_at_ms.load(Ordering::Acquire))
                    >= 5_000
                {
                    let _ = rt.build_sanitized_diagnostic_json().await;
                }
                let snapshot = rt.ui_snapshot();
                let identity = snapshot.img_base_url;
                let share_epoch = snapshot.coord.as_ref().map(|coord| coord.share.share_epoch);
                let generation = *rt.room_generation.borrow();
                if let Some(stats) = rt.media.collect_stats().await {
                    let current = rt.ui_snapshot();
                    if *rt.room_generation.borrow() != generation
                        || current.img_base_url != identity
                        || current.coord.as_ref().map(|coord| coord.share.share_epoch)
                            != share_epoch
                    {
                        continue;
                    }
                    rt.emit_custom_event(
                        EVENT_MEDIA_STATS,
                        json!({
                            "roomSessionId": identity,
                            "shareEpoch": share_epoch,
                            "connectionType": stats.connection_type,
                            "rttMs": stats.rtt_ms,
                            "lossPct": stats.loss_pct,
                            "width": stats.width,
                            "height": stats.height,
                            "fps": stats.fps,
                            "bitrateKbps": stats.bitrate_kbps,
                            "qualityState": stats.quality_state,
                            "iceRouteDetails": stats.ice_route_details,
                            "encoderDetails": stats.encoder_details,
                            "voiceTransport": stats.voice_transport,
                        }),
                    );
                }
            }
        });
    }

    /// Generates an allowlisted + second-layer regex-audited diagnostic JSON string.
    pub async fn build_sanitized_diagnostic_json(&self) -> String {
        let generation = *self.room_generation.borrow();
        let media = self.media.collect_stats().await;
        // A recent frame from the current authorized live mic is required.
        // No mock/configuration inference and no device open for diagnostics.
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let processing = if self.mic_muted.load(Ordering::Acquire) {
            None
        } else {
            self.voice_runtime
                .latest(
                    *self.room_generation.borrow(),
                    self.mic_generation.load(Ordering::Acquire),
                )
                .map(|sample| self.voice_summary(&sample))
        };
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let processing: Option<ll_proto::VoiceDspSummary> = None;
        let (report, secrets) = {
            let sess = self.session.read().expect("session lock");
            let peer_count = sess.coord.as_ref().map_or(0, |c| c.peers.len());
            let share_active = sess
                .coord
                .as_ref()
                .is_some_and(|c| c.share.status == ShareCoordStatus::Active);
            let control_active = sess.coord.as_ref().is_some_and(|c| {
                matches!(
                    c.control.status,
                    ll_proto::ControlCoordStatus::Active | ll_proto::ControlCoordStatus::Paused
                )
            });
            let role = if !share_active {
                "voice"
            } else if sess
                .coord
                .as_ref()
                .and_then(|c| c.share.sharer_peer_id.as_deref())
                == sess.self_peer_id.as_deref()
            {
                "sharer"
            } else {
                "viewer"
            };

            let mut nicknames = Vec::new();
            if let Ok(settings) = self.settings.read() {
                if !settings.self_nickname.is_empty() {
                    nicknames.push(settings.self_nickname.clone());
                }
            }
            if let Some(coord) = &sess.coord {
                for p in &coord.peers {
                    nicknames.push(p.nickname.clone());
                }
            }
            let chat_snippets = sess
                .chat
                .messages_meta()
                .into_iter()
                .filter_map(|m| m.text)
                .collect();

            let raw_key = self
                .raw_room_key
                .read()
                .ok()
                .and_then(|g| g.as_ref().map(|z| (**z).clone()));

            let timeline = self.timeline.read().map(|t| t.clone()).unwrap_or_default();

            let report = DiagnosticReport {
                schema_version: 1,
                generated_at_utc: format!("{}ms", Self::now_ms()),
                app_version: self.app_version.clone(),
                commit_id: build_commit_id().to_owned(),
                os: std::env::consts::OS.to_owned(),
                os_version: os_version_string(),
                arch: std::env::consts::ARCH.to_owned(),
                in_room: sess.phase != RoomPhase::Lobby,
                peer_count,
                role: role.to_owned(),
                share_active,
                control_active,
                muted: sess.local_voice.muted,
                mic_perm: sess.local_voice.mic_perm,
                aec_active: processing.as_ref().is_some_and(|p| p.aec_active),
                ns_active: processing.as_ref().is_some_and(|p| p.ns_active),
                agc_active: processing.as_ref().is_some_and(|p| p.agc_active),
                voice_processing: processing,
                output_switched_count: self.output_switched_count.load(Ordering::SeqCst),
                media,
                timeline,
            };

            let secrets = SensitiveSecrets {
                raw_key,
                nicknames,
                chat_snippets,
            };
            (report, secrets)
        };

        // The extra fields are explicit aggregate-only snapshots, never packet
        // payloads, coordinates, keys or session/peer identifiers.
        let mut raw = serde_json::to_value(&report).unwrap_or_default();
        if report.in_room && *self.room_generation.borrow() == generation {
            raw["remoteControl"] = json!({
                "controllerRtt": self.control_latency_snapshot(),
                "hostInput": self.host_input_latency.snapshot(*self.room_generation.borrow()),
                "videoIpc": crate::commands::video_ipc_diagnostics(self),
                "transport": self.real_media.as_ref().and_then(|media| media.control_transport_stats()),
            });
        }
        raw["reconnect"] = self.reconnect_diagnostics();
        if let Some(media) = self.real_media.as_ref() {
            raw["nativeEncoded"] = media.native_encoded_diagnostics().as_json();
            let tap = media.video_tap_statistics();
            raw["videoTap"] = json!({
                "decodeInvocations": tap.native_decode_invocations,
                "decodeKeyframes": tap.native_decode_keyframes,
                "keyframeRequests": tap.native_keyframe_requests,
                "keyframeRequestSuccesses": tap.native_keyframe_request_successes,
                "configuredDecoders": tap.native_configured_decoders,
                "acceptedFrames": tap.accepted_frames,
                "dispatchedFrames": tap.frames_dispatched_to_callback,
                "keyframes": tap.keyframes,
                "note": "decodeInvocations=0 means RTP/H264 negotiation or decoder factory selection failed before tap; configuredDecoders=0 means tap decoder was not created"
            });
        }
        if let Some(d) = self
            .real_capture
            .as_ref()
            .and_then(|capture| capture.native_capture_diagnostics())
        {
            raw["nativeCapture"] = json!({
                "active": d.active,
                "inputPath": d.input_path,
                "encoderBackend": d.encoder_backend,
                "sourceWidth": d.source_width,
                "sourceHeight": d.source_height,
                "sourceFormat": d.source_format,
                "targetWidth": d.target_width,
                "targetHeight": d.target_height,
                "pendingFrames": d.pending_frames,
                "submitLastMs": d.submit_last_ms,
                "pollLastMs": d.poll_last_ms,
                "submitCount": d.submit_count,
                "pollCount": d.poll_count,
                "outputCount": d.output_count,
                "submitFailures": d.submit_failures,
                "lastHresult": d.last_hresult,
                "nvencStage": d.nvenc_stage,
                "cpuFallbackActive": d.cpu_fallback_active,
            });
        }
        let json = audit_and_redact(&raw.to_string(), &secrets).0;
        if let Ok(mut cache) = self.diagnostic_cache.write() {
            *cache = Some(json.clone());
        }
        self.diagnostic_cache_at_ms
            .store(Self::now_ms(), Ordering::Release);
        json
    }

    /// Exports one local snapshot and requests a sanitized snapshot from each
    /// currently connected peer. The envelope intentionally uses arrays so a
    /// future multi-peer room can be represented without changing the format.
    pub async fn build_sanitized_diagnostic_pair_json(&self) -> String {
        let local_json = self.build_sanitized_diagnostic_json().await;
        let local = serde_json::from_str::<serde_json::Value>(&local_json)
            .unwrap_or_else(|_| serde_json::json!({"status": "invalid_local_snapshot"}));
        let peer_ids = self
            .session
            .read()
            .ok()
            .and_then(|session| {
                session.coord.as_ref().map(|coord| {
                    coord
                        .peers
                        .iter()
                        .filter(|peer| {
                            session.self_peer_id.as_deref() != Some(peer.peer_id.as_str())
                        })
                        .map(|peer| peer.peer_id.clone())
                        .collect::<Vec<_>>()
                })
            })
            .unwrap_or_default();
        let mut remote = Vec::with_capacity(peer_ids.len());
        if peer_ids.is_empty() {
            remote.push(serde_json::json!({
                "status": "unavailable",
                "reason": "no_connected_peer",
            }));
        }
        if let Some(media) = &self.real_media {
            for peer_id in peer_ids {
                let value = match media.request_peer_diagnostic(&peer_id).await {
                    Ok(json) => serde_json::from_str::<serde_json::Value>(&json).unwrap_or_else(
                        |_| serde_json::json!({"status": "invalid_remote_snapshot"}),
                    ),
                    Err(_) => serde_json::json!({"status": "timeout"}),
                };
                remote.push(value);
            }
        }
        serde_json::to_string_pretty(&serde_json::json!({
            "schemaVersion": 2,
            "generatedAtUtc": format!("{}ms", Self::now_ms()),
            "commitId": build_commit_id(),
            "local": [local],
            "remote": remote,
        }))
        .unwrap_or_else(|_| "{}".to_owned())
    }
    /// Full cleanup on room leave or window close: revokes remote control, stops capture & audio,
    /// disconnects media & signaling, wipes chat & keys, rotates nonce, and releases wake lock.
    pub async fn shutdown_all(&self) {
        self.invalidate_room_operation();
        self.cut_local_sender();
        self.stop_live_mic();
        self.emergency_remote_stop();
        let _operation = self.room_op.lock().await;
        self.shutdown_room_locked().await;
    }

    pub async fn shutdown_room_locked(&self) {
        self.detach_video_channel(None);
        self.stop_live_audio_io();
        self.leave_signaling();
        self.stop_local_share().await;
        let _ = self.audio.set_muted(true).await;
        let _ = self.audio.reset_room_gains().await;
        self.media.shutdown_all().await;

        {
            if let Ok(mut sess) = self.session.write() {
                let releases = sess.leave_room();
                let _ =
                    crate::remote_safety::release_locked(&mut sess, self.input.as_ref(), &releases);
            }
        }
        if let Ok(mut key) = self.raw_room_key.write() {
            *key = None;
        }
        if let Ok(mut rid) = self.derived_room_id.write() {
            *rid = None;
        }
        self.clear_nonce();
        self.wake_lock.set_needed(false);
        if let Ok(mut gp) = self.gamepad_slots.lock() {
            gp.release_all();
        }
        crate::v3::reset(self);
    }
}

pub fn os_version_string() -> String {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("sw_vers")
            .arg("-productVersion")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "macos".to_owned())
    }
    #[cfg(target_os = "windows")]
    {
        "windows".to_owned()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::consts::OS.to_owned()
    }
}

#[cfg(test)]
mod wake_and_diagnostic_tests {
    use super::*;
    use std::sync::mpsc as sync_mpsc;

    struct BlockingBackend {
        entered: sync_mpsc::Sender<()>,
        proceed: sync_mpsc::Receiver<()>,
        live: Arc<AtomicU32>,
    }
    impl WakeBackend for BlockingBackend {
        fn acquire(&mut self) -> bool {
            self.entered.send(()).unwrap();
            self.proceed.recv_timeout(Duration::from_secs(3)).unwrap();
            self.live.fetch_add(1, Ordering::SeqCst);
            true
        }
        fn release(&mut self) {
            self.live.store(0, Ordering::SeqCst);
        }
    }

    #[test]
    fn wake_acquire_and_release_are_one_serialized_resource_transition() {
        let (entered_tx, entered_rx) = sync_mpsc::channel();
        let (proceed_tx, proceed_rx) = sync_mpsc::channel();
        let (released_tx, released_rx) = sync_mpsc::channel();
        let live = Arc::new(AtomicU32::new(0));
        let guard = WakeLockGuard::with_backend(Box::new(BlockingBackend {
            entered: entered_tx,
            proceed: proceed_rx,
            live: live.clone(),
        }));
        std::thread::scope(|scope| {
            scope.spawn(|| guard.set_needed(true));
            entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(
                guard.state.try_lock().is_err(),
                "resource acquire must hold the state lock"
            );
            scope.spawn(|| {
                guard.set_needed(false);
                released_tx.send(()).unwrap();
            });
            proceed_tx.send(()).unwrap();
            released_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        assert!(!guard.is_active());
        assert_eq!(
            live.load(Ordering::SeqCst),
            0,
            "the release must clean the newly acquired resource"
        );
    }

    #[test]
    fn wake_refresh_cannot_reacquire_after_a_concurrent_room_exit() {
        let dir = std::env::temp_dir().join(format!("ll-wake-refresh-{}", uuid::Uuid::now_v7()));
        let mut rt =
            AppRuntime::new_with_defaults(dir.join("settings.json"), dir.join("downloads"), false);
        let (entered_tx, entered_rx) = sync_mpsc::channel();
        let (proceed_tx, proceed_rx) = sync_mpsc::channel();
        let live = Arc::new(AtomicU32::new(0));
        rt.wake_lock = Arc::new(WakeLockGuard::with_backend(Box::new(BlockingBackend {
            entered: entered_tx,
            proceed: proceed_rx,
            live: live.clone(),
        })));
        {
            let mut session = rt.session.write().unwrap();
            session.phase = RoomPhase::Active;
            session.local_voice.muted = false;
        }
        std::thread::scope(|scope| {
            scope.spawn(|| rt.refresh_wake_lock());
            entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(
                rt.session.try_write().is_err(),
                "stale wake decision cannot escape its session read lock"
            );
            scope.spawn(|| {
                rt.session.write().unwrap().leave_room();
                rt.refresh_wake_lock();
            });
            proceed_tx.send(()).unwrap();
        });
        assert!(!rt.wake_lock.is_active());
        assert_eq!(live.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    struct RetryBackend {
        attempts: Arc<AtomicU32>,
        live: Arc<AtomicBool>,
    }
    impl WakeBackend for RetryBackend {
        fn acquire(&mut self) -> bool {
            let success = self.attempts.fetch_add(1, Ordering::SeqCst) > 0;
            self.live.store(success, Ordering::SeqCst);
            success
        }
        fn release(&mut self) {
            self.live.store(false, Ordering::SeqCst);
        }
    }

    #[test]
    fn unsuccessful_acquire_is_not_reported_active_and_drop_always_releases() {
        let attempts = Arc::new(AtomicU32::new(0));
        let live = Arc::new(AtomicBool::new(false));
        {
            let guard = WakeLockGuard::with_backend(Box::new(RetryBackend {
                attempts: attempts.clone(),
                live: live.clone(),
            }));
            guard.set_needed(true);
            assert!(!guard.is_active());
            guard.set_needed(true);
            assert!(guard.is_active());
            guard.set_needed(true);
            assert_eq!(attempts.load(Ordering::SeqCst), 2);
            assert!(live.load(Ordering::SeqCst));
        }
        assert!(!live.load(Ordering::SeqCst));
    }

    #[test]
    fn execution_state_worker_sets_and_clears_on_same_thread() {
        let (tx, rx) = sync_mpsc::channel();
        let caller = std::thread::current().id();
        // Substitute a recorder for the Windows execution-state API. The
        // exact worker lifetime is exercised without changing device power.
        let assertion = ThreadWakeAssertion::start(move |needed| {
            tx.send((needed, std::thread::current().id())).unwrap();
            true
        })
        .expect("synthetic execution state");
        let (needed, worker) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(needed);
        assert_ne!(worker, caller);
        std::thread::spawn(move || drop(assertion)).join().unwrap();
        let (needed, released_on) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!needed);
        assert_eq!(
            released_on, worker,
            "Windows state must be cleared on its owner thread"
        );

        assert!(ThreadWakeAssertion::start(|_| false).is_none());
    }

    #[tokio::test]
    async fn diagnostic_does_not_infer_three_a_from_empty_degradation_flags() {
        let dir = std::env::temp_dir().join(format!("ll-diag-3a-{}", uuid::Uuid::now_v7()));
        let rt =
            AppRuntime::new_with_defaults(dir.join("settings.json"), dir.join("downloads"), false);
        {
            let mut session = rt.session.write().unwrap();
            session.phase = RoomPhase::Active;
            session.local_voice.muted = false;
            session.local_voice.processing_degraded.clear();
        }
        let report: serde_json::Value =
            serde_json::from_str(&rt.build_sanitized_diagnostic_json().await).unwrap();
        assert_eq!(report["aecActive"], json!(false));
        assert_eq!(report["nsActive"], json!(false));
        assert_eq!(report["agcActive"], json!(false));
        let pair: serde_json::Value =
            serde_json::from_str(&rt.build_sanitized_diagnostic_pair_json().await).unwrap();
        assert_eq!(pair["schemaVersion"], json!(2));
        assert_eq!(pair["local"].as_array().map(|v| v.len()), Some(1));
        assert_eq!(pair["remote"].as_array().map(|v| v.len()), Some(1));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod pcm_gate_tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn overload_before_welcome_keeps_reset_permit_for_exact_room() {
        let dir = std::env::temp_dir().join(format!("ll-ingress-reset-{}", uuid::Uuid::now_v7()));
        let rt =
            AppRuntime::new_with_defaults(dir.join("settings.json"), dir.join("downloads"), false);
        let generation = rt.begin_room_operation();
        rt.session.write().unwrap().phase = RoomPhase::Connecting;
        assert!(!rt.request_room_reset(generation));
        assert!(rt.request_room_reset_impl(generation, 23, true, || true));
        assert_eq!(rt.room_reset_generation.load(Ordering::Acquire), generation);
        assert_eq!(rt.room_reset_transport.load(Ordering::Acquire), 23);
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            rt.room_reset.notified(),
        )
        .await
        .unwrap();
        // If that transport vanished or a newer room started it cannot reset a later app.
        assert!(!rt.room_reset_matches(generation));
        rt.invalidate_room_operation();
        let next = rt.begin_room_operation();
        rt.session.write().unwrap().phase = RoomPhase::Active;
        assert!(!rt.request_room_reset_impl(generation, 23, true, || true));
        assert!(!rt.request_room_reset_impl(next, 24, true, || false));
        assert!(rt.request_room_reset(next));
        assert!(rt.room_reset_matches(next));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn native_pcm_gate_delivers_current_generation_only_and_stops_before_cleanup() {
        let dir = std::env::temp_dir().join(format!("ll-pcm-gate-{}", uuid::Uuid::now_v7()));
        // Mock ports only. The sink measures synthetic delivery and never opens
        // a real speaker, microphone, capture source, or network connection.
        let rt =
            AppRuntime::new_with_defaults(dir.join("settings.json"), dir.join("downloads"), false);
        let room = rt.begin_room_operation();
        rt.session.write().unwrap().phase = RoomPhase::Active;
        let count = Cell::new(0);
        let sink = |gain| {
            count.set(count.get() + 1);
            gain
        };
        let audio = rt.share_audio_generation.load(Ordering::Acquire);
        assert!(rt
            .with_current_pcm_gate(room.wrapping_add(1), audio, PcmGateKind::Share, sink)
            .is_err());
        assert!(rt
            .with_current_pcm_gate(room, audio.wrapping_add(1), PcmGateKind::Share, sink)
            .is_err());
        assert_eq!(count.get(), 0);
        rt.session.write().unwrap().local_voice.send_share_gain = 0.25;
        assert_eq!(
            rt.with_current_pcm_gate(room, audio, PcmGateKind::Share, sink),
            Ok(Some(0.25))
        );
        rt.cut_local_sender();
        assert!(rt
            .with_current_pcm_gate(room, audio, PcmGateKind::Share, sink)
            .is_err());
        assert_eq!(count.get(), 1);
        let next_audio = rt.share_audio_generation.load(Ordering::Acquire);
        rt.session.write().unwrap().phase = RoomPhase::Reconnecting;
        assert_eq!(
            rt.with_current_pcm_gate(room, next_audio, PcmGateKind::Share, sink),
            Ok(None)
        );
        rt.session.write().unwrap().phase = RoomPhase::Active;

        let mic = rt.mic_generation.load(Ordering::Acquire);
        assert_eq!(
            rt.with_current_pcm_gate(room, mic, PcmGateKind::Mic, sink),
            Ok(None)
        ); // default muted
        assert!(rt
            .with_current_pcm_gate(room.wrapping_add(1), mic, PcmGateKind::Mic, sink)
            .is_err());
        assert!(rt
            .with_current_pcm_gate(room, mic.wrapping_add(1), PcmGateKind::Mic, sink)
            .is_err());
        rt.mic_muted.store(false, Ordering::Release);
        assert_eq!(
            rt.with_current_pcm_gate(room, mic, PcmGateKind::Mic, sink),
            Ok(Some(1.0))
        );
        rt.stop_live_mic();
        assert!(rt
            .with_current_pcm_gate(room, mic, PcmGateKind::Mic, sink)
            .is_err());
        let next_mic = rt.mic_generation.load(Ordering::Acquire);
        assert_eq!(
            rt.with_current_pcm_gate(room, next_mic, PcmGateKind::Mic, sink),
            Ok(None)
        );
        rt.invalidate_room_operation();
        assert!(rt
            .with_current_pcm_gate(room, next_audio, PcmGateKind::Share, sink)
            .is_err());
        assert_eq!(count.get(), 2, "one share and one voice delivery only");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pcm_delivery_critical_section_serializes_producer_cutoff() {
        let dir = std::env::temp_dir().join(format!("ll-pcm-race-{}", uuid::Uuid::now_v7()));
        let rt =
            AppRuntime::new_with_defaults(dir.join("settings.json"), dir.join("downloads"), false);
        let room = rt.begin_room_operation();
        rt.session.write().unwrap().phase = RoomPhase::Active;
        let producer = rt.share_audio_generation.load(Ordering::Acquire);
        let deliveries = AtomicU32::new(0);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (cut_tx, cut_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let rt_ref = &rt;
            let deliveries_ref = &deliveries;
            scope.spawn(move || {
                rt_ref
                    .with_current_pcm_gate(room, producer, PcmGateKind::Share, |_| {
                        entered_tx.send(()).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                        deliveries_ref.fetch_add(1, Ordering::SeqCst);
                    })
                    .unwrap()
                    .unwrap();
            });
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            // The producer has passed validation but not finished delivery.
            // Cutoff cannot race past the native injection critical section.
            assert!(rt.local_sender_gate.try_lock().is_err());
            scope.spawn(|| {
                rt.cut_local_sender();
                cut_tx.send(()).unwrap();
            });
            release_tx.send(()).unwrap();
            cut_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(rt
                .with_current_pcm_gate(room, producer, PcmGateKind::Share, |_| {
                    deliveries.fetch_add(1, Ordering::SeqCst);
                })
                .is_err());
        });
        assert_eq!(deliveries.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn native_pcm_poll_once_drops_pending_future_without_delivering() {
        struct PendingDelivery<'a> {
            polls: &'a Cell<u32>,
            dropped: &'a Cell<bool>,
            deliveries: &'a Cell<u32>,
        }
        impl Future for PendingDelivery<'_> {
            type Output = ();
            fn poll(self: std::pin::Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
                let attempts = self.polls.get() + 1;
                self.polls.set(attempts);
                if attempts == 1 {
                    Poll::Pending
                } else {
                    self.deliveries.set(self.deliveries.get() + 1);
                    Poll::Ready(())
                }
            }
        }
        impl Drop for PendingDelivery<'_> {
            fn drop(&mut self) {
                self.dropped.set(true);
            }
        }
        let polls = Cell::new(0);
        let dropped = Cell::new(false);
        let delivered = Cell::new(0);
        assert_eq!(
            poll_native_once(PendingDelivery {
                polls: &polls,
                dropped: &dropped,
                deliveries: &delivered
            }),
            None
        );
        assert_eq!(polls.get(), 1);
        assert!(dropped.get());
        assert_eq!(delivered.get(), 0);
        assert_eq!(
            poll_native_once(async {
                delivered.set(delivered.get() + 1);
                7
            }),
            Some(7)
        );
        assert_eq!(delivered.get(), 1);
    }
}
