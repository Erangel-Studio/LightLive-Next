//! 4-slot virtual gamepad allocator, scope policy, and per-slot monotonic sequence filtering.
//!
//! Enforces V3-01 acceptance criteria:
//! - Up to 4 independent slots (`0..=3`) across room members without cross-slot interference.
//! - Gamepad-only scope (`SCOPE_GAMEPAD` without `SCOPE_KM`) explicitly permits window-only
//!   sharing (exempt from full-monitor restriction) and never grabs/blocks host keyboard/mouse.
//! - Per-slot `peer_id`, `control_epoch`, `last_seq`, and `last_activity_ms` tracking with
//!   strict monotonic `seq` filtering.

use ll_proto::{
    ControlEpoch, ControlScopeMask, ErrorCode, GamepadSlotAssignment, LlError, PeerId,
    ShareSourceKind, SCOPE_GAMEPAD, SCOPE_KM, SCOPE_NONE,
};

use super::types::{GamepadStateFrame, GAMEPAD_MAX_SLOTS};

/// Returns `true` when the granted scope includes gamepad assistance without keyboard/mouse control.
pub const fn is_gamepad_only_scope(scope: ControlScopeMask) -> bool {
    (scope & SCOPE_GAMEPAD) != 0 && (scope & SCOPE_KM) == 0
}

/// Returns `true` when the granted scope takes over host keyboard/mouse input.
///
/// Gamepad-only sessions return `false` so the host keeps full local keyboard & mouse freedom.
pub const fn grabs_host_keyboard_mouse(scope: ControlScopeMask) -> bool {
    (scope & SCOPE_KM) != 0
}

/// Validates whether `source_kind` is permitted under `scope`.
///
/// - `SCOPE_GAMEPAD` without `SCOPE_KM` explicitly allows **window-only sharing** as well as
///   full-display sharing (V3-01).
/// - Any scope including `SCOPE_KM` requires a full display and rejects `ShareSourceKind::Window`
///   with `LL_E_CTRL_WINDOW_ONLY_DENY`.
pub fn validate_gamepad_scope_for_source(
    scope: ControlScopeMask,
    source_kind: ShareSourceKind,
) -> Result<(), LlError> {
    if scope == SCOPE_NONE {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "control scope is empty",
        ));
    }

    if (scope & SCOPE_KM) != 0 && source_kind == ShareSourceKind::Window {
        return Err(LlError::new(ErrorCode::CtrlWindowOnlyDeny));
    }

    Ok(())
}

/// Immutable snapshot of one occupied virtual gamepad slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GamepadSlotState {
    pub slot: u8,
    pub peer_id: PeerId,
    pub control_epoch: ControlEpoch,
    pub last_seq: Option<u32>,
    pub last_activity_ms: u64,
    pub last_frame: GamepadStateFrame,
}

/// Outcome of validating and accepting a remote gamepad frame against [`GamepadSlotManager`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GamepadFrameDecision {
    Accepted(GamepadStateFrame),
    DroppedInvalidSlot,
    DroppedScopeDenied,
    DroppedStaleEpoch,
    DroppedSlotUnowned,
    DroppedOutOfOrder { last_seq: u32, received_seq: u32 },
}

#[derive(Debug, Clone)]
struct SlotEntry {
    peer_id: PeerId,
    control_epoch: ControlEpoch,
    last_seq: Option<u32>,
    last_activity_ms: u64,
    last_frame: GamepadStateFrame,
}

/// Manages 4 independent virtual gamepad slots (`0..=3`) for a room control session.
#[derive(Debug, Clone)]
pub struct GamepadSlotManager {
    slots: [Option<SlotEntry>; GAMEPAD_MAX_SLOTS],
    control_epoch: ControlEpoch,
    granted_scope: ControlScopeMask,
}

impl Default for GamepadSlotManager {
    fn default() -> Self {
        Self::new()
    }
}

impl GamepadSlotManager {
    /// Creates an empty 4-slot manager with default gamepad-only scope and epoch `1`.
    pub fn new() -> Self {
        Self::with_session(1, SCOPE_GAMEPAD)
    }

