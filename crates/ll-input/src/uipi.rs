//! 5-second throttled Windows UIPI / elevated foreground window notifier.
//!
//! Per docs/06-Detailed-Design.md § 7.2 Invariant 6:
//! When Windows `SendInput` returns `0` because the foreground window runs elevated
//! (Admin / UAC desktop), the host MUST emit an honest `LL_E_CTRL_ELEVATED_WINDOW`
//! notification at most once every 5,000 ms rather than silently dropping input or
//! spamming toasts at 120 Hz.

use std::sync::Mutex;
use std::time::Instant;

use ll_proto::{ErrorCode, LlError};

/// Minimum interval between consecutive `LL_E_CTRL_ELEVATED_WINDOW` notifications.
pub const UIPI_THROTTLE_MS: u64 = 5_000;

/// Thread-safe, 5-second throttled UIPI / elevated-window detector.
#[derive(Debug)]
pub struct ElevatedWindowNotifier {
    throttle_ms: u64,
    last_emitted_ms: Mutex<Option<u64>>,
    started_at: Instant,
}

impl Default for ElevatedWindowNotifier {
    fn default() -> Self {
        Self::new()
    }
}

impl ElevatedWindowNotifier {
    pub fn new() -> Self {
        Self::with_throttle_ms(UIPI_THROTTLE_MS)
    }

    pub fn with_throttle_ms(throttle_ms: u64) -> Self {
        Self {
            throttle_ms,
            last_emitted_ms: Mutex::new(None),
            started_at: Instant::now(),
        }
    }

    /// Evaluates whether a UIPI block at monotonic timestamp `now_ms` should emit
    /// `LL_E_CTRL_ELEVATED_WINDOW` (`Some(LlError)`) or be suppressed by the 5s throttle (`None`).
    pub fn try_notify_at(&self, now_ms: u64) -> Option<LlError> {
        let mut guard = self
            .last_emitted_ms
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let should_emit = match *guard {
            None => true,
            Some(prev) => now_ms.saturating_sub(prev) >= self.throttle_ms,
        };
        if should_emit {
            *guard = Some(now_ms);
            Some(LlError::new(ErrorCode::CtrlElevatedWindow))
        } else {
            None
        }
    }

    /// Evaluates using the notifier's internal monotonic clock.
    pub fn try_notify(&self) -> Option<LlError> {
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        self.try_notify_at(now_ms)
    }

    /// Clears throttle state (e.g. when starting a fresh remote control epoch).
    pub fn reset(&self) {
        let mut guard = self
            .last_emitted_ms
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    pub fn throttle_ms(&self) -> u64 {
        self.throttle_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elevated_window_notifier_enforces_strict_5s_throttle() {
        let notifier = ElevatedWindowNotifier::new();
        assert_eq!(notifier.throttle_ms(), 5_000);

        // First blocked SendInput emits LL_E_CTRL_ELEVATED_WINDOW immediately
        let first = notifier.try_notify_at(10_000).expect("first emit");
        assert_eq!(first.code, ErrorCode::CtrlElevatedWindow);

        // Rapid bursts inside the 5,000 ms window are throttled
        assert!(notifier.try_notify_at(10_001).is_none());
        assert!(notifier.try_notify_at(12_500).is_none());
        assert!(notifier.try_notify_at(14_999).is_none());

        // Exactly at +5,000 ms emits again
        let second = notifier.try_notify_at(15_000).expect("second emit at +5s");
        assert_eq!(second.code, ErrorCode::CtrlElevatedWindow);

        // Next window suppressed again
        assert!(notifier.try_notify_at(19_999).is_none());

        // Reset allows immediate re-notification on a new session
        notifier.reset();
        let after_reset = notifier.try_notify_at(19_999).expect("emit after reset");
        assert_eq!(after_reset.code, ErrorCode::CtrlElevatedWindow);
    }
}
