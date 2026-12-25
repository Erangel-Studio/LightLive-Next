import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ipcClient, normalizeVideoChannelPacket } from "../ipc/client";
import { WebCodecsCanvas } from "../renderer/WebCodecsCanvas";
import {
  encodeVideoFramePacket,
  VIDEO_CODEC_H264_ANNEXB,
  VIDEO_FLAG_CONFIG_RESET,
  VIDEO_FLAG_KEYFRAME,
} from "../renderer/annexb";

describe("WebCodecsCanvas renderer invariants", () => {
  let packetHandler: ((pkt: Uint8Array) => void) | null = null;
  let configuredArgs: VideoDecoderConfig[] = [];
  let decodedChunks: Array<{ type: string; timestamp: number }> = [];
  let mockQueueSize = 0;
  let mockErrorCb: ((err: DOMException) => void) | null = null;
  let mockOutputCb: ((frame: VideoFrame) => void) | null = null;

  const origVideoDecoder = globalThis.VideoDecoder;
  const origEncodedVideoChunk = globalThis.EncodedVideoChunk;

  beforeEach(() => {
    vi.useFakeTimers();
    packetHandler = null;
    configuredArgs = [];
    decodedChunks = [];
    mockQueueSize = 0;
    mockOutputCb = null;
    mockErrorCb = null;

    vi.spyOn(ipcClient, "attachVideoChannel").mockImplementation(async (cb) => {
      packetHandler = cb;
      return () => {
        packetHandler = null;
      };
    });
    vi.spyOn(ipcClient, "videoRequestKeyframe").mockResolvedValue(undefined);
    vi.spyOn(ipcClient, "ctrlReportDecoderStall").mockResolvedValue(undefined);
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({
      drawImage: vi.fn(),
    } as unknown as CanvasRenderingContext2D);

    class FakeEncodedVideoChunk {
      type: string;
      timestamp: number;
      data: AllowSharedBufferSource;
      constructor(init: EncodedVideoChunkInit) {
        this.type = init.type;
        this.timestamp = init.timestamp;
        this.data = init.data;
      }
    }

    class FakeVideoDecoder {
      state: DecoderState = "unconfigured";
      constructor(init: VideoDecoderInit) {
        mockOutputCb = init.output;
        mockErrorCb = init.error;
      }
      get decodeQueueSize() {
        return mockQueueSize;
      }
      configure(cfg: VideoDecoderConfig) {
        configuredArgs.push(cfg);
        this.state = "configured";
      }
      decode(chunk: EncodedVideoChunk) {
        decodedChunks.push({ type: chunk.type, timestamp: chunk.timestamp });
      }
      close() {
        this.state = "closed";
      }
    }

    // @ts-expect-error test mock
    globalThis.EncodedVideoChunk = FakeEncodedVideoChunk;
    // @ts-expect-error test mock
    globalThis.VideoDecoder = FakeVideoDecoder;
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.useRealTimers();
    globalThis.VideoDecoder = origVideoDecoder;
    globalThis.EncodedVideoChunk = origEncodedVideoChunk;
  });

  it("receives Tauri raw ArrayBuffer/view and rejects invalid IPC bodies", () => {
    const packet=encodeVideoFramePacket({
      codec:VIDEO_CODEC_H264_ANNEXB, flags:VIDEO_FLAG_KEYFRAME, shareEpoch:5, width:640, height:360, timestampUs:42,
      payload:new Uint8Array([0,0,0,1,0x65,0xff]),
    });
    expect(normalizeVideoChannelPacket(packet.buffer)).toEqual(packet);
    const container=new Uint8Array(packet.byteLength+8);
    container.set(packet,4);
    expect(normalizeVideoChannelPacket(new DataView(container.buffer,4,packet.byteLength))).toEqual(packet);
    expect(normalizeVideoChannelPacket(Array.from(packet))).toEqual(packet);
    expect(normalizeVideoChannelPacket({data:Array.from(packet)})).toBeNull();
    expect(normalizeVideoChannelPacket([256,NaN])).toBeNull();
  });

  it("configures Annex-B decoder without description, drops stale epoch & backpressured deltas, closes frames, and detects 2s stall", async () => {
    const { getByTestId } = render(<WebCodecsCanvas shareEpoch={5} isControlFocused={true} />);
    await vi.advanceTimersByTimeAsync(0);
    expect(packetHandler).not.toBeNull();
    expect(ipcClient.attachVideoChannel).toHaveBeenCalledWith(expect.any(Function),5,expect.any(Function));

    const sps4k = new Uint8Array([
      0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x33,
      0x00, 0x00, 0x00, 0x01, 0x65, 0x88,
    ]);

    // 1. Stale share_epoch (4 < 5) must be dropped
    packetHandler!(
      encodeVideoFramePacket({
        codec: VIDEO_CODEC_H264_ANNEXB,
        flags: VIDEO_FLAG_KEYFRAME,
        shareEpoch: 4,
        width: 3840,
        height: 2160,
        timestampUs: 100,
        payload: sps4k,
      }),
    );
    expect(configuredArgs).toHaveLength(0);
    // Future epochs also wait for authoritative owner/epoch state.
    packetHandler!(encodeVideoFramePacket({ codec: VIDEO_CODEC_H264_ANNEXB, flags: VIDEO_FLAG_KEYFRAME, shareEpoch: 6, width: 3840, height: 2160, timestampUs: 101, payload: sps4k }));
    expect(configuredArgs).toHaveLength(0);

    // 2. Valid keyframe (epoch 5) configures avc1.640033 with NO description
    packetHandler!(
      encodeVideoFramePacket({
        codec: VIDEO_CODEC_H264_ANNEXB,
        flags: VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_CONFIG_RESET,
        shareEpoch: 5,
        width: 3840,
        height: 2160,
        timestampUs: 200,
        payload: sps4k,
      }),
    );
    expect(configuredArgs).toHaveLength(1);
    expect(configuredArgs[0]).toEqual({
      codec: "avc1.640033",
      codedWidth: 3840,
      codedHeight: 2160,
      hardwareAcceleration: "prefer-hardware",
      optimizeForLatency: true,
    });
    expect("description" in configuredArgs[0]).toBe(false);
    expect(decodedChunks).toHaveLength(1);

    // 3. Backpressure: queueSize > 2 drops delta and requests PLI keyframe
    mockQueueSize = 3;
    packetHandler!(
      encodeVideoFramePacket({
        codec: VIDEO_CODEC_H264_ANNEXB,
        flags: 0,
        shareEpoch: 5,
        width: 3840,
        height: 2160,
        timestampUs: 300,
        payload: new Uint8Array([0x00, 0x00, 0x00, 0x01, 0x41, 0x9a]),
      }),
    );
    expect(decodedChunks).toHaveLength(1);
    expect(ipcClient.videoRequestKeyframe).toHaveBeenCalledWith(5);

    // 4. VideoFrame output ALWAYS calls frame.close() in finally
    const closeSpy = vi.fn();
    act(() => {
      mockOutputCb!({
        displayWidth: 3840,
        displayHeight: 2160,
        close: closeSpy,
      } as unknown as VideoFrame);
    });
    expect(closeSpy).toHaveBeenCalledTimes(1);
    expect(getByTestId("video-renderer").dataset.videoPackets).toBe("4");
    expect(getByTestId("video-renderer").dataset.videoStale).toBe("2");
    expect(getByTestId("video-renderer").dataset.videoSubmitted).toBe("1");
    expect(getByTestId("video-renderer").dataset.videoRendered).toBe("1");

    const requestsBeforeErrors = vi.mocked(ipcClient.videoRequestKeyframe).mock.calls.length;
    act(() => { for (let i = 0; i < 10; i++) mockErrorCb!(new DOMException("decode")); });
    expect(vi.mocked(ipcClient.videoRequestKeyframe).mock.calls.length).toBeLessThanOrEqual(requestsBeforeErrors + 1);

    // 5. After 2,000 ms without new decoded frames while focused, reports decoder stall
    await act(async () => { await vi.advanceTimersByTimeAsync(2250); });
    expect(ipcClient.ctrlReportDecoderStall).toHaveBeenCalledTimes(1);
  });
});

type DecoderState = "unconfigured" | "configured" | "closed";