    /// Creates an empty 4-slot manager bound to a specific `control_epoch` and `granted_scope`.
    pub fn with_session(control_epoch: ControlEpoch, granted_scope: ControlScopeMask) -> Self {
        Self {
            slots: [None, None, None, None],
            control_epoch,
            granted_scope,
        }
    }

    /// Updates the active session's epoch and scope after verifying share-source compatibility.
    ///
    /// Changing `control_epoch` clears stale slots from the prior epoch and returns the
    /// slot indices that were released so the caller can unplug them cleanly.
    pub fn configure_session(
        &mut self,
        control_epoch: ControlEpoch,
        granted_scope: ControlScopeMask,
        source_kind: ShareSourceKind,
    ) -> Result<Vec<u8>, LlError> {
        validate_gamepad_scope_for_source(granted_scope, source_kind)?;
        let released =
            if control_epoch != self.control_epoch || (granted_scope & SCOPE_GAMEPAD) == 0 {
                self.release_all()
            } else {
                Vec::new()
            };
        self.control_epoch = control_epoch;
        self.granted_scope = granted_scope;
        Ok(released)
    }

    pub const fn control_epoch(&self) -> ControlEpoch {
        self.control_epoch
    }

    pub const fn granted_scope(&self) -> ControlScopeMask {
        self.granted_scope
    }

    /// Returns `false` for gamepad-only sessions so host keyboard/mouse is never grabbed.
    pub const fn grabs_host_keyboard_mouse(&self) -> bool {
        grabs_host_keyboard_mouse(self.granted_scope)
    }

    /// Assigns a virtual gamepad slot (`0..=3`) to `peer_id`.
    ///
    /// - If `preferred_slot` is `Some(slot)`: validates range `0..=3`, returns `Ok(slot)`
    ///   idempotently if already owned by `peer_id`, or errors if owned by another peer.
    /// - If `preferred_slot` is `None`: allocates the lowest free slot (`0..=3`).
    pub fn assign_slot(
        &mut self,
        peer_id: impl Into<PeerId>,
        preferred_slot: Option<u8>,
    ) -> Result<u8, LlError> {
        self.assign_slot_at(peer_id, preferred_slot, 0)
    }

