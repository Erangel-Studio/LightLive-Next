import { describe, expect, it } from "vitest";
import {
  encodeVideoFramePacket,
  extractAnnexBNalUnits,
  HEVC_FALLBACK_CODEC,
  parseH264CodecFromAnnexB,
  parseHevcCodecFromAnnexB,
  parseVideoFramePacket,
  resolveCodecString,
  VIDEO_CODEC_H264_ANNEXB,
  VIDEO_CODEC_HEVC_ANNEXB,
  VIDEO_FLAG_CONFIG_RESET,
  VIDEO_FLAG_KEYFRAME,
} from "../renderer/annexb";

describe("annexb 24-byte VideoFramePacket & SPS parser", () => {
  it("encodes and decodes a 24-byte LE VideoFramePacket accurately", () => {
    const payload = new Uint8Array([0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x33]);
    const encoded = encodeVideoFramePacket({
      codec: VIDEO_CODEC_H264_ANNEXB,
      flags: VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_CONFIG_RESET,
      shareEpoch: 42,
      width: 3840,
      height: 2160,
      timestampUs: 123_456_789,
      payload,
    });

    expect(encoded.byteLength).toBe(24 + payload.byteLength);

    const parsed = parseVideoFramePacket(encoded);
    expect(parsed).not.toBeNull();
    expect(parsed!.codec).toBe(VIDEO_CODEC_H264_ANNEXB);
    expect(parsed!.isKeyframe).toBe(true);
    expect(parsed!.configReset).toBe(true);
    expect(parsed!.shareEpoch).toBe(42);
    expect(parsed!.width).toBe(3840);
    expect(parsed!.height).toBe(2160);
    expect(parsed!.timestampUs).toBe(123_456_789);
    expect(Array.from(parsed!.payload)).toEqual(Array.from(payload));
  });

  it("rejects packets with invalid magic or truncated length", () => {
    const valid = encodeVideoFramePacket({
      codec: VIDEO_CODEC_H264_ANNEXB,
      flags: VIDEO_FLAG_KEYFRAME,
      shareEpoch: 1,
      width: 1920,
      height: 1080,
      timestampUs: 1000,
      payload: new Uint8Array([1, 2, 3, 4]),
    });

    // Wrong magic
    const badMagic = new Uint8Array(valid);
    badMagic[0] = 0x00;
    expect(parseVideoFramePacket(badMagic)).toBeNull();

    // Truncated payload
    expect(parseVideoFramePacket(valid.subarray(0, valid.byteLength - 1))).toBeNull();

    const zeroWidth = new Uint8Array(valid);
    new DataView(zeroWidth.buffer).setUint16(8, 0, true);
    expect(parseVideoFramePacket(zeroWidth)).toBeNull();
    const unsafeTimestamp = new Uint8Array(valid);
    new DataView(unsafeTimestamp.buffer).setBigUint64(12, BigInt(Number.MAX_SAFE_INTEGER) + 1n, true);
    expect(parseVideoFramePacket(unsafeTimestamp)).toBeNull();

    // Too short header
    expect(parseVideoFramePacket(new Uint8Array(10))).toBeNull();
  });

  it("parses H.264 Constrained Baseline L3.1 SPS to avc1.42c01f", () => {
    const bitstream = new Uint8Array([
      // 4-byte start code + SPS (NAL type 7 = 0x67, profile=0x42, constraints=0xc0, level=0x1f)
      0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01,
      // 3-byte start code + PPS (NAL type 8 = 0x68)
      0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
      // 4-byte start code + IDR slice (NAL type 5 = 0x65)
      0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84,
    ]);

    const nals = extractAnnexBNalUnits(bitstream);
    expect(nals).toHaveLength(3);
    expect(parseH264CodecFromAnnexB(bitstream)).toBe("avc1.42c01f");
    expect(resolveCodecString(VIDEO_CODEC_H264_ANNEXB, bitstream)).toBe("avc1.42c01f");
  });

  it("parses H.264 High L5.1 (4K60) SPS to avc1.640033", () => {
    const bitstream = new Uint8Array([
      // AUD NAL before SPS
      0x00, 0x00, 0x00, 0x01, 0x09, 0xf0,
      // 3-byte start code + SPS (0x67, 0x64, 0x00, 0x33)
      0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x33, 0xac, 0xd9,
    ]);

    expect(parseH264CodecFromAnnexB(bitstream)).toBe("avc1.640033");
    expect(resolveCodecString(VIDEO_CODEC_H264_ANNEXB, bitstream)).toBe("avc1.640033");
  });

  it("returns null for H.264 delta frames without SPS and returns HEVC fallback", () => {
    const deltaOnly = new Uint8Array([0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x24]);
    expect(parseH264CodecFromAnnexB(deltaOnly)).toBeNull();

    const shortHevc = new Uint8Array([0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c]);
    expect(parseHevcCodecFromAnnexB(shortHevc)).toBe(HEVC_FALLBACK_CODEC);
    expect(resolveCodecString(VIDEO_CODEC_HEVC_ANNEXB, shortHevc)).toBe(HEVC_FALLBACK_CODEC);
  });
});
