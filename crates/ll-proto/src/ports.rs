//! Frozen cross-crate Rust Trait ports so Wave 1 & Wave 2 parallel Agents
//! build cleanly against identical boundaries without editing shared files.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::errors::LlError;
use crate::types::{
    DisplayBounds, MediaStatsSummary, MicPermState, PeerId, QualityPresetId, ShareSourceKind,
    UpdateChannel, UpdateManifest, VideoEncoderPreference,
};
use crate::wire::{CtrlRealtimePacket, CtrlReliableMsg, MouseButton, VideoFramePacket};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MacAppAudioSource {
    pub pid: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceList {
    pub inputs: Vec<AudioDeviceInfo>,
    pub outputs: Vec<AudioDeviceInfo>,
    pub mac_apps: Vec<MacAppAudioSource>,
    pub perm_state: MicPermState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSourceInfo {
    pub id: String,
    pub name: String,
    pub kind: ShareSourceKind,
    pub is_primary: bool,
    pub bounds: DisplayBounds,
    pub scale_factor_pct: u16,
    pub thumb_data_url: Option<String>,
}

/// Callback invoked when `ll-media` receives a compressed Annex-B video frame before decode.
pub type EncodedVideoCallback = Arc<dyn Fn(VideoFramePacket) + Send + Sync>;

#[async_trait]
pub trait AudioPipelinePort: Send + Sync {
    async fn list_devices(&self) -> Result<AudioDeviceList, LlError>;
    async fn set_muted(&self, muted: bool) -> Result<(), LlError>;
    async fn set_input_device(&self, id: Option<String>) -> Result<(), LlError>;
    async fn set_output_device(&self, id: Option<String>) -> Result<(), LlError>;
    async fn set_peer_volume(&self, peer_id: &PeerId, gain: f32) -> Result<(), LlError>;
    async fn set_peer_muted(&self, peer_id: &PeerId, muted: bool) -> Result<(), LlError>;
    async fn set_send_share_gain(&self, gain: f32) -> Result<(), LlError>;
    async fn set_recv_share_gain(&self, gain: f32) -> Result<(), LlError>;
    async fn start_share_audio(&self, mac_app_pid: Option<u32>) -> Result<(), LlError>;
    async fn stop_share_audio(&self) -> Result<(), LlError>;
    async fn reset_room_gains(&self) -> Result<(), LlError>;
}

#[async_trait]
pub trait VideoCapturePort: Send + Sync {
    /// Exact currently captured source; never infer a window from the display list.
    fn active_capture_source(&self) -> Option<CaptureSourceInfo> {
        None
    }
    async fn list_sources(&self) -> Result<Vec<CaptureSourceInfo>, LlError>;
    async fn start_capture(
        &self,
        source_kind: ShareSourceKind,
        source_id: &str,
        preset: QualityPresetId,
    ) -> Result<CaptureSourceInfo, LlError>;
    async fn stop_capture(&self) -> Result<(), LlError>;
    fn is_self_window_on_display(&self, display_id: &str) -> bool;
    /// Whether the active capture has a native encoded-frame producer.
    /// `None` means the backend does not expose this capability.
    fn native_encoder_active(&self) -> Option<bool> {
        None
    }
}

#[async_trait]
pub trait MediaEnginePort: Send + Sync {
    fn set_encoded_video_callback(&self, cb: Option<EncodedVideoCallback>);
    async fn connect_peer(&self, peer_id: &PeerId, polite: bool) -> Result<(), LlError>;
    async fn disconnect_peer(&self, peer_id: &PeerId) -> Result<(), LlError>;
    async fn set_share_preset(&self, preset: QualityPresetId) -> Result<(), LlError>;
    fn set_video_encoder_preference(&self, preference: VideoEncoderPreference);
    async fn set_viewer_preset(
        &self,
        viewer_peer_id: &PeerId,
        max_preset: QualityPresetId,
    ) -> Result<(), LlError>;
    async fn request_keyframe(&self) -> Result<(), LlError>;
    async fn send_chat_text(
        &self,
        peer_ids: &[PeerId],
        msg_id: &str,
        text: &str,
    ) -> Result<(), LlError>;
    async fn send_chat_image(
        &self,
        peer_ids: &[PeerId],
        msg_id: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<(), LlError>;
    async fn send_ctrl_reliable(
        &self,
        peer_id: &PeerId,
        msg: &CtrlReliableMsg,
    ) -> Result<(), LlError>;
    async fn send_ctrl_realtime(
        &self,
        peer_id: &PeerId,
        pkt: &CtrlRealtimePacket,
    ) -> Result<(), LlError>;
    async fn collect_stats(&self) -> Option<MediaStatsSummary>;
    async fn shutdown_all(&self);
}

pub trait InputInjectorPort: Send + Sync {
    fn move_abs(&self, px: i32, py: i32, bounds: DisplayBounds) -> Result<(), LlError>;
    fn move_rel(&self, dx: i16, dy: i16) -> Result<(), LlError>;
    fn mouse_button(&self, button: MouseButton, down: bool) -> Result<(), LlError>;
    fn mouse_wheel(&self, dx: f64, dy: f64) -> Result<(), LlError>;
    fn key_event(&self, code: &str, down: bool, smart_cross_os_map: bool) -> Result<(), LlError>;
    fn ime_commit(&self, text: &str) -> Result<(), LlError>;
}

#[async_trait]
pub trait UpdaterPort: Send + Sync {
    async fn check(&self, channel: UpdateChannel) -> Result<Option<UpdateManifest>, LlError>;
    async fn download(&self, manifest: &UpdateManifest) -> Result<String, LlError>;
    async fn cancel_download(&self) -> Result<(), LlError>;
    async fn install_and_restart(&self, installer_path: &str) -> Result<(), LlError>;
}
