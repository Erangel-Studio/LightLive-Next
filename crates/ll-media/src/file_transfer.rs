//! Negotiated `file` SCTP DataChannel (`DC_ID_FILE = 3`) small-file transfer engine
//! (docs/06-Detailed-Design.md § 5.3 & docs/08-Execution-and-Acceptance.md V3-03).
//!
//! Security & privacy invariants:
//! - **Mutual opt-in gate**: disabled by default on both ends (`local_enabled = false`,
//!   `remote_enabled = false`). Sending or accepting an offer fails with
//!   `ErrorCode::InvalidState` unless both peers have explicitly opted in for the session.
//! - **Strict size & type safety**: `1..=10 MiB`, optional non-image-only rejection for
//!   chat-only image types, and mandatory `requires_manual_warning = true` for executable
//!   extensions (never auto-executed).
//! - **Sender path anonymization**: strips all Windows/UNC/POSIX directory paths, control
//!   characters, traversal segments, and BiDi spoofing characters before putting any name
//!   on the wire, with optional `file-<shortid>.<ext>` anonymization.
//! - **Manual save only**: completed inbound files are SHA-256 verified and held in memory
//!   in `ManualSaveRequired` state until the user explicitly chooses to save them.

use std::collections::HashMap;

use ll_proto::{ErrorCode, LlError, PeerId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Maximum allowed small-file transfer size (10 MiB).
pub const MAX_FILE_TRANSFER_BYTES: usize = 10 * 1024 * 1024;

/// Binary chunk payload size over SCTP `file` DataChannel (16 KiB).
pub const FILE_CHUNK_SIZE: usize = 16 * 1024;

/// Binary chunk header length: 16-byte transfer UUID + u32 chunk_index LE + u32 total_chunks LE.
pub const FILE_CHUNK_HEADER_LEN: usize = 24;

/// Stalled incomplete transfer garbage-collection timeout (60 seconds).
pub const FILE_ASSEMBLY_TTL_MS: u64 = 60_000;

/// Maximum concurrent incomplete inbound transfers allowed per remote peer.
pub const MAX_CONCURRENT_INBOUND_FILES_PER_PEER: usize = 2;
const MAX_RETAINED_INBOUND_FILES_PER_PEER: usize = 4;
const MAX_RETAINED_INBOUND_FILES_TOTAL: usize = 8;

/// Maximum character length of a wire-safe sanitized filename.
pub const MAX_SANITIZED_FILENAME_CHARS: usize = 120;

/// Extensions that MUST be flagged with `requires_manual_warning = true` and never auto-executed.
pub const DANGEROUS_EXECUTABLE_EXTENSIONS: &[&str] = &[
    "exe", "bat", "cmd", "ps1", "sh", "app", "dmg", "pkg", "msi", "scr", "vbs",
];

/// Chat-only image extensions rejected when `non_image_only` mode is enabled.
pub const CHAT_ONLY_IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif"];

/// Chat-only image MIME types rejected when `non_image_only` mode is enabled.
pub const CHAT_ONLY_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

/// Control JSON messages exchanged on the reliable `file` SCTP DataChannel (`DC_ID_FILE = 3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum FileTransferControlMsg {
    OptIn {
        enabled: bool,
    },
    Offer {
        #[serde(rename = "transferId")]
        transfer_id: String,
        #[serde(rename = "fileName")]
        file_name: String,
        #[serde(rename = "byteLen")]
        byte_len: usize,
        #[serde(rename = "totalChunks")]
        total_chunks: u32,
        sha256: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
        #[serde(rename = "requiresManualWarning")]
        requires_manual_warning: bool,
    },
    Accept {
        #[serde(rename = "transferId")]
        transfer_id: String,
    },
    Reject {
        #[serde(rename = "transferId")]
        transfer_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Cancel {
        #[serde(rename = "transferId")]
        transfer_id: String,
    },
    Complete {
        #[serde(rename = "transferId")]
        transfer_id: String,
        ok: bool,
    },
}

/// Decoded binary chunk frame view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileChunkFrame<'a> {
    pub transfer_id: [u8; 16],
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub payload: &'a [u8],
}

/// Per-peer mutual opt-in state (both `false` by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerFileConsent {
    pub local_enabled: bool,
    pub remote_enabled: bool,
}

impl PeerFileConsent {
    pub const fn is_mutually_enabled(self) -> bool {
        self.local_enabled && self.remote_enabled
    }
}

/// Outbound file preparation options.
#[derive(Debug, Clone, Default)]
pub struct OutboundFileOptions {
    /// When `true`, rejects chat-only image types (`.png`/`.jpg`/`.jpeg`/`.webp`/`.gif`).
    pub non_image_only: bool,
    /// When `true`, replaces filename stem with `file-<shortid>.<ext>`.
    pub anonymize_name: bool,
    /// Optional sender-supplied MIME type for validation & offer metadata.
    pub mime: Option<String>,
}

/// Validated, chunked outbound file ready to transmit over `DC_ID_FILE`.
#[derive(Debug, Clone)]
pub struct PreparedFileTransfer {
    pub transfer_id: String,
    pub transfer_id_bytes: [u8; 16],
    pub sanitized_name: String,
    pub byte_len: usize,
    pub total_chunks: u32,
    pub sha256: String,
    pub requires_manual_warning: bool,
    pub offer_msg: FileTransferControlMsg,
    pub chunks: Vec<Vec<u8>>,
}

