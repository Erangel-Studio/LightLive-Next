//! Bounded, generation-scoped ingress from native WebRTC callbacks.
//!
//! Native callbacks must not await a congested UI. Separate reliable/realtime
//! control, chat and file lanes keep a file acknowledgement from blocking an
//! emergency release. Reliable saturation fails the exact peer transport and
//! notifies the host independently of the saturated channel.

use crate::chat_dc::{encode_ack_message, ChatDcSession};
use libwebrtc::data_channel::DataChannel;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use ll_proto::{CtrlRealtimePayload, CtrlReliableMsg};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::{mpsc, watch, Notify, OwnedSemaphorePermit, Semaphore};

use crate::peer::InboundMediaEvent;

const CONTROL_SLOTS: usize = 128;
const REALTIME_SLOTS: usize = 256;
// Absolute pointer snapshots are disposable, unlike reliable key/button edges.
// Limit even malicious epoch churn and never replay old queued mouse positions.
const MOTION_SLOTS: usize = 16;
const MOTION_MAX_AGE: Duration = Duration::from_millis(100);

#[derive(Default)]
struct MotionQueue {
    entries: Mutex<BTreeMap<(u64, u32), (Instant, InboundEnvelope)>>,
    ready: Notify,
}

impl MotionQueue {
    fn push(&self, stamp: &InboundStamp, event: InboundMediaEvent) -> bool {
        let InboundMediaEvent::CtrlRealtime { packet, .. } = &event else {
            return false;
        };
        let key = (stamp.peer_instance, packet.control_epoch);
        let seq = packet.seq;
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        let now = Instant::now();
        entries.retain(|_, (at, entry)| {
            entry.stamp.is_current() && now.saturating_duration_since(*at) <= MOTION_MAX_AGE
        });
        if !stamp.is_current() {
            return false;
        }
        if let Some((_, entry)) = entries.get(&key) {
            if let InboundMediaEvent::CtrlRealtime { packet: prev, .. } = &entry.event {
                // Out-of-order packets do not replace newer coordinates.
                let distance = seq.wrapping_sub(prev.seq);
                if distance == 0 || distance >= (1 << 31) {
                    return true;
                }
            }
        } else if entries.len() >= MOTION_SLOTS {
            // Motion overload is lossy by design; never evict a reliable edge.
            return true;
        }
        entries.insert(
            key,
            (
                now,
                InboundEnvelope {
                    stamp: stamp.clone(),
                    queued_at: now,
                    event,
                    permit: None,
                    receipt: None,
                },
            ),
        );
        self.ready.notify_one();
        true
    }

    fn discard_peer(&self, stamp: &InboundStamp) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.retain(|(instance, _), _| *instance != stamp.peer_instance);
        }
    }

    fn take(&self) -> Option<InboundEnvelope> {
        let mut entries = self.entries.lock().ok()?;
        let now = Instant::now();
        entries.retain(|_, (at, entry)| {
            entry.stamp.is_current() && now.saturating_duration_since(*at) <= MOTION_MAX_AGE
        });
        // Oldest waiting peer first: a fast sender cannot monopolize the queue.
        let key = entries
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(key, _)| *key)?;
        entries.remove(&key).map(|(_, entry)| entry)
    }
}
const CHAT_SLOTS: usize = 32;
const CHAT_BYTES: usize = 20 * 1024 * 1024;
const FILE_SLOTS: usize = 256;
const FILE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Generation {
    // Serialize synchronous control sends against room/transport generation changes.
    // Native ingress callback validation remains lock-free.
    outbound_gate: RwLock<()>,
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
    queued_at: Instant,
    stamp: InboundStamp,
    event: InboundMediaEvent,
    permit: Option<OwnedSemaphorePermit>,
    receipt: Option<ChatReceipt>,
}

impl InboundEnvelope {
    /// Local monotonic time of admission; coalesced motion keeps the newest sample.
    pub fn queued_at(&self) -> Instant {
        self.queued_at
    }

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
    motion: Arc<MotionQueue>,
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
    motion: Arc<MotionQueue>,
    faults: watch::Receiver<Vec<Fault>>,
    seen_transport: u64,
    seen_faults: BTreeSet<u64>,
}

pub struct InboundLaneReceiver(mpsc::Receiver<InboundEnvelope>);

