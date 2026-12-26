//! Local, bounded control-channel RTT measurement. A ping receipt is not an
//! input-execution or video-presentation acknowledgement.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ll_proto::{CtrlRealtimePacket, CtrlRealtimePayload, PeerId};
use serde::Serialize;

use crate::{controller_focus::FocusTarget, wiring::AppRuntime};

const MAX_SAMPLES: usize = 64;
const PING_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_SAMPLE_AGE: Duration = Duration::from_secs(15);

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    target: FocusTarget,
    focus: u64,
    transport: u64,
}

#[derive(Default)]
pub(crate) struct ControlLatency {
    scope: Option<Scope>,
    pending: VecDeque<(u32, u32, Instant)>,
    samples: VecDeque<(Instant, f64)>,
    sent: u64,
    received: u64,
    expired: u64,
    send_failed: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ControlLatencySnapshot {
    sent: u64,
    received: u64,
    expired: u64,
    send_failed: u64,
    pending: usize,
    sample_count: usize,
    rtt_p50_ms: Option<f64>,
    rtt_p95_ms: Option<f64>,
    rtt_p99_ms: Option<f64>,
}

impl ControlLatency {
    fn prune(&mut self, now: Instant) {
        let before = self.pending.len();
        self.pending
            .retain(|(_, _, t)| now.saturating_duration_since(*t) <= PING_TIMEOUT);
        self.expired += (before - self.pending.len()) as u64;
        self.samples
            .retain(|(t, _)| now.saturating_duration_since(*t) <= MAX_SAMPLE_AGE);
    }

    fn begin(&mut self, scope: Scope, seq: u32, stamp: u32, now: Instant) {
        if self.scope.as_ref() != Some(&scope) {
            *self = Self {
                scope: Some(scope),
                ..Default::default()
            };
        }
        self.prune(now);
        if self.pending.len() >= MAX_SAMPLES {
            self.pending.pop_front();
            self.expired += 1;
        }
        self.sent += 1;
        self.pending.push_back((seq, stamp, now));
    }

    fn failed(&mut self, scope: &Scope, seq: u32) {
        if self.scope.as_ref() != Some(scope) {
            return;
        }
        if let Some(i) = self.pending.iter().position(|(s, _, _)| *s == seq) {
            self.pending.remove(i);
            self.send_failed += 1;
        }
    }

    fn pong(&mut self, scope: &Scope, seq: u32, stamp: u32, now: Instant) {
        if self.scope.as_ref() != Some(scope) {
            return;
        }
        self.prune(now);
        let Some(i) = self
            .pending
            .iter()
            .position(|(s, t, _)| *s == seq && *t == stamp)
        else {
            return;
        };
        let Some((_, _, start)) = self.pending.remove(i) else {
            return;
        };
        self.received += 1;
        if self.samples.len() >= MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((
            now,
            now.saturating_duration_since(start).as_secs_f64() * 1000.0,
        ));
    }

    fn summary(&mut self, scope: &Scope, now: Instant) -> Option<ControlLatencySnapshot> {
        if self.scope.as_ref() != Some(scope) {
            return None;
        }
        self.prune(now);
        let mut values: Vec<f64> = self.samples.iter().map(|(_, v)| *v).collect();
        values.sort_by(f64::total_cmp);
        let pct = |p: f64| {
            if values.is_empty() {
                None
            } else {
                Some(values[((values.len() as f64 * p).ceil() as usize).saturating_sub(1)])
            }
        };
        Some(ControlLatencySnapshot {
            sent: self.sent,
            received: self.received,
            expired: self.expired,
            send_failed: self.send_failed,
            pending: self.pending.len(),
            sample_count: values.len(),
            rtt_p50_ms: pct(0.50),
            rtt_p95_ms: pct(0.95),
            rtt_p99_ms: pct(0.99),
        })
    }
}

impl AppRuntime {
    fn control_latency_scope(&self) -> Option<Scope> {
        let target = self.controller_target()?;
        let focus = self.session.read().ok()?.local_control.focus_generation;
        if !self.controller_focus.ready()
            || !self.controller_focus.is_current(focus)
            || !self.controller_target_is_current(&target)
        {
            return None;
        }
        let transport = self.real_media.as_ref()?.inbound_transport_generation();
        Some(Scope {
            target,
            focus,
            transport,
        })
    }