/// Metadata for an incoming file offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundFileOffer {
    pub transfer_id: String,
    pub file_name: String,
    pub byte_len: usize,
    pub total_chunks: u32,
    pub sha256: String,
    pub mime: Option<String>,
    pub requires_manual_warning: bool,
}

/// Lifecycle state of an inbound file transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InboundTransferState {
    Offered,
    Receiving,
    ManualSaveRequired,
}

/// Read-only progress snapshot for UI rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboundFileSummary {
    pub transfer_id: String,
    pub peer_id: PeerId,
    pub file_name: String,
    pub byte_len: usize,
    pub received_bytes: usize,
    pub received_chunks: u32,
    pub total_chunks: u32,
    pub requires_manual_warning: bool,
    pub state: InboundTransferState,
}

/// Completed, SHA-256 verified file returned ONLY when receiver explicitly triggers manual save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedInboundFile {
    pub transfer_id: String,
    pub peer_id: PeerId,
    pub file_name: String,
    pub byte_len: usize,
    pub sha256: String,
    pub requires_manual_warning: bool,
    pub bytes: Vec<u8>,
}

/// Computes lowercase hex SHA-256 digest of a byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Encodes a binary chunk frame: `[transfer_id 16B] [chunk_index u32 LE] [total_chunks u32 LE] [payload...]`.
pub fn encode_file_chunk(
    transfer_id: &[u8; 16],
    chunk_index: u32,
    total_chunks: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(FILE_CHUNK_HEADER_LEN + payload.len());
    out.extend_from_slice(transfer_id);
    out.extend_from_slice(&chunk_index.to_le_bytes());
    out.extend_from_slice(&total_chunks.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Decodes and validates a binary chunk frame header.
pub fn decode_file_chunk(bytes: &[u8]) -> Option<FileChunkFrame<'_>> {
    if bytes.len() < FILE_CHUNK_HEADER_LEN {
        return None;
    }
    let mut transfer_id = [0u8; 16];
    transfer_id.copy_from_slice(&bytes[0..16]);
    let chunk_index = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let total_chunks = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    let payload = &bytes[FILE_CHUNK_HEADER_LEN..];

    if total_chunks == 0 || chunk_index >= total_chunks || payload.len() > FILE_CHUNK_SIZE {
        return None;
    }

    Some(FileChunkFrame {
        transfer_id,
        chunk_index,
        total_chunks,
        payload,
    })
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}'
    )
}

fn split_stem_and_ext(clean_name: &str) -> (&str, Option<&str>) {
    if let Some((stem, ext)) = clean_name.rsplit_once('.') {
        let ext_clean = ext.trim();
        let valid_ext = !stem.is_empty()
            && !ext_clean.is_empty()
            && ext_clean.len() <= 16
            && ext_clean
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '_');
        if valid_ext {
            return (stem, Some(ext_clean));
        }
    }
    (clean_name, None)
}

/// Extracts the lowercased extension (without leading dot), if any.
pub fn extract_lowercase_extension(filename: &str) -> Option<String> {
    let (_, ext) = split_stem_and_ext(filename.trim().trim_end_matches('.'));
    ext.map(|e| e.to_ascii_lowercase())
}

/// Returns `true` if `filename` has a dangerous executable extension that requires
/// an explicit manual safety warning and must never be auto-executed.
pub fn is_dangerous_executable(filename: &str) -> bool {
    let sanitized = sanitize_outbound_filename(filename, false);
    match extract_lowercase_extension(&sanitized) {
        Some(ext) => DANGEROUS_EXECUTABLE_EXTENSIONS.contains(&ext.as_str()),
        None => false,
    }
}

/// Returns `true` if the file extension or optional MIME matches a chat-only image type.
pub fn is_chat_only_image(filename: &str, mime: Option<&str>) -> bool {
    if let Some(m) = mime {
        let norm = m.trim().to_ascii_lowercase();
        if CHAT_ONLY_IMAGE_MIMES.contains(&norm.as_str()) {
            return true;
        }
    }
    match extract_lowercase_extension(filename) {
        Some(ext) => CHAT_ONLY_IMAGE_EXTENSIONS.contains(&ext.as_str()),
        None => false,
    }
}

/// Strips ALL directory components (Windows `C:\...`, UNC `\\host\share\...`, macOS/POSIX `/...`),
/// control & BiDi characters, `..` traversal sequences, and truncates safely to `<= 120` chars
/// while preserving the extension.
///
/// When `anonymize_name == true`, replaces the stem with `file-<shortid>` (preserving extension).
pub fn sanitize_outbound_filename(raw_path_or_name: &str, anonymize_name: bool) -> String {
    let generated_id = if anonymize_name {
        let u = Uuid::now_v7();
        let hex_str = hex::encode(u.as_bytes());
        hex_str[hex_str.len() - 8..].to_owned()
    } else {
        String::new()
    };
    sanitize_outbound_filename_with_id(raw_path_or_name, anonymize_name, &generated_id)
}

