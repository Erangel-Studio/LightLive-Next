use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub type PeerId = String;
pub type StateEpoch = u32;
pub type ShareEpoch = u32;
pub type ControlEpoch = u32;
pub type MediaEpoch = u32;

/// Control permission bitmask: bit0 = Keyboard+Mouse, bit1 = Gamepad (V3).
pub type ControlScopeMask = u8;
pub const SCOPE_NONE: ControlScopeMask = 0;
pub const SCOPE_KM: ControlScopeMask = 1 << 0;
pub const SCOPE_GAMEPAD: ControlScopeMask = 1 << 1;

pub const MAX_ROOM_PEERS: usize = 3;
pub const MIN_ROOM_KEY_CHARS: usize = 6;
pub const MAX_ROOM_KEY_CHARS: usize = 128;
pub const MAX_CHAT_TEXT_CHARS: usize = 2000;
pub const MAX_CHAT_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_CHAT_MESSAGES: usize = 200;
pub const MAX_CHAT_IMAGES: usize = 50;
pub const MAX_CHAT_RAM_BYTES: usize = 150 * 1024 * 1024;
pub const REQUEST_TTL_MS: u64 = 30_000;
pub const CTRL_COOLDOWN_MS: u64 = 60_000;
pub const CTRL_HANDSHAKE_GRACE_MS: u64 = 5_000;
pub const CTRL_WATCHDOG_MS: u64 = 2_000;
pub const PILL_GUARD_MARGIN_PX: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Platform {
    Windows,
    Macos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum QualityPresetId {
    #[default]
    #[serde(rename = "office_1080p30")]
    Office1080p30,
    #[serde(rename = "game_720p60")]
    Game720p60,
    #[serde(rename = "game_1080p60")]
    Game1080p60,
    #[serde(rename = "high_1440p60")]
    High1440p60,
    #[serde(rename = "ultra_4k60")]
    Ultra4k60,
    #[serde(rename = "saver_720p30")]
    Saver720p30,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DegradationPreference {
    /// Keep the requested resolution and frame-rate targets; rate control may still drop frames.
    MaintainFramerateAndResolution,
    MaintainResolution,
    MaintainFramerate,
    Balanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityPresetSpec {
    pub id: QualityPresetId,
    pub label_zh: &'static str,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub max_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub degradation: DegradationPreference,
}

impl QualityPresetId {
    /// A native Retina frame may be taller than 2160 without exceeding the
    /// Ultra preset's 4K pixel budget. Keep both axes within the 3840px
    /// encoder bound; this is not a 5K/6K preset.
    pub fn allows_native_ultra_dimensions(self, width: u32, height: u32) -> bool {
        if self != Self::Ultra4k60 || width < 2 || height < 2 {
            return false;
        }
        let spec = self.spec();
        let max_axis = spec.width.max(spec.height);
        width <= max_axis
            && height <= max_axis
            && u64::from(width) * u64::from(height)
                <= u64::from(spec.width) * u64::from(spec.height)
    }

    pub const fn spec(self) -> QualityPresetSpec {
        use DegradationPreference::*;
        use QualityPresetId::*;
        match self {
            Office1080p30 => QualityPresetSpec {
                id: self,
                label_zh: "普通屏幕 · 1080p30",
                width: 1920,
                height: 1080,
                fps: 30,
                max_bitrate_kbps: 6000,
                min_bitrate_kbps: 800,
                degradation: MaintainResolution,
            },
            Game720p60 => QualityPresetSpec {
                id: self,
                label_zh: "游戏流畅 · 720p60",
                width: 1280,
                height: 720,
                fps: 60,
                max_bitrate_kbps: 4500,
                min_bitrate_kbps: 1000,
                degradation: MaintainFramerate,
            },
            Game1080p60 => QualityPresetSpec {
                id: self,
                label_zh: "游戏低延迟 · 1080p60",
                width: 1920,
                height: 1080,
                fps: 60,
                max_bitrate_kbps: 8000,
                min_bitrate_kbps: 1500,
                degradation: MaintainFramerate,
            },
            High1440p60 => QualityPresetSpec {
                id: self,
                label_zh: "高画质 · 1440p60",
                width: 2560,
                height: 1440,
                fps: 60,
                max_bitrate_kbps: 10000,
                min_bitrate_kbps: 2000,
                degradation: MaintainFramerate,
            },
            Ultra4k60 => QualityPresetSpec {
                id: self,
                label_zh: "超清 · 4K60",
                width: 3840,
                height: 2160,
                fps: 60,
                max_bitrate_kbps: 12000,
                min_bitrate_kbps: 2500,
                degradation: MaintainFramerateAndResolution,
            },
            Saver720p30 => QualityPresetSpec {
                id: self,
                label_zh: "弱网省流 · 720p30",
                width: 1280,
                height: 720,
                fps: 30,
                max_bitrate_kbps: 1200,
                min_bitrate_kbps: 350,
                degradation: Balanced,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayCoordSpace {
    /// Windows virtual desktop physical pixels (supports negative x/y for left/top secondary monitors).
    WinVirtualPx,
    /// macOS CGDisplayBounds global logical points (never Retina 2x backing pixels).
    MacGlobalPt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub coord_space: DisplayCoordSpace,
}

impl DisplayBounds {
    pub fn inflate(self, margin: i32) -> Self {
        Self {
            x: self.x.saturating_sub(margin),
            y: self.y.saturating_sub(margin),
            width: self.width.saturating_add(margin.saturating_mul(2)),
            height: self.height.saturating_add(margin.saturating_mul(2)),
            coord_space: self.coord_space,
        }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x
            && px < self.x.saturating_add(self.width)
            && py >= self.y
            && py < self.y.saturating_add(self.height)
    }

    /// Maps normalized `[0.0, 1.0]^2` strictly clamped within `[x, x + width - 1] x [y, y + height - 1]`.
    pub fn map_normalized(self, x_norm: f64, y_norm: f64) -> (i32, i32) {
        let xn = x_norm.clamp(0.0, 1.0);
        let yn = y_norm.clamp(0.0, 1.0);
        let max_dx = (self.width - 1).max(0) as f64;
        let max_dy = (self.height - 1).max(0) as f64;
        let px = self.x + (xn * max_dx).round() as i32;
        let py = self.y + (yn * max_dy).round() as i32;
        (
            px.clamp(self.x, self.x + (self.width - 1).max(0)),
            py.clamp(self.y, self.y + (self.height - 1).max(0)),
        )
    }

    /// Converts a Windows virtual pixel coordinate `(px, py)` into `SendInput`
    /// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` `0..=65535` space.
    pub fn to_win_virtualdesk_abs(px: i32, py: i32, virtual_desktop: DisplayBounds) -> (i32, i32) {
        let vw = (virtual_desktop.width - 1).max(1) as f64;
        let vh = (virtual_desktop.height - 1).max(1) as f64;
        let nx = ((px - virtual_desktop.x) as f64 / vw).clamp(0.0, 1.0);
        let ny = ((py - virtual_desktop.y) as f64 / vh).clamp(0.0, 1.0);
        ((nx * 65535.0).round() as i32, (ny * 65535.0).round() as i32)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerCapabilities {
    pub can_share_audio: bool,
    pub can_be_controlled_km: bool,
    pub can_be_controlled_gamepad: bool,
    pub can_decode_hevc: bool,
    pub app_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerSummary {
    pub peer_id: PeerId,
    pub avatar_slot: u8,
    pub nickname: String,
    pub platform: Platform,
    pub capabilities: PeerCapabilities,
    pub voice_muted: bool,
    pub joined_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShareSourceKind {
    Display,
    Window,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingSwapState {
    pub swap_id: String,
    pub requester_peer_id: PeerId,
    pub expires_at_ms: u64,
    pub approved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareCoordState {
    pub status: ShareCoordStatus,
    pub share_epoch: ShareEpoch,
    pub sharer_peer_id: Option<PeerId>,
    pub preset_id: QualityPresetId,
    pub source_kind: Option<ShareSourceKind>,
    pub source_display_id: Option<String>,
    pub display_width: u32,
    pub display_height: u32,
    pub has_audio: bool,
    pub pending_swap: Option<PendingSwapState>,
}

impl Default for ShareCoordState {
    fn default() -> Self {
        Self {
            status: ShareCoordStatus::Idle,
            share_epoch: 0,
            sharer_peer_id: None,
            preset_id: QualityPresetId::Office1080p30,
            source_kind: None,
            source_display_id: None,
            display_width: 0,
            display_height: 0,
            has_audio: false,
            pending_swap: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShareCoordStatus {
    Idle,
    Active,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingControlRequest {
    pub request_id: String,
    pub requester_peer_id: PeerId,
    pub target_peer_id: PeerId,
    pub requested_scope: ControlScopeMask,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GamepadSlotAssignment {
    pub slot: u8,
    pub peer_id: PeerId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ControlCoordStatus {
    None,
    Pending,
    Active,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlCoordState {
    pub status: ControlCoordStatus,
    pub control_epoch: ControlEpoch,
    pub host_peer_id: Option<PeerId>,
    pub controller_peer_id: Option<PeerId>,
    pub granted_scope: ControlScopeMask,
    pub gamepad_slots: Vec<GamepadSlotAssignment>,
    pub pending_request: Option<PendingControlRequest>,
}

impl Default for ControlCoordState {
    fn default() -> Self {
        Self {
            status: ControlCoordStatus::None,
            control_epoch: 0,
            host_peer_id: None,
            controller_peer_id: None,
            granted_scope: SCOPE_NONE,
            gamepad_slots: Vec::new(),
            pending_request: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomCoordSnapshot {
    pub proto_version: u8,
    pub state_epoch: StateEpoch,
    pub coordinator_peer_id: PeerId,
    pub peers: Vec<PeerSummary>,
    pub share: ShareCoordState,
    pub control: ControlCoordState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RoomPhase {
    #[default]
    Lobby,
    Connecting,
    Active,
    Reconnecting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicPermState {
    Unknown,
    Granted,
    Denied,
    PermanentlyDenied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlViewMode {
    None,
    Requesting,
    IncomingApproval,
    L3aStandby,
    L3bActive,
    HostActive,
    HostPaused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChatMsgKind {
    Text,
    Image,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChatMsgStatus {
    Sending,
    Sent,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatImageMeta {
    pub width: u32,
    pub height: u32,
    pub full_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMsgMeta {
    pub msg_id: String,
    pub sender_peer_id: PeerId,
    pub sent_at_ms: u64,
    pub kind: ChatMsgKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<ChatImageMeta>,
    pub status: ChatMsgStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalVoiceUi {
    pub muted: bool,
    pub mic_perm: MicPermState,
    pub processing_degraded: Vec<String>,
    pub peer_volumes: BTreeMap<PeerId, f32>,
    pub peer_muted: BTreeMap<PeerId, bool>,
    pub send_share_gain: f32,
    pub recv_share_gain: f32,
}

impl Default for LocalVoiceUi {
    fn default() -> Self {
        Self {
            muted: true,
            mic_perm: MicPermState::Unknown,
            processing_degraded: Vec::new(),
            peer_volumes: BTreeMap::new(),
            peer_muted: BTreeMap::new(),
            send_share_gain: 1.0,
            recv_share_gain: 1.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalShareUi {
    pub hide_local_mirror: bool,
    pub viewer_max_preset: Option<QualityPresetId>,
    pub coord_anomaly: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalControlUi {
    pub view_mode: ControlViewMode,
    #[serde(default)]
    pub focus_generation: u64,
    pub relative_mouse_locked: bool,
    pub smart_cross_os_map: bool,
    pub emergency_still_sharing_banner: bool,
    pub mini_pill_visible: bool,
}

impl Default for LocalControlUi {
    fn default() -> Self {
        Self {
            view_mode: ControlViewMode::None,
            focus_generation: 0,
            relative_mouse_locked: false,
            smart_cross_os_map: true,
            emergency_still_sharing_banner: false,
            mini_pill_visible: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatUiState {
    pub can_send: bool,
    pub messages: Vec<ChatMsgMeta>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdaterStatusKind {
    #[default]
    Idle,
    Unconfigured,
    Checking,
    Available,
    Downloading,
    Ready,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterUiState {
    pub status: UpdaterStatusKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes_md: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_pct: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// Complete frontend Zustand projection emitted via `ll://state_snapshot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppUiSnapshot {
    pub phase: RoomPhase,
    pub self_peer_id: Option<PeerId>,
    pub room_key_masked: Option<String>,
    pub can_reveal_key: bool,
    pub img_base_url: Option<String>,
    pub coord: Option<RoomCoordSnapshot>,
    pub local_voice: LocalVoiceUi,
    pub local_share: LocalShareUi,
    pub local_control: LocalControlUi,
    pub chat: ChatUiState,
    pub updater: UpdaterUiState,
}

impl Default for AppUiSnapshot {
    fn default() -> Self {
        Self {
            phase: RoomPhase::Lobby,
            self_peer_id: None,
            room_key_masked: None,
            can_reveal_key: false,
            img_base_url: None,
            coord: None,
            local_voice: LocalVoiceUi::default(),
            local_share: LocalShareUi::default(),
            local_control: LocalControlUi::default(),
            chat: ChatUiState::default(),
            updater: UpdaterUiState::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowBoundsSetting {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub monitor_name: String,
}

impl WindowBoundsSetting {
    /// Clamps saved window dimensions cleanly into `[min(960x640, work_area), work_area]`.
    pub fn clamp_to_work_area(saved_w: u32, saved_h: u32, work_w: u32, work_h: u32) -> (u32, u32) {
        let min_w = 960u32.min(work_w);
        let min_h = 640u32.min(work_h);
        (saved_w.clamp(min_w, work_w), saved_h.clamp(min_h, work_h))
    }
}

/// Local microphone preferences, not a claim that the DSP is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VoiceProcessingSettings {
    pub echo_cancellation: bool,
    pub noise_suppression: bool,
    pub automatic_gain: bool,
    pub input_gain_percent: u16,
}

impl Default for VoiceProcessingSettings {
    fn default() -> Self {
        Self {
            echo_cancellation: true,
            noise_suppression: true,
            automatic_gain: true,
            input_gain_percent: 100,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioSettings {
    pub preferred_input_id: Option<String>,
    pub preferred_output_id: Option<String>,
    pub default_share_preset: QualityPresetId,
    #[serde(default)]
    pub voice_processing: VoiceProcessingSettings,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvancedSettings {
    pub custom_signaling_url: Option<String>,
    pub custom_turn_urls: Vec<String>,
    #[serde(default)]
    pub video_encoder: VideoEncoderPreference,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoEncoderPreference {
    #[default]
    Hardware,
    Software,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterSettings {
    pub channel: UpdateChannel,
    pub skipped_version: Option<String>,
    pub snooze_until_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSettings {
    pub schema_version: u8,
    pub theme: ThemeMode,
    pub self_nickname: String,
    pub window_bounds: Option<WindowBoundsSetting>,
    pub audio: AudioSettings,
    pub advanced: AdvancedSettings,
    pub updater: UpdaterSettings,
}

impl Default for LocalSettings {
    fn default() -> Self {
        Self {
            schema_version: 1,
            theme: ThemeMode::System,
            self_nickname: String::new(),
            window_bounds: None,
            audio: AudioSettings::default(),
            advanced: AdvancedSettings::default(),
            updater: UpdaterSettings::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAsset {
    pub file_name: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateManifest {
    pub schema_version: u8,
    pub channel: UpdateChannel,
    pub version: String,
    pub published_at_ms: u64,
    pub notes_md: String,
    pub assets: BTreeMap<String, UpdateAsset>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature_ed25519: Option<String>,
}

/// Address categories for diagnostic ICE candidates. Never serialize the actual address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IceAddressKind {
    Unknown,
    Mdns,
    Loopback,
    Private,
    LinkLocal,
    CarrierNat,
    Synthetic,
    Public,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IceCandidateKind {
    Host,
    Srflx,
    Prflx,
    Relay,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IceRouteProtocol {
    Udp,
    Tcp,
    Tls,
    Unknown,
}

/// Only known ICE service port categories, never an arbitrary peer port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IcePortKind {
    StunTurn,
    TlsTurn,
    Https,
    Http,
    Dns,
    Other,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaIceRouteDetails {
    pub local_candidate_type: IceCandidateKind,
    pub remote_candidate_type: IceCandidateKind,
    pub local_address_kind: IceAddressKind,
    pub remote_address_kind: IceAddressKind,
    pub protocol: IceRouteProtocol,
    pub remote_port_kind: IcePortKind,
    pub relay_protocol: IceRouteProtocol,
    /// Cumulative counters for the selected pair, not the whole process.
    pub bytes_sent: u64,
    pub bytes_received: u64,
    /// Rates are absent on the first sample, after a route change, or unavailable telemetry.
    pub tx_kbps: Option<u32>,
    pub rx_kbps: Option<u32>,
    pub available_outgoing_kbps: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderLimitation {
    None,
    Cpu,
    Bandwidth,
    Other,
}

/// Only export known encoder families, never an arbitrary implementation string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderImplementationKind {
    VideoToolbox,
    MediaFoundation,
    OpenH264,
    Other,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaEncoderDetails {
    pub quality_limitation_reason: EncoderLimitation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder_implementation: Option<EncoderImplementationKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_efficient_encoder: Option<bool>,
    pub encoder_target_kbps: Option<u32>,
    pub sender_allocation_kbps: Option<u32>,
    pub sender_target_fps: Option<u32>,
    pub sender_scale_down: Option<f64>,
    pub source_width: Option<u32>,
    pub source_height: Option<u32>,
    /// Native WebRTC video-source frame rate (not a synthetic capture target).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fps: Option<u32>,
    /// Measured encoded frames/sec and average encoding time over the recent interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoded_fps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_encode_ms: Option<f64>,
    /// A target shortfall is informative even if a static desktop sends few frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps_below_target: Option<bool>,
    /// Describes whether frames reach the encoder through a native GPU path.
    /// `cpu_i420` means the compatibility path performs a CPU readback and
    /// color conversion before encoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_path: Option<String>,
    /// True when the requested 4K60 path is running through a compatibility
    /// fallback. The reason is intentionally allowlisted and diagnostic-safe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceTransportStats {
    /// Voice RTP for the selected peer, not the room aggregate, video or shared
    /// application audio. None means unavailable/unproven (not zero).
    pub tx_kbps: Option<u32>,
    pub rx_kbps: Option<u32>,
    pub tx_loss_pct: Option<f64>,
    pub rx_loss_pct: Option<f64>,
    pub tx_rtt_ms: Option<f64>,
    pub rx_jitter_ms: Option<f64>,
    /// Average playout-buffer delay over the most recent measured interval.
    pub rx_jitter_buffer_ms: Option<f64>,
    /// Samples concealed by the receiving decoder in the measured interval.
    pub rx_concealed_samples: Option<u64>,
    pub tx_codec: Option<VoiceCodecKind>,
    pub rx_codec: Option<VoiceCodecKind>,
    /// Explicit values in selected Opus codec's negotiated fmtp. This is
    /// signaling evidence, not proof that every RTP packet uses FEC/DTX.
    pub tx_opus_fec_signaled: Option<bool>,
    pub rx_opus_fec_signaled: Option<bool>,
    pub tx_opus_dtx_signaled: Option<bool>,
    pub rx_opus_dtx_signaled: Option<bool>,
}

/// Allowlisted codec family only; never export arbitrary SDP/codec strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceCodecKind {
    Opus,
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaStatsSummary {
    pub preset: QualityPresetId,
    pub connection_type: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub rtt_ms: u32,
    pub loss_pct: f32,
    pub quality_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ice_route_details: Option<MediaIceRouteDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder_details: Option<MediaEncoderDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_transport: Option<VoiceTransportStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_inbound: Option<MediaVideoInboundStats>,
}

/// Aggregate-only inbound screen-video counters. No addresses, room keys or
/// payloads are retained; these fields distinguish RTP arrival from decoder
/// and renderer failures in sanitized diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaVideoInboundStats {
    pub packets_received: u64,
    pub bytes_received: u64,
    pub packets_lost: i64,
    pub ssrc: u32,
    pub codec_mime_type: Option<String>,
    pub payload_type: Option<u32>,
    pub codec_fmtp: Option<String>,
    pub frames_received: u64,
    pub frames_decoded: u32,
    pub key_frames_decoded: u32,
    pub frames_rendered: u32,
    pub pli_count: u32,
    pub fir_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagTimelineEntry {
    pub ts_offset_ms: u64,
    pub level: String,
    pub event: String,
    pub code: Option<String>,
}

/// Only numeric/boolean local DSP telemetry; never raw PCM or a device identifier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceDspSummary {
    pub aec_active: bool,
    pub ns_active: bool,
    pub agc_active: bool,
    pub raw_rms: f32,
    pub processed_rms: f32,
    pub processing_ms: f64,
    pub clipped_samples: u16,
    pub render_reference: bool,
    pub delay_known: bool,
    pub capture_dropped: u64,
    #[serde(default)]
    pub capture_queue_full: u64,
    #[serde(default)]
    pub capture_stale: u64,
    #[serde(default)]
    pub capture_invalid_pcm: u64,
    #[serde(default)]
    pub capture_native_send_failed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_gap_ms: Option<u64>,
    #[serde(default)]
    pub reference_dropped: u64,
    #[serde(default)]
    pub processor_resets: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_erle_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_echo_delay_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_erl_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_frame_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_capture: Option<VoiceNativeCaptureSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playout: Option<VoicePlayoutSummary>,
    pub degraded: bool,
}

/// Native input callback counters in the device sample clock, not 10ms
/// processed PCM frames. Scoped to one native capture generation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceNativeCaptureSummary {
    pub callback_count: u64,
    pub input_sample_frames: u64,
    pub dropped_sample_frames: u64,
    pub max_callback_sample_frames: u64,
    pub sample_rate: f64,
}

/// Local playback counters, scoped to an output generation, not network loss.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoicePlayoutSummary {
    pub mixer_underrun_events: u64,
    pub mixer_overflow_samples: u64,
    pub mixer_clock_discarded_samples: u64,
    pub skipped_clock_ticks: u64,
    pub device_underrun_samples: u64,
    pub device_overflow_samples: u64,
    pub native_reference_drops: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticReport {
    pub schema_version: u8,
    pub generated_at_utc: String,
    pub app_version: String,
    pub commit_id: String,
    pub os: String,
    pub os_version: String,
    pub arch: String,
    pub in_room: bool,
    pub peer_count: usize,
    pub role: String,
    pub share_active: bool,
    pub control_active: bool,
    pub muted: bool,
    pub mic_perm: MicPermState,
    pub aec_active: bool,
    pub ns_active: bool,
    pub agc_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_processing: Option<VoiceDspSummary>,
    pub output_switched_count: u32,
    pub media: Option<MediaStatsSummary>,
    pub timeline: Vec<DiagTimelineEntry>,
}