    pub(crate) fn track_control_ping(&self, target: &FocusTarget, packet: &CtrlRealtimePacket) {
        let CtrlRealtimePayload::Ping { sent_ts_ms } = packet.payload else {
            return;
        };
        let Some(scope) = self.control_latency_scope().filter(|s| &s.target == target) else {
            return;
        };
        if let Ok(mut stats) = self.control_latency.lock() {
            stats.begin(scope, packet.seq, sent_ts_ms, Instant::now());
        }
    }

    pub(crate) fn track_control_ping_failure(&self, target: &FocusTarget, seq: u32) {
        let Some(scope) = self.control_latency_scope().filter(|s| &s.target == target) else {
            return;
        };
        if let Ok(mut stats) = self.control_latency.lock() {
            stats.failed(&scope, seq);
        }
    }

    /// Only a response to an exact outstanding ping from the authenticated current
    /// host can affect stats. A Pong never passes through the native input guard.
    pub(crate) fn record_control_pong(
        &self,
        stamp: &ll_media::inbound::InboundStamp,
        peer: &PeerId,
        packet: &CtrlRealtimePacket,
    ) -> bool {
        let CtrlRealtimePayload::Pong { sent_ts_ms } = packet.payload else {
            return false;
        };
        if let Some(scope) = self.control_latency_scope() {
            if stamp.is_current()
                && stamp.host_generation() == scope.target.room_generation
                && stamp.transport_generation() == scope.transport
                && stamp.peer_id() == peer.as_str()
                && &scope.target.host == peer
                && packet.control_epoch == scope.target.control_epoch
            {
                if let Ok(mut stats) = self.control_latency.lock() {
                    stats.pong(&scope, packet.seq, sent_ts_ms, Instant::now());
                }
            }
        }
        true
    }

    pub(crate) fn control_latency_snapshot(&self) -> Option<ControlLatencySnapshot> {
        let scope = self.control_latency_scope()?;
        self.control_latency
            .lock()
            .ok()?
            .summary(&scope, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scope(focus: u64) -> Scope {
        Scope {
            target: FocusTarget {
                room_generation: 1,
                session_id: "private-session".into(),
                share_epoch: 2,
                control_epoch: 3,
                host: "private-peer".into(),
                controller_platform: ll_proto::Platform::Macos,
                host_platform: ll_proto::Platform::Windows,
            },
            focus,
            transport: 4,
        }
    }
    #[test]
    fn validates_exact_scope_seq_timestamp_and_expires_old_samples() {
        let mut tracker = ControlLatency::default();
        let a = scope(5);
        let b = scope(6);
        let start = Instant::now();
        tracker.begin(a.clone(), 42, 100, start);
        tracker.pong(&b, 42, 100, start + Duration::from_millis(1));
        tracker.pong(&a, 42, 99, start + Duration::from_millis(1));
        tracker.pong(&a, 42, 100, start + Duration::from_millis(31));
        tracker.pong(&a, 42, 100, start + Duration::from_millis(99));
        tracker.begin(a.clone(), 43, 102, start + Duration::from_millis(100));
        tracker.begin(a.clone(), 44, 104, start + Duration::from_millis(150));
        tracker.failed(&a, 44);
        let summary = tracker.summary(&a, start + Duration::from_secs(2)).unwrap();
        assert_eq!(
            (
                summary.sent,
                summary.received,
                summary.expired,
                summary.send_failed,
                summary.pending
            ),
            (3, 1, 1, 1, 0)
        );
        assert_eq!(summary.rtt_p95_ms, Some(31.0));
        let json = serde_json::to_string(&summary).unwrap();
        assert!(!json.contains("private"));
        assert!(tracker
            .summary(&b, start + Duration::from_secs(2))
            .is_none());
        assert_eq!(
            tracker
                .summary(&a, start + Duration::from_secs(16))
                .unwrap()
                .sample_count,
            0
        );
        tracker.begin(b.clone(), 45, 106, start + Duration::from_secs(17));
        assert_eq!(
            tracker
                .summary(&b, start + Duration::from_secs(17))
                .unwrap()
                .sent,
            1
        );
    }
}
