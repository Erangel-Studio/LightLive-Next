//! `chat` SCTP DataChannel framing, image chunking, reassembly, idempotency,
//! and per-peer delivery acknowledgement tracking (docs/06-Detailed-Design.md § 5.3.1).

use std::collections::{HashMap, HashSet, VecDeque};

use ll_proto::{
    decode_chat_img_chunk, encode_chat_img_chunk, ErrorCode, LlError, PeerId,
    CHAT_IMG_MAX_CHUNK_PAYLOAD, MAX_CHAT_IMAGE_BYTES, MAX_CHAT_TEXT_CHARS,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Maximum concurrent in-flight image reassemblies allowed per remote peer.
pub const MAX_CONCURRENT_IMAGE_ASSEMBLIES_PER_PEER: usize = 3;

/// Incomplete image reassembly expiration timeout in milliseconds (30 seconds).
pub const IMAGE_ASSEMBLY_TTL_MS: u64 = 30_000;

/// Per-message delivery acknowledgement timeout in milliseconds (5 seconds).
pub const CHAT_ACK_TIMEOUT_MS: u64 = 5_000;

/// Allowed MIME types for room chat images.
pub const ALLOWED_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

const MAX_SEEN_MSG_IDS: usize = 2048;
const MAX_OUTBOUND_DELIVERY_RECORDS: usize = 2048;

/// JSON messages sent on the reliable `chat` SCTP DataChannel (`binary = false`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum ChatDcJsonMsg {
    Text {
        #[serde(rename = "msgId")]
        msg_id: String,
        #[serde(rename = "sentAtMs")]
        sent_at_ms: u64,
        body: String,
    },
    ImgMeta {
        #[serde(rename = "msgId")]
        msg_id: String,
        #[serde(rename = "sentAtMs")]
        sent_at_ms: u64,
        mime: String,
        #[serde(rename = "byteLen")]
        byte_len: usize,
        width: u32,
        height: u32,
        #[serde(rename = "chunkCount")]
        chunk_count: u16,
        sha256: String,
    },
    Ack {
        #[serde(rename = "msgId")]
        msg_id: String,
        ok: bool,
    },
}

/// Prepared outbound image transfer: metadata JSON + binary chunk frames (`<= 16 KiB` payload each).
#[derive(Debug, Clone)]
pub struct PreparedImageTransfer {
    pub meta_json: String,
    pub meta: ChatDcJsonMsg,
    pub chunks: Vec<Vec<u8>>,
    pub sha256: String,
}

/// Verified, fully reassembled inbound image emitted by [`ImageReassembler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedChatImage {
    pub peer_id: PeerId,
    pub msg_id: String,
    pub sent_at_ms: u64,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

/// Generates a new RFC 9562 UUID v7 string for chat messages.
pub fn new_msg_id_v7() -> String {
    Uuid::now_v7().to_string()
}

/// Parses a UUID string into its 16-byte RFC 9562 Big-Endian representation.
pub fn parse_msg_id_uuid_bytes(msg_id: &str) -> Result<[u8; 16], LlError> {
    let parsed = Uuid::parse_str(msg_id.trim()).map_err(|e| {
        LlError::with_detail(ErrorCode::InvalidState, format!("invalid msgId UUID: {e}"))
    })?;
    Ok(*parsed.as_bytes())
}

/// Returns `true` if the MIME type is allowed for chat image transfers.
pub fn is_allowed_image_mime(mime: &str) -> bool {
    let normalized = mime.trim().to_ascii_lowercase();
    ALLOWED_IMAGE_MIMES.contains(&normalized.as_str())
}

/// Validates a chat text body (`1..=2000` Unicode scalar values).
pub fn validate_chat_text(body: &str) -> Result<(), LlError> {
    let len = body.chars().count();
    if len == 0 {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "chat text message cannot be empty",
        ));
    }
    if len > MAX_CHAT_TEXT_CHARS {
        return Err(LlError::new(ErrorCode::ChatTextTooLong));
    }
    Ok(())
}

/// Validates and encodes a chat text JSON message.
pub fn encode_text_message(msg_id: &str, sent_at_ms: u64, body: &str) -> Result<String, LlError> {
    validate_chat_text(body)?;
    let msg = ChatDcJsonMsg::Text {
        msg_id: msg_id.to_owned(),
        sent_at_ms,
        body: body.to_owned(),
    };
    serde_json::to_string(&msg)
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("serialize chat text: {e}")))
}

/// Encodes a delivery acknowledgement JSON message (`{ t: "ack", msgId, ok }`).
pub fn encode_ack_message(msg_id: &str, ok: bool) -> String {
    let msg = ChatDcJsonMsg::Ack {
        msg_id: msg_id.to_owned(),
        ok,
    };
    serde_json::to_string(&msg).expect("ChatDcJsonMsg::Ack serialization is infallible")
}

