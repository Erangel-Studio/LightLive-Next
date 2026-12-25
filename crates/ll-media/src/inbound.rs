//! Bounded, generation-scoped ingress from native WebRTC callbacks.
//!
//! Native callbacks must not await a congested UI. Separate reliable/realtime
//! control, chat and file lanes keep a file acknowledgement from blocking an
//! emergency release. Reliable saturation fails the exact peer transport and
//! notifies the host independently of the saturated channel.

use crate::chat_dc::{encode_ack_message, ChatDcSession};
use libwebrtc::data_channel::DataChannel;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};

use crate::peer::InboundMediaEvent;

const CONTROL_SLOTS: usize = 128;
const REALTIME_SLOTS: usize = 256;
const CHAT_SLOTS: usize = 32;
const CHAT_BYTES: usize = 20 * 1024 * 1024;
const FILE_SLOTS: usize = 256;
const FILE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Generation {
    host: AtomicU64,
    transport: AtomicU64,
    next_peer: AtomicU64,
}

/// Non-forgeable peer/transport stamp retained until the consumer processes an event.
#[derive(Clone)]
pub struct InboundStamp {
    context: Arc<Generation>,
    host: u64,
    transport: u64,
    peer_instance: u64,
    peer_id: Arc<str>,
    closed: Arc<AtomicBool>,
    faulted: Arc<AtomicBool>,
    is_fault: bool,
}

impl InboundStamp {
    fn transport_current(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
            && self.context.host.load(Ordering::Acquire) == self.host
            && self.context.transport.load(Ordering::Acquire) == self.transport
    }

    pub fn is_current(&self) -> bool {
        self.transport_current() && (self.is_fault || !self.faulted.load(Ordering::Acquire))
    }

    pub fn host_generation(&self) -> u64 {
        self.host
    }
    pub fn transport_generation(&self) -> u64 {
        self.transport
    }
    pub fn peer_id(&self) -> &str {
        &self.peer_id
    }
}

pub struct InboundEnvelope {
    stamp: InboundStamp,
    event: InboundMediaEvent,
    permit: Option<OwnedSemaphorePermit>,
    receipt: Option<ChatReceipt>,
}

impl InboundEnvelope {
    pub fn into_parts(
        self,
    ) -> (
        InboundStamp,
        InboundMediaEvent,
        Option<OwnedSemaphorePermit>,
        Option<ChatReceipt>,
    ) {
        (self.stamp, self.event, self.permit, self.receipt)
    }
}

/// Positive chat ACK is sent only after the actual receiving application accepts the
/// message. Dropped/stale/unadmitted receipts never claim successful delivery.
pub struct ChatReceipt {
    stamp: InboundStamp,
    dc: DataChannel,
    chat: Arc<Mutex<ChatDcSession>>,
    msg_id: String,
    finished: bool,
}

impl ChatReceipt {
    fn complete(&mut self, accepted: bool) {
        if self.finished {
            return;
        }
        self.finished = true;
        if !self.stamp.transport_current() {
            return;
        }
        let ok = accepted && self.stamp.is_current();
        if let Ok(mut chat) = self.chat.lock() {
            chat.finish_receipt(self.stamp.peer_id(), &self.msg_id, ok);
        }
        let ack = encode_ack_message(&self.msg_id, ok);
        let _ = self.dc.send(ack.as_bytes(), false);
    }
    pub fn finish(mut self, accepted: bool) {
        self.complete(accepted);
    }
}
impl Drop for ChatReceipt {
    fn drop(&mut self) {
        self.complete(false);
    }
}

#[derive(Clone)]
struct Fault {
    stamp: InboundStamp,
}

#[derive(Clone)]
pub(crate) struct InboundQueue {
    context: Arc<Generation>,
    reliable: mpsc::Sender<InboundEnvelope>,
    realtime: mpsc::Sender<InboundEnvelope>,
    chat: mpsc::Sender<InboundEnvelope>,
    file: mpsc::Sender<InboundEnvelope>,
    chat_budget: Arc<Semaphore>,
    file_budget: Arc<Semaphore>,
    faults: watch::Sender<Vec<Fault>>,
}

pub struct InboundMediaReceiver {
    control: InboundControlReceiver,
    chat: InboundLaneReceiver,
    file: InboundLaneReceiver,
}

