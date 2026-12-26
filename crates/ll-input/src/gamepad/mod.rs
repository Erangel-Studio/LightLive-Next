//! V3 4-slot virtual gamepad assistance subsystem (`ll-input::gamepad`).
//!
//! Aligns with `docs/06-Detailed-Design.md` & `docs/08-Execution-and-Acceptance.md` § 5.3
//! (V3-01 4-slot isolated gamepad-only window sharing & V3-02 anti-drift disconnect/blur watchdog).

pub mod adapter;
pub mod allocator;
pub mod types;
pub mod watchdog;

pub use adapter::{
    apply_watchdog_frames, create_platform_gamepad_injector, GamepadDriverStatus, GamepadInjector,
    MockGamepadInjector, PlatformGamepadInjector, UNSUPPORTED_HOST_OS_HINT_ZH,
    VIGEM_MISSING_HINT_ZH,
};
pub use allocator::{
    grabs_host_keyboard_mouse, is_gamepad_only_scope, validate_gamepad_scope_for_source,
    GamepadFrameDecision, GamepadSlotManager, GamepadSlotState,
};
pub use types::{
    apply_deadzone, apply_default_deadzone, buttons as gamepad_buttons, decode_gamepad_frame,
    encode_gamepad_frame, encode_gamepad_frame_into, GamepadStateFrame, DEFAULT_RADIAL_DEADZONE,
    GAMEPAD_MAX_SLOTS, GAMEPAD_WIRE_LEN, GAMEPAD_WIRE_TYPE,
};
pub use watchdog::{GamepadWatchdog, GAMEPAD_AXIS_CENTER_MS, GAMEPAD_BUTTON_RELEASE_MS};

#[cfg(test)]
mod tests {
    use ll_proto::{ShareSourceKind, SCOPE_GAMEPAD};

    use super::*;

    #[test]
    fn end_to_end_four_slot_wire_deadzone_and_watchdog_pipeline() {
        let mut manager = GamepadSlotManager::new();
        manager
            .configure_session(9, SCOPE_GAMEPAD, ShareSourceKind::Window)
            .expect("gamepad-only allows window sharing");
        assert!(!manager.grabs_host_keyboard_mouse());

        let injector = MockGamepadInjector::new();
        let mut watchdog = GamepadWatchdog::new();

        // Assign 4 independent slots and plug them into the virtual injector.
        let peers = ["peer-1", "peer-2", "peer-3", "peer-4"];
        for (expected_slot, peer) in peers.iter().enumerate() {
            let slot = manager.assign_slot_at(*peer, None, 1_000).unwrap();
            assert_eq!(slot, expected_slot as u8);
            injector.plug_in(slot).unwrap();
        }

        // Encode -> decode -> deadzone -> accept -> inject across all 4 slots.
        for (idx, peer) in peers.iter().enumerate() {
            let raw = GamepadStateFrame {
                slot: idx as u8,
                seq: 1,
                buttons: gamepad_buttons::A | (1u16 << idx),
                lx: if idx == 0 { 1_200 } else { 20_000 }, // slot 0 is micro-drift (<8%)
                ly: if idx == 0 { -900 } else { -12_000 },
                rx: 0,
                ry: 0,
                lt: 100 + (idx as u8) * 30,
                rt: 255,
            };
            let wire = encode_gamepad_frame(&raw).unwrap();
            let decoded = decode_gamepad_frame(&wire)
                .unwrap()
                .with_deadzone(DEFAULT_RADIAL_DEADZONE);

            if idx == 0 {
                assert_eq!((decoded.lx, decoded.ly), (0, 0));
            } else {
                assert_ne!(decoded.lx, 0);
            }

            match manager.accept_frame(peer, 9, decoded, 1_050) {
                GamepadFrameDecision::Accepted(accepted) => {
                    watchdog.on_frame(accepted, 1_050);
                    injector.submit_report(&accepted).unwrap();
                }
                other => panic!("expected accepted frame for {peer}, got {other:?}"),
            }
        }

        // Slot 1 physical unplug -> immediate neutral injection.
        let unplug_neutral = watchdog
            .on_controller_disconnect(1, 1_100)
            .expect("slot 1 disconnect produces neutral");
        injector.submit_report(&unplug_neutral).unwrap();
        assert!(injector.latest_frame(1).unwrap().is_neutral());

        // Remaining slots stall for 250 ms -> axes/triggers centered (slot 0 still had lt/rt).
        let centered = watchdog.tick(1_300);
        assert_eq!(centered.len(), 3);
        assert!(apply_watchdog_frames(&injector, &centered).is_empty());
        for slot in [0u8, 2, 3] {
            let latest = injector.latest_frame(slot).unwrap();
            assert!(!latest.has_active_axes_or_triggers());
            assert_ne!(latest.buttons, 0);
        }

        // At 500 ms -> all remaining buttons force-released.
        let released = watchdog.tick(1_550);
        assert_eq!(released.len(), 3);
        assert!(apply_watchdog_frames(&injector, &released).is_empty());
        for slot in [0u8, 2, 3] {
            assert!(injector.latest_frame(slot).unwrap().is_neutral());
        }
    }
}
