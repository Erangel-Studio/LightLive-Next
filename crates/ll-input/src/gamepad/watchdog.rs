//! Disconnect and focus-loss anti-drift watchdog for 4-slot virtual gamepads.
//!
//! Enforces V3-02 acceptance criteria (`docs/08-Execution-and-Acceptance.md` § 5.3):
//! - Analog sticks and triggers are zeroed/centered within **≤ 250 ms** (`GAMEPAD_AXIS_CENTER_MS`)
//!   of packet stall, disconnect, or focus loss.
//! - All digital buttons are force-released within **≤ 500 ms** (`GAMEPAD_BUTTON_RELEASE_MS`).
//! - Explicit controller unplug (`on_controller_disconnect`) and window blur (`on_window_blur`)
//!   immediately emit an exact neutral [`GamepadStateFrame`] so stuck sticks, triggers, or
//!   buttons are impossible.

use super::types::{GamepadStateFrame, GAMEPAD_MAX_SLOTS};

/// Maximum elapsed time before analog sticks and triggers are force-centered (250 ms).
pub const GAMEPAD_AXIS_CENTER_MS: u64 = 250;

/// Maximum elapsed time before all held gamepad buttons are force-released (500 ms).
pub const GAMEPAD_BUTTON_RELEASE_MS: u64 = 500;

#[derive(Debug, Clone, Copy)]
struct SlotWatchdog {
    last_frame: GamepadStateFrame,
    last_frame_ms: u64,
    axes_centered: bool,
    buttons_released: bool,
}

impl SlotWatchdog {
    fn from_frame(frame: GamepadStateFrame, now_ms: u64) -> Self {
        Self {
            last_frame: frame,
            last_frame_ms: now_ms,
            axes_centered: !frame.has_active_axes_or_triggers(),
            buttons_released: frame.buttons == 0,
        }
    }
}

/// Per-slot anti-drift watchdog guaranteeing centered axes ≤ 250 ms and released buttons ≤ 500 ms.
#[derive(Debug, Default, Clone)]
pub struct GamepadWatchdog {
    slots: [Option<SlotWatchdog>; GAMEPAD_MAX_SLOTS],
}

impl GamepadWatchdog {
    pub const fn new() -> Self {
        Self {
            slots: [None, None, None, None],
        }
    }

    /// Feeds an accepted remote gamepad frame into the watchdog for `frame.slot`.
    pub fn on_frame(&mut self, frame: GamepadStateFrame, now_ms: u64) {
        if !GamepadStateFrame::is_valid_slot(frame.slot) {
            return;
        }
        self.slots[frame.slot as usize] = Some(SlotWatchdog::from_frame(frame, now_ms));
    }

    /// Handles a physical controller disconnect for `slot` at `now_ms`.
    ///
    /// Immediately emits an exact neutral [`GamepadStateFrame`] (0 ms ≤ 250 ms / 500 ms)
    /// whenever the slot holds any non-zero axis, trigger, or button, and clears the slot.
    pub fn on_controller_disconnect(&mut self, slot: u8, now_ms: u64) -> Option<GamepadStateFrame> {
        self.force_neutral_slot(slot, now_ms, true)
    }

    /// Handles controller window focus loss (blur) for `slot` at `now_ms`.
    ///
    /// Immediately emits an exact neutral [`GamepadStateFrame`] (0 ms ≤ 250 ms / 500 ms)
    /// whenever the slot holds any non-zero axis, trigger, or button so drift cannot persist
    /// while the window is unfocused.
    pub fn on_window_blur(&mut self, slot: u8, now_ms: u64) -> Option<GamepadStateFrame> {
        self.force_neutral_slot(slot, now_ms, false)
    }

    /// Forces all active slots to neutral on global window blur or emergency stop.
    pub fn on_all_blur(&mut self, now_ms: u64) -> Vec<GamepadStateFrame> {
        let mut out = Vec::new();
        for slot in 0..GAMEPAD_MAX_SLOTS as u8 {
            if let Some(frame) = self.on_window_blur(slot, now_ms) {
                out.push(frame);
            }
        }
        out
    }

    /// Removes watchdog state for `slot` after explicit slot release/unplug.
    pub fn clear_slot(&mut self, slot: u8) {
        if GamepadStateFrame::is_valid_slot(slot) {
            self.slots[slot as usize] = None;
        }
    }

