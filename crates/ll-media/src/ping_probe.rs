//! Mutual-consent P2P latency probe & `F8` instant disconnect engine
//! (docs/08-Execution-and-Acceptance.md V3-04).
//!
//! Protocol guarantees:
//! - Strict mutual-consent state machine:
//!   `Idle` -> `Requested { target_peer_id, requested_at_ms }` ->
//!   `Active { peer_id, session_id, started_at_ms }` -> `Idle`.
//! - Either side calling `disconnect()` (bound to UI button or `F8` shortcut) immediately
//!   transitions to `Idle`, produces [`PingProbeControl::Stop`], and permanently revokes
//!   that `session_id` so any subsequent probe packets for it are rejected.
//! - Compact 24-byte binary probe frame (`PingProbePacket`) with rolling 30-sample RTT
//!   statistics (`current`, `min`, `avg`, `p95`, `jitter`, `loss_pct`).

use std::collections::{HashMap, HashSet, VecDeque};

use ll_proto::{ErrorCode, LlError, PeerId};
use serde::{Deserialize, Serialize};

/// Exact wire byte length of a [`PingProbePacket`].
pub const PING_PROBE_PACKET_LEN: usize = 24;

/// 4-byte wire magic prefix for [`PingProbePacket`].
pub const PING_PROBE_MAGIC: [u8; 4] = *b"LLPG";

/// Rolling sample window size for RTT / jitter / loss statistics.
pub const PING_STATS_WINDOW_SIZE: usize = 30;

/// Default probe timeout in microseconds (2 seconds).
pub const DEFAULT_PING_TIMEOUT_US: u64 = 2_000_000;

/// Control messages for mutual-consent P2P latency probing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum PingProbeControl {
    Request {
        #[serde(rename = "requestedAtMs")]
        requested_at_ms: u64,
    },
    Accept {
        #[serde(rename = "sessionId")]
        session_id: u32,
    },
    Reject {
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Stop {
        #[serde(rename = "sessionId")]
        session_id: u32,
    },
}

/// Mutual-consent session state machine.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum PingProbeState {
    #[default]
    Idle,
    Requested {
        #[serde(rename = "targetPeerId")]
        target_peer_id: PeerId,
        #[serde(rename = "requestedAtMs")]
        requested_at_ms: u64,
    },
    Active {
        #[serde(rename = "peerId")]
        peer_id: PeerId,
        #[serde(rename = "sessionId")]
        session_id: u32,
        #[serde(rename = "startedAtMs")]
        started_at_ms: u64,
    },
}

/// Pending inbound probe request awaiting explicit local user consent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IncomingPingRequest {
    pub from_peer_id: PeerId,
    pub requested_at_ms: u64,
}

/// Compact 24-byte binary probe frame:
/// `[magic 4B "LLPG"] [session_id u32 LE] [seq u32 LE] [sent_at_us u64 LE] [is_pong u8] [reserved 3B]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingProbePacket {
    pub session_id: u32,
    pub seq: u32,
    pub sent_at_us: u64,
    pub is_pong: u8,
}

impl PingProbePacket {
    /// Encodes this probe packet into its fixed 24-byte wire representation.
    pub fn encode(&self) -> [u8; PING_PROBE_PACKET_LEN] {
        let mut out = [0u8; PING_PROBE_PACKET_LEN];
        out[0..4].copy_from_slice(&PING_PROBE_MAGIC);
        out[4..8].copy_from_slice(&self.session_id.to_le_bytes());
        out[8..12].copy_from_slice(&self.seq.to_le_bytes());
        out[12..20].copy_from_slice(&self.sent_at_us.to_le_bytes());
        out[20] = if self.is_pong != 0 { 1 } else { 0 };
        out
    }

    /// Decodes a 24-byte wire buffer into a [`PingProbePacket`].
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != PING_PROBE_PACKET_LEN {
            return None;
        }
        if bytes[0..4] != PING_PROBE_MAGIC {
            return None;
        }
        let is_pong = bytes[20];
        if is_pong > 1 {
            return None;
        }
        let session_id = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let seq = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let sent_at_us = u64::from_le_bytes([
            bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18], bytes[19],
        ]);
        Some(Self {
            session_id,
            seq,
            sent_at_us,
            is_pong,
        })
    }
}

