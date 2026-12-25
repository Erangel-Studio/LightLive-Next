//! Dependency-injected `AppRuntime` holding `RoomSession`, `LocalSettings`,
//! cross-crate Trait ports (`AudioPipelinePort`, `VideoCapturePort`, `MediaEnginePort`,
//! `UpdaterPort`), and OS wake-lock management.
//!
//! Wave 1-Merge (`W1-M1`) swaps `MockAudioPipeline` / `MockVideoCapture` / `MockMediaEngine`
//! for the real `ll-audio` / `ll-capture` / `ll-media` backends in [`AppRuntime::new_with_defaults`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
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
use ll_audio::AudioPipeline;
use ll_capture::CaptureManager;
use ll_input::{create_native_injector, GamepadSlotManager, GamepadWatchdog, MockInputInjector};
use ll_media::{FileTransferSession, MediaEngine, MediaEngineConfig, PingProbeSession};
use ll_room::{export_sanitized_json, RoomSession, SensitiveSecrets};
use ll_updater::{CrashReportStore, R2Updater, R2UpdaterConfig, DEFAULT_R2_PUBLIC_BASE_URL};
use zeroize::Zeroizing;

use crate::protocols::generate_session_nonce;
use crate::settings::load_settings;

/// Keeps the OS display/system awake while microphone is open or screen sharing is active.
pub struct WakeLockGuard {
    enable_os_hooks: bool,
    active: AtomicBool,
    #[cfg(target_os = "macos")]
    child: Mutex<Option<std::process::Child>>,
}