    /// Advances watchdog deadlines to `now_ms`, producing neutral / axis-centered frames
    /// for any slot that has gone silent:
    /// - At `elapsed >= 250 ms` (`GAMEPAD_AXIS_CENTER_MS`): zeros all sticks and triggers.
    /// - At `elapsed >= 500 ms` (`GAMEPAD_BUTTON_RELEASE_MS`): releases all held buttons.
    pub fn tick(&mut self, now_ms: u64) -> Vec<GamepadStateFrame> {
        let mut emitted = Vec::new();

        for entry_opt in &mut self.slots {
            let Some(entry) = entry_opt.as_mut() else {
                continue;
            };

            let elapsed = now_ms.saturating_sub(entry.last_frame_ms);

            if elapsed >= GAMEPAD_BUTTON_RELEASE_MS {
                if !entry.axes_centered || !entry.buttons_released {
                    let next_seq = entry.last_frame.seq.wrapping_add(1);
                    let neutral = GamepadStateFrame::neutral(entry.last_frame.slot, next_seq);
                    entry.last_frame = neutral;
                    entry.axes_centered = true;
                    entry.buttons_released = true;
                    emitted.push(neutral);
                }
            } else if elapsed >= GAMEPAD_AXIS_CENTER_MS && !entry.axes_centered {
                let next_seq = entry.last_frame.seq.wrapping_add(1);
                let centered = entry.last_frame.centered_axes(next_seq);
                entry.last_frame = centered;
                entry.axes_centered = true;
                entry.buttons_released = centered.buttons == 0;
                emitted.push(centered);
            }
        }

        emitted
    }

    /// Returns the last tracked frame for `slot` (including watchdog-synthesized resets).
    pub fn last_frame(&self, slot: u8) -> Option<GamepadStateFrame> {
        if !GamepadStateFrame::is_valid_slot(slot) {
            return None;
        }
        self.slots[slot as usize].map(|entry| entry.last_frame)
    }

    fn force_neutral_slot(
        &mut self,
        slot: u8,
        now_ms: u64,
        remove_slot: bool,
    ) -> Option<GamepadStateFrame> {
        if !GamepadStateFrame::is_valid_slot(slot) {
            return None;
        }

        let entry = self.slots[slot as usize]?;
        let needs_reset = !entry.last_frame.is_neutral();
        let next_seq = entry.last_frame.seq.wrapping_add(1);
        let neutral = GamepadStateFrame::neutral(slot, next_seq);

        if remove_slot {
            self.slots[slot as usize] = None;
        } else {
            self.slots[slot as usize] = Some(SlotWatchdog {
                last_frame: neutral,
                last_frame_ms: now_ms,
                axes_centered: true,
                buttons_released: true,
            });
        }

        if needs_reset {
            Some(neutral)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamepad::types::buttons;

    #[test]
    fn tick_centers_axes_at_250ms_and_releases_buttons_at_500ms() {
        let mut wd = GamepadWatchdog::new();
        let active = GamepadStateFrame {
            slot: 0,
            seq: 10,
            buttons: buttons::A | buttons::X,
            lx: 28_000,
            ly: -19_000,
            rx: -12_000,
            ry: 16_000,
            lt: 200,
            rt: 255,
        };
        wd.on_frame(active, 1_000);

        // Before 250 ms: untouched.
        assert!(wd.tick(1_249).is_empty());

        // At 250 ms: axes and triggers centered, held buttons preserved until 500 ms.
        let at_250 = wd.tick(1_250);
        assert_eq!(at_250.len(), 1);
        assert_eq!(at_250[0].slot, 0);
        assert_eq!(at_250[0].seq, 11);
        assert_eq!(at_250[0].buttons, buttons::A | buttons::X);
        assert!(!at_250[0].has_active_axes_or_triggers());

        // Between 250 ms and 499 ms: idempotent, no duplicate frames.
        assert!(wd.tick(1_499).is_empty());

        // At 500 ms: all buttons force-released.
        let at_500 = wd.tick(1_500);
        assert_eq!(at_500.len(), 1);
        assert_eq!(at_500[0], GamepadStateFrame::neutral(0, 12));

        // Subsequent ticks emit nothing.
        assert!(wd.tick(2_000).is_empty());
    }

    #[test]
    fn controller_disconnect_and_window_blur_emit_immediate_neutral_frames() {
        let mut wd = GamepadWatchdog::new();
        wd.on_frame(
            GamepadStateFrame {
                slot: 1,
                seq: 42,
                buttons: buttons::B,
                lx: 30_000,
                ly: 0,
                rx: 0,
                ry: 0,
                lt: 180,
                rt: 0,
            },
            500,
        );
        wd.on_frame(
            GamepadStateFrame {
                slot: 2,
                seq: 7,
                buttons: buttons::START,
                lx: 0,
                ly: -30_000,
                rx: 0,
                ry: 0,
                lt: 0,
                rt: 240,
            },
            510,
        );

        let disconnect_neutral = wd
            .on_controller_disconnect(1, 520)
            .expect("disconnect emits neutral frame");
        assert_eq!(disconnect_neutral, GamepadStateFrame::neutral(1, 43));
        // Second disconnect on already cleared slot is a no-op.
        assert!(wd.on_controller_disconnect(1, 530).is_none());

        let blur_neutral = wd
            .on_window_blur(2, 540)
            .expect("window blur emits neutral frame");
        assert_eq!(blur_neutral, GamepadStateFrame::neutral(2, 8));
        // Already neutral after blur, so subsequent ticks do not emit duplicates.
        assert!(wd.tick(1_500).is_empty());
    }
}