/// Computes lowercase hex SHA-256 digest of a byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Best-effort zero-dependency header probe for PNG / GIF / JPEG / WebP dimensions.
/// Returns `(0, 0)` if headers are absent or unrecognized (e.g. synthetic test payloads).
pub fn probe_image_dimensions(mime: &str, bytes: &[u8]) -> (u32, u32) {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => {
            if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
                let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
                let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
                return (w, h);
            }
        }
        "image/gif" => {
            if bytes.len() >= 10 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
                let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
                let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
                return (w, h);
            }
        }
        "image/jpeg" => {
            if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
                let mut i = 2usize;
                while i + 9 < bytes.len() {
                    if bytes[i] != 0xFF {
                        i += 1;
                        continue;
                    }
                    let marker = bytes[i + 1];
                    if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
                        let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                        let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as u32;
                        return (w, h);
                    }
                    if marker == 0xD9 || marker == 0xDA {
                        break;
                    }
                    let seg_len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
                    if seg_len < 2 {
                        break;
                    }
                    i += 2 + seg_len;
                }
            }
        }
        "image/webp"
            if bytes.len() >= 30
                && &bytes[0..4] == b"RIFF"
                && &bytes[8..12] == b"WEBP"
                && &bytes[12..16] == b"VP8X" =>
        {
            let w = 1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
            let h = 1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
            return (w, h);
        }
        _ => {}
    }
    (0, 0)
}

/// Validates and splits an image payload into an `imgMeta` JSON envelope plus
/// binary `img_chunk` frames (`<= 16 KiB` payload each) with RFC 9562 16-byte UUID and SHA-256.
pub fn prepare_image_transfer(
    msg_id: &str,
    sent_at_ms: u64,
    mime: &str,
    width: u32,
    height: u32,
    bytes: &[u8],
) -> Result<PreparedImageTransfer, LlError> {
    if !is_allowed_image_mime(mime) {
        return Err(LlError::new(ErrorCode::ChatUnsupportedType));
    }
    if bytes.is_empty() {
        return Err(LlError::with_detail(
            ErrorCode::ChatUnsupportedType,
            "image payload cannot be empty",
        ));
    }
    if bytes.len() > MAX_CHAT_IMAGE_BYTES {
        return Err(LlError::new(ErrorCode::ChatImageTooLarge));
    }

    let msg_id_bytes = parse_msg_id_uuid_bytes(msg_id)?;
    let normalized_mime = mime.trim().to_ascii_lowercase();
    let sha256 = sha256_hex(bytes);

    let chunk_count_usize = bytes.len().div_ceil(CHAT_IMG_MAX_CHUNK_PAYLOAD);
    let chunk_count = u16::try_from(chunk_count_usize).map_err(|_| {
        LlError::with_detail(ErrorCode::ChatImageTooLarge, "chunk count exceeds u16")
    })?;

    let mut chunks = Vec::with_capacity(chunk_count_usize);
    for (idx, slice) in bytes.chunks(CHAT_IMG_MAX_CHUNK_PAYLOAD).enumerate() {
        chunks.push(encode_chat_img_chunk(&msg_id_bytes, idx as u16, slice));
    }

    let (eff_w, eff_h) = if width == 0 && height == 0 {
        probe_image_dimensions(&normalized_mime, bytes)
    } else {
        (width, height)
    };

    let meta = ChatDcJsonMsg::ImgMeta {
        msg_id: msg_id.to_owned(),
        sent_at_ms,
        mime: normalized_mime,
        byte_len: bytes.len(),
        width: eff_w,
        height: eff_h,
        chunk_count,
        sha256: sha256.clone(),
    };

    let meta_json = serde_json::to_string(&meta).map_err(|e| {
        LlError::with_detail(ErrorCode::Internal, format!("serialize imgMeta: {e}"))
    })?;

    Ok(PreparedImageTransfer {
        meta_json,
        meta,
        chunks,
        sha256,
    })
}

#[derive(Debug)]
struct PendingImageAssembly {
    msg_id: String,
    sent_at_ms: u64,
    mime: String,
    byte_len: usize,
    width: u32,
    height: u32,
    chunk_count: usize,
    expected_sha256: String,
    created_at_ms: u64,
    received_chunks: usize,
    received_bytes: usize,
    slots: Vec<Option<Vec<u8>>>,
}

/// Reassembles incoming chunked chat images while enforcing:
/// - `<= 10 MiB` max payload
/// - Allowed MIME (`image/png | image/jpeg | image/webp | image/gif`)
/// - Max `3` concurrent in-flight assemblies per remote peer
/// - `30_000 ms` incomplete buffer garbage collection
/// - Exact `byte_len` and `SHA-256` verification before emission
#[derive(Debug, Default)]
pub struct ImageReassembler {
    inflight: HashMap<(PeerId, [u8; 16]), PendingImageAssembly>,
}