/// Deterministic variant of [`sanitize_outbound_filename`] allowing a caller-specified short ID.
pub fn sanitize_outbound_filename_with_id(
    raw_path_or_name: &str,
    anonymize_name: bool,
    short_id: &str,
) -> String {
    // 1. Strip control and BiDi override characters first so path separators can't hide.
    let no_ctrl: String = raw_path_or_name
        .chars()
        .filter(|&c| !c.is_control() && !is_bidi_control(c))
        .collect();

    // 2. Strip trailing path separators (e.g. macOS `.app/` bundle path), then extract basename.
    let trimmed_sep = no_ctrl.trim().trim_end_matches(['/', '\\']);
    let mut base = trimmed_sep
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_owned();

    // 3. Strip bare Windows drive prefix like `C:secret.txt` (no slash after colon).
    let bytes = base.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        base = base[2..].to_owned();
    }

    // 4. Remove traversal `..` and replace filesystem-unsafe characters.
    while base.contains("..") {
        base = base.replace("..", ".");
    }
    let cleaned: String = base
        .chars()
        .filter(|&c| c != '/' && c != '\\')
        .map(|c| match c {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();

    let cleaned = cleaned.trim().trim_matches('.').trim();
    let (raw_stem, ext) = split_stem_and_ext(cleaned);
    let clean_stem = raw_stem.trim().trim_matches('.').trim();

    let stem_owned = if anonymize_name {
        let safe_id: String = short_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(12)
            .collect();
        let id = if safe_id.is_empty() {
            "anon".to_owned()
        } else {
            safe_id.to_ascii_lowercase()
        };
        format!("file-{id}")
    } else if clean_stem.is_empty() {
        "file".to_owned()
    } else {
        clean_stem.to_owned()
    };

    // 5. Truncate safely to <= MAX_SANITIZED_FILENAME_CHARS preserving extension.
    match ext {
        Some(ext_str) => {
            let dot_ext = format!(".{ext_str}");
            let ext_chars = dot_ext.chars().count();
            if ext_chars >= MAX_SANITIZED_FILENAME_CHARS {
                return dot_ext.chars().take(MAX_SANITIZED_FILENAME_CHARS).collect();
            }
            let max_stem_chars = MAX_SANITIZED_FILENAME_CHARS - ext_chars;
            let truncated_stem: String = stem_owned.chars().take(max_stem_chars).collect();
            let final_stem = truncated_stem.trim_end_matches([' ', '.']);
            let final_stem = if final_stem.is_empty() {
                "file"
            } else {
                final_stem
            };
            format!("{final_stem}{dot_ext}")
        }
        None => {
            let truncated: String = stem_owned
                .chars()
                .take(MAX_SANITIZED_FILENAME_CHARS)
                .collect();
            let final_name = truncated.trim_end_matches([' ', '.']);
            if final_name.is_empty() {
                "file".to_owned()
            } else {
                final_name.to_owned()
            }
        }
    }
}

fn parse_transfer_uuid(transfer_id: &str) -> Result<[u8; 16], LlError> {
    let parsed = Uuid::parse_str(transfer_id.trim()).map_err(|e| {
        LlError::with_detail(
            ErrorCode::InvalidState,
            format!("invalid transferId UUID: {e}"),
        )
    })?;
    Ok(*parsed.as_bytes())
}

#[derive(Debug)]
struct InboundTransferEntry {
    transfer_id: String,
    peer_id: PeerId,
    file_name: String,
    byte_len: usize,
    total_chunks: u32,
    expected_sha256: String,
    requires_manual_warning: bool,
    last_activity_ms: u64,
    state: InboundTransferState,
    received_chunks: u32,
    received_bytes: usize,
    slots: Vec<Option<Vec<u8>>>,
    completed_bytes: Option<Vec<u8>>,
}

impl InboundTransferEntry {
    fn summary(&self) -> InboundFileSummary {
        InboundFileSummary {
            transfer_id: self.transfer_id.clone(),
            peer_id: self.peer_id.clone(),
            file_name: self.file_name.clone(),
            byte_len: self.byte_len,
            received_bytes: self.received_bytes,
            received_chunks: self.received_chunks,
            total_chunks: self.total_chunks,
            requires_manual_warning: self.requires_manual_warning,
            state: self.state,
        }
    }
}

/// Stateful per-room file transfer gate, chunker, reassembler, and manual-save buffer.
#[derive(Debug, Default)]
pub struct FileTransferSession {
    consents: HashMap<PeerId, PeerFileConsent>,
    inbound: HashMap<(PeerId, [u8; 16]), InboundTransferEntry>,
    non_image_only_inbound: bool,
}

impl FileTransferSession {
    /// Creates a new session with file transfer DISABLED by default for all peers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures whether inbound offers reject chat-only image types.
    pub fn with_non_image_only_inbound(mut self, enabled: bool) -> Self {
        self.non_image_only_inbound = enabled;
        self
    }

    /// Returns the consent flags for `peer_id` (both `false` by default).
    pub fn consent_state(&self, peer_id: &str) -> PeerFileConsent {
        self.consents.get(peer_id).copied().unwrap_or_default()
    }

    /// Returns `true` iff BOTH local and remote peer have explicitly opted in.
    pub fn is_mutually_enabled(&self, peer_id: &str) -> bool {
        self.consent_state(peer_id).is_mutually_enabled()
    }

    /// Sets local opt-in state for `peer_id` and produces the wire `OptIn` control message.
    /// Disabling opt-in immediately drops incomplete inbound transfers from that peer.
    pub fn set_local_enabled(&mut self, peer_id: &str, enabled: bool) -> FileTransferControlMsg {
        let entry = self.consents.entry(peer_id.to_owned()).or_default();
        entry.local_enabled = enabled;
        if !enabled {
            self.drop_incomplete_for_peer(peer_id);
        }
        FileTransferControlMsg::OptIn { enabled }
    }

    /// Applies remote peer's `OptIn` control message.
    /// Disabling opt-in immediately drops incomplete inbound transfers from that peer.
    pub fn apply_remote_opt_in(&mut self, peer_id: &str, enabled: bool) {
        let entry = self.consents.entry(peer_id.to_owned()).or_default();
        entry.remote_enabled = enabled;
        if !enabled {
            self.drop_incomplete_for_peer(peer_id);
        }
    }

    fn drop_incomplete_for_peer(&mut self, peer_id: &str) {
        self.inbound.retain(|(p, _), entry| {
            !(p == peer_id && entry.state != InboundTransferState::ManualSaveRequired)
        });
    }

    fn require_mutual_opt_in(&self, peer_id: &str) -> Result<(), LlError> {
        if !self.is_mutually_enabled(peer_id) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "file transfer requires mutual opt-in from both local and remote peers",
            ));
        }
        Ok(())
    }

    /// Validates mutual opt-in, size, type, anonymizes the sender path/filename,
    /// and chunks the payload into 16 KiB frames with SHA-256 metadata.
    pub fn prepare_outbound_file(
        &self,
        peer_id: &str,
        raw_path_or_name: &str,
        bytes: &[u8],
        options: OutboundFileOptions,
    ) -> Result<PreparedFileTransfer, LlError> {
        self.require_mutual_opt_in(peer_id)?;

        if bytes.is_empty() {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "file payload cannot be empty",
            ));
        }
        if bytes.len() > MAX_FILE_TRANSFER_BYTES {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!(
                    "file size {} exceeds maximum {} bytes (10 MiB)",
                    bytes.len(),
                    MAX_FILE_TRANSFER_BYTES
                ),
            ));
        }

        let sanitized_name = sanitize_outbound_filename(raw_path_or_name, options.anonymize_name);
        if options.non_image_only && is_chat_only_image(&sanitized_name, options.mime.as_deref()) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "chat-only image type rejected in non-image-only file transfer mode",
            ));
        }

        let requires_manual_warning = is_dangerous_executable(&sanitized_name);
        let transfer_uuid = Uuid::now_v7();
        let transfer_id = transfer_uuid.to_string();
        let transfer_id_bytes = *transfer_uuid.as_bytes();
        let sha256 = sha256_hex(bytes);

        let total_chunks_usize = bytes.len().div_ceil(FILE_CHUNK_SIZE);
        let total_chunks = u32::try_from(total_chunks_usize)
            .map_err(|_| LlError::with_detail(ErrorCode::InvalidState, "chunk count overflow"))?;

        let mut chunks = Vec::with_capacity(total_chunks_usize);
        for (idx, slice) in bytes.chunks(FILE_CHUNK_SIZE).enumerate() {
            chunks.push(encode_file_chunk(
                &transfer_id_bytes,
                idx as u32,
                total_chunks,
                slice,
            ));
        }

        let offer_msg = FileTransferControlMsg::Offer {
            transfer_id: transfer_id.clone(),
            file_name: sanitized_name.clone(),
            byte_len: bytes.len(),
            total_chunks,
            sha256: sha256.clone(),
            mime: options.mime,
            requires_manual_warning,
        };

        Ok(PreparedFileTransfer {
            transfer_id,
            transfer_id_bytes,
            sanitized_name,
            byte_len: bytes.len(),
            total_chunks,
            sha256,
            requires_manual_warning,
            offer_msg,
            chunks,
        })
    }

    /// Evicts incomplete (`Offered` / `Receiving`) transfers that have stalled for `>= 60s`.
    /// Completed `ManualSaveRequired` files are NOT evicted by stalled-transfer GC.
    pub fn gc_stalled(&mut self, now_ms: u64) -> Vec<(PeerId, String)> {
        let mut evicted = Vec::new();
        self.inbound.retain(|(peer_id, _), entry| {
            if entry.state == InboundTransferState::ManualSaveRequired {
                return true;
            }
            let stalled = now_ms.saturating_sub(entry.last_activity_ms) >= FILE_ASSEMBLY_TTL_MS;
            if stalled {
                evicted.push((peer_id.clone(), entry.transfer_id.clone()));
            }
            !stalled
        });
        evicted
    }

    /// Registers an incoming file offer after enforcing mutual opt-in, size/type limits,
    /// defensive filename sanitization, and the 2-concurrent-transfers-per-peer cap.
    pub fn receive_offer(
        &mut self,
        peer_id: &str,
        offer: InboundFileOffer,
        now_ms: u64,
    ) -> Result<InboundFileSummary, LlError> {
        self.gc_stalled(now_ms);
        self.require_mutual_opt_in(peer_id)?;

        if offer.byte_len == 0 || offer.byte_len > MAX_FILE_TRANSFER_BYTES {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!("invalid inbound file size: {} bytes", offer.byte_len),
            ));
        }
        let expected_chunks = offer.byte_len.div_ceil(FILE_CHUNK_SIZE);
        if offer.total_chunks == 0 || offer.total_chunks as usize != expected_chunks {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!(
                    "totalChunks mismatch: got {}, expected {expected_chunks}",
                    offer.total_chunks
                ),
            ));
        }

        let expected_sha256 = offer.sha256.trim().to_ascii_lowercase();
        if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "invalid sha256 hex digest in file offer",
            ));
        }

        // Defensively re-sanitize incoming filename and recompute executable warning locally.
        let safe_name = sanitize_outbound_filename(&offer.file_name, false);
        if self.non_image_only_inbound && is_chat_only_image(&safe_name, offer.mime.as_deref()) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "chat-only image rejected in non-image-only mode",
            ));
        }
        let requires_manual_warning =
            offer.requires_manual_warning || is_dangerous_executable(&safe_name);

        let id_bytes = parse_transfer_uuid(&offer.transfer_id)?;
        let key = (peer_id.to_owned(), id_bytes);
        if self.inbound.contains_key(&key) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "duplicate inbound transferId",
            ));
        }

        // Received files awaiting an explicit save also consume memory. Reject new
        // offers rather than silently deleting already delivered user content.
        if self.inbound.len() >= MAX_RETAINED_INBOUND_FILES_TOTAL
            || self.inbound.keys().filter(|(p, _)| p == peer_id).count()
                >= MAX_RETAINED_INBOUND_FILES_PER_PEER
        {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "received-file buffer is full; save or dismiss existing transfers",
            ));
        }
        let active_for_peer = self
            .inbound
            .iter()
            .filter(|((p, _), e)| {
                p == peer_id && e.state != InboundTransferState::ManualSaveRequired
            })
            .count();
        if active_for_peer >= MAX_CONCURRENT_INBOUND_FILES_PER_PEER {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!(
                    "peer already has {MAX_CONCURRENT_INBOUND_FILES_PER_PEER} concurrent inbound file transfers"
                ),
            ));
        }

        let entry = InboundTransferEntry {
            transfer_id: offer.transfer_id,
            peer_id: peer_id.to_owned(),
            file_name: safe_name,
            byte_len: offer.byte_len,
            total_chunks: offer.total_chunks,
            expected_sha256,
            requires_manual_warning,
            last_activity_ms: now_ms,
            state: InboundTransferState::Offered,
            received_chunks: 0,
            received_bytes: 0,
            slots: vec![None; offer.total_chunks as usize],
            completed_bytes: None,
        };
        let summary = entry.summary();
        self.inbound.insert(key, entry);
        Ok(summary)
    }

    /// Explicitly accepts an offered inbound transfer, transitioning it to `Receiving`.
    /// Fails with `ErrorCode::InvalidState` unless mutual opt-in is still active.
    pub fn accept_offer(
        &mut self,
        peer_id: &str,
        transfer_id: &str,
        now_ms: u64,
    ) -> Result<FileTransferControlMsg, LlError> {
        self.gc_stalled(now_ms);
        self.require_mutual_opt_in(peer_id)?;

        let id_bytes = parse_transfer_uuid(transfer_id)?;
        let key = (peer_id.to_owned(), id_bytes);
        let entry = self.inbound.get_mut(&key).ok_or_else(|| {
            LlError::with_detail(ErrorCode::InvalidState, "unknown inbound file offer")
        })?;
        if entry.state != InboundTransferState::Offered {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "transfer is not in Offered state",
            ));
        }
        entry.state = InboundTransferState::Receiving;
        entry.last_activity_ms = now_ms;

        Ok(FileTransferControlMsg::Accept {
            transfer_id: entry.transfer_id.clone(),
        })
    }

    /// Rejects or cancels an inbound transfer and frees its buffer.
    pub fn reject_or_cancel(
        &mut self,
        peer_id: &str,
        transfer_id: &str,
        reason: Option<String>,
    ) -> Result<FileTransferControlMsg, LlError> {
        let id_bytes = parse_transfer_uuid(transfer_id)?;
        let key = (peer_id.to_owned(), id_bytes);
        let entry = self.inbound.remove(&key).ok_or_else(|| {
            LlError::with_detail(ErrorCode::InvalidState, "unknown inbound file transfer")
        })?;
        if entry.state == InboundTransferState::Offered {
            Ok(FileTransferControlMsg::Reject {
                transfer_id: entry.transfer_id,
                reason,
            })
        } else {
            Ok(FileTransferControlMsg::Cancel {
                transfer_id: entry.transfer_id,
            })
        }
    }

    /// Pushes a binary chunk frame for an accepted (`Receiving`) inbound transfer.
    ///
    /// On final chunk arrival, verifies exact byte length and SHA-256 digest and transitions
    /// the transfer into `ManualSaveRequired` (held in memory — never auto-written or executed).
    pub fn push_chunk(
        &mut self,
        peer_id: &str,
        raw_frame: &[u8],
        now_ms: u64,
    ) -> Result<InboundFileSummary, LlError> {
        self.gc_stalled(now_ms);
        self.require_mutual_opt_in(peer_id)?;

        let frame = decode_file_chunk(raw_frame).ok_or_else(|| {
            LlError::with_detail(ErrorCode::InvalidState, "malformed file chunk frame")
        })?;

        let key = (peer_id.to_owned(), frame.transfer_id);
        let entry = self.inbound.get_mut(&key).ok_or_else(|| {
            LlError::with_detail(ErrorCode::InvalidState, "chunk for unknown transfer")
        })?;

        if entry.state != InboundTransferState::Receiving {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "transfer must be accepted before receiving chunks",
            ));
        }
        if frame.total_chunks != entry.total_chunks {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "chunk total_chunks does not match offer metadata",
            ));
        }

        let idx = frame.chunk_index as usize;
        if entry.slots[idx].is_none() {
            let next_bytes = entry.received_bytes.saturating_add(frame.payload.len());
            if next_bytes > entry.byte_len {
                self.inbound.remove(&key);
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "inbound file chunks exceed declared byte_len",
                ));
            }
            entry.slots[idx] = Some(frame.payload.to_vec());
            entry.received_chunks += 1;
            entry.received_bytes = next_bytes;
        }
        entry.last_activity_ms = now_ms;

        if entry.received_chunks == entry.total_chunks {
            let mut assembled = Vec::with_capacity(entry.byte_len);
            for slot in &mut entry.slots {
                if let Some(chunk) = slot.take() {
                    assembled.extend_from_slice(&chunk);
                }
            }
            if assembled.len() != entry.byte_len {
                self.inbound.remove(&key);
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "assembled file byte length mismatch",
                ));
            }
            let actual_sha256 = sha256_hex(&assembled);
            if actual_sha256 != entry.expected_sha256 {
                self.inbound.remove(&key);
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "assembled file SHA-256 checksum mismatch",
                ));
            }

            entry.completed_bytes = Some(assembled);
            entry.state = InboundTransferState::ManualSaveRequired;
        }

        Ok(entry.summary())
    }

    /// Revoke a peer's consent and discard its buffered transfers at room departure.
    pub fn forget_peer(&mut self, peer_id: &str) {
        self.consents.remove(peer_id);
        self.inbound.retain(|(peer, _), _| peer != peer_id);
    }

    /// Borrow verified bytes for an explicit manual save, without consuming them if I/O fails.
    pub fn completed_bytes_for_manual_save(
        &self,
        peer_id: &str,
        transfer_id: &str,
        acknowledged_warning: bool,
    ) -> Result<&[u8], LlError> {
        let id = parse_transfer_uuid(transfer_id)?;
        let entry = self
            .inbound
            .get(&(peer_id.to_owned(), id))
            .filter(|e| e.state == InboundTransferState::ManualSaveRequired)
            .ok_or_else(|| {
                LlError::with_detail(ErrorCode::InvalidState, "file transfer is not complete")
            })?;
        if entry.requires_manual_warning && !acknowledged_warning {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "executable warning not acknowledged",
            ));
        }
        entry.completed_bytes.as_deref().ok_or_else(|| {
            LlError::with_detail(ErrorCode::Internal, "missing assembled bytes buffer")
        })
    }

    /// Consumes a completed transfer in `ManualSaveRequired` state when the user explicitly
    /// clicks "手动保存". Returns `ErrorCode::InvalidState` if not yet complete.
    pub fn take_completed_for_manual_save(
        &mut self,
        peer_id: &str,
        transfer_id: &str,
    ) -> Result<CompletedInboundFile, LlError> {
        let id_bytes = parse_transfer_uuid(transfer_id)?;
        let key = (peer_id.to_owned(), id_bytes);

        match self.inbound.get(&key) {
            Some(entry) if entry.state == InboundTransferState::ManualSaveRequired => {}
            Some(_) => {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "file transfer is not complete yet",
                ));
            }
            None => {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "unknown inbound file transfer",
                ));
            }
        }

        let entry = self.inbound.remove(&key).expect("verified key exists");
        let bytes = entry.completed_bytes.ok_or_else(|| {
            LlError::with_detail(ErrorCode::Internal, "missing assembled bytes buffer")
        })?;

        Ok(CompletedInboundFile {
            transfer_id: entry.transfer_id,
            peer_id: entry.peer_id,
            file_name: entry.file_name,
            byte_len: entry.byte_len,
            sha256: entry.expected_sha256,
            requires_manual_warning: entry.requires_manual_warning,
            bytes,
        })
    }

    /// Lists all current inbound transfer summaries for UI display.
    pub fn list_inbound_summaries(&self) -> Vec<InboundFileSummary> {
        self.inbound.values().map(|e| e.summary()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enable_both(session: &mut FileTransferSession, peer: &str) {
        let msg = session.set_local_enabled(peer, true);
        assert_eq!(msg, FileTransferControlMsg::OptIn { enabled: true });
        session.apply_remote_opt_in(peer, true);
        assert!(session.is_mutually_enabled(peer));
    }

    #[test]
    fn mutual_opt_in_gate_blocks_send_and_accept_by_default() {
        let mut session = FileTransferSession::new();
        let peer = "peer-b";
        assert!(!session.is_mutually_enabled(peer));

        // 1. Both disabled -> send fails with InvalidState
        let err = session
            .prepare_outbound_file(peer, "notes.txt", b"hello", OutboundFileOptions::default())
            .expect_err("must block when both disabled");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // 2. Only local enabled -> still fails with InvalidState
        session.set_local_enabled(peer, true);
        let err = session
            .prepare_outbound_file(peer, "notes.txt", b"hello", OutboundFileOptions::default())
            .expect_err("must block when remote disabled");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // 3. Only remote enabled -> receive_offer fails with InvalidState
        session.set_local_enabled(peer, false);
        session.apply_remote_opt_in(peer, true);
        let offer = InboundFileOffer {
            transfer_id: Uuid::now_v7().to_string(),
            file_name: "notes.txt".to_owned(),
            byte_len: 5,
            total_chunks: 1,
            sha256: sha256_hex(b"hello"),
            mime: None,
            requires_manual_warning: false,
        };
        let err = session
            .receive_offer(peer, offer.clone(), 1000)
            .expect_err("must block offer when local disabled");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // 4. Both enabled -> offer accepted, then revoking local blocks accept_offer
        session.set_local_enabled(peer, true);
        session
            .receive_offer(peer, offer.clone(), 1000)
            .expect("offer succeeds when mutually enabled");
        session.set_local_enabled(peer, false);
        let err = session
            .accept_offer(peer, &offer.transfer_id, 1100)
            .expect_err("accept must fail after opt-in disabled");
        assert_eq!(err.code, ErrorCode::InvalidState);
    }

    #[test]
    fn size_and_type_safety_enforced() {
        let mut session = FileTransferSession::new();
        enable_both(&mut session, "peer-b");

        // Empty rejected
        let err = session
            .prepare_outbound_file("peer-b", "empty.txt", b"", OutboundFileOptions::default())
            .expect_err("empty file rejected");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // > 10 MiB rejected
        let oversized = vec![0x41u8; MAX_FILE_TRANSFER_BYTES + 1];
        let err = session
            .prepare_outbound_file(
                "peer-b",
                "big.zip",
                &oversized,
                OutboundFileOptions::default(),
            )
            .expect_err(">10 MiB rejected");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // Exactly 10 MiB allowed
        let exact_max = vec![0x42u8; MAX_FILE_TRANSFER_BYTES];
        let prepared = session
            .prepare_outbound_file(
                "peer-b",
                "max.sav",
                &exact_max,
                OutboundFileOptions::default(),
            )
            .expect("10 MiB allowed");
        assert_eq!(prepared.byte_len, MAX_FILE_TRANSFER_BYTES);
        assert_eq!(prepared.total_chunks, 640);
        assert!(!prepared.requires_manual_warning);

        // Chat-only image rejected in non_image_only mode
        let err = session
            .prepare_outbound_file(
                "peer-b",
                "photo.png",
                b"png-bytes",
                OutboundFileOptions {
                    non_image_only: true,
                    anonymize_name: false,
                    mime: Some("image/png".to_owned()),
                },
            )
            .expect_err("chat-only image rejected when non_image_only=true");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // Non-image files (.zip, .pdf, .txt, .json, .log, .sav) succeed without executable warning
        for name in ["a.zip", "b.pdf", "c.txt", "d.json", "e.log", "f.sav"] {
            let prep = session
                .prepare_outbound_file(
                    "peer-b",
                    name,
                    b"ok",
                    OutboundFileOptions {
                        non_image_only: true,
                        anonymize_name: false,
                        mime: None,
                    },
                )
                .expect("non-image file allowed");
            assert!(!prep.requires_manual_warning, "{name} should not warn");
        }

        // All dangerous executable extensions flagged with requires_manual_warning = true
        for ext in DANGEROUS_EXECUTABLE_EXTENSIONS {
            let name = format!("installer.{ext}");
            let prep = session
                .prepare_outbound_file("peer-b", &name, b"MZ", OutboundFileOptions::default())
                .expect("executable prepared with warning");
            assert!(
                prep.requires_manual_warning,
                "{name} must require manual warning"
            );
            assert!(is_dangerous_executable(&name));
        }
    }

    #[test]
    fn sanitize_outbound_filename_strips_paths_controls_traversal_and_truncates() {
        // Windows path
        assert_eq!(
            sanitize_outbound_filename(r"C:\Users\alice\Documents\secret_save.sav", false),
            "secret_save.sav"
        );
        // UNC path
        assert_eq!(
            sanitize_outbound_filename(r"\\fileserver\private$\alice\report.pdf", false),
            "report.pdf"
        );
        // macOS / POSIX path
        assert_eq!(
            sanitize_outbound_filename("/Users/alice/Desktop/project.zip", false),
            "project.zip"
        );
        // Traversal + control chars + BiDi override
        let evil = "../../etc/\x00\x1f\u{202E}evil..name.exe";
        let sanitized = sanitize_outbound_filename(evil, false);
        assert!(!sanitized.contains(".."));
        assert!(!sanitized.contains('/'));
        assert!(!sanitized.contains('\\'));
        assert!(!sanitized.chars().any(|c| c.is_control()));
        assert!(sanitized.ends_with(".exe"));
        assert!(is_dangerous_executable(&sanitized));

        // Truncation to <= 120 chars preserving extension
        let long_stem = "a".repeat(200);
        let long_name = format!("/Users/alice/{long_stem}.json");
        let truncated = sanitize_outbound_filename(&long_name, false);
        assert_eq!(truncated.chars().count(), MAX_SANITIZED_FILENAME_CHARS);
        assert!(truncated.ends_with(".json"));

        // Strict anonymization mode
        let anon = sanitize_outbound_filename_with_id(
            r"C:\Users\alice\tax-return-2026.pdf",
            true,
            "9f8e7d6c",
        );
        assert_eq!(anon, "file-9f8e7d6c.pdf");
    }

    #[test]
    fn chunk_encode_decode_reassembly_sha256_and_manual_save_required() {
        let mut sender = FileTransferSession::new();
        let mut receiver = FileTransferSession::new();
        enable_both(&mut sender, "peer-rx");
        enable_both(&mut receiver, "peer-tx");

        // 40 KiB -> 3 chunks (16 + 16 + 8 KiB)
        let payload: Vec<u8> = (0..(40 * 1024)).map(|i| (i % 251) as u8).collect();
        let prepared = sender
            .prepare_outbound_file(
                "peer-rx",
                r"C:\Users\alice\Desktop\save_slot_1.sav",
                &payload,
                OutboundFileOptions::default(),
            )
            .expect("prepare");
        assert_eq!(prepared.sanitized_name, "save_slot_1.sav");
        assert_eq!(prepared.total_chunks, 3);
        assert_eq!(prepared.chunks.len(), 3);

        // Verify binary chunk header roundtrip
        let first = decode_file_chunk(&prepared.chunks[0]).expect("decode chunk 0");
        assert_eq!(first.transfer_id, prepared.transfer_id_bytes);
        assert_eq!(first.chunk_index, 0);
        assert_eq!(first.total_chunks, 3);
        assert_eq!(first.payload.len(), FILE_CHUNK_SIZE);

        let offer = InboundFileOffer {
            transfer_id: prepared.transfer_id.clone(),
            file_name: prepared.sanitized_name.clone(),
            byte_len: prepared.byte_len,
            total_chunks: prepared.total_chunks,
            sha256: prepared.sha256.clone(),
            mime: None,
            requires_manual_warning: prepared.requires_manual_warning,
        };
        let offered = receiver
            .receive_offer("peer-tx", offer, 1_000)
            .expect("receive offer");
        assert_eq!(offered.state, InboundTransferState::Offered);

        // Pushing chunk before accept fails
        let err = receiver
            .push_chunk("peer-tx", &prepared.chunks[0], 1_010)
            .expect_err("must accept before chunks");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // Accept and push chunks out of order
        receiver
            .accept_offer("peer-tx", &prepared.transfer_id, 1_020)
            .expect("accept");
        let s1 = receiver
            .push_chunk("peer-tx", &prepared.chunks[2], 1_030)
            .expect("chunk 2");
        assert_eq!(s1.state, InboundTransferState::Receiving);
        assert_eq!(s1.received_chunks, 1);

        // Cannot manual-save before complete
        let err = receiver
            .take_completed_for_manual_save("peer-tx", &prepared.transfer_id)
            .expect_err("not ready for manual save");
        assert_eq!(err.code, ErrorCode::InvalidState);

        receiver
            .push_chunk("peer-tx", &prepared.chunks[0], 1_040)
            .expect("chunk 0");
        let done = receiver
            .push_chunk("peer-tx", &prepared.chunks[1], 1_050)
            .expect("chunk 1");
        assert_eq!(done.state, InboundTransferState::ManualSaveRequired);
        assert_eq!(done.received_bytes, payload.len());

        // Stalled GC must NOT evict a completed ManualSaveRequired file
        let evicted = receiver.gc_stalled(100_000);
        assert!(evicted.is_empty());

        // Receiver explicitly triggers manual save
        let saved = receiver
            .take_completed_for_manual_save("peer-tx", &prepared.transfer_id)
            .expect("manual save");
        assert_eq!(saved.file_name, "save_slot_1.sav");
        assert_eq!(saved.bytes, payload);
        assert_eq!(saved.sha256, prepared.sha256);
    }

    #[test]
    fn sha256_mismatch_concurrency_cap_and_60s_stalled_gc() {
        let mut session = FileTransferSession::new();
        enable_both(&mut session, "peer-tx");

        // 1. Concurrency cap = 2 per peer
        let id1 = Uuid::now_v7();
        let id2 = Uuid::now_v7();
        let id3 = Uuid::now_v7();
        for id in [id1, id2] {
            session
                .receive_offer(
                    "peer-tx",
                    InboundFileOffer {
                        transfer_id: id.to_string(),
                        file_name: "part.log".to_owned(),
                        byte_len: 10,
                        total_chunks: 1,
                        sha256: sha256_hex(b"0123456789"),
                        mime: None,
                        requires_manual_warning: false,
                    },
                    10_000,
                )
                .expect("within cap");
        }
        let err = session
            .receive_offer(
                "peer-tx",
                InboundFileOffer {
                    transfer_id: id3.to_string(),
                    file_name: "third.log".to_owned(),
                    byte_len: 10,
                    total_chunks: 1,
                    sha256: sha256_hex(b"0123456789"),
                    mime: None,
                    requires_manual_warning: false,
                },
                10_100,
            )
            .expect_err("3rd concurrent inbound must fail");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // 2. SHA-256 mismatch rejects corrupted payload
        session
            .accept_offer("peer-tx", &id1.to_string(), 10_200)
            .expect("accept id1");
        let corrupt = encode_file_chunk(id1.as_bytes(), 0, 1, b"corrupted!");
        let err = session
            .push_chunk("peer-tx", &corrupt, 10_300)
            .expect_err("sha256 mismatch must fail");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // 3. Stalled 60s GC evicts id2 (last_activity_ms = 10_000) at t = 70_000
        let evicted = session.gc_stalled(10_000 + FILE_ASSEMBLY_TTL_MS);
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].1, id2.to_string());
    }
}
