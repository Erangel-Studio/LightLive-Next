//! LightLive-Next WebRTC media & SCTP DataChannel engine (`crates/ll-media`).
//!
//! Implements [`ll_proto::MediaEnginePort`] over prebuilt `libwebrtc 0.5.2`:
//! - Zero-playout-delay `PeerConnectionFactory` with Full-Mesh Polite Peer negotiation
//! - Mandatory `dtlsProof` HMAC verification before `setRemoteDescription`
//! - 24-byte Annex-B compressed video frame tap (`webrtc_sys::encoded_decoder_tap`)
//! - 4 negotiated SCTP DataChannels (`0=chat`, `1=ctrl-reliable`, `2=ctrl-realtime`, `3=file`)
//! - `chat` text + 10 MiB / 16 KiB chunked image transfer with SHA-256 & 30s GC

pub mod bitrate;
pub mod chat_dc;
pub mod engine;
pub mod file_transfer;
pub mod latency;
pub mod inbound;
pub mod peer;
pub mod ping_probe;
pub mod signaling_client;
pub mod video;
pub mod voice_processing;

pub use bitrate::{
    allocate_fair_uplink, BitrateControlConfig, MultiViewerBitrateController,
    ViewerBitrateAllocation, ViewerBudgetInput, ABSOLUTE_MIN_BITRATE_KBPS, MAX_DEGRADED_STEP,
    QUALITY_STATE_DEGRADED, QUALITY_STATE_RECOVERED, QUALITY_STATE_STABLE,
};
pub use chat_dc::{
    encode_ack_message, encode_text_message, is_allowed_image_mime, new_msg_id_v7,
    parse_msg_id_uuid_bytes, prepare_image_transfer, validate_chat_text, ChatDcDispatchResult,
    ChatDcJsonMsg, ChatDcSession, ChatInboundAction, CompletedChatImage, ImageReassembler,
    OutboundDeliveryTracker, PreparedImageTransfer, ALLOWED_IMAGE_MIMES, CHAT_ACK_TIMEOUT_MS,
    IMAGE_ASSEMBLY_TTL_MS, MAX_CONCURRENT_IMAGE_ASSEMBLIES_PER_PEER,
};
pub use engine::{MediaEngine, MediaEngineConfig};
pub use file_transfer::{
    decode_file_chunk, encode_file_chunk, extract_lowercase_extension, is_chat_only_image,
    is_dangerous_executable, sanitize_outbound_filename, sanitize_outbound_filename_with_id,
    CompletedInboundFile, FileChunkFrame, FileTransferControlMsg, FileTransferSession,
    InboundFileOffer, InboundFileSummary, InboundTransferState, OutboundFileOptions,
    PeerFileConsent, PreparedFileTransfer, CHAT_ONLY_IMAGE_EXTENSIONS, CHAT_ONLY_IMAGE_MIMES,
    DANGEROUS_EXECUTABLE_EXTENSIONS, FILE_ASSEMBLY_TTL_MS, FILE_CHUNK_HEADER_LEN, FILE_CHUNK_SIZE,
    MAX_CONCURRENT_INBOUND_FILES_PER_PEER, MAX_FILE_TRANSFER_BYTES, MAX_SANITIZED_FILENAME_CHARS,
};
pub use latency::{
    encode_playout_delay_rtp_header_ext, inject_playout_delay_ext, preset_allows_hevc,
    verify_zero_playout_delay, EncoderCapabilities, EncoderFallbackChain, EncoderFallbackNotice,
    EncoderFallbackReason, EncoderSelection, LatencyMetricsWindow, LatencyWindowSummary,
    LowLatencyConfig, VideoEncoderKind, PRD_GAME_P95_TARGET_MS, PRD_MAX_HEALTHY_FPS_JITTER_PCT,
    PRD_OFFICE_P95_TARGET_MS,
};
pub use ll_proto::MediaEnginePort;
pub use peer::{
    IceCandidatePayload, InboundMediaEvent, OutboundSignal, PeerSession, PeerSessionParams,
    RemoteAudioCallback, RoomMediaAuth, DC_ID_CHAT, DC_ID_CTRL_REALTIME, DC_ID_CTRL_RELIABLE,
    DC_ID_FILE, DC_LABEL_CHAT, DC_LABEL_CTRL_REALTIME, DC_LABEL_CTRL_RELIABLE, DC_LABEL_FILE,
};
pub use ping_probe::{
    IncomingPingRequest, PingProbeControl, PingProbePacket, PingProbeSession, PingProbeState,
    PingStatsSnapshot, PingStatsWindow, DEFAULT_PING_TIMEOUT_US, PING_PROBE_MAGIC,
    PING_PROBE_PACKET_LEN, PING_STATS_WINDOW_SIZE,
};
pub use signaling_client::{
    build_room_ws_url, connect_and_drive_signaling, connect_and_drive_signaling_with_resume,
    fetch_turn_credentials, normalize_http_base_url, parse_turn_credentials_json,
    SignalingConnectParams, SignalingEvent, SignalingHandle, DEFAULT_SIGNALING_BASE_URL,
    SIGNALING_CONNECT_TIMEOUT, SIGNALING_HEARTBEAT_INTERVAL,
};
pub use video::{
    compute_fair_viewer_bitrates, effective_viewer_preset, extract_sdp_dtls_fingerprint,
    is_polite_peer, list_h264_nal_types, needs_turn_refresh, parse_h264_sps_codec_string,
    VideoTapHandle, PLAYOUT_DELAY_EXTMAP_URI, TURN_REFRESH_LEAD_MS,
};