impl ImageReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Garbage-collects all incomplete image assemblies older than [`IMAGE_ASSEMBLY_TTL_MS`].
    /// Returns the evicted `(peer_id, msg_id)` pairs.
    pub fn gc_expired(&mut self, now_ms: u64) -> Vec<(PeerId, String)> {
        let mut evicted = Vec::new();
        self.inflight.retain(|(peer_id, _), entry| {
            let expired = now_ms.saturating_sub(entry.created_at_ms) >= IMAGE_ASSEMBLY_TTL_MS;
            if expired {
                evicted.push((peer_id.clone(), entry.msg_id.clone()));
            }
            !expired
        });
        evicted
    }

    /// Registers metadata for an incoming chunked image from `peer_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_image(
        &mut self,
        peer_id: &str,
        msg_id: &str,
        sent_at_ms: u64,
        mime: &str,
        byte_len: usize,
        width: u32,
        height: u32,
        chunk_count: u16,
        sha256: &str,
        now_ms: u64,
    ) -> Result<(), LlError> {
        self.gc_expired(now_ms);

        if !is_allowed_image_mime(mime) {
            return Err(LlError::new(ErrorCode::ChatUnsupportedType));
        }
        if byte_len == 0 || byte_len > MAX_CHAT_IMAGE_BYTES {
            return Err(LlError::new(ErrorCode::ChatImageTooLarge));
        }
        let expected_chunks = byte_len.div_ceil(CHAT_IMG_MAX_CHUNK_PAYLOAD);
        if chunk_count as usize != expected_chunks || chunk_count == 0 {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!(
                    "chunkCount mismatch: got {chunk_count}, expected {expected_chunks} for {byte_len} bytes"
                ),
            ));
        }
        let expected_sha256 = sha256.trim().to_ascii_lowercase();
        if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "invalid imgMeta sha256 hex",
            ));
        }

        let msg_id_bytes = parse_msg_id_uuid_bytes(msg_id)?;
        let key = (peer_id.to_owned(), msg_id_bytes);

        if self.inflight.contains_key(&key) {
            // Already receiving this msg_id from this peer (idempotent re-send of meta).
            return Ok(());
        }

        let active_for_peer = self.active_count_for_peer(peer_id);
        if active_for_peer >= MAX_CONCURRENT_IMAGE_ASSEMBLIES_PER_PEER {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!(
                    "peer {peer_id} exceeded max concurrent image assemblies ({MAX_CONCURRENT_IMAGE_ASSEMBLIES_PER_PEER})"
                ),
            ));
        }

        self.inflight.insert(
            key,
            PendingImageAssembly {
                msg_id: msg_id.to_owned(),
                sent_at_ms,
                mime: mime.trim().to_ascii_lowercase(),
                byte_len,
                width,
                height,
                chunk_count: chunk_count as usize,
                expected_sha256,
                created_at_ms: now_ms,
                received_chunks: 0,
                received_bytes: 0,
                slots: vec![None; chunk_count as usize],
            },
        );
        Ok(())
    }

    /// Ingests one binary `img_chunk` frame (`[0x49][msgId_16B][chunkIdx u16 LE][bytes...]`).
    /// Returns `Ok(Some(CompletedChatImage))` when all chunks arrive and pass `byte_len` + `SHA-256` verification.
    pub fn on_chunk(
        &mut self,
        peer_id: &str,
        raw_frame: &[u8],
        now_ms: u64,
    ) -> Result<Option<CompletedChatImage>, LlError> {
        self.gc_expired(now_ms);

        let (msg_id_bytes, chunk_idx, payload) =
            decode_chat_img_chunk(raw_frame).ok_or_else(|| {
                LlError::with_detail(ErrorCode::InvalidState, "malformed chat image chunk frame")
            })?;

        if payload.len() > CHAT_IMG_MAX_CHUNK_PAYLOAD {
            return Err(LlError::with_detail(
                ErrorCode::ChatImageTooLarge,
                "chat image chunk exceeds 16 KiB",
            ));
        }

        let key = (peer_id.to_owned(), msg_id_bytes);
        let completed = {
            let entry = self.inflight.get_mut(&key).ok_or_else(|| {
                LlError::with_detail(
                    ErrorCode::InvalidState,
                    "received image chunk with no active imgMeta",
                )
            })?;

            let idx = chunk_idx as usize;
            if idx >= entry.chunk_count {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    format!(
                        "chunkIdx {idx} out of range (chunkCount={})",
                        entry.chunk_count
                    ),
                ));
            }

            if entry.slots[idx].is_none() {
                let new_total = entry.received_bytes.saturating_add(payload.len());
                if new_total > entry.byte_len {
                    // Abort & drop buffer immediately on overflow attempt.
                    self.inflight.remove(&key);
                    return Err(LlError::with_detail(
                        ErrorCode::ChatImageTooLarge,
                        "received chunk bytes exceed declared byteLen",
                    ));
                }
                entry.slots[idx] = Some(payload.to_vec());
                entry.received_chunks += 1;
                entry.received_bytes = new_total;
            }

            entry.received_chunks == entry.chunk_count
        };

        if !completed {
            return Ok(None);
        }

        // Remove from inflight map immediately regardless of verification outcome.
        let entry = self
            .inflight
            .remove(&key)
            .expect("key was just verified to exist");

        let mut assembled = Vec::with_capacity(entry.byte_len);
        for chunk in entry.slots.into_iter().flatten() {
            assembled.extend_from_slice(&chunk);
        }

        if assembled.len() != entry.byte_len {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!(
                    "assembled image length {} does not match declared byteLen {}",
                    assembled.len(),
                    entry.byte_len
                ),
            ));
        }

        let actual_sha256 = sha256_hex(&assembled);
        if actual_sha256 != entry.expected_sha256 {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!(
                    "chat image SHA-256 mismatch: expected {}, got {actual_sha256}",
                    entry.expected_sha256
                ),
            ));
        }

        Ok(Some(CompletedChatImage {
            peer_id: peer_id.to_owned(),
            msg_id: entry.msg_id,
            sent_at_ms: entry.sent_at_ms,
            mime: entry.mime,
            width: entry.width,
            height: entry.height,
            bytes: assembled,
            sha256: actual_sha256,
        }))
    }

    pub fn active_count_for_peer(&self, peer_id: &str) -> usize {
        self.inflight.keys().filter(|(p, _)| p == peer_id).count()
    }

    pub fn total_active_count(&self) -> usize {
        self.inflight.len()
    }

    pub fn remove_peer(&mut self, peer_id: &str) {
        self.inflight.retain(|(p, _), _| p != peer_id);
    }

    pub fn clear(&mut self) {
        self.inflight.clear();
    }
}