    /// Same as [`Self::assign_slot`], recording an initial `now_ms` activity timestamp.
    pub fn assign_slot_at(
        &mut self,
        peer_id: impl Into<PeerId>,
        preferred_slot: Option<u8>,
        now_ms: u64,
    ) -> Result<u8, LlError> {
        if (self.granted_scope & SCOPE_GAMEPAD) == 0 {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "gamepad scope is not granted for this session",
            ));
        }

        let peer_id = peer_id.into();
        if peer_id.trim().is_empty() {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "peer_id cannot be empty",
            ));
        }

        let target_slot = match preferred_slot {
            Some(slot) => {
                if !GamepadStateFrame::is_valid_slot(slot) {
                    return Err(LlError::with_detail(
                        ErrorCode::InvalidState,
                        format!("preferred gamepad slot {} out of range 0..=3", slot),
                    ));
                }
                if let Some(existing) = &self.slots[slot as usize] {
                    if existing.peer_id == peer_id {
                        return Ok(slot);
                    }
                    return Err(LlError::with_detail(
                        ErrorCode::InvalidState,
                        format!("gamepad slot {} is already occupied", slot),
                    ));
                }
                slot
            }
            None => {
                let Some(idx) = self.slots.iter().position(Option::is_none) else {
                    return Err(LlError::with_detail(
                        ErrorCode::InvalidState,
                        "all 4 virtual gamepad slots are currently occupied",
                    ));
                };
                idx as u8
            }
        };

        self.slots[target_slot as usize] = Some(SlotEntry {
            peer_id,
            control_epoch: self.control_epoch,
            last_seq: None,
            last_activity_ms: now_ms,
            last_frame: GamepadStateFrame::neutral(target_slot, 0),
        });

        Ok(target_slot)
    }

    /// Validates an incoming frame for slot ownership, control epoch, scope, and per-slot
    /// monotonic sequence order, updating `last_seq` and `last_activity_ms` on acceptance.
    pub fn accept_frame(
        &mut self,
        peer_id: &str,
        control_epoch: ControlEpoch,
        frame: GamepadStateFrame,
        now_ms: u64,
    ) -> GamepadFrameDecision {
        if !GamepadStateFrame::is_valid_slot(frame.slot) {
            return GamepadFrameDecision::DroppedInvalidSlot;
        }
        if (self.granted_scope & SCOPE_GAMEPAD) == 0 {
            return GamepadFrameDecision::DroppedScopeDenied;
        }
        if control_epoch != self.control_epoch {
            return GamepadFrameDecision::DroppedStaleEpoch;
        }

        let Some(entry) = self.slots[frame.slot as usize].as_mut() else {
            return GamepadFrameDecision::DroppedSlotUnowned;
        };

        if entry.peer_id != peer_id || entry.control_epoch != control_epoch {
            return GamepadFrameDecision::DroppedSlotUnowned;
        }

        if let Some(last_seq) = entry.last_seq {
            if frame.seq <= last_seq {
                return GamepadFrameDecision::DroppedOutOfOrder {
                    last_seq,
                    received_seq: frame.seq,
                };
            }
        }

        entry.last_seq = Some(frame.seq);
        entry.last_activity_ms = now_ms;
        entry.last_frame = frame;
        GamepadFrameDecision::Accepted(frame)
    }

    /// Releases a single slot by index, returning its previous state if occupied.
    pub fn release_slot(&mut self, slot: u8) -> Option<GamepadSlotState> {
        if !GamepadStateFrame::is_valid_slot(slot) {
            return None;
        }
        self.slots[slot as usize]
            .take()
            .map(|entry| GamepadSlotState {
                slot,
                peer_id: entry.peer_id,
                control_epoch: entry.control_epoch,
                last_seq: entry.last_seq,
                last_activity_ms: entry.last_activity_ms,
                last_frame: entry.last_frame,
            })
    }

    /// Releases every slot owned by `peer_id` and returns the freed slot indices in order.
    pub fn release_peer_slots(&mut self, peer_id: &str) -> Vec<u8> {
        let mut released = Vec::new();
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            let owned = slot
                .as_ref()
                .map(|entry| entry.peer_id == peer_id)
                .unwrap_or(false);
            if owned {
                *slot = None;
                released.push(idx as u8);
            }
        }
        released
    }

    /// Releases all occupied slots and returns their indices in ascending order.
    pub fn release_all(&mut self) -> Vec<u8> {
        let mut released = Vec::new();
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.take().is_some() {
                released.push(idx as u8);
            }
        }
        released
    }

    /// Returns the owner `peer_id` for `slot`, if occupied.
    pub fn slot_owner(&self, slot: u8) -> Option<&str> {
        if !GamepadStateFrame::is_valid_slot(slot) {
            return None;
        }
        self.slots[slot as usize]
            .as_ref()
            .map(|entry| entry.peer_id.as_str())
    }

    /// Returns the number of currently occupied virtual gamepad slots.
    pub fn occupied_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// Returns a sorted snapshot of all occupied slots with their metadata.
    pub fn snapshot(&self) -> Vec<GamepadSlotState> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                entry.as_ref().map(|e| GamepadSlotState {
                    slot: idx as u8,
                    peer_id: e.peer_id.clone(),
                    control_epoch: e.control_epoch,
                    last_seq: e.last_seq,
                    last_activity_ms: e.last_activity_ms,
                    last_frame: e.last_frame,
                })
            })
            .collect()
    }

    /// Converts current slot ownership into `ll_proto::GamepadSlotAssignment` records.
    pub fn slot_assignments(&self) -> Vec<GamepadSlotAssignment> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                entry.as_ref().map(|e| GamepadSlotAssignment {
                    slot: idx as u8,
                    peer_id: e.peer_id.clone(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamepad::types::buttons;

    #[test]
    fn gamepad_only_scope_allows_window_sharing_and_never_grabs_host_km() {
        assert!(is_gamepad_only_scope(SCOPE_GAMEPAD));
        assert!(!grabs_host_keyboard_mouse(SCOPE_GAMEPAD));
        assert!(validate_gamepad_scope_for_source(SCOPE_GAMEPAD, ShareSourceKind::Window).is_ok());
        assert!(validate_gamepad_scope_for_source(SCOPE_GAMEPAD, ShareSourceKind::Display).is_ok());

        // KM or KM+Gamepad still enforces full-monitor restriction.
        assert!(grabs_host_keyboard_mouse(SCOPE_KM));
        assert!(grabs_host_keyboard_mouse(SCOPE_KM | SCOPE_GAMEPAD));
        let err =
            validate_gamepad_scope_for_source(SCOPE_KM | SCOPE_GAMEPAD, ShareSourceKind::Window)
                .unwrap_err();
        assert_eq!(err.code, ErrorCode::CtrlWindowOnlyDeny);
    }

    #[test]
    fn four_slots_allocate_independently_without_cross_slot_interference() {
        let mut mgr = GamepadSlotManager::new();
        mgr.configure_session(5, SCOPE_GAMEPAD, ShareSourceKind::Window)
            .expect("gamepad-only window sharing allowed");
        assert!(!mgr.grabs_host_keyboard_mouse());

        let s0 = mgr.assign_slot_at("peer-a", None, 100).unwrap();
        let s1 = mgr.assign_slot_at("peer-b", None, 110).unwrap();
        let s2 = mgr.assign_slot_at("peer-c", Some(2), 120).unwrap();
        let s3 = mgr.assign_slot_at("peer-d", None, 130).unwrap();
        assert_eq!([s0, s1, s2, s3], [0, 1, 2, 3]);
        assert_eq!(mgr.occupied_count(), 4);

        // Fifth allocation fails cleanly.
        assert!(mgr.assign_slot("peer-e", None).is_err());
        // Cannot steal an occupied preferred slot.
        assert!(mgr.assign_slot("peer-b", Some(0)).is_err());

        // Peer A injects into slot 0, Peer B injects into slot 1; cross-slot injection is dropped.
        let frame_a = GamepadStateFrame {
            slot: 0,
            seq: 1,
            buttons: buttons::A,
            lx: 12_000,
            ..GamepadStateFrame::default()
        };
        assert_eq!(
            mgr.accept_frame("peer-a", 5, frame_a, 200),
            GamepadFrameDecision::Accepted(frame_a)
        );
        assert_eq!(
            mgr.accept_frame("peer-b", 5, frame_a, 205),
            GamepadFrameDecision::DroppedSlotUnowned
        );

        // Monotonic seq drops duplicate and older packets per slot without affecting other slots.
        assert_eq!(
            mgr.accept_frame("peer-a", 5, frame_a, 210),
            GamepadFrameDecision::DroppedOutOfOrder {
                last_seq: 1,
                received_seq: 1,
            }
        );

        let frame_b = GamepadStateFrame {
            slot: 1,
            seq: 0, // Independent slot starts with last_seq = None, so seq 0 is valid!
            buttons: buttons::B,
            rx: -15_000,
            ..GamepadStateFrame::default()
        };
        assert_eq!(
            mgr.accept_frame("peer-b", 5, frame_b, 215),
            GamepadFrameDecision::Accepted(frame_b)
        );

        // Stale control epoch is rejected.
        let frame_stale = GamepadStateFrame {
            slot: 0,
            seq: 2,
            ..frame_a
        };
        assert_eq!(
            mgr.accept_frame("peer-a", 4, frame_stale, 220),
            GamepadFrameDecision::DroppedStaleEpoch
        );

        // Releasing peer-b frees only slot 1.
        assert_eq!(mgr.release_peer_slots("peer-b"), vec![1]);
        assert_eq!(mgr.occupied_count(), 3);
        assert_eq!(mgr.slot_owner(1), None);
        assert_eq!(mgr.slot_owner(0), Some("peer-a"));

        // Release all clears remaining slots.
        assert_eq!(mgr.release_all(), vec![0, 2, 3]);
        assert_eq!(mgr.occupied_count(), 0);
    }
}