pub struct InboundControlReceiver {
    reliable: mpsc::Receiver<InboundEnvelope>,
    realtime: mpsc::Receiver<InboundEnvelope>,
    faults: watch::Receiver<Vec<Fault>>,
    seen_transport: u64,
    seen_faults: BTreeSet<u64>,
}

pub struct InboundLaneReceiver(mpsc::Receiver<InboundEnvelope>);

impl InboundQueue {
    pub(crate) fn new() -> (Self, InboundMediaReceiver) {
        let (reliable, reliable_rx) = mpsc::channel(CONTROL_SLOTS);
        let (realtime, realtime_rx) = mpsc::channel(REALTIME_SLOTS);
        let (chat, chat_rx) = mpsc::channel(CHAT_SLOTS);
        let (file, file_rx) = mpsc::channel(FILE_SLOTS);
        let (faults, faults_rx) = watch::channel(Vec::new());
        let context = Arc::new(Generation::default());
        context.transport.store(1, Ordering::Release);
        (
            Self {
                context,
                reliable,
                realtime,
                chat,
                file,
                chat_budget: Arc::new(Semaphore::new(CHAT_BYTES)),
                file_budget: Arc::new(Semaphore::new(FILE_BYTES)),
                faults,
            },
            InboundMediaReceiver {
                control: InboundControlReceiver {
                    reliable: reliable_rx,
                    realtime: realtime_rx,
                    faults: faults_rx,
                    seen_transport: 0,
                    seen_faults: BTreeSet::new(),
                },
                chat: InboundLaneReceiver(chat_rx),
                file: InboundLaneReceiver(file_rx),
            },
        )
    }

    pub(crate) fn set_host_generation(&self, host: u64) {
        self.context.host.store(host, Ordering::Release);
        self.invalidate();
    }

    pub(crate) fn invalidate(&self) {
        self.context.transport.fetch_add(1, Ordering::AcqRel);
        self.faults.send_replace(Vec::new());
    }

    pub(crate) fn generation(&self) -> (u64, u64) {
        (
            self.context.host.load(Ordering::Acquire),
            self.context.transport.load(Ordering::Acquire),
        )
    }

    pub(crate) fn peer(
        &self,
        peer_id: &str,
        generation: (u64, u64),
        closed: Arc<AtomicBool>,
    ) -> PeerIngress {
        PeerIngress {
            queue: self.clone(),
            stamp: InboundStamp {
                context: Arc::clone(&self.context),
                host: generation.0,
                transport: generation.1,
                peer_instance: self.context.next_peer.fetch_add(1, Ordering::Relaxed),
                peer_id: Arc::from(peer_id),
                closed,
                faulted: Arc::new(AtomicBool::new(false)),
                is_fault: false,
            },
        }
    }
}

#[derive(Clone)]
pub(crate) struct PeerIngress {
    queue: InboundQueue,
    stamp: InboundStamp,
}

impl PeerIngress {
    pub(crate) fn is_current(&self) -> bool {
        self.stamp.is_current()
    }

    fn overload(&self) {
        if !self.stamp.transport_current() || self.stamp.faulted.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut stamp = self.stamp.clone();
        stamp.is_fault = true;
        // At most the two live peer instances can fault. Do not retain obsolete
        // peers or old room faults, and never replace another live peer's fault.
        self.queue.faults.send_modify(|faults| {
            faults.retain(|f| f.stamp.transport_current());
            if stamp.transport_current()
                && !faults
                    .iter()
                    .any(|f| f.stamp.peer_instance == stamp.peer_instance)
            {
                faults.push(Fault { stamp });
            }
        });
    }

