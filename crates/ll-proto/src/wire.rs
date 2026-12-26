use serde::{Deserialize, Serialize};

use crate::types::{ControlEpoch, QualityPresetId, ShareEpoch, StateEpoch};

/// 24-byte Little-Endian compressed video frame header pushed over Tauri binary Channel.
pub const VIDEO_FRAME_MAGIC: u16 = 0x4C4C; // "LL"
pub const VIDEO_FRAME_HEADER_LEN: usize = 24;

pub const VIDEO_CODEC_H264_ANNEXB: u8 = 1;
pub const VIDEO_CODEC_HEVC_ANNEXB: u8 = 2;

pub const VIDEO_FLAG_KEYFRAME: u8 = 1 << 0;
pub const VIDEO_FLAG_CONFIG_RESET: u8 = 1 << 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFramePacket {
    pub codec: u8,
    pub flags: u8,
    pub share_epoch: ShareEpoch,
    pub width: u16,
    pub height: u16,
    pub timestamp_us: u64,
    pub payload: Vec<u8>,
}

impl VideoFramePacket {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(VIDEO_FRAME_HEADER_LEN + self.payload.len());
        out.extend_from_slice(&VIDEO_FRAME_MAGIC.to_le_bytes());
        out.push(self.codec);
        out.push(self.flags);
        out.extend_from_slice(&self.share_epoch.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.timestamp_us.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < VIDEO_FRAME_HEADER_LEN {
            return None;
        }
        let magic = u16::from_le_bytes([bytes[0], bytes[1]]);
        if magic != VIDEO_FRAME_MAGIC {
            return None;
        }
        let codec = bytes[2];
        let flags = bytes[3];
        let share_epoch = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let width = u16::from_le_bytes([bytes[8], bytes[9]]);
        let height = u16::from_le_bytes([bytes[10], bytes[11]]);
        let timestamp_us = u64::from_le_bytes([
            bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18], bytes[19],
        ]);
        let payload_len = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]) as usize;
        if bytes.len() != VIDEO_FRAME_HEADER_LEN + payload_len {
            return None;
        }
        Some(Self {
            codec,
            flags,
            share_epoch,
            width,
            height,
            timestamp_us,
            payload: bytes[VIDEO_FRAME_HEADER_LEN..].to_vec(),
        })
    }
}

