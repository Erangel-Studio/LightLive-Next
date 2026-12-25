use std::collections::{HashMap, HashSet, VecDeque};

use ll_proto::{
    ChatImageMeta, ChatMsgKind, ChatMsgMeta, ChatMsgStatus, ErrorCode, LlError, PeerId,
    MAX_CHAT_IMAGES, MAX_CHAT_IMAGE_BYTES, MAX_CHAT_MESSAGES, MAX_CHAT_RAM_BYTES,
    MAX_CHAT_TEXT_CHARS,
};

#[derive(Debug, Clone)]
pub struct StoredImage {
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub thumb_bytes: Vec<u8>,
    pub full_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageReadResult {
    pub mime: String,
    pub bytes: Vec<u8>,
    pub fell_back_to_thumb: bool,
}

#[derive(Debug, Clone)]
struct ChatEntry {
    meta: ChatMsgMeta,
    pending_peers: HashSet<PeerId>,
    failed_peers: HashSet<PeerId>,
}

/// Pure in-memory ephemeral room chat store:
/// - <= 200 messages, <= 50 images, <= 150 MiB total image RAM
/// - Idempotent deduplication by `msg_id`
/// - Graceful fallback to thumbnail when full image is evicted for RAM cap
#[derive(Debug, Default)]
pub struct ChatStore {
    entries: VecDeque<ChatEntry>,
    seen_ids: HashSet<String>,
    images: HashMap<String, StoredImage>,
    image_order: VecDeque<String>,
    total_image_bytes: usize,
    ram_cap_bytes: usize,
}

impl ChatStore {
    pub fn new() -> Self {
        Self::with_ram_cap(MAX_CHAT_RAM_BYTES)
    }

    pub fn with_ram_cap(ram_cap_bytes: usize) -> Self {
        Self {
            ram_cap_bytes,
            ..Self::default()
        }
    }

    pub fn validate_text(text: &str) -> Result<(), LlError> {
        let len = text.chars().count();
        if len == 0 {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if len > MAX_CHAT_TEXT_CHARS {
            return Err(LlError::new(ErrorCode::ChatTextTooLong));
        }
        Ok(())
    }

    pub fn validate_image(mime: &str, bytes_len: usize) -> Result<(), LlError> {
        if !matches!(
            mime,
            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
        ) {
            return Err(LlError::new(ErrorCode::ChatUnsupportedType));
        }
        if bytes_len == 0 || bytes_len > MAX_CHAT_IMAGE_BYTES {
            return Err(LlError::new(ErrorCode::ChatImageTooLarge));
        }
        Ok(())
    }

    /// Inserts a text message idempotently (returns `false` if duplicate `msg_id`).
    pub fn push_text(
        &mut self,
        msg_id: String,
        sender_peer_id: PeerId,
        sent_at_ms: u64,
        text: String,
        target_peers: &[PeerId],
        is_self: bool,
    ) -> Result<bool, LlError> {
        Self::validate_text(&text)?;
        if !self.seen_ids.insert(msg_id.clone()) {
            return Ok(false);
        }
        let pending_peers: HashSet<PeerId> = if is_self {
            target_peers.iter().cloned().collect()
        } else {
            HashSet::new()
        };
        let status = if is_self && !pending_peers.is_empty() {
            ChatMsgStatus::Sending
        } else {
            ChatMsgStatus::Sent
        };
        self.entries.push_back(ChatEntry {
            meta: ChatMsgMeta {
                msg_id,
                sender_peer_id,
                sent_at_ms,
                kind: ChatMsgKind::Text,
                text: Some(text),
                image: None,
                status,
            },
            pending_peers,
            failed_peers: HashSet::new(),
        });
        self.enforce_limits();
        Ok(true)
    }

    /// Inserts an image message idempotently, enforcing <= 50 images and <= 150 MiB RAM.
    #[allow(clippy::too_many_arguments)]
    pub fn push_image(
        &mut self,
        msg_id: String,
        sender_peer_id: PeerId,
        sent_at_ms: u64,
        mime: String,
        width: u32,
        height: u32,
        thumb_bytes: Vec<u8>,
        full_bytes: Vec<u8>,
        target_peers: &[PeerId],
        is_self: bool,
    ) -> Result<bool, LlError> {
        Self::validate_image(&mime, full_bytes.len())?;
        if !self.seen_ids.insert(msg_id.clone()) {
            return Ok(false);
        }
        let added = thumb_bytes.len() + full_bytes.len();
        self.total_image_bytes = self.total_image_bytes.saturating_add(added);
        self.images.insert(
            msg_id.clone(),
            StoredImage {
                mime,
                width,
                height,
                thumb_bytes,
                full_bytes: Some(full_bytes),
            },
        );
        self.image_order.push_back(msg_id.clone());

        let pending_peers: HashSet<PeerId> = if is_self {
            target_peers.iter().cloned().collect()
        } else {
            HashSet::new()
        };
        let status = if is_self && !pending_peers.is_empty() {
            ChatMsgStatus::Sending
        } else {
            ChatMsgStatus::Sent
        };
        self.entries.push_back(ChatEntry {
            meta: ChatMsgMeta {
                msg_id,
                sender_peer_id,
                sent_at_ms,
                kind: ChatMsgKind::Image,
                text: None,
                image: Some(ChatImageMeta {
                    width,
                    height,
                    full_available: true,
                }),
                status,
            },
            pending_peers,
            failed_peers: HashSet::new(),
        });
        self.enforce_limits();
        Ok(true)
    }

    pub fn ack_from_peer(&mut self, msg_id: &str, peer_id: &PeerId) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.meta.msg_id == msg_id) {
            entry.pending_peers.remove(peer_id);
            entry.failed_peers.remove(peer_id);
            if entry.pending_peers.is_empty() && entry.failed_peers.is_empty() {
                entry.meta.status = ChatMsgStatus::Sent;
            }
        }
    }