/// Tracks per-message outbound delivery acknowledgements and failed peer subsets.
#[derive(Debug, Default)]
pub struct OutboundDeliveryTracker {
    records: HashMap<String, OutboundDeliveryRecord>,
}

#[derive(Debug, Clone)]
pub struct OutboundDeliveryRecord {
    pub sent_at_ms: u64,
    pub pending_peers: HashSet<PeerId>,
    pub failed_peers: HashSet<PeerId>,
}

impl OutboundDeliveryTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, msg_id: &str, targets: &[PeerId], now_ms: u64) {
        if !self.records.contains_key(msg_id) && self.records.len() >= MAX_OUTBOUND_DELIVERY_RECORDS
        {
            if let Some(oldest) = self
                .records
                .iter()
                .min_by_key(|(_, r)| r.sent_at_ms)
                .map(|(id, _)| id.clone())
            {
                self.records.remove(&oldest);
            }
        }
        let pending_peers = targets.iter().cloned().collect();
        self.records.insert(
            msg_id.to_owned(),
            OutboundDeliveryRecord {
                sent_at_ms: now_ms,
                pending_peers,
                failed_peers: HashSet::new(),
            },
        );
    }

    pub fn mark_send_failed(&mut self, msg_id: &str, peer_id: &str) {
        if let Some(rec) = self.records.get_mut(msg_id) {
            rec.pending_peers.remove(peer_id);
            rec.failed_peers.insert(peer_id.to_owned());
        }
    }

    pub fn mark_ack(&mut self, msg_id: &str, peer_id: &str) -> bool {
        if let Some(rec) = self.records.get_mut(msg_id) {
            let removed_pending = rec.pending_peers.remove(peer_id);
            let removed_failed = rec.failed_peers.remove(peer_id);
            return removed_pending || removed_failed;
        }
        false
    }

    /// Moves any peers that haven't acked within [`CHAT_ACK_TIMEOUT_MS`] into `failed_peers`.
    /// Returns the list of `msg_id`s that newly transitioned any peer to failed.
    pub fn check_timeouts(&mut self, now_ms: u64) -> Vec<String> {
        let mut timed_out = Vec::new();
        for (msg_id, rec) in &mut self.records {
            if !rec.pending_peers.is_empty()
                && now_ms.saturating_sub(rec.sent_at_ms) >= CHAT_ACK_TIMEOUT_MS
            {
                let expired: Vec<PeerId> = rec.pending_peers.drain().collect();
                for peer in expired {
                    rec.failed_peers.insert(peer);
                }
                timed_out.push(msg_id.clone());
            }
        }
        timed_out
    }

    pub fn failed_peers(&self, msg_id: &str) -> Vec<PeerId> {
        self.records
            .get(msg_id)
            .map(|r| {
                let mut peers: Vec<PeerId> = r.failed_peers.iter().cloned().collect();
                peers.sort();
                peers
            })
            .unwrap_or_default()
    }

    pub fn is_all_acked(&self, msg_id: &str) -> bool {
        self.records
            .get(msg_id)
            .map(|r| r.pending_peers.is_empty() && r.failed_peers.is_empty())
            .unwrap_or(false)
    }

    /// Moves `failed_peers` back to `pending_peers` for subset retry and returns those peers.
    pub fn prepare_retry(&mut self, msg_id: &str, now_ms: u64) -> Vec<PeerId> {
        let Some(rec) = self.records.get_mut(msg_id) else {
            return Vec::new();
        };
        let mut retry_targets: Vec<PeerId> = rec.failed_peers.drain().collect();
        retry_targets.sort();
        for peer in &retry_targets {
            rec.pending_peers.insert(peer.clone());
        }
        rec.sent_at_ms = now_ms;
        retry_targets
    }

    pub fn clear(&mut self) {
        self.records.clear();
    }
}