impl InboundQueue {
    pub(crate) fn new() -> (Self, InboundMediaReceiver) {
        let (reliable, reliable_rx) = mpsc::channel(CONTROL_SLOTS);
        let (realtime, realtime_rx) = mpsc::channel(REALTIME_SLOTS);
        let motion = Arc::new(MotionQueue::default());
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
                motion: Arc::clone(&motion),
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
                    motion,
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
        let _gate = self
            .context
            .outbound_gate
            .write()
            .unwrap_or_else(|e| e.into_inner());
        self.context.host.store(host, Ordering::Release);
        self.invalidate_locked();
    }

    pub(crate) fn invalidate(&self) {
        let _gate = self
            .context
            .outbound_gate
            .write()
            .unwrap_or_else(|e| e.into_inner());
        self.invalidate_locked();
    }

    fn invalidate_locked(&self) {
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

    /// Keep a faulted-but-not-yet-closed transport's counters observable until teardown.
    pub(crate) fn transport_is_current(&self) -> bool {
        self.stamp.transport_current()
    }

    /// An admitted synchronous outbound send cannot cross transport invalidation.
    /// Do not hold this guard across an await or invoke a generation change inside.
    pub(crate) fn with_current_outbound<T>(&self, send: impl FnOnce() -> T) -> Option<T> {
        let _gate = self.stamp.context.outbound_gate.read().ok()?;
        self.is_current().then(send)
    }

    pub(crate) fn overload(&self) {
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
        // The same peer's reliable input edge supersedes any mouse snapshots
        // already waiting locally. Late cross-stream packets still require the
        // host's focus/sequence validation; SCTP streams have no global ordering.
        if matches!(&event, InboundMediaEvent::CtrlRealtime { packet, .. }
            if matches!(packet.payload, CtrlRealtimePayload::AbsMove { .. }))
        {
            return self.queue.motion.push(&self.stamp, event);
        }
        if matches!(&event, InboundMediaEvent::CtrlReliable { msg, .. }
            if !matches!(msg, CtrlReliableMsg::ViewerQualityPref { .. }))
        {
            self.queue.motion.discard_peer(&self.stamp);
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
            queued_at: Instant::now(),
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
            queued_at: Instant::now(),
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
                    queued_at: Instant::now(),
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
            // A notification can cover multiple motion snapshots, so check the
            // queue every iteration, after prioritizing the reliable and other
            // realtime lanes (heartbeat, etc.). A Notify permit preserves wakeups.
            let item = if let Ok(item) = self.reliable.try_recv() {
                item
            } else if let Ok(item) = self.realtime.try_recv() {
                item
            } else if let Some(item) = self.motion.take() {
                item
            } else {
                tokio::select! { biased;
                    changed = self.faults.changed() => { if changed.is_err() { return None; } continue; }
                    item = self.reliable.recv() => item,
                    item = self.realtime.recv() => item,
                    _ = self.motion.ready.notified() => { continue; }
                }?
            };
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

    fn realtime(
        peer: &str,
        epoch: u32,
        seq: u32,
        payload: CtrlRealtimePayload,
    ) -> InboundMediaEvent {
        InboundMediaEvent::CtrlRealtime {
            peer_id: peer.into(),
            packet: CtrlRealtimePacket {
                flags: 0,
                control_epoch: epoch,
                seq,
                payload,
            },
        }
    }

    fn motion(peer: &str, epoch: u32, seq: u32) -> InboundMediaEvent {
        realtime(
            peer,
            epoch,
            seq,
            CtrlRealtimePayload::AbsMove {
                x_u16: seq as u16,
                y_u16: 0,
            },
        )
    }

    #[tokio::test]
    async fn motion_flood_coalesces_but_heartbeat_and_reliable_release_are_not_dropped() {
        let (queue, rx) = InboundQueue::new();
        let (mut control, _, _) = rx.split();
        let peer = queue.peer("p", queue.generation(), Arc::new(AtomicBool::new(false)));
        for seq in 1..=10_000 {
            assert!(peer.send(motion("p", 7, seq)));
        }
        // Unordered late arrival must not replace the highest current sequence.
        assert!(peer.send(motion("p", 7, 9_999)));
        assert!(peer.is_current());
        assert_eq!(queue.motion.entries.lock().unwrap().len(), 1);
        let ping = realtime("p", 7, 10_001, CtrlRealtimePayload::Ping { sent_ts_ms: 10 });
        assert!(peer.send(ping.clone()));
        assert_eq!(control.recv().await.unwrap().event, ping);
        assert_eq!(control.recv().await.unwrap().event, motion("p", 7, 10_000));

        assert!(peer.send(motion("p", 7, 10_002)));
        let released = InboundMediaEvent::CtrlReliable {
            peer_id: "p".into(),
            msg: CtrlReliableMsg::Key {
                control_epoch: 7,
                seq: 10_003,
                down: false,
                code: "KeyA".into(),
                repeat: false,
                smart_cross_os_map: false,
            },
        };
        assert!(peer.send(released.clone()));
        assert_eq!(control.recv().await.unwrap().event, released);
        // Release invalidates queued pre-edge mouse coordinates.
        assert!(queue.motion.entries.lock().unwrap().is_empty());
        assert!(peer.is_current());
    }

    #[tokio::test]
    async fn latest_motion_isolated_by_peer_instance_and_epoch_and_expired() {
        let (queue, rx) = InboundQueue::new();
        let (mut control, _, _) = rx.split();
        let closed = Arc::new(AtomicBool::new(false));
        let old = queue.peer("same", queue.generation(), Arc::clone(&closed));
        let new = queue.peer("same", queue.generation(), Arc::new(AtomicBool::new(false)));
        assert!(old.send(motion("same", 1, 100)));
        closed.store(true, Ordering::Release);
        assert!(new.send(motion("same", 1, 1)));
        assert!(new.send(motion("same", 2, 1)));
        assert!(new.send(motion("same", 2, 2)));
        assert_eq!(queue.motion.entries.lock().unwrap().len(), 2);
        // Age one entry deterministically, no sleeps or real input.
        {
            let mut entries = queue.motion.entries.lock().unwrap();
            entries.get_mut(&(new.stamp.peer_instance, 1)).unwrap().0 =
                Instant::now() - MOTION_MAX_AGE - Duration::from_millis(1);
        }
        assert_eq!(control.recv().await.unwrap().event, motion("same", 2, 2));
        assert!(queue.motion.entries.lock().unwrap().is_empty());

        for epoch in 1..100 {
            assert!(new.send(motion("same", epoch, 1)));
        }
        assert!(queue.motion.entries.lock().unwrap().len() <= MOTION_SLOTS);
        assert!(new.is_current());
        queue.invalidate();
        assert!(queue.motion.take().is_none());
    }

    #[tokio::test]
    async fn envelope_reports_actual_admission_of_latest_motion() {
        let (queue, rx) = InboundQueue::new();
        let (mut control, _, _) = rx.split();
        let peer = queue.peer("p", queue.generation(), Arc::new(AtomicBool::new(false)));
        assert!(peer.send(motion("p", 1, 1)));
        let before = Instant::now();
        assert!(peer.send(motion("p", 1, 2)));
        let after = Instant::now();
        // Out-of-order packet must not replace the current position or timestamp.
        assert!(peer.send(motion("p", 1, 1)));
        let envelope = control.recv().await.unwrap();
        assert!(envelope.queued_at() >= before && envelope.queued_at() <= after);
        assert_eq!(envelope.event, motion("p", 1, 2));
    }

    #[test]
    fn current_outbound_never_admits_old_transport_generation() {
        let (queue, _rx) = InboundQueue::new();
        let old = queue.peer("p", queue.generation(), Arc::new(AtomicBool::new(false)));
        assert_eq!(old.with_current_outbound(|| 7), Some(7));
        queue.invalidate();
        assert_eq!(
            old.with_current_outbound(|| panic!("stale outbound invoked")),
            None::<()>
        );
        let current = queue.peer("p", queue.generation(), Arc::new(AtomicBool::new(false)));
        assert_eq!(current.with_current_outbound(|| 8), Some(8));
    }

    #[tokio::test]
    async fn reliable_overflow_faults_exact_peer_instead_of_dropping_release() {
        let (queue, rx) = InboundQueue::new();
        let (mut control, _, _) = rx.split();
        let peer = queue.peer("p", queue.generation(), Arc::new(AtomicBool::new(false)));
        let released = InboundMediaEvent::CtrlReliable {
            peer_id: "p".into(),
            msg: CtrlReliableMsg::Key {
                control_epoch: 7,
                seq: 5,
                down: false,
                code: "KeyA".into(),
                repeat: false,
                smart_cross_os_map: false,
            },
        };
        for _ in 0..CONTROL_SLOTS {
            assert!(peer.send(released.clone()));
        }
        assert!(!peer.send(released));
        assert!(!peer.is_current());
        assert_eq!(
            control.recv().await.unwrap().event,
            InboundMediaEvent::QueueOverload {
                peer_id: "p".into()
            }
        );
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
