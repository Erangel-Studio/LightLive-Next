export const VIDEO_FRAME_MAGIC = 0x4c4c;
export const VIDEO_FRAME_HEADER_LEN = 24;

export const VIDEO_CODEC_H264_ANNEXB = 1;
export const VIDEO_CODEC_HEVC_ANNEXB = 2;

export const VIDEO_FLAG_KEYFRAME = 1 << 0;
export const VIDEO_FLAG_CONFIG_RESET = 1 << 1;

export const HEVC_FALLBACK_CODEC = "hvc1.1.6.L153.B0";

export interface ParsedVideoFramePacket {
  codec: number;
  flags: number;
  isKeyframe: boolean;
  configReset: boolean;
  shareEpoch: number;
  width: number;
  height: number;
  timestampUs: number;
  payload: Uint8Array;
}

/**
 * Decodes the 24-byte Little-Endian compressed video frame packet pushed from Rust.
 * Layout:
 *   0..2   u16 magic (0x4C4C)
 *   2..3   u8  codec (1=H264 Annex-B, 2=HEVC Annex-B)
 *   3..4   u8  flags (bit0=is_keyframe, bit1=config_reset)
 *   4..8   u32 share_epoch
 *   8..10  u16 width
 *   10..12 u16 height
 *   12..20 u64 timestamp_us
 *   20..24 u32 payload_len
 *   24..   u8[] payload
 */
export function parseVideoFramePacket(data: Uint8Array): ParsedVideoFramePacket | null {
  if (data.byteLength < VIDEO_FRAME_HEADER_LEN) {
    return null;
  }
  const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
  const magic = view.getUint16(0, true);
  if (magic !== VIDEO_FRAME_MAGIC) {
    return null;
  }

  const codec = view.getUint8(2);
  const flags = view.getUint8(3);
  const shareEpoch = view.getUint32(4, true);
  const width = view.getUint16(8, true);
  const height = view.getUint16(10, true);
  const timestampBig = view.getBigUint64(12, true);
  const payloadLen = view.getUint32(20, true);

  if (width === 0 || height === 0 || payloadLen === 0 || timestampBig > BigInt(Number.MAX_SAFE_INTEGER) ||
      data.byteLength !== VIDEO_FRAME_HEADER_LEN + payloadLen) {
    return null;
  }

  return {
    codec,
    flags,
    isKeyframe: (flags & VIDEO_FLAG_KEYFRAME) !== 0,
    configReset: (flags & VIDEO_FLAG_CONFIG_RESET) !== 0,
    shareEpoch,
    width,
    height,
    timestampUs: Number(timestampBig),
    payload: data.subarray(VIDEO_FRAME_HEADER_LEN),
  };
}

/**
 * Encodes a VideoFramePacket in 24-byte LE header format (useful for unit tests and probes).
 */
export function encodeVideoFramePacket(params: {
  codec: number;
  flags: number;
  shareEpoch: number;
  width: number;
  height: number;
  timestampUs: number | bigint;
  payload: Uint8Array;
}): Uint8Array {
  const out = new Uint8Array(VIDEO_FRAME_HEADER_LEN + params.payload.byteLength);
  const view = new DataView(out.buffer);
  view.setUint16(0, VIDEO_FRAME_MAGIC, true);
  view.setUint8(2, params.codec);
  view.setUint8(3, params.flags);
  view.setUint32(4, params.shareEpoch, true);
  view.setUint16(8, params.width, true);
  view.setUint16(10, params.height, true);
  view.setBigUint64(12, BigInt(params.timestampUs), true);
  view.setUint32(20, params.payload.byteLength, true);
  out.set(params.payload, VIDEO_FRAME_HEADER_LEN);
  return out;
}

/**
 * Splits an Annex-B byte stream (3-byte `00 00 01` or 4-byte `00 00 00 01` start codes)
 * into individual NAL unit slices (excluding the start codes).
 */
export function extractAnnexBNalUnits(payload: Uint8Array): Uint8Array[] {
  const nals: Uint8Array[] = [];
  const len = payload.byteLength;
  let i = 0;

  const findStartCode = (from: number): { start: number; scLen: number } | null => {
    for (let idx = from; idx + 2 < len; idx += 1) {
      if (payload[idx] === 0x00 && payload[idx + 1] === 0x00) {
        if (payload[idx + 2] === 0x01) {
          return { start: idx, scLen: 3 };
        }
        if (idx + 3 < len && payload[idx + 2] === 0x00 && payload[idx + 3] === 0x01) {
          return { start: idx, scLen: 4 };
        }
      }
    }
    return null;
  };

  let cur = findStartCode(i);
  while (cur !== null) {
    const nalStart = cur.start + cur.scLen;
    const next = findStartCode(nalStart);
    const nalEnd = next ? next.start : len;
    if (nalEnd > nalStart) {
      nals.push(payload.subarray(nalStart, nalEnd));
    }
    cur = next;
  }

  return nals;
}

function toHex2(byte: number): string {
  return (byte & 0xff).toString(16).padStart(2, "0");
}

/**
 * Parses H.264 SPS NAL unit (NAL type 7) from an Annex-B bitstream and returns
 * the exact RFC 6381 codec string `avc1.PPCCLL` (e.g., `avc1.42c01f`, `avc1.640033`).
 */
export function parseH264CodecFromAnnexB(payload: Uint8Array): string | null {
  const nals = extractAnnexBNalUnits(payload);
  for (const nal of nals) {
    if (nal.byteLength >= 4 && (nal[0] & 0x1f) === 7) {
      const profileIdc = nal[1];
      const constraintFlags = nal[2];
      const levelIdc = nal[3];
      return `avc1.${toHex2(profileIdc)}${toHex2(constraintFlags)}${toHex2(levelIdc)}`;
    }
  }
  return null;
}

/**
 * Parses HEVC SPS NAL unit (NAL type 33) if present, or returns the safe fallback `hvc1.1.6.L153.B0`.
 */
export function parseHevcCodecFromAnnexB(payload: Uint8Array): string {
  const nals = extractAnnexBNalUnits(payload);
  for (const nal of nals) {
    const nalType = (nal[0] >> 1) & 0x3f;
    // HEVC SPS has 2-byte NAL header + 1-byte vps/sub_layer + 12-byte profile_tier_level
    if (nalType === 33 && nal.byteLength >= 15) {
      const generalByte = nal[3];
      const profileIdc = generalByte & 0x1f;
      const tierFlag = (generalByte >> 5) & 0x01;
      const levelIdc = nal[14];
      if (profileIdc > 0 && levelIdc > 0) {
        const tierChar = tierFlag === 1 ? "H" : "L";
        return `hvc1.${profileIdc}.6.${tierChar}${levelIdc}.B0`;
      }
    }
  }
  return HEVC_FALLBACK_CODEC;
}

export function resolveCodecString(codec: number, payload: Uint8Array): string | null {
  if (codec === VIDEO_CODEC_H264_ANNEXB) {
    return parseH264CodecFromAnnexB(payload);
  }
  if (codec === VIDEO_CODEC_HEVC_ANNEXB) {
    return parseHevcCodecFromAnnexB(payload);
  }
  return null;
}