impl WakeLockGuard {
    pub fn new(enable_os_hooks: bool) -> Self {
        Self {
            enable_os_hooks,
            active: AtomicBool::new(false),
            #[cfg(target_os = "macos")]
            child: Mutex::new(None),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub fn set_needed(&self, needed: bool) {
        let prev = self.active.swap(needed, Ordering::SeqCst);
        if prev == needed || !self.enable_os_hooks {
            return;
        }
        if needed {
            self.acquire_os();
        } else {
            self.release_os();
        }
    }

    #[cfg(target_os = "macos")]
    fn acquire_os(&self) {
        let pid = std::process::id().to_string();
        if let Ok(child) = std::process::Command::new("caffeinate")
            .args(["-d", "-i", "-w", &pid])
            .spawn()
        {
            if let Ok(mut guard) = self.child.lock() {
                if let Some(mut old) = guard.replace(child) {
                    let _ = old.kill();
                    let _ = old.wait();
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn release_os(&self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn acquire_os(&self) {
        const ES_CONTINUOUS: u32 = 0x8000_0000;
        const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
        const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
        #[link(name = "kernel32")]
        extern "system" {
            fn SetThreadExecutionState(es_flags: u32) -> u32;
        }
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        }
    }

    #[cfg(target_os = "windows")]
    fn release_os(&self) {
        const ES_CONTINUOUS: u32 = 0x8000_0000;
        #[link(name = "kernel32")]
        extern "system" {
            fn SetThreadExecutionState(es_flags: u32) -> u32;
        }
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    fn acquire_os(&self) {}

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    fn release_os(&self) {}
}

impl Drop for WakeLockGuard {
    fn drop(&mut self) {
        self.set_needed(false);
    }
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
        Ok(src)
    }

    async fn stop_capture(&self) -> Result<(), LlError> {
        self.capturing.store(false, Ordering::SeqCst);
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
    pub capture: Arc<dyn VideoCapturePort>,
    pub media: Arc<dyn MediaEnginePort>,
    pub input: Arc<dyn InputInjectorPort>,
    pub updater: Arc<dyn UpdaterPort>,
    pub ctrl_input_seq: AtomicU32,
    pub r2_updater: Option<Arc<R2Updater>>,
    pub wake_lock: Arc<WakeLockGuard>,
    pub timeline: RwLock<Vec<DiagTimelineEntry>>,
    pub started_at: Instant,
    pub output_switched_count: AtomicU32,
    pub latest_manifest: RwLock<Option<UpdateManifest>>,
    pub downloaded_installer_path: RwLock<Option<String>>,
    pub key_reveal_generation: AtomicU64,
    // Wave 3 subsystems
    pub gamepad_slots: Mutex<GamepadSlotManager>,
    pub gamepad_watchdog: Mutex<GamepadWatchdog>,
    pub file_transfer: Mutex<FileTransferSession>,
    pub ping_probe: Mutex<PingProbeSession>,
    pub crash_store: CrashReportStore,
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
        let mut upd_cfg = R2UpdaterConfig::new(
            update_base,
            env!("CARGO_PKG_VERSION"),
            download_dir,
        );
        upd_cfg.skipped_version = settings.updater.skipped_version.clone();
        upd_cfg.snooze_until_ms = settings.updater.snooze_until_ms;

        let r2 = Arc::new(
            R2Updater::new(upd_cfg).expect("R2Updater rustls client initialization"),
        );
        let updater_port: Arc<dyn UpdaterPort> = r2.clone();

        let audio: Arc<dyn AudioPipelinePort> = if enable_os_hooks {
            Arc::new(AudioPipeline::new_native())
        } else {
            Arc::new(MockAudioPipeline::default())
        };
        let capture: Arc<dyn VideoCapturePort> = if enable_os_hooks {
            Arc::new(CaptureManager::new_native())
        } else {
            Arc::new(MockVideoCapture::default())
        };
        let media: Arc<dyn MediaEnginePort> = if enable_os_hooks {
            Arc::new(MediaEngine::new(MediaEngineConfig::default()))
        } else {
            Arc::new(MockMediaEngine::default())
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
            capture,
            media,
            input: Arc::new(MockInputInjector::new(Self::current_platform())),
            updater,
            ctrl_input_seq: AtomicU32::new(1),
            r2_updater,
            wake_lock: Arc::new(WakeLockGuard::new(enable_os_hooks)),
            timeline: RwLock::new(Vec::new()),
            started_at: Instant::now(),
            output_switched_count: AtomicU32::new(0),
            latest_manifest: RwLock::new(None),
            downloaded_installer_path: RwLock::new(None),
            key_reveal_generation: AtomicU64::new(0),
            gamepad_slots: Mutex::new(GamepadSlotManager::new()),
            gamepad_watchdog: Mutex::new(GamepadWatchdog::new()),
            file_transfer: Mutex::new(FileTransferSession::new().with_non_image_only_inbound(true)),
            ping_probe: Mutex::new(PingProbeSession::new()),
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

    pub fn refresh_wake_lock(&self) {
        let needed = self
            .session
            .read()
            .map(|s| {
                let in_room = s.phase == RoomPhase::Active || s.phase == RoomPhase::Reconnecting;
                let mic_open = !s.local_voice.muted;
                let sharing = s
                    .coord
                    .as_ref()
                    .is_some_and(|c| c.share.status == ShareCoordStatus::Active);
                in_room && (mic_open || sharing)
            })
            .unwrap_or(false);
        self.wake_lock.set_needed(needed);
    }

    pub fn ui_snapshot(&self) -> AppUiSnapshot {
        self.session
            .read()
            .map(|s| s.ui_snapshot())
            .unwrap_or_default()
    }

    /// Generates an allowlisted + second-layer regex-audited diagnostic JSON string.
    pub async fn build_sanitized_diagnostic_json(&self) -> String {
        let media = self.media.collect_stats().await;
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
            } else if sess.coord.as_ref().and_then(|c| c.share.sharer_peer_id.as_deref())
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

            let timeline = self
                .timeline
                .read()
                .map(|t| t.clone())
                .unwrap_or_default();

            let report = DiagnosticReport {
                schema_version: 1,
                generated_at_utc: format!("{}ms", Self::now_ms()),
                app_version: self.app_version.clone(),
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
                aec_active: !sess
                    .local_voice
                    .processing_degraded
                    .iter()
                    .any(|s| s == "aec"),
                ns_active: !sess
                    .local_voice
                    .processing_degraded
                    .iter()
                    .any(|s| s == "ns"),
                agc_active: !sess
                    .local_voice
                    .processing_degraded
                    .iter()
                    .any(|s| s == "agc"),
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

        export_sanitized_json(&report, &secrets)
    }

    /// Full cleanup on room leave or window close: revokes remote control, stops capture & audio,
    /// disconnects media, wipes chat & keys, rotates nonce, and releases wake lock.
    pub async fn shutdown_all(&self) {
        let _ = self.capture.stop_capture().await;
        let _ = self.audio.stop_share_audio().await;
        let _ = self.audio.set_muted(true).await;
        let _ = self.audio.reset_room_gains().await;
        self.media.shutdown_all().await;

        if let Ok(mut sess) = self.session.write() {
            let _ = sess.leave_room();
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
        if let Ok(mut ft) = self.file_transfer.lock() {
            *ft = FileTransferSession::new().with_non_image_only_inbound(true);
        }
        if let Ok(mut pp) = self.ping_probe.lock() {
            let _ = pp.disconnect();
        }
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