    pub fn mark_send_timeout(&mut self, msg_id: &str) -> Vec<PeerId> {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.meta.msg_id == msg_id) {
            if !entry.pending_peers.is_empty() {
                for p in entry.pending_peers.drain() {
                    entry.failed_peers.insert(p);
                }
                entry.meta.status = ChatMsgStatus::Failed;
            }
            return entry.failed_peers.iter().cloned().collect();
        }
        Vec::new()
    }

    pub fn prepare_retry(&mut self, msg_id: &str) -> Option<Vec<PeerId>> {
        let entry = self.entries.iter_mut().find(|e| e.meta.msg_id == msg_id)?;
        if entry.meta.status != ChatMsgStatus::Failed || entry.failed_peers.is_empty() {
            return None;
        }
        let targets: Vec<PeerId> = entry.failed_peers.drain().collect();
        for p in &targets {
            entry.pending_peers.insert(p.clone());
        }
        entry.meta.status = ChatMsgStatus::Sending;
        Some(targets)
    }

    pub fn delete_failed(&mut self, msg_id: &str) -> bool {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.meta.msg_id == msg_id && e.meta.status == ChatMsgStatus::Failed)
        {
            self.entries.remove(pos);
            self.remove_image_completely(msg_id);
            return true;
        }
        false
    }

    pub fn read_thumb(&self, msg_id: &str) -> Option<ImageReadResult> {
        let img = self.images.get(msg_id)?;
        Some(ImageReadResult {
            mime: img.mime.clone(),
            bytes: img.thumb_bytes.clone(),
            fell_back_to_thumb: false,
        })
    }

    /// Reads full-resolution image if still resident; otherwise gracefully falls back
    /// to thumbnail (never 404 for an existing chat entry).
    pub fn read_full_or_thumb(&self, msg_id: &str) -> Option<ImageReadResult> {
        let img = self.images.get(msg_id)?;
        if let Some(full) = &img.full_bytes {
            Some(ImageReadResult {
                mime: img.mime.clone(),
                bytes: full.clone(),
                fell_back_to_thumb: false,
            })
        } else {
            Some(ImageReadResult {
                mime: img.mime.clone(),
                bytes: img.thumb_bytes.clone(),
                fell_back_to_thumb: true,
            })
        }
    }

    pub fn messages_meta(&self) -> Vec<ChatMsgMeta> {
        self.entries.iter().map(|e| e.meta.clone()).collect()
    }

    pub fn total_image_bytes(&self) -> usize {
        self.total_image_bytes
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.seen_ids.clear();
        self.images.clear();
        self.image_order.clear();
        self.total_image_bytes = 0;
    }

    fn remove_image_completely(&mut self, msg_id: &str) {
        if let Some(img) = self.images.remove(msg_id) {
            let freed = img.thumb_bytes.len() + img.full_bytes.map_or(0, |b| b.len());
            self.total_image_bytes = self.total_image_bytes.saturating_sub(freed);
        }
        self.image_order.retain(|id| id != msg_id);
    }

    fn enforce_limits(&mut self) {
        // 1. Cap total messages at 200
        while self.entries.len() > MAX_CHAT_MESSAGES {
            if let Some(evicted) = self.entries.pop_front() {
                self.remove_image_completely(&evicted.meta.msg_id);
            }
        }
        // 2. Cap total images at 50 (remove oldest image entries)
        while self.image_order.len() > MAX_CHAT_IMAGES {
            if let Some(old_id) = self.image_order.pop_front() {
                self.remove_image_completely(&old_id);
                self.entries.retain(|e| e.meta.msg_id != old_id);
            }
        }
        // 3. Cap total image RAM at 150 MiB: evict oldest `full_bytes` first while keeping thumbnails
        if self.total_image_bytes > self.ram_cap_bytes {
            let ids: Vec<String> = self.image_order.iter().cloned().collect();
            for id in ids {
                if self.total_image_bytes <= self.ram_cap_bytes {
                    break;
                }
                if let Some(img) = self.images.get_mut(&id) {
                    if let Some(full) = img.full_bytes.take() {
                        self.total_image_bytes = self.total_image_bytes.saturating_sub(full.len());
                        if let Some(entry) = self.entries.iter_mut().find(|e| e.meta.msg_id == id) {
                            if let Some(ref mut meta) = entry.meta.image {
                                meta.full_available = false;
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_ack_timeout_and_subset_retry() {
        let mut store = ChatStore::new();
        let peers = vec!["peerB".to_owned(), "peerC".to_owned()];
        assert!(store
            .push_text("m1".into(), "peerA".into(), 1000, "hi".into(), &peers, true)
            .unwrap());
        // Duplicate msg_id ignored idempotently
        assert!(!store
            .push_text("m1".into(), "peerA".into(), 1000, "hi".into(), &peers, true)
            .unwrap());

        store.ack_from_peer("m1", &"peerB".to_owned());
        let failed = store.mark_send_timeout("m1");
        assert_eq!(failed, vec!["peerC".to_owned()]);
        assert_eq!(store.messages_meta()[0].status, ChatMsgStatus::Failed);

        let retry_targets = store.prepare_retry("m1").unwrap();
        assert_eq!(retry_targets, vec!["peerC".to_owned()]);
        store.ack_from_peer("m1", &"peerC".to_owned());
        assert_eq!(store.messages_meta()[0].status, ChatMsgStatus::Sent);
    }

    #[test]
    fn ram_cap_evicts_full_image_and_gracefully_falls_back_to_thumb() {
        // Use small 1000-byte cap to deterministically test 150 MiB LRU logic
        let mut store = ChatStore::with_ram_cap(1000);
        store
            .push_image(
                "img1".into(),
                "peerA".into(),
                1,
                "image/png".into(),
                1920,
                1080,
                vec![1; 100],
                vec![2; 600],
                &[],
                false,
            )
            .unwrap();
        store
            .push_image(
                "img2".into(),
                "peerA".into(),
                2,
                "image/png".into(),
                1920,
                1080,
                vec![3; 100],
                vec![4; 600],
                &[],
                false,
            )
            .unwrap();

        assert!(store.total_image_bytes() <= 1000);
        let metas = store.messages_meta();
        assert!(!metas[0].image.as_ref().unwrap().full_available);
        assert!(metas[1].image.as_ref().unwrap().full_available);

        let fallback = store.read_full_or_thumb("img1").unwrap();
        assert!(fallback.fell_back_to_thumb);
        assert_eq!(fallback.bytes, vec![1; 100]);

        let intact = store.read_full_or_thumb("img2").unwrap();
        assert!(!intact.fell_back_to_thumb);
        assert_eq!(intact.bytes, vec![4; 600]);

        store.clear();
        assert_eq!(store.total_image_bytes(), 0);
        assert!(store.messages_meta().is_empty());
    }
}
