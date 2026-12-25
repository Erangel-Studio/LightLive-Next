//! Canonical 4-slot Xbox 360 / XInput gamepad frame, compact 18-byte wire codec,
//! and radial deadzone filtering for LightLive-Next V3.

use ll_proto::{CtrlRealtimePayload, ErrorCode, LlError};

/// Maximum number of concurrent virtual gamepad slots (0..=3).
pub const GAMEPAD_MAX_SLOTS: usize = 4;

/// Compact wire packet discriminator byte for standalone gamepad frames over `ctrl-realtime`.
pub const GAMEPAD_WIRE_TYPE: u8 = 0x20;

/// Exact encoded byte length of a [`GamepadStateFrame`] on the wire:
/// `type(1) + slot(1) + seq(4) + buttons(2) + lx(2) + ly(2) + rx(2) + ry(2) + lt(1) + rt(1) = 18 B`.
pub const GAMEPAD_WIRE_LEN: usize = 18;

/// Default inner radial deadzone ratio (8%) to zero out micro-drift.
pub const DEFAULT_RADIAL_DEADZONE: f32 = 0.08;

/// Standard XInput / Xbox 360 controller button bitmask constants.
pub mod buttons {
    pub const DPAD_UP: u16 = 0x0001;
    pub const DPAD_DOWN: u16 = 0x0002;
    pub const DPAD_LEFT: u16 = 0x0004;
    pub const DPAD_RIGHT: u16 = 0x0008;
    pub const START: u16 = 0x0010;
    pub const BACK: u16 = 0x0020;
    pub const LEFT_THUMB: u16 = 0x0040;
    pub const RIGHT_THUMB: u16 = 0x0080;
    pub const LEFT_SHOULDER: u16 = 0x0100;
    pub const RIGHT_SHOULDER: u16 = 0x0200;
    pub const GUIDE: u16 = 0x0400;
    pub const A: u16 = 0x1000;
    pub const B: u16 = 0x2000;
    pub const X: u16 = 0x4000;
    pub const Y: u16 = 0x8000;

    /// Convenience alias for `LEFT_SHOULDER`.
    pub const LB: u16 = LEFT_SHOULDER;
    /// Convenience alias for `RIGHT_SHOULDER`.
    pub const RB: u16 = RIGHT_SHOULDER;
    /// Convenience alias for `LEFT_THUMB`.
    pub const LS: u16 = LEFT_THUMB;
    /// Convenience alias for `RIGHT_THUMB`.
    pub const RS: u16 = RIGHT_THUMB;
}

/// Canonical virtual gamepad state frame for one of the 4 virtual Xbox 360 slots (`0..=3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GamepadStateFrame {
    /// Virtual controller slot index (`0..=3`).
    pub slot: u8,
    /// Per-slot monotonically increasing sequence number.
    pub seq: u32,
    /// Standard XInput / Xbox 360 button bitmask (see [`buttons`]).
    pub buttons: u16,
    /// Left stick X axis (`-32768..=32767`).
    pub lx: i16,
    /// Left stick Y axis (`-32768..=32767`).
    pub ly: i16,
    /// Right stick X axis (`-32768..=32767`).
    pub rx: i16,
    /// Right stick Y axis (`-32768..=32767`).
    pub ry: i16,
    /// Left trigger (`0..=255`).
    pub lt: u8,
    /// Right trigger (`0..=255`).
    pub rt: u8,
}

impl GamepadStateFrame {
    /// Returns `true` when `slot` is in the valid range `0..=3`.
    pub const fn is_valid_slot(slot: u8) -> bool {
        (slot as usize) < GAMEPAD_MAX_SLOTS
    }

    /// Constructs an all-zero neutral frame (centered sticks, released triggers and buttons).
    pub const fn neutral(slot: u8, seq: u32) -> Self {
        Self {
            slot,
            seq,
            buttons: 0,
            lx: 0,
            ly: 0,
            rx: 0,
            ry: 0,
            lt: 0,
            rt: 0,
        }
    }

    /// Returns a copy of this frame with all sticks and triggers zeroed/centered,
    /// preserving the currently held buttons until the button-release deadline.
    pub const fn centered_axes(self, seq: u32) -> Self {
        Self {
            slot: self.slot,
            seq,
            buttons: self.buttons,
            lx: 0,
            ly: 0,
            rx: 0,
            ry: 0,
            lt: 0,
            rt: 0,
        }
    }

    /// Returns `true` when all buttons, sticks, and triggers are completely released/centered.
    pub const fn is_neutral(&self) -> bool {
        self.buttons == 0
            && self.lx == 0
            && self.ly == 0
            && self.rx == 0
            && self.ry == 0
            && self.lt == 0
            && self.rt == 0
    }

