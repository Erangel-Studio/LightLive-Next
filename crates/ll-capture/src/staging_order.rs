//! Timestamp bookkeeping for the two nonblocking WGC readback slots.
//! Keep slot age tied to its source frame, not the polling time.
// A newer frame normally replaces an immediately preceding copy. If the
// previous copy is already older than a useful interactive frame, wait for
// the newest one rather than replaying obsolete content.
const FALLBACK_MAX_AGE_US: u64 = 100_000;
#[derive(Default)]
pub(super) struct StagingOrder {
    timestamps: [Option<u64>; 2],
    write_index: usize,
    last_emitted: Option<u64>,
}

impl StagingOrder {
    pub(super) fn stage(&mut self, timestamp_us: u64) -> usize {
        let index = self.write_index;
        self.write_index = 1 - index;
        self.timestamps[index] = Some(timestamp_us);
        index
    }

    /// Most recent pending source first; a busy GPU may still leave an older
    /// slot ready. Never offer a previously emitted or superseded timestamp.
    pub(super) fn pending(&self) -> [Option<(usize, u64)>; 2] {
        let candidate = |i: usize| {
            self.timestamps[i]
                .filter(|&ts| self.last_emitted.is_none_or(|last| ts > last))
                .map(|ts| (i, ts))
        };
        let mut slots = [candidate(0), candidate(1)];
        if slots[1].map(|(_, ts)| ts) > slots[0].map(|(_, ts)| ts) {
            slots.swap(0, 1);
        }
        if let [Some((_, newest)), Some((_, older))] = slots {
            if newest.saturating_sub(older) > FALLBACK_MAX_AGE_US {
                slots[1] = None;
            }
        }
        slots
    }

    pub(super) fn emitted(&mut self, timestamp_us: u64) {
        self.last_emitted = Some(timestamp_us);
        for ts in &mut self.timestamps {
            if ts.is_some_and(|ts| ts <= timestamp_us) {
                *ts = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_slot_is_tried_before_previous_and_retains_capture_timestamp() {
        let mut order = StagingOrder::default();
        assert_eq!(order.stage(17_000), 0);
        assert_eq!(order.pending(), [Some((0, 17_000)), None]);
        assert_eq!(order.stage(33_000), 1);
        assert_eq!(order.pending(), [Some((1, 33_000)), Some((0, 17_000))]);
        order.emitted(33_000);
        assert_eq!(order.pending(), [None, None]);
    }

    #[test]
    fn older_ready_slot_can_be_read_while_newer_slot_remains_pending() {
        let mut order = StagingOrder::default();
        order.stage(10);
        order.stage(20);
        order.emitted(10);
        assert_eq!(order.pending(), [Some((1, 20)), None]);
        // A poll without a new WinRT frame can still deliver the pending copy.
        order.emitted(20);
        assert_eq!(order.pending(), [None, None]);
        order.stage(20);
        order.stage(19);
        assert_eq!(order.pending(), [None, None]);
    }

    #[test]
    fn old_pending_copy_is_not_replayed_when_new_frame_is_far_ahead() {
        let mut order = StagingOrder::default();
        order.stage(10_000);
        order.stage(210_000);
        assert_eq!(order.pending(), [Some((1, 210_000)), None]);
    }

    #[test]
    fn saturated_slots_are_overwritten_without_replaying_oldest_frame() {
        let mut order = StagingOrder::default();
        order.stage(10);
        order.stage(20);
        order.stage(30);
        assert_eq!(order.pending(), [Some((0, 30)), Some((1, 20))]);
    }
}
