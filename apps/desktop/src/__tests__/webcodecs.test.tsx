import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ipcClient, normalizeVideoChannelPacket } from "../ipc/client";
import { WebCodecsCanvas, getVideoRendererLatencyDiagnostics } from "../renderer/WebCodecsCanvas";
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
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date", "performance"] });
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
    expect(ipcClient.attachVideoChannel).toHaveBeenCalledWith(expect.any(Function),5,expect.any(Function),expect.any(Function),expect.any(Function));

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

    // 3. Absolute queue bound drops delta and requests PLI keyframe
    const oldOutput = mockOutputCb!;
    mockQueueSize = 8;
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

    // 4. Old queued VideoFrame output is closed but never painted after reset.
    const closeSpy = vi.fn();
    act(() => {
      oldOutput({
        displayWidth: 3840,
        displayHeight: 2160,
        timestamp: 200,
        close: closeSpy,
      } as unknown as VideoFrame);
    });
    expect(closeSpy).toHaveBeenCalledTimes(1);
    // A new IDR starts a fresh decoder, not a continuation of the old GOP.
    mockQueueSize = 0;
    packetHandler!(encodeVideoFramePacket({ codec: VIDEO_CODEC_H264_ANNEXB, flags: VIDEO_FLAG_KEYFRAME, shareEpoch: 5, width: 3840, height: 2160, timestampUs: 400, payload: sps4k }));
    expect(configuredArgs).toHaveLength(2);
    act(() => {
      mockOutputCb!({ displayWidth: 3840, displayHeight: 2160, timestamp: 400, close: closeSpy } as unknown as VideoFrame);
    });
    expect(closeSpy).toHaveBeenCalledTimes(2);
    await act(async () => { await vi.advanceTimersByTimeAsync(250); });
    expect(getByTestId("video-renderer").dataset.videoPackets).toBe("5");
    expect(getByTestId("video-renderer").dataset.videoStale).toBe("2");
    expect(getByTestId("video-renderer").dataset.videoSubmitted).toBe("2");
    // Backpressure no longer resets immediately on the first dropped delta;
    // the queued output remains valid until the recovery keyframe arrives.
    expect(getByTestId("video-renderer").dataset.videoRendered).toBe("2");
    expect(getByTestId("video-renderer").dataset.videoStaleOutputs).toBe("0");
    expect(getByTestId("video-renderer").dataset.videoDecoderResets).toBe("1");
    expect(getVideoRendererLatencyDiagnostics(5)).toMatchObject({
      inputFps: 3, decodedFps: 2, renderedFps: 2,
      receivedFrames: 3, submittedFrames: 2, renderedFrames: 2,
    });
    expect(getVideoRendererLatencyDiagnostics(6)).toBeNull();

    const requestsBeforeErrors = vi.mocked(ipcClient.videoRequestKeyframe).mock.calls.length;
    act(() => { for (let i = 0; i < 10; i++) mockErrorCb!(new DOMException("decode")); });
    expect(vi.mocked(ipcClient.videoRequestKeyframe).mock.calls.length).toBeLessThanOrEqual(requestsBeforeErrors + 1);

    // 5. After 2,000 ms without new decoded frames while focused, reports decoder stall
    await act(async () => { await vi.advanceTimersByTimeAsync(2250); });
    expect(ipcClient.ctrlReportDecoderStall).toHaveBeenCalledTimes(1);
    expect(getVideoRendererLatencyDiagnostics(5)).toMatchObject({
      inputFps: 0, decodedFps: 0, renderedFps: 0,
    });
  });

  it("absorbs a short IPC burst without discarding the GOP, but resets aged queued work", async () => {
    render(<WebCodecsCanvas shareEpoch={9} />);
    await vi.advanceTimersByTimeAsync(0);
    const sendFrame = (timestampUs: number, keyframe = false) => packetHandler!(encodeVideoFramePacket({
      codec: VIDEO_CODEC_H264_ANNEXB,
      flags: keyframe ? VIDEO_FLAG_KEYFRAME : 0,
      shareEpoch: 9, width: 2560, height: 1440, timestampUs,
      payload: keyframe ? new Uint8Array([0, 0, 0, 1, 0x67, 0x64, 0, 0x33, 0, 0, 0, 1, 0x65, 0x88]) : new Uint8Array([0, 0, 0, 1, 0x41, 0x9a]),
    }));
    sendFrame(100, true);
    sendFrame(200);
    sendFrame(300);
    mockQueueSize = 3;
    sendFrame(400); // Four frames arrived in one recent IPC burst.
    expect(decodedChunks.map(c => c.timestamp)).toEqual([100, 200, 300, 400]);
    expect(configuredArgs).toHaveLength(1);
    await act(async () => { await vi.advanceTimersByTimeAsync(55); });
    sendFrame(500); // Sustained aged queue now requires a fresh keyframe.
    expect(decodedChunks.map(c => c.timestamp)).toEqual([100, 200, 300, 400]);
    mockQueueSize = 0;
    sendFrame(600);
    expect(decodedChunks).toHaveLength(4);
    sendFrame(700, true);
    expect(configuredArgs).toHaveLength(2);
    expect(decodedChunks.at(-1)?.timestamp).toBe(700);
  });

  it("never reconfigures on delta configReset, keeps canvas visible across static stalls/recovery, and awaits keyframe after backpressure drop", async () => {
    const { container } = render(<WebCodecsCanvas shareEpoch={7} isControlFocused={false} />);
    await vi.advanceTimersByTimeAsync(0);
    const canvas = container.querySelector("canvas") as HTMLCanvasElement;
    expect(canvas.style.visibility).toBe("hidden");

    const sps1080 = new Uint8Array([
      0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28,
      0x00, 0x00, 0x00, 0x01, 0x65, 0x88,
    ]);
    const deltaPayload = new Uint8Array([0x00, 0x00, 0x00, 0x01, 0x41, 0x9a]);

    // 1. Keyframe configures decoder once without prematurely resizing canvas before output()
    packetHandler!(
      encodeVideoFramePacket({
        codec: VIDEO_CODEC_H264_ANNEXB,
        flags: VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_CONFIG_RESET,
        shareEpoch: 7,
        width: 1920,
        height: 1088,
        timestampUs: 100,
        payload: sps1080,
      }),
    );
    expect(configuredArgs).toHaveLength(1);
    expect(canvas.width).not.toBe(1920);

    // Output draws at display size (1920x1080) and reveals canvas
    act(() => {
      mockOutputCb!({
        displayWidth: 1920,
        displayHeight: 1080,
        timestamp: 100,
        close: vi.fn(),
      } as unknown as VideoFrame);
    });
    expect(canvas.width).toBe(1920);
    expect(canvas.height).toBe(1080);
    expect(canvas.style.visibility).toBe("visible");

    // 2. Delta frame with stale CONFIG_RESET & different packet height must NOT reconfigure or resize canvas
    packetHandler!(
      encodeVideoFramePacket({
        codec: VIDEO_CODEC_H264_ANNEXB,
        flags: VIDEO_FLAG_CONFIG_RESET,
        shareEpoch: 7,
        width: 1920,
        height: 1088,
        timestampUs: 200,
        payload: deltaPayload,
      }),
    );
    expect(configuredArgs).toHaveLength(1);
    expect(canvas.height).toBe(1080);
    expect(decodedChunks).toHaveLength(2);
    expect(decodedChunks[1].type).toBe("delta");
    act(() => {
      mockOutputCb!({ displayWidth: 1920, displayHeight: 1080, timestamp: 200, close: vi.fn() } as unknown as VideoFrame);
    });

    // 3. Static screen >2s keeps last rendered frame visible (no black flash) and still decodes next delta
    await act(async () => { await vi.advanceTimersByTimeAsync(2500); });
    expect(canvas.style.visibility).toBe("visible");
    packetHandler!(
      encodeVideoFramePacket({
        codec: VIDEO_CODEC_H264_ANNEXB,
        flags: 0,
        shareEpoch: 7,
        width: 1920,
        height: 1080,
        timestampUs: 300,
        payload: deltaPayload,
      }),
    );
    expect(decodedChunks).toHaveLength(3);

    // 4. Backpressure drop enters awaitingKeyframe so subsequent delta frames wait for a fresh IDR
    mockQueueSize = 8;
    packetHandler!(
      encodeVideoFramePacket({
        codec: VIDEO_CODEC_H264_ANNEXB,
        flags: 0,
        shareEpoch: 7,
        width: 1920,
        height: 1080,
        timestampUs: 400,
        payload: deltaPayload,
      }),
    );
    mockQueueSize = 0;
    packetHandler!(
      encodeVideoFramePacket({
        codec: VIDEO_CODEC_H264_ANNEXB,
        flags: 0,
        shareEpoch: 7,
        width: 1920,
        height: 1080,
        timestampUs: 500,
        payload: deltaPayload,
      }),
    );
    expect(decodedChunks).toHaveLength(3);
    expect(canvas.style.visibility).toBe("visible");

    // 5. Transient decoder error keeps last rendered canvas visible until next keyframe arrives
    act(() => { mockErrorCb!(new DOMException("transient decode error")); });
    expect(canvas.style.visibility).toBe("visible");
  });
});

type DecoderState = "unconfigured" | "configured" | "closed";