/// Binary framing for unreliable `ctrl-realtime` SCTP DataChannel (10-byte LE header).
pub const CTRL_RT_HEADER_LEN: usize = 10;
pub const CTRL_RT_ABS_MOVE: u8 = 0x01;
pub const CTRL_RT_REL_DELTA: u8 = 0x02;
pub const CTRL_RT_PING: u8 = 0x03;
pub const CTRL_RT_PONG: u8 = 0x04;
pub const CTRL_RT_GAMEPAD: u8 = 0x05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlRealtimePayload {
    AbsMove {
        x_u16: u16,
        y_u16: u16,
    },
    RelDelta {
        dx: i16,
        dy: i16,
    },
    Ping {
        sent_ts_ms: u32,
    },
    Pong {
        sent_ts_ms: u32,
    },
    Gamepad {
        slot: u8,
        buttons: u16,
        lx: i16,
        ly: i16,
        rx: i16,
        ry: i16,
        lt: u8,
        rt: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CtrlRealtimePacket {
    pub flags: u8,
    pub control_epoch: ControlEpoch,
    pub seq: u32,
    pub payload: CtrlRealtimePayload,
}

impl CtrlRealtimePacket {
    pub fn msg_type(&self) -> u8 {
        match self.payload {
            CtrlRealtimePayload::AbsMove { .. } => CTRL_RT_ABS_MOVE,
            CtrlRealtimePayload::RelDelta { .. } => CTRL_RT_REL_DELTA,
            CtrlRealtimePayload::Ping { .. } => CTRL_RT_PING,
            CtrlRealtimePayload::Pong { .. } => CTRL_RT_PONG,
            CtrlRealtimePayload::Gamepad { .. } => CTRL_RT_GAMEPAD,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(21);
        out.push(self.msg_type());
        out.push(self.flags);
        out.extend_from_slice(&self.control_epoch.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        match self.payload {
            CtrlRealtimePayload::AbsMove { x_u16, y_u16 } => {
                out.extend_from_slice(&x_u16.to_le_bytes());
                out.extend_from_slice(&y_u16.to_le_bytes());
            }
            CtrlRealtimePayload::RelDelta { dx, dy } => {
                out.extend_from_slice(&dx.to_le_bytes());
                out.extend_from_slice(&dy.to_le_bytes());
            }
            CtrlRealtimePayload::Ping { sent_ts_ms } | CtrlRealtimePayload::Pong { sent_ts_ms } => {
                out.extend_from_slice(&sent_ts_ms.to_le_bytes());
            }
            CtrlRealtimePayload::Gamepad {
                slot,
                buttons,
                lx,
                ly,
                rx,
                ry,
                lt,
                rt,
            } => {
                out.push(slot);
                out.extend_from_slice(&buttons.to_le_bytes());
                out.extend_from_slice(&lx.to_le_bytes());
                out.extend_from_slice(&ly.to_le_bytes());
                out.extend_from_slice(&rx.to_le_bytes());
                out.extend_from_slice(&ry.to_le_bytes());
                out.push(lt);
                out.push(rt);
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < CTRL_RT_HEADER_LEN {
            return None;
        }
        let msg_type = bytes[0];
        let flags = bytes[1];
        let control_epoch = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
        let seq = u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
        let body = &bytes[CTRL_RT_HEADER_LEN..];

        let payload = match msg_type {
            CTRL_RT_ABS_MOVE if body.len() == 4 => CtrlRealtimePayload::AbsMove {
                x_u16: u16::from_le_bytes([body[0], body[1]]),
                y_u16: u16::from_le_bytes([body[2], body[3]]),
            },
            CTRL_RT_REL_DELTA if body.len() == 4 => CtrlRealtimePayload::RelDelta {
                dx: i16::from_le_bytes([body[0], body[1]]),
                dy: i16::from_le_bytes([body[2], body[3]]),
            },
            CTRL_RT_PING if body.len() == 4 => CtrlRealtimePayload::Ping {
                sent_ts_ms: u32::from_le_bytes([body[0], body[1], body[2], body[3]]),
            },
            CTRL_RT_PONG if body.len() == 4 => CtrlRealtimePayload::Pong {
                sent_ts_ms: u32::from_le_bytes([body[0], body[1], body[2], body[3]]),
            },
            CTRL_RT_GAMEPAD if body.len() == 13 => CtrlRealtimePayload::Gamepad {
                slot: body[0],
                buttons: u16::from_le_bytes([body[1], body[2]]),
                lx: i16::from_le_bytes([body[3], body[4]]),
                ly: i16::from_le_bytes([body[5], body[6]]),
                rx: i16::from_le_bytes([body[7], body[8]]),
                ry: i16::from_le_bytes([body[9], body[10]]),
                lt: body[11],
                rt: body[12],
            },
            _ => return None,
        };

        Some(Self {
            flags,
            control_epoch,
            seq,
            payload,
        })
    }
}

/// Binary chat image chunk framing: `[0x49 ('I')] [msgId_16B BE] [chunkIdx u16 LE] [bytes...]`.
pub const CHAT_IMG_CHUNK_MAGIC: u8 = b'I';
pub const CHAT_IMG_CHUNK_HEADER_LEN: usize = 19;
pub const CHAT_IMG_MAX_CHUNK_PAYLOAD: usize = 16 * 1024;

pub fn encode_chat_img_chunk(msg_id_bytes: &[u8; 16], chunk_idx: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(CHAT_IMG_CHUNK_HEADER_LEN + payload.len());
    out.push(CHAT_IMG_CHUNK_MAGIC);
    out.extend_from_slice(msg_id_bytes);
    out.extend_from_slice(&chunk_idx.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode_chat_img_chunk(bytes: &[u8]) -> Option<([u8; 16], u16, &[u8])> {
    if bytes.len() < CHAT_IMG_CHUNK_HEADER_LEN || bytes[0] != CHAT_IMG_CHUNK_MAGIC {
        return None;
    }
    let mut msg_id = [0u8; 16];
    msg_id.copy_from_slice(&bytes[1..17]);
    let chunk_idx = u16::from_le_bytes([bytes[17], bytes[18]]);
    Some((msg_id, chunk_idx, &bytes[19..]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum CtrlReliableMsg {
    Key {
        #[serde(rename = "controlEpoch")]
        control_epoch: ControlEpoch,
        seq: u32,
        down: bool,
        code: String,
        repeat: bool,
        #[serde(rename = "smartCrossOsMap")]
        smart_cross_os_map: bool,
    },
    MouseBtn {
        #[serde(rename = "controlEpoch")]
        control_epoch: ControlEpoch,
        seq: u32,
        down: bool,
        button: MouseButton,
        #[serde(rename = "xNorm")]
        x_norm: f64,
        #[serde(rename = "yNorm")]
        y_norm: f64,
    },
    Wheel {
        #[serde(rename = "controlEpoch")]
        control_epoch: ControlEpoch,
        seq: u32,
        dx: f64,
        dy: f64,
        #[serde(rename = "xNorm")]
        x_norm: f64,
        #[serde(rename = "yNorm")]
        y_norm: f64,
    },
    ImeCommit {
        #[serde(rename = "controlEpoch")]
        control_epoch: ControlEpoch,
        seq: u32,
        text: String,
    },
    FocusState {
        #[serde(rename = "controlEpoch")]
        control_epoch: ControlEpoch,
        focused: bool,
        #[serde(rename = "relativeMouse")]
        relative_mouse: bool,
    },
    /// Explicit focused-input lease. Old clients cannot acknowledge this request,
    /// so the new controller remains safely in standby instead of sending input.
    FocusRequest {
        #[serde(rename = "controlEpoch")]
        control_epoch: ControlEpoch,
        #[serde(rename = "focusGeneration")]
        focus_generation: u64,
        seq: u32,
        focused: bool,
        #[serde(rename = "relativeMouse")]
        relative_mouse: bool,
    },
    FocusAck {
        #[serde(rename = "controlEpoch")]
        control_epoch: ControlEpoch,
        #[serde(rename = "focusGeneration")]
        focus_generation: u64,
        focused: bool,
    },
    ViewerQualityPref {
        #[serde(rename = "shareEpoch")]
        share_epoch: ShareEpoch,
        #[serde(rename = "maxPresetId")]
        max_preset_id: QualityPresetId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsEnvelope<T = serde_json::Value> {
    pub v: u8,
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_epoch: Option<StateEpoch>,
    pub payload: T,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DisplayBounds, DisplayCoordSpace, WindowBoundsSetting};

    #[test]
    fn video_frame_packet_roundtrip() {
        let pkt = VideoFramePacket {
            codec: VIDEO_CODEC_H264_ANNEXB,
            flags: VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_CONFIG_RESET,
            share_epoch: 42,
            width: 3840,
            height: 2160,
            timestamp_us: 123_456_789,
            payload: vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x33],
        };
        let encoded = pkt.encode();
        assert_eq!(encoded.len(), 24 + 8);
        assert_eq!(VideoFramePacket::decode(&encoded), Some(pkt));
    }

    #[test]
    fn ctrl_realtime_packet_roundtrip_all_variants() {
        let cases = vec![
            (
                14usize,
                CtrlRealtimePacket {
                    flags: 0,
                    control_epoch: 7,
                    seq: 101,
                    payload: CtrlRealtimePayload::AbsMove {
                        x_u16: 32768,
                        y_u16: 65535,
                    },
                },
            ),
            (
                14usize,
                CtrlRealtimePacket {
                    flags: 1,
                    control_epoch: 7,
                    seq: 102,
                    payload: CtrlRealtimePayload::RelDelta { dx: -45, dy: 120 },
                },
            ),
            (
                14usize,
                CtrlRealtimePacket {
                    flags: 0,
                    control_epoch: 7,
                    seq: 5,
                    payload: CtrlRealtimePayload::Ping { sent_ts_ms: 99999 },
                },
            ),
            (
                23usize,
                CtrlRealtimePacket {
                    flags: 0,
                    control_epoch: 7,
                    seq: 9,
                    payload: CtrlRealtimePayload::Gamepad {
                        slot: 1,
                        buttons: 0x1005,
                        lx: -12000,
                        ly: 32767,
                        rx: 0,
                        ry: -32768,
                        lt: 128,
                        rt: 255,
                    },
                },
            ),
        ];

        for (expected_len, pkt) in cases {
            let enc = pkt.encode();
            assert_eq!(enc.len(), expected_len);
            assert_eq!(CtrlRealtimePacket::decode(&enc), Some(pkt));
        }
    }

    #[test]
    fn chat_img_chunk_roundtrip() {
        let id = [0xAB; 16];
        let enc = encode_chat_img_chunk(&id, 3, b"hello-img");
        let (dec_id, idx, body) = decode_chat_img_chunk(&enc).expect("decode");
        assert_eq!(dec_id, id);
        assert_eq!(idx, 3);
        assert_eq!(body, b"hello-img");
    }

    #[test]
    fn display_bounds_negative_coords_and_virtualdesk() {
        let left_monitor = DisplayBounds {
            x: -2560,
            y: 0,
            width: 2560,
            height: 1440,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        };
        let virtual_desk = DisplayBounds {
            x: -2560,
            y: 0,
            width: 2560 + 3840,
            height: 2160,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        };
        // Even out-of-range normalized inputs clamp strictly inside left monitor
        assert_eq!(left_monitor.map_normalized(-0.5, 1.5), (-2560, 1439));
        assert_eq!(left_monitor.map_normalized(1.5, 0.0), (-1, 0));

        let (abs_x, abs_y) = DisplayBounds::to_win_virtualdesk_abs(-2560, 0, virtual_desk);
        assert_eq!((abs_x, abs_y), (0, 0));
    }

    #[test]
    fn window_bounds_clamp_formula() {
        assert_eq!(
            WindowBoundsSetting::clamp_to_work_area(1280, 800, 3840, 2160),
            (1280, 800)
        );
        assert_eq!(
            WindowBoundsSetting::clamp_to_work_area(3000, 1800, 1920, 1040),
            (1920, 1040)
        );
        assert_eq!(
            WindowBoundsSetting::clamp_to_work_area(600, 400, 1920, 1040),
            (960, 640)
        );
    }
}