    /// Returns false before wire success acknowledgement if the event cannot be admitted.
    pub(crate) fn send(&self, event: InboundMediaEvent) -> bool {
        self.send_inner(event, None)
    }
    pub(crate) fn send_chat(
        &self,
        event: InboundMediaEvent,
        dc: DataChannel,
        chat: Arc<Mutex<ChatDcSession>>,
        msg_id: String,
    ) -> bool {
        self.send_inner(
            event,
            Some(ChatReceipt {
                stamp: self.stamp.clone(),
                dc,
                chat,
                msg_id,
                finished: false,
            }),
        )
    }
    fn send_inner(&self, event: InboundMediaEvent, receipt: Option<ChatReceipt>) -> bool {
        if !self.is_current() {
            return false;
        }
        let (tx, budget, bytes) = match &event {
            InboundMediaEvent::ChatText { body, .. } => (
                &self.queue.chat,
                Some(&self.queue.chat_budget),
                body.len().saturating_add(256),
            ),
            InboundMediaEvent::ChatImage(img) => (
                &self.queue.chat,
                Some(&self.queue.chat_budget),
                img.bytes.len().saturating_add(256),
            ),
            InboundMediaEvent::ChatAck { .. } => {
                (&self.queue.chat, Some(&self.queue.chat_budget), 256)
            }
            InboundMediaEvent::CtrlRealtime { .. } => (&self.queue.realtime, None, 0),
            InboundMediaEvent::FileChunk { bytes, .. } => (
                &self.queue.file,
                Some(&self.queue.file_budget),
                bytes.len().saturating_add(128),
            ),
            _ => (&self.queue.reliable, None, 0),
        };
        let Ok(slot) = tx.try_reserve() else {
            self.overload();
            return false;
        };
        let permit = match budget {
            Some(budget) => match Arc::clone(budget)
                .try_acquire_many_owned(bytes.try_into().unwrap_or(u32::MAX))
            {
                Ok(p) => Some(p),
                Err(_) => {
                    self.overload();
                    return false;
                }
            },
            None => None,
        };
        if !self.is_current() {
            return false;
        }
        slot.send(InboundEnvelope {
            stamp: self.stamp.clone(),
            event,
            permit,
            receipt,
        });
        true
    }

    /// Reserve queue slot and byte budget *before* copying any native file payload.
    pub(crate) fn send_file(&self, bytes: &[u8]) -> bool {
        if !self.is_current()
            || bytes.is_empty()
            || bytes.len()
                > crate::file_transfer::FILE_CHUNK_SIZE
                    + crate::file_transfer::FILE_CHUNK_HEADER_LEN
        {
            return false;
        }
        let Ok(slot) = self.queue.file.try_reserve() else {
            self.overload();
            return false;
        };
        let Ok(permit) =
            Arc::clone(&self.queue.file_budget).try_acquire_many_owned((bytes.len() + 128) as u32)
        else {
            self.overload();
            return false;
        };
        if !self.is_current() {
            return false;
        }
        slot.send(InboundEnvelope {
            stamp: self.stamp.clone(),
            event: InboundMediaEvent::FileChunk {
                peer_id: self.stamp.peer_id.to_string(),
                bytes: bytes.to_vec(),
            },
            permit: Some(permit),
            receipt: None,
        });
        true
    }
}

impl InboundControlReceiver {
    fn next_fault(&mut self) -> Option<InboundEnvelope> {
        let faults = self.faults.borrow_and_update();
        self.seen_faults
            .retain(|id| faults.iter().any(|f| f.stamp.peer_instance == *id));
        for fault in faults.iter().filter(|f| f.stamp.is_current()) {
            if self.seen_transport != fault.stamp.transport {
                self.seen_transport = fault.stamp.transport;
                self.seen_faults.clear();
            }
            if self.seen_faults.insert(fault.stamp.peer_instance) {
                return Some(InboundEnvelope {
                    stamp: fault.stamp.clone(),
                    event: InboundMediaEvent::QueueOverload {
                        peer_id: fault.stamp.peer_id.to_string(),
                    },
                    permit: None,
                    receipt: None,
                });
            }
        }
        None
    }

    pub async fn recv(&mut self) -> Option<InboundEnvelope> {
        loop {
            if let Some(fault) = self.next_fault() {
                return Some(fault);
            }
            let item = tokio::select! { biased;
                changed = self.faults.changed() => { if changed.is_err() { return None; } continue; }
                item = self.reliable.recv() => item,
                item = self.realtime.recv() => item,
            }?;
            if item.stamp.is_current() {
                return Some(item);
            }
        }
    }
}

impl InboundLaneReceiver {
    pub async fn recv(&mut self) -> Option<InboundEnvelope> {
        while let Some(item) = self.0.recv().await {
            if item.stamp.is_current() {
                return Some(item);
            }
        }
        None
    }
}

impl InboundMediaReceiver {
    pub fn split(
        self,
    ) -> (
        InboundControlReceiver,
        InboundLaneReceiver,
        InboundLaneReceiver,
    ) {
        (self.control, self.chat, self.file)
    }