/// Rolling RTT / jitter / loss snapshot computed from the last 30 probe samples.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PingStatsSnapshot {
    pub sample_count: usize,
    pub current_rtt_ms: f64,
    pub min_rtt_ms: f64,
    pub avg_rtt_ms: f64,
    pub p95_rtt_ms: f64,
    pub jitter_ms: f64,
    pub loss_pct: f64,
}

/// Rolling 30-sample RTT & packet-loss statistics window.
#[derive(Debug, Clone)]
pub struct PingStatsWindow {
    capacity: usize,
    rtt_samples_ms: VecDeque<f64>,
    outcomes: VecDeque<bool>,
}

impl Default for PingStatsWindow {
    fn default() -> Self {
        Self::new(PING_STATS_WINDOW_SIZE)
    }
}

impl PingStatsWindow {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            rtt_samples_ms: VecDeque::with_capacity(cap),
            outcomes: VecDeque::with_capacity(cap),
        }
    }

    pub fn clear(&mut self) {
        self.rtt_samples_ms.clear();
        self.outcomes.clear();
    }

    /// Records a received RTT sample in milliseconds.
    pub fn record_rtt_ms(&mut self, rtt_ms: f64) {
        let clamped = if rtt_ms.is_finite() && rtt_ms >= 0.0 {
            rtt_ms
        } else {
            0.0
        };
        if self.rtt_samples_ms.len() == self.capacity {
            self.rtt_samples_ms.pop_front();
        }
        self.rtt_samples_ms.push_back(clamped);
        self.push_outcome(true);
    }

    /// Records a lost / timed-out probe packet.
    pub fn record_loss(&mut self) {
        self.push_outcome(false);
    }

    fn push_outcome(&mut self, ok: bool) {
        if self.outcomes.len() == self.capacity {
            self.outcomes.pop_front();
        }
        self.outcomes.push_back(ok);
    }

    /// Computes rolling statistics over the active window.
    pub fn snapshot(&self) -> PingStatsSnapshot {
        let loss_pct = if self.outcomes.is_empty() {
            0.0
        } else {
            let lost = self.outcomes.iter().filter(|&&ok| !ok).count();
            (lost as f64 / self.outcomes.len() as f64) * 100.0
        };

        if self.rtt_samples_ms.is_empty() {
            return PingStatsSnapshot {
                sample_count: 0,
                current_rtt_ms: 0.0,
                min_rtt_ms: 0.0,
                avg_rtt_ms: 0.0,
                p95_rtt_ms: 0.0,
                jitter_ms: 0.0,
                loss_pct,
            };
        }

        let current_rtt_ms = *self.rtt_samples_ms.back().unwrap_or(&0.0);
        let mut sorted: Vec<f64> = self.rtt_samples_ms.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));

        let min_rtt_ms = sorted[0];
        let sum: f64 = sorted.iter().sum();
        let avg_rtt_ms = sum / sorted.len() as f64;

        let p95_idx = ((sorted.len() as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        let p95_rtt_ms = sorted[p95_idx];

        let jitter_ms = if self.rtt_samples_ms.len() >= 2 {
            let mut diff_sum = 0.0;
            let mut prev = self.rtt_samples_ms[0];
            for &sample in self.rtt_samples_ms.iter().skip(1) {
                diff_sum += (sample - prev).abs();
                prev = sample;
            }
            diff_sum / (self.rtt_samples_ms.len() - 1) as f64
        } else {
            0.0
        };

        PingStatsSnapshot {
            sample_count: self.rtt_samples_ms.len(),
            current_rtt_ms,
            min_rtt_ms,
            avg_rtt_ms,
            p95_rtt_ms,
            jitter_ms,
            loss_pct,
        }
    }
}

/// Mutual-consent P2P latency probe session controller.
const MAX_REVOKED_PROBE_SESSIONS: usize = 1024;
const MAX_INFLIGHT_PINGS: usize = 256;