/// High-level event produced by [`ChatDcSession::on_incoming_frame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatInboundAction {
    Text {
        peer_id: PeerId,
        msg_id: String,
        sent_at_ms: u64,
        body: String,
    },
    Image(CompletedChatImage),
    Ack {
        peer_id: PeerId,
        msg_id: String,
        ok: bool,
    },
}

/// Result of dispatching one incoming `chat` DataChannel frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatDcDispatchResult {
    pub action: Option<ChatInboundAction>,
    pub reply_ack_json: Option<String>,
}

/// Stateful `chat` DataChannel coordinator handling text, image reassembly,
/// `msgId` idempotent deduplication, and delivery ack tracking.
#[derive(Debug, Default)]
pub struct ChatDcSession {
    pub reassembler: ImageReassembler,
    pub delivery: OutboundDeliveryTracker,
    seen_set: HashSet<String>,
    seen_order: VecDeque<String>,
    pending_receipts: HashMap<String, PeerId>,
}

impl ChatDcSession {
    pub fn new() -> Self {
        Self::default()
    }

    fn is_seen(&self, msg_id: &str) -> bool {
        self.seen_set.contains(msg_id)
    }

    fn mark_seen(&mut self, msg_id: String) {
        if self.seen_set.insert(msg_id.clone()) {
            self.seen_order.push_back(msg_id);
            while self.seen_order.len() > MAX_SEEN_MSG_IDS {
                if let Some(oldest) = self.seen_order.pop_front() {
                    self.seen_set.remove(&oldest);
                }
            }
        }
    }

    pub(crate) fn defer_receipt(&mut self, peer_id: &str, msg_id: &str) {
        self.pending_receipts
            .insert(msg_id.to_owned(), peer_id.to_owned());
    }

    pub(crate) fn receipt_pending(&self, msg_id: &str) -> bool {
        self.pending_receipts.contains_key(msg_id)
    }

    pub(crate) fn finish_receipt(&mut self, peer_id: &str, msg_id: &str, ok: bool) {
        if self.pending_receipts.get(msg_id).map(String::as_str) != Some(peer_id) {
            return;
        }
        self.pending_receipts.remove(msg_id);
        if !ok {
            self.seen_set.remove(msg_id);
            self.seen_order.retain(|id| id != msg_id);
        }
    }