    /// Compatibility for headless tests and single consumers. Desktop assigns each lane
    /// its own worker, so asynchronous file replies do not hold the control worker.
    pub async fn recv(&mut self) -> Option<InboundMediaEvent> {
        let item = tokio::select! { biased;
            item = self.control.recv() => item,
            item = self.chat.recv() => item,
            item = self.file.recv() => item,
        }?;
        let (stamp, event, _permit, receipt) = item.into_parts();
        if let Some(receipt) = receipt {
            receipt.finish(stamp.is_current());
        }
        Some(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ll_proto::{CtrlRealtimePacket, CtrlRealtimePayload, CtrlReliableMsg};
    use std::time::Duration;

    fn text(peer: &str, body: &str) -> InboundMediaEvent {
        InboundMediaEvent::ChatText {
            peer_id: peer.to_owned(),
            msg_id: uuid::Uuid::now_v7().to_string(),
            sent_at_ms: 1,
            body: body.to_owned(),
        }
    }

    #[tokio::test]
    async fn file_flood_is_bounded_and_control_release_precedes_realtime() {
        let (queue, rx) = InboundQueue::new();
        let (mut control, _chat, mut file) = rx.split();
        let flood = queue.peer(
            "flood",
            queue.generation(),
            Arc::new(AtomicBool::new(false)),
        );
        let safe = queue.peer("safe", queue.generation(), Arc::new(AtomicBool::new(false)));
        let chunk = vec![42u8; crate::file_transfer::FILE_CHUNK_SIZE];
        let mut admitted = 0;
        for _ in 0..10_000 {
            if flood.send_file(&chunk) {
                admitted += 1;
            }
        }
        assert!(
            admitted > 0 && admitted <= FILE_SLOTS && admitted * (chunk.len() + 128) <= FILE_BYTES
        );
        assert!(!flood.is_current());
        assert!(!flood.send(text("flood", "should not be admitted")));
        assert!(safe.send(InboundMediaEvent::CtrlRealtime {
            peer_id: "safe".into(),
            packet: CtrlRealtimePacket {
                flags: 0,
                control_epoch: 1,
                seq: 1,
                payload: CtrlRealtimePayload::AbsMove { x_u16: 1, y_u16: 1 }
            }
        }));
        let release = CtrlReliableMsg::Key {
            control_epoch: 1,
            seq: 2,
            down: false,
            code: "KeyA".into(),
            repeat: false,
            smart_cross_os_map: false,
        };
        assert!(safe.send(InboundMediaEvent::CtrlReliable {
            peer_id: "safe".into(),
            msg: release.clone()
        }));
        let fault = control.recv().await.unwrap();
        let (stamp, event, _, _) = fault.into_parts();
        assert!(stamp.is_current());
        assert_eq!(
            event,
            InboundMediaEvent::QueueOverload {
                peer_id: "flood".into()
            }
        );
        let release_event = control.recv().await.unwrap();
        assert_eq!(
            release_event.event,
            InboundMediaEvent::CtrlReliable {
                peer_id: "safe".into(),
                msg: release
            }
        );
        // Faulted peer's old file data cannot be processed; draining releases every permit.
        assert!(tokio::time::timeout(Duration::from_millis(20), file.recv())
            .await
            .is_err());
        assert_eq!(queue.file_budget.available_permits(), FILE_BYTES);
    }

    #[tokio::test]
    async fn stale_peer_and_old_room_events_cannot_cross_generation() {
        let (queue, rx) = InboundQueue::new();
        let (_control, mut chat, _file) = rx.split();
        queue.set_host_generation(1);
        let closed = Arc::new(AtomicBool::new(false));
        let old = queue.peer("same", queue.generation(), Arc::clone(&closed));
        assert!(old.send(text("same", "already extracted old")));
        let extracted = chat.recv().await.unwrap();
        assert!(old.send(text("same", "queued old")));
        queue.set_host_generation(2);
        assert!(!extracted.stamp.is_current());
        assert!(!old.send(text("same", "late native callback")));
        let current = queue.peer("same", queue.generation(), Arc::new(AtomicBool::new(false)));
        assert!(current.send(text("same", "current")));
        let current_msg = chat.recv().await.unwrap();
        assert_eq!(current_msg.stamp.host_generation(), 2);
        assert!(
            matches!(current_msg.event,InboundMediaEvent::ChatText{ref body,..} if body=="current")
        );
        closed.store(true, Ordering::Release);
        assert!(!old.is_current());
        queue.invalidate();
        assert!(!current_msg.stamp.is_current());
    }
}