    /// Returns `true` if any analog stick axis or trigger is non-zero.
    pub const fn has_active_axes_or_triggers(&self) -> bool {
        self.lx != 0 || self.ly != 0 || self.rx != 0 || self.ry != 0 || self.lt != 0 || self.rt != 0
    }

    /// Applies a radial inner deadzone to both left and right thumbsticks.
    pub fn with_deadzone(self, deadzone_ratio: f32) -> Self {
        let (lx, ly) = apply_deadzone(self.lx, self.ly, deadzone_ratio);
        let (rx, ry) = apply_deadzone(self.rx, self.ry, deadzone_ratio);
        Self {
            lx,
            ly,
            rx,
            ry,
            ..self
        }
    }

    /// Converts this frame into an `ll_proto::CtrlRealtimePayload::Gamepad` payload.
    pub const fn to_ctrl_realtime_payload(self) -> CtrlRealtimePayload {
        CtrlRealtimePayload::Gamepad {
            slot: self.slot,
            buttons: self.buttons,
            lx: self.lx,
            ly: self.ly,
            rx: self.rx,
            ry: self.ry,
            lt: self.lt,
            rt: self.rt,
        }
    }

    /// Constructs a [`GamepadStateFrame`] from an `ll_proto::CtrlRealtimePayload::Gamepad`
    /// and packet sequence number.
    pub const fn from_ctrl_realtime_payload(
        seq: u32,
        payload: CtrlRealtimePayload,
    ) -> Option<Self> {
        match payload {
            CtrlRealtimePayload::Gamepad {
                slot,
                buttons,
                lx,
                ly,
                rx,
                ry,
                lt,
                rt,
            } => Some(Self {
                slot,
                seq,
                buttons,
                lx,
                ly,
                rx,
                ry,
                lt,
                rt,
            }),
            _ => None,
        }
    }
}

/// Applies a scaled inner radial deadzone to a 2D analog stick pair `(x, y)`.
///
/// - Any stick vector whose radial magnitude is at or below `deadzone_ratio` (default `0.08`,
///   i.e. 8%) is cleanly zeroed to `(0, 0)` so micro-drift never leaks to the host.
/// - Vectors beyond the deadzone are smoothly rescaled across `[0.0, 1.0]` to avoid
///   a deadzone jump at the boundary.
/// - `deadzone_ratio <= 0.0` returns `(x, y)` unchanged.
pub fn apply_deadzone(x: i16, y: i16, deadzone_ratio: f32) -> (i16, i16) {
    let dz = if deadzone_ratio.is_nan() {
        DEFAULT_RADIAL_DEADZONE
    } else {
        deadzone_ratio.clamp(0.0, 0.99)
    };

    if dz <= 0.0 {
        return (x, y);
    }

    let nx = (f32::from(x) / 32767.0).clamp(-1.0, 1.0);
    let ny = (f32::from(y) / 32767.0).clamp(-1.0, 1.0);
    let mag = (nx * nx + ny * ny).sqrt();

    if mag <= dz || mag == 0.0 {
        return (0, 0);
    }

    let clamped_mag = mag.min(1.0);
    let rescaled = ((clamped_mag - dz) / (1.0 - dz)).clamp(0.0, 1.0);
    let scale = rescaled / mag;

    let out_x = (nx * scale * 32767.0)
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
    let out_y = (ny * scale * 32767.0)
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
    (out_x, out_y)
}

/// Convenience wrapper applying [`DEFAULT_RADIAL_DEADZONE`] (8%) to a stick pair.
pub fn apply_default_deadzone(x: i16, y: i16) -> (i16, i16) {
    apply_deadzone(x, y, DEFAULT_RADIAL_DEADZONE)
}

/// Encodes a [`GamepadStateFrame`] into a stack-allocated 18-byte binary wire packet
/// (zero heap allocations) with type byte `0x20`.
pub fn encode_gamepad_frame(frame: &GamepadStateFrame) -> Result<[u8; GAMEPAD_WIRE_LEN], LlError> {
    let mut buf = [0u8; GAMEPAD_WIRE_LEN];
    encode_gamepad_frame_into(frame, &mut buf)?;
    Ok(buf)
}