    /// Processes a raw frame from `peer_id`'s `chat` DataChannel.
    pub fn on_incoming_frame(
        &mut self,
        peer_id: &str,
        data: &[u8],
        binary: bool,
        now_ms: u64,
    ) -> Result<ChatDcDispatchResult, LlError> {
        let cap = if binary {
            ll_proto::CHAT_IMG_CHUNK_HEADER_LEN + CHAT_IMG_MAX_CHUNK_PAYLOAD
        } else {
            MAX_CHAT_TEXT_CHARS * 12 + 512
        };
        if data.is_empty() || data.len() > cap {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if binary {
            let completed = self.reassembler.on_chunk(peer_id, data, now_ms)?;
            if let Some(img) = completed {
                let ack = encode_ack_message(&img.msg_id, true);
                if self.is_seen(&img.msg_id) {
                    return Ok(ChatDcDispatchResult {
                        action: None,
                        reply_ack_json: Some(ack),
                    });
                }
                self.mark_seen(img.msg_id.clone());
                return Ok(ChatDcDispatchResult {
                    action: Some(ChatInboundAction::Image(img)),
                    reply_ack_json: Some(ack),
                });
            }
            return Ok(ChatDcDispatchResult {
                action: None,
                reply_ack_json: None,
            });
        }

        let text = std::str::from_utf8(data).map_err(|e| {
            LlError::with_detail(ErrorCode::InvalidState, format!("chat JSON not utf8: {e}"))
        })?;
        let parsed: ChatDcJsonMsg = serde_json::from_str(text).map_err(|e| {
            LlError::with_detail(ErrorCode::InvalidState, format!("invalid chat JSON: {e}"))
        })?;

        let id = match &parsed {
            ChatDcJsonMsg::Text { msg_id, .. }
            | ChatDcJsonMsg::ImgMeta { msg_id, .. }
            | ChatDcJsonMsg::Ack { msg_id, .. } => msg_id,
        };
        if id.len() != 36
            || Uuid::parse_str(id)
                .ok()
                .is_none_or(|uuid| uuid.to_string() != *id)
        {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        match parsed {
            ChatDcJsonMsg::Text {
                msg_id,
                sent_at_ms,
                body,
            } => {
                validate_chat_text(&body)?;
                let ack = encode_ack_message(&msg_id, true);
                if self.is_seen(&msg_id) {
                    // Idempotent duplicate: still reply ack, do not duplicate message.
                    return Ok(ChatDcDispatchResult {
                        action: None,
                        reply_ack_json: Some(ack),
                    });
                }
                self.mark_seen(msg_id.clone());
                Ok(ChatDcDispatchResult {
                    action: Some(ChatInboundAction::Text {
                        peer_id: peer_id.to_owned(),
                        msg_id,
                        sent_at_ms,
                        body,
                    }),
                    reply_ack_json: Some(ack),
                })
            }
            ChatDcJsonMsg::ImgMeta {
                msg_id,
                sent_at_ms,
                mime,
                byte_len,
                width,
                height,
                chunk_count,
                sha256,
            } => {
                if self.is_seen(&msg_id) {
                    // Already received & completed: reply ack immediately.
                    return Ok(ChatDcDispatchResult {
                        action: None,
                        reply_ack_json: Some(encode_ack_message(&msg_id, true)),
                    });
                }
                self.reassembler.begin_image(
                    peer_id,
                    &msg_id,
                    sent_at_ms,
                    &mime,
                    byte_len,
                    width,
                    height,
                    chunk_count,
                    &sha256,
                    now_ms,
                )?;
                Ok(ChatDcDispatchResult {
                    action: None,
                    reply_ack_json: None,
                })
            }
            ChatDcJsonMsg::Ack { msg_id, ok } => {
                if ok {
                    self.delivery.mark_ack(&msg_id, peer_id);
                } else {
                    self.delivery.mark_send_failed(&msg_id, peer_id);
                }
                Ok(ChatDcDispatchResult {
                    action: Some(ChatInboundAction::Ack {
                        peer_id: peer_id.to_owned(),
                        msg_id,
                        ok,
                    }),
                    reply_ack_json: None,
                })
            }
        }
    }

    pub fn remove_peer(&mut self, peer_id: &str) {
        self.reassembler.remove_peer(peer_id);
        let pending: Vec<_> = self
            .pending_receipts
            .iter()
            .filter(|(_, peer)| peer.as_str() == peer_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in pending {
            self.finish_receipt(peer_id, &id, false);
        }
    }

    pub fn clear(&mut self) {
        self.reassembler.clear();
        self.delivery.clear();
        self.seen_set.clear();
        self.seen_order.clear();
        self.pending_receipts.clear();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ingress_caps_and_unconsumed_chat_receipt_can_retry() {
        let mut chat = ChatDcSession::default();
        let id = new_msg_id_v7();
        let text = encode_text_message(&id, 1, "bounded").unwrap();
        let first = chat
            .on_incoming_frame("peer", text.as_bytes(), false, 1)
            .unwrap();
        assert!(first.action.is_some());
        chat.defer_receipt("peer", &id);
        assert!(chat.receipt_pending(&id));
        let duplicate = chat
            .on_incoming_frame("peer", text.as_bytes(), false, 2)
            .unwrap();
        assert!(duplicate.action.is_none());
        // The channel suppresses this duplicate ACK while the actual receipt is pending.
        chat.finish_receipt("peer", &id, false);
        assert!(!chat.receipt_pending(&id));
        assert!(chat
            .on_incoming_frame("peer", text.as_bytes(), false, 3)
            .unwrap()
            .action
            .is_some());
        let malformed = br#"{"t":"text","msgId":"not-a-uuid","sentAtMs":1,"body":"x"}"#;
        assert!(chat.on_incoming_frame("peer", malformed, false, 4).is_err());
        let giant = vec![b' '; MAX_CHAT_TEXT_CHARS * 12 + 513];
        assert!(chat.on_incoming_frame("peer", &giant, false, 4).is_err());
        let giant_binary =
            vec![0; ll_proto::CHAT_IMG_CHUNK_HEADER_LEN + CHAT_IMG_MAX_CHUNK_PAYLOAD + 1];
        assert!(chat
            .on_incoming_frame("peer", &giant_binary, true, 4)
            .is_err());
    }

    #[test]
    fn delivery_history_is_bounded_even_without_acks() {
        let mut state = OutboundDeliveryTracker::new();
        let peers = vec!["peer-a".to_owned()];
        for i in 0..MAX_OUTBOUND_DELIVERY_RECORDS + 10 {
            state.register(&format!("msg-{i}"), &peers, i as u64);
        }
        assert_eq!(state.records.len(), MAX_OUTBOUND_DELIVERY_RECORDS);
        assert!(!state.records.contains_key("msg-0"));
    }

    use super::*;

    #[test]
    fn chat_text_validation_and_json_schema() {
        let msg_id = new_msg_id_v7();
        let ok_body = "a".repeat(MAX_CHAT_TEXT_CHARS);
        let encoded = encode_text_message(&msg_id, 1_766_640_001_234, &ok_body).expect("encode ok");
        let val: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(val["t"], "text");
        assert_eq!(val["msgId"], msg_id);
        assert_eq!(val["sentAtMs"], 1_766_640_001_234u64);
        assert_eq!(val["body"].as_str().unwrap().len(), MAX_CHAT_TEXT_CHARS);

        // > 2000 chars rejected with LL_E_CHAT_TEXT_TOO_LONG
        let too_long = "中".repeat(MAX_CHAT_TEXT_CHARS + 1);
        let err = encode_text_message(&msg_id, 1_766_640_001_235, &too_long).unwrap_err();
        assert_eq!(err.code, ErrorCode::ChatTextTooLong);

        // Empty text rejected
        let empty_err = encode_text_message(&msg_id, 1_766_640_001_236, "").unwrap_err();
        assert_eq!(empty_err.code, ErrorCode::InvalidState);

        // Ack JSON schema check
        let ack_json = encode_ack_message(&msg_id, true);
        let ack_val: serde_json::Value = serde_json::from_str(&ack_json).unwrap();
        assert_eq!(ack_val["t"], "ack");
        assert_eq!(ack_val["msgId"], msg_id);
        assert_eq!(ack_val["ok"], true);
    }

    #[test]
    fn chat_image_10mib_multi_chunk_roundtrip() {
        let msg_id = new_msg_id_v7();
        // Exact 10 MiB boundary (640 chunks of 16 KiB)
        let mut payload = vec![0u8; MAX_CHAT_IMAGE_BYTES];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31)) ^ (i >> 8)) as u8;
        }

        let transfer = prepare_image_transfer(
            &msg_id,
            1_766_640_002_000,
            "image/png",
            1920,
            1080,
            &payload,
        )
        .expect("prepare 10 MiB image");
        assert_eq!(transfer.chunks.len(), 640);
        for chunk in &transfer.chunks {
            assert!(
                chunk.len() <= ll_proto::CHAT_IMG_CHUNK_HEADER_LEN + CHAT_IMG_MAX_CHUNK_PAYLOAD
            );
        }

        let mut session = ChatDcSession::new();
        let meta_res = session
            .on_incoming_frame("peerB", transfer.meta_json.as_bytes(), false, 10_000)
            .expect("ingest meta");
        assert!(meta_res.action.is_none());
        assert!(meta_res.reply_ack_json.is_none());

        let mut final_res = None;
        for (idx, chunk) in transfer.chunks.iter().enumerate() {
            let res = session
                .on_incoming_frame("peerB", chunk, true, 10_000 + idx as u64)
                .expect("ingest chunk");
            if res.action.is_some() {
                final_res = Some(res);
            }
        }

        let completed = final_res.expect("should emit completed image");
        assert!(completed.reply_ack_json.is_some());
        match completed.action.unwrap() {
            ChatInboundAction::Image(img) => {
                assert_eq!(img.peer_id, "peerB");
                assert_eq!(img.msg_id, msg_id);
                assert_eq!(img.mime, "image/png");
                assert_eq!(img.width, 1920);
                assert_eq!(img.height, 1080);
                assert_eq!(img.bytes.len(), MAX_CHAT_IMAGE_BYTES);
                assert_eq!(img.bytes, payload);
                assert_eq!(img.sha256, transfer.sha256);
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(session.reassembler.total_active_count(), 0);

        // Over 10 MiB must be rejected
        let oversized = vec![0xABu8; MAX_CHAT_IMAGE_BYTES + 1];
        let err = prepare_image_transfer(&new_msg_id_v7(), 1, "image/png", 10, 10, &oversized)
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ChatImageTooLarge);

        // Unsupported MIME must be rejected
        let err = prepare_image_transfer(&new_msg_id_v7(), 1, "image/svg+xml", 10, 10, b"svg")
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ChatUnsupportedType);
    }

