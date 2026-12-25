//! LightLive-Next WebRTC media & SCTP DataChannel engine (`crates/ll-media`).
//!
//! Implements [`ll_proto::MediaEnginePort`] over prebuilt `libwebrtc 0.5.2`:
//! - Zero-playout-delay `PeerConnectionFactory` with Full-Mesh Polite Peer negotiation
//! - Mandatory `dtlsProof` HMAC verification before `setRemoteDescription`
//! - 24-byte Annex-B compressed video frame tap (`webrtc_sys::encoded_decoder_tap`)
//! - 4 negotiated SCTP DataChannels (`0=chat`, `1=ctrl-reliable`, `2=ctrl-realtime`, `3=file`)
//! - `chat` text + 10 MiB / 16 KiB chunked image transfer with SHA-256 & 30s GC

pub mod chat_dc;
pub mod engine;
pub mod peer;
pub mod video;

pub use chat_dc::{
    encode_ack_message, encode_text_message, is_allowed_image_mime, new_msg_id_v7,
    parse_msg_id_uuid_bytes, prepare_image_transfer, validate_chat_text, ChatDcDispatchResult,
    ChatDcJsonMsg, ChatDcSession, ChatInboundAction, CompletedChatImage, ImageReassembler,
    OutboundDeliveryTracker, PreparedImageTransfer, ALLOWED_IMAGE_MIMES, CHAT_ACK_TIMEOUT_MS,
    IMAGE_ASSEMBLY_TTL_MS, MAX_CONCURRENT_IMAGE_ASSEMBLIES_PER_PEER,
};
pub use engine::{MediaEngine, MediaEngineConfig};
pub use ll_proto::MediaEnginePort;
pub use peer::{
    IceCandidatePayload, InboundMediaEvent, OutboundSignal, PeerSession, PeerSessionParams,
    RoomMediaAuth, DC_ID_CHAT, DC_ID_CTRL_REALTIME, DC_ID_CTRL_RELIABLE, DC_ID_FILE,
    DC_LABEL_CHAT, DC_LABEL_CTRL_REALTIME, DC_LABEL_CTRL_RELIABLE, DC_LABEL_FILE,
};
pub use video::{
    compute_fair_viewer_bitrates, effective_viewer_preset, extract_sdp_dtls_fingerprint,
    is_polite_peer, list_h264_nal_types, needs_turn_refresh, parse_h264_sps_codec_string,
    VideoTapHandle, PLAYOUT_DELAY_EXTMAP_URI, TURN_REFRESH_LEAD_MS,
};