/// Writes a [`GamepadStateFrame`] directly into a caller-supplied 18-byte buffer
/// with zero heap allocations.
pub fn encode_gamepad_frame_into(
    frame: &GamepadStateFrame,
    out: &mut [u8; GAMEPAD_WIRE_LEN],
) -> Result<(), LlError> {
    if !GamepadStateFrame::is_valid_slot(frame.slot) {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            format!("gamepad slot {} out of range 0..=3", frame.slot),
        ));
    }

    out[0] = GAMEPAD_WIRE_TYPE;
    out[1] = frame.slot;
    out[2..6].copy_from_slice(&frame.seq.to_le_bytes());
    out[6..8].copy_from_slice(&frame.buttons.to_le_bytes());
    out[8..10].copy_from_slice(&frame.lx.to_le_bytes());
    out[10..12].copy_from_slice(&frame.ly.to_le_bytes());
    out[12..14].copy_from_slice(&frame.rx.to_le_bytes());
    out[14..16].copy_from_slice(&frame.ry.to_le_bytes());
    out[16] = frame.lt;
    out[17] = frame.rt;
    Ok(())
}

/// Decodes a compact 18-byte binary gamepad wire packet (`type == 0x20`).
pub fn decode_gamepad_frame(bytes: &[u8]) -> Result<GamepadStateFrame, LlError> {
    if bytes.len() != GAMEPAD_WIRE_LEN {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            format!(
                "invalid gamepad wire length: expected {}, got {}",
                GAMEPAD_WIRE_LEN,
                bytes.len()
            ),
        ));
    }

    if bytes[0] != GAMEPAD_WIRE_TYPE {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            format!(
                "unexpected gamepad wire type byte: expected 0x{:02x}, got 0x{:02x}",
                GAMEPAD_WIRE_TYPE, bytes[0]
            ),
        ));
    }

    let slot = bytes[1];
    if !GamepadStateFrame::is_valid_slot(slot) {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            format!("gamepad slot {} out of range 0..=3", slot),
        ));
    }

    Ok(GamepadStateFrame {
        slot,
        seq: u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]),
        buttons: u16::from_le_bytes([bytes[6], bytes[7]]),
        lx: i16::from_le_bytes([bytes[8], bytes[9]]),
        ly: i16::from_le_bytes([bytes[10], bytes[11]]),
        rx: i16::from_le_bytes([bytes[12], bytes[13]]),
        ry: i16::from_le_bytes([bytes[14], bytes[15]]),
        lt: bytes[16],
        rt: bytes[17],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_codec_roundtrip_is_exact_18_bytes_with_type_0x20() {
        let frame = GamepadStateFrame {
            slot: 3,
            seq: 0x0102_0304,
            buttons: buttons::A | buttons::RB | buttons::GUIDE | buttons::DPAD_UP,
            lx: -16_384,
            ly: 24_576,
            rx: 32_767,
            ry: -32_768,
            lt: 128,
            rt: 255,
        };

        let encoded = encode_gamepad_frame(&frame).expect("valid frame encodes");
        assert_eq!(encoded.len(), GAMEPAD_WIRE_LEN);
        assert_eq!(encoded[0], GAMEPAD_WIRE_TYPE);
        assert_eq!(encoded[1], 3);

        let decoded = decode_gamepad_frame(&encoded).expect("valid bytes decode");
        assert_eq!(decoded, frame);
    }

    #[test]
    fn wire_codec_rejects_invalid_slot_type_or_length() {
        let bad_slot = GamepadStateFrame {
            slot: 4,
            ..GamepadStateFrame::default()
        };
        assert!(encode_gamepad_frame(&bad_slot).is_err());

        let mut encoded = encode_gamepad_frame(&GamepadStateFrame::neutral(1, 7)).unwrap();
        assert!(decode_gamepad_frame(&encoded[..17]).is_err());

        encoded[0] = 0x21;
        assert!(decode_gamepad_frame(&encoded).is_err());

        encoded[0] = GAMEPAD_WIRE_TYPE;
        encoded[1] = 4;
        assert!(decode_gamepad_frame(&encoded).is_err());
    }

    #[test]
    fn deadzone_zeros_micro_drift_and_rescales_outer_deflection() {
        // 8% of 32767 is ~2621; diagonal (1800, 1800) has mag ~2545 (< 2621) -> zeroed.
        assert_eq!(apply_default_deadzone(1800, 1800), (0, 0));
        assert_eq!(apply_deadzone(-2000, 500, 0.08), (0, 0));

        // Full deflection maps to full range.
        assert_eq!(apply_default_deadzone(32_767, 0), (32_767, 0));
        assert_eq!(apply_default_deadzone(0, -32_767), (0, -32_767));

        // Just above deadzone starts smoothly near zero instead of jumping.
        let (x_near, y_near) = apply_deadzone(3277, 0, 0.08); // ~10% deflection
        assert!(x_near > 0 && x_near < 1500, "unexpected x_near={x_near}");
        assert_eq!(y_near, 0);

        // Zero deadzone passes raw input through untouched.
        assert_eq!(apply_deadzone(123, -456, 0.0), (123, -456));
    }
}