    #[test]
    fn chat_image_tampered_sha256_rejected_and_cleaned() {
        let msg_id = new_msg_id_v7();
        let data = vec![0x42u8; 40_000]; // 3 chunks
        let mut transfer =
            prepare_image_transfer(&msg_id, 1000, "image/jpeg", 640, 480, &data).unwrap();
        assert_eq!(transfer.chunks.len(), 3);

        // Flip one byte inside chunk 1 payload
        let last_idx = transfer.chunks[1].len() - 1;
        transfer.chunks[1][last_idx] ^= 0xFF;

        let mut reassembler = ImageReassembler::new();
        let ChatDcJsonMsg::ImgMeta {
            mime,
            byte_len,
            width,
            height,
            chunk_count,
            sha256,
            ..
        } = transfer.meta
        else {
            unreachable!()
        };
        reassembler
            .begin_image(
                "peerB",
                &msg_id,
                1000,
                &mime,
                byte_len,
                width,
                height,
                chunk_count,
                &sha256,
                1000,
            )
            .unwrap();

        assert!(reassembler
            .on_chunk("peerB", &transfer.chunks[0], 1010)
            .unwrap()
            .is_none());
        assert!(reassembler
            .on_chunk("peerB", &transfer.chunks[1], 1020)
            .unwrap()
            .is_none());
        let err = reassembler
            .on_chunk("peerB", &transfer.chunks[2], 1030)
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidState);
        assert!(err.detail.as_deref().unwrap_or("").contains("SHA-256"));
        assert_eq!(reassembler.total_active_count(), 0);
    }

    #[test]
    fn chat_image_max_3_concurrent_per_peer_and_30s_gc() {
        let mut reassembler = ImageReassembler::new();
        let sample = vec![1u8; 32 * 1024]; // 2 chunks
        let sample_sha = sha256_hex(&sample);

        let mut ids = Vec::new();
        for i in 0..3 {
            let id = new_msg_id_v7();
            reassembler
                .begin_image(
                    "peerB",
                    &id,
                    1000 + i,
                    "image/webp",
                    sample.len(),
                    100,
                    100,
                    2,
                    &sample_sha,
                    1_000,
                )
                .expect("within 3 concurrent limit");
            ids.push(id);
        }
        assert_eq!(reassembler.active_count_for_peer("peerB"), 3);

        // 4th concurrent from same peer is rejected at t=5_000
        let fourth = new_msg_id_v7();
        let err = reassembler
            .begin_image(
                "peerB",
                &fourth,
                5000,
                "image/webp",
                sample.len(),
                100,
                100,
                2,
                &sample_sha,
                5_000,
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidState);

        // Different peer still allowed
        let peer_c_id = new_msg_id_v7();
        reassembler
            .begin_image(
                "peerC",
                &peer_c_id,
                5000,
                "image/gif",
                sample.len(),
                100,
                100,
                2,
                &sample_sha,
                5_000,
            )
            .expect("peerC has its own quota");
        assert_eq!(reassembler.active_count_for_peer("peerC"), 1);

        // At t = 1_000 + 29_999 (not yet 30s), peerB's 3 entries remain
        assert!(reassembler.gc_expired(30_999).is_empty());
        assert_eq!(reassembler.active_count_for_peer("peerB"), 3);

        // At t = 1_000 + 30_000 (30s elapsed), peerB's 3 incomplete buffers are GC'd, peerC stays
        let evicted = reassembler.gc_expired(31_000);
        assert_eq!(evicted.len(), 3);
        assert_eq!(reassembler.active_count_for_peer("peerB"), 0);
        assert_eq!(reassembler.active_count_for_peer("peerC"), 1);

        // Now peerB can start a new image again
        reassembler
            .begin_image(
                "peerB",
                &fourth,
                31_000,
                "image/png",
                sample.len(),
                100,
                100,
                2,
                &sample_sha,
                31_000,
            )
            .expect("allowed after GC");
    }

    #[test]
    fn chat_idempotent_dedup_and_failed_peer_subset_retry() {
        let mut session = ChatDcSession::new();
        let msg_id = new_msg_id_v7();
        let json = encode_text_message(&msg_id, 1000, "hello world").unwrap();

        // First arrival delivers text + ack
        let r1 = session
            .on_incoming_frame("peerB", json.as_bytes(), false, 1000)
            .unwrap();
        assert!(matches!(r1.action, Some(ChatInboundAction::Text { .. })));
        assert!(r1.reply_ack_json.is_some());

        // Duplicate arrival still replies ack, does not duplicate message
        let r2 = session
            .on_incoming_frame("peerB", json.as_bytes(), false, 1050)
            .unwrap();
        assert!(r2.action.is_none());
        assert!(r2.reply_ack_json.is_some());

        // Delivery tracker subset retry: peerB acks, peerC times out after 5s
        let out_id = new_msg_id_v7();
        session
            .delivery
            .register(&out_id, &["peerB".to_owned(), "peerC".to_owned()], 2_000);
        let ack_b = encode_ack_message(&out_id, true);
        session
            .on_incoming_frame("peerB", ack_b.as_bytes(), false, 2_100)
            .unwrap();
        assert!(!session.delivery.is_all_acked(&out_id));

        let timed_out = session.delivery.check_timeouts(7_000);
        assert_eq!(timed_out, vec![out_id.clone()]);
        assert_eq!(
            session.delivery.failed_peers(&out_id),
            vec!["peerC".to_owned()]
        );

        let retry_targets = session.delivery.prepare_retry(&out_id, 7_500);
        assert_eq!(retry_targets, vec!["peerC".to_owned()]);

        let ack_c = encode_ack_message(&out_id, true);
        session
            .on_incoming_frame("peerC", ack_c.as_bytes(), false, 7_600)
            .unwrap();
        assert!(session.delivery.is_all_acked(&out_id));
    }
}