#[derive(Debug)]
pub struct PingProbeSession {
    state: PingProbeState,
    pending_incoming: Option<IncomingPingRequest>,
    revoked_sessions: HashSet<u32>,
    next_seq: u32,
    inflight_pings: HashMap<u32, u64>,
    stats: PingStatsWindow,
}

impl Default for PingProbeSession {
    fn default() -> Self {
        Self::new()
    }
}

impl PingProbeSession {
    pub fn new() -> Self {
        Self {
            state: PingProbeState::Idle,
            pending_incoming: None,
            revoked_sessions: HashSet::new(),
            next_seq: 0,
            inflight_pings: HashMap::new(),
            stats: PingStatsWindow::default(),
        }
    }

    pub fn state(&self) -> &PingProbeState {
        &self.state
    }

    pub fn pending_incoming(&self) -> Option<&IncomingPingRequest> {
        self.pending_incoming.as_ref()
    }

    pub fn stats(&self) -> PingStatsSnapshot {
        self.stats.snapshot()
    }

    /// Initiates a mutual-consent probe request to `target_peer_id`.
    pub fn request_probe(
        &mut self,
        target_peer_id: &str,
        now_ms: u64,
    ) -> Result<PingProbeControl, LlError> {
        if !matches!(self.state, PingProbeState::Idle) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "ping probe session is not idle",
            ));
        }
        if target_peer_id.trim().is_empty() {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "target peer_id cannot be empty",
            ));
        }
        self.pending_incoming = None;
        self.state = PingProbeState::Requested {
            target_peer_id: target_peer_id.to_owned(),
            requested_at_ms: now_ms,
        };
        Ok(PingProbeControl::Request {
            requested_at_ms: now_ms,
        })
    }

    /// Records an incoming probe request from `from_peer_id` for explicit local consent.
    pub fn receive_request(
        &mut self,
        from_peer_id: &str,
        requested_at_ms: u64,
    ) -> Result<(), LlError> {
        if !matches!(self.state, PingProbeState::Idle) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "cannot accept incoming probe request while session is busy",
            ));
        }
        self.pending_incoming = Some(IncomingPingRequest {
            from_peer_id: from_peer_id.to_owned(),
            requested_at_ms,
        });
        Ok(())
    }

    /// Responder explicitly accepts an incoming probe request and enters `Active`.
    pub fn accept_incoming(
        &mut self,
        from_peer_id: &str,
        session_id: u32,
        now_ms: u64,
    ) -> Result<PingProbeControl, LlError> {
        if !matches!(self.state, PingProbeState::Idle) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "ping probe session is not idle",
            ));
        }
        if session_id == 0
            || self.revoked_sessions.len() >= MAX_REVOKED_PROBE_SESSIONS
            || self.revoked_sessions.contains(&session_id)
        {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "invalid or revoked ping probe session_id",
            ));
        }
        match &self.pending_incoming {
            Some(req) if req.from_peer_id == from_peer_id => {}
            _ => {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "no matching incoming probe request from peer",
                ));
            }
        }
        self.pending_incoming = None;
        self.next_seq = 0;
        self.inflight_pings.clear();
        self.stats.clear();
        self.state = PingProbeState::Active {
            peer_id: from_peer_id.to_owned(),
            session_id,
            started_at_ms: now_ms,
        };
        Ok(PingProbeControl::Accept { session_id })
    }

    /// Responder explicitly rejects an incoming probe request.
    pub fn reject_incoming(
        &mut self,
        from_peer_id: &str,
        reason: Option<String>,
    ) -> Result<PingProbeControl, LlError> {
        match &self.pending_incoming {
            Some(req) if req.from_peer_id == from_peer_id => {
                self.pending_incoming = None;
                Ok(PingProbeControl::Reject { reason })
            }
            _ => Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "no matching incoming probe request to reject",
            )),
        }
    }

    /// Requester handles remote `Accept` and transitions `Requested` -> `Active`.
    pub fn handle_accept(
        &mut self,
        from_peer_id: &str,
        session_id: u32,
        now_ms: u64,
    ) -> Result<(), LlError> {
        if session_id == 0
            || self.revoked_sessions.len() >= MAX_REVOKED_PROBE_SESSIONS
            || self.revoked_sessions.contains(&session_id)
        {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "invalid or revoked ping probe session_id",
            ));
        }
        match &self.state {
            PingProbeState::Requested { target_peer_id, .. } if target_peer_id == from_peer_id => {
                self.next_seq = 0;
                self.inflight_pings.clear();
                self.stats.clear();
                self.state = PingProbeState::Active {
                    peer_id: from_peer_id.to_owned(),
                    session_id,
                    started_at_ms: now_ms,
                };
                Ok(())
            }
            _ => Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "unexpected Accept when not waiting on this peer",
            )),
        }
    }

    /// Requester handles remote `Reject` and returns to `Idle`.
    pub fn handle_reject(&mut self, from_peer_id: &str) -> Result<(), LlError> {
        match &self.state {
            PingProbeState::Requested { target_peer_id, .. } if target_peer_id == from_peer_id => {
                self.state = PingProbeState::Idle;
                Ok(())
            }
            _ => Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "unexpected Reject when not waiting on this peer",
            )),
        }
    }

    /// Instant disconnect (bound to UI "立即断开（F8）" button or global `F8` key).
    ///
    /// Immediately transitions to `Idle`, emits [`PingProbeControl::Stop`], and permanently
    /// revokes the active `session_id` so any subsequent packets for that session are rejected.
    pub fn disconnect(&mut self) -> PingProbeControl {
        let session_id = match self.state {
            PingProbeState::Active { session_id, .. } => {
                self.revoked_sessions.insert(session_id);
                session_id
            }
            PingProbeState::Requested { .. } | PingProbeState::Idle => 0,
        };
        self.state = PingProbeState::Idle;
        self.pending_incoming = None;
        self.inflight_pings.clear();
        self.stats.clear();
        PingProbeControl::Stop { session_id }
    }

    /// Handles a remote [`PingProbeControl::Stop`] message.
    pub fn handle_remote_stop(&mut self, session_id: u32) {
        // Only revoke an actually active session. Unsolicited Stop cannot fill the ledger.
        if matches!(self.state, PingProbeState::Active { session_id: id, .. } if session_id == 0 || id == session_id)
        {
            if let PingProbeState::Active { session_id: id, .. } = self.state {
                self.revoked_sessions.insert(id);
            }
        }
        match &self.state {
            PingProbeState::Active {
                session_id: active_id,
                ..
            } if session_id == 0 || *active_id == session_id => {
                self.state = PingProbeState::Idle;
                self.inflight_pings.clear();
                self.stats.clear();
            }
            PingProbeState::Requested { .. } => {
                self.state = PingProbeState::Idle;
            }
            PingProbeState::Idle => {
                self.pending_incoming = None;
            }
            _ => {}
        }
    }

    /// Produces the next outbound Ping packet when `Active`.
    pub fn next_ping_packet(&mut self, now_us: u64) -> Result<PingProbePacket, LlError> {
        let session_id = match self.state {
            PingProbeState::Active { session_id, .. } => session_id,
            _ => {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "cannot send ping when probe session is not active",
                ));
            }
        };
        if self.inflight_pings.len() >= MAX_INFLIGHT_PINGS {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "too many unanswered probe packets",
            ));
        }
        self.next_seq = self.next_seq.checked_add(1).ok_or_else(|| {
            LlError::with_detail(
                ErrorCode::InvalidState,
                "probe sequence exhausted; reconnect",
            )
        })?;
        let seq = self.next_seq;
        self.inflight_pings.insert(seq, now_us);
        Ok(PingProbePacket {
            session_id,
            seq,
            sent_at_us: now_us,
            is_pong: 0,
        })
    }

    /// Expires unanswered outbound pings older than `timeout_us` and records them as packet loss.
    pub fn expire_timed_out_pings(&mut self, now_us: u64, timeout_us: u64) -> usize {
        let mut lost = 0usize;
        self.inflight_pings.retain(|_, &mut sent_us| {
            let expired = now_us.saturating_sub(sent_us) >= timeout_us;
            if expired {
                lost += 1;
            }
            !expired
        });
        for _ in 0..lost {
            self.stats.record_loss();
        }
        lost
    }

    /// Handles an incoming binary [`PingProbePacket`].
    ///
    /// - Rejects packets from revoked sessions or when not `Active` on matching `session_id`.
    /// - For inbound Ping (`is_pong == 0`): returns `Ok(Some(pong_packet))` to echo immediately.
    /// - For inbound Pong (`is_pong == 1`): records rolling RTT sample and returns `Ok(None)`.
    pub fn handle_probe_packet(
        &mut self,
        packet: PingProbePacket,
        now_us: u64,
    ) -> Result<Option<PingProbePacket>, LlError> {
        if self.revoked_sessions.contains(&packet.session_id) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "probe packet rejected: session was disconnected",
            ));
        }

        let active_session_id = match self.state {
            PingProbeState::Active { session_id, .. } => session_id,
            _ => {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "probe packet rejected: session is not active",
                ));
            }
        };

        if packet.session_id != active_session_id {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "probe packet session_id mismatch",
            ));
        }

        if packet.is_pong == 0 {
            return Ok(Some(PingProbePacket {
                session_id: packet.session_id,
                seq: packet.seq,
                sent_at_us: packet.sent_at_us,
                is_pong: 1,
            }));
        }

        // Only a matching locally-issued sequence may contribute an RTT sample.
        let sent_us = self.inflight_pings.remove(&packet.seq).ok_or_else(|| {
            LlError::with_detail(ErrorCode::InvalidState, "unsolicited or duplicate pong")
        })?;
        let rtt_us = now_us.saturating_sub(sent_us);
        self.stats.record_rtt_ms(rtt_us as f64 / 1000.0);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unauthorized_or_duplicate_pong_does_not_update_rtt() {
        let mut requester = PingProbeSession::new();
        requester.request_probe("peer", 0).unwrap();
        requester.handle_accept("peer", 1, 0).unwrap();
        let forged = PingProbePacket {
            session_id: 1,
            seq: 999,
            sent_at_us: 1,
            is_pong: 1,
        };
        assert!(requester.handle_probe_packet(forged, 100000).is_err());
        assert_eq!(requester.stats().sample_count, 0);
        let ping = requester.next_ping_packet(100).unwrap();
        let pong = PingProbePacket { is_pong: 1, ..ping };
        requester.handle_probe_packet(pong, 1100).unwrap();
        assert_eq!(requester.stats().sample_count, 1);
        assert!(requester.handle_probe_packet(pong, 2100).is_err());
        assert_eq!(requester.stats().sample_count, 1);
    }

    use super::*;

    #[test]
    fn probe_packet_24_byte_binary_roundtrip() {
        let pkt = PingProbePacket {
            session_id: 0x1122_3344,
            seq: 42,
            sent_at_us: 9_876_543_210,
            is_pong: 1,
        };
        let encoded = pkt.encode();
        assert_eq!(encoded.len(), PING_PROBE_PACKET_LEN);
        assert_eq!(encoded.len(), 24);
        assert_eq!(PingProbePacket::decode(&encoded), Some(pkt));

        // Corrupt magic rejected
        let mut bad_magic = encoded;
        bad_magic[0] = b'X';
        assert_eq!(PingProbePacket::decode(&bad_magic), None);

        // Wrong length rejected
        assert_eq!(PingProbePacket::decode(&encoded[..23]), None);
    }

    #[test]
    fn mutual_consent_and_f8_instant_disconnect_revokes_session() {
        let mut requester = PingProbeSession::new();
        let mut responder = PingProbeSession::new();

        assert_eq!(*requester.state(), PingProbeState::Idle);
        assert_eq!(*responder.state(), PingProbeState::Idle);

        // Cannot send pings before mutual consent
        assert_eq!(
            requester.next_ping_packet(1_000).unwrap_err().code,
            ErrorCode::InvalidState
        );

        // 1. Requester sends Request -> Requested
        let req_msg = requester.request_probe("peer-b", 10_000).expect("request");
        assert_eq!(
            req_msg,
            PingProbeControl::Request {
                requested_at_ms: 10_000
            }
        );
        assert_eq!(
            *requester.state(),
            PingProbeState::Requested {
                target_peer_id: "peer-b".to_owned(),
                requested_at_ms: 10_000,
            }
        );

        // 2. Responder receives Request and explicitly Accepts -> Active
        responder
            .receive_request("peer-a", 10_000)
            .expect("receive request");
        let accept_msg = responder
            .accept_incoming("peer-a", 77, 10_500)
            .expect("accept");
        assert_eq!(accept_msg, PingProbeControl::Accept { session_id: 77 });
        assert_eq!(
            *responder.state(),
            PingProbeState::Active {
                peer_id: "peer-a".to_owned(),
                session_id: 77,
                started_at_ms: 10_500,
            }
        );

        // 3. Requester handles Accept -> Active
        requester
            .handle_accept("peer-b", 77, 10_550)
            .expect("handle accept");
        assert_eq!(
            *requester.state(),
            PingProbeState::Active {
                peer_id: "peer-b".to_owned(),
                session_id: 77,
                started_at_ms: 10_550,
            }
        );

        // 4. Exchange ping / pong
        let ping = requester.next_ping_packet(1_000_000).expect("ping");
        let pong = responder
            .handle_probe_packet(ping, 1_008_000)
            .expect("pong")
            .expect("responder echoes pong");
        assert_eq!(pong.is_pong, 1);
        assert_eq!(pong.seq, ping.seq);
        assert!(requester
            .handle_probe_packet(pong, 1_016_500)
            .expect("consume pong")
            .is_none());
        assert!((requester.stats().current_rtt_ms - 16.5).abs() < 1e-6);

        // 5. F8 instant disconnect immediately transitions to Idle, emits Stop, and rejects later packets
        let stop = requester.disconnect();
        assert_eq!(stop, PingProbeControl::Stop { session_id: 77 });
        assert_eq!(*requester.state(), PingProbeState::Idle);

        // Subsequent probe packets for session 77 MUST be rejected
        let err = requester
            .handle_probe_packet(pong, 1_050_000)
            .expect_err("revoked session packet rejected");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // Responder handles remote Stop -> Idle and rejects revoked session_id
        responder.handle_remote_stop(77);
        assert_eq!(*responder.state(), PingProbeState::Idle);
        let err = responder
            .handle_probe_packet(ping, 1_060_000)
            .expect_err("responder rejects stopped session");
        assert_eq!(err.code, ErrorCode::InvalidState);
    }

    #[test]
    fn rolling_30_sample_stats_and_packet_loss() {
        let mut requester = PingProbeSession::new();
        requester.request_probe("peer-b", 100).unwrap();
        requester.handle_accept("peer-b", 9, 150).unwrap();

        // Feed 35 samples so window evicts first 5 and keeps last 30 (RTTs 10..=39 ms)
        for i in 5..40u64 {
            let t0 = i * 1_000_000;
            let ping = requester.next_ping_packet(t0).unwrap();
            let pong = PingProbePacket { is_pong: 1, ..ping };
            requester.handle_probe_packet(pong, t0 + i * 1_000).unwrap();
        }

        let snap = requester.stats();
        assert_eq!(snap.sample_count, 30);
        assert!((snap.current_rtt_ms - 39.0).abs() < 1e-6);
        assert!((snap.min_rtt_ms - 10.0).abs() < 1e-6);
        // Mean of 10..=39 is 24.5
        assert!((snap.avg_rtt_ms - 24.5).abs() < 1e-6);
        // 95th percentile of 30 sorted items (10..=39): ceil(28.5)-1 = idx 28 -> 38.0
        assert!((snap.p95_rtt_ms - 38.0).abs() < 1e-6);
        // Consecutive step is always 1.0 ms -> jitter = 1.0 ms
        assert!((snap.jitter_ms - 1.0).abs() < 1e-6);
        assert!((snap.loss_pct - 0.0).abs() < 1e-6);

        // Now send 3 pings that time out -> 3 lost out of 30 recent outcomes = 10.0%
        for k in 0..3u64 {
            let _ = requester
                .next_ping_packet(100_000_000 + k * 10_000)
                .unwrap();
        }
        let expired = requester.expire_timed_out_pings(105_000_000, DEFAULT_PING_TIMEOUT_US);
        assert_eq!(expired, 3);
        let snap2 = requester.stats();
        assert!((snap2.loss_pct - 10.0).abs() < 1e-6);
    }
}
