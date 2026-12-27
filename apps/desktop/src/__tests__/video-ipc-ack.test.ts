import { mockIPC, clearMocks } from "@tauri-apps/api/mocks";
import type { Channel } from "@tauri-apps/api/core";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ipcClient, type VideoIpcFlowStats } from "../ipc/client";

const ackStats = (consumed: number): VideoIpcFlowStats => ({
  consumed,
  inFlight: 0,
  pendingBytes: 0,
  oldestPendingMs: null,
  maxAckAgeMs: 125,
  droppedFrames: 0,
  droppedWindow: 0,
  droppedBytes: 0,
  droppedAge: 0,
  droppedWaitingKeyframe: 0,
  droppedPoisoned: 0,
  queued: 0,
  maxDispatchUs: 0,
  awaitingKeyframe: false,
  needsReattach: false,
});

describe("video native ACK flow", () => {
  afterEach(() => {
    clearMocks();
    vi.useRealTimers();
  });

  it("immediately flushes consumed frames that arrived during a slow ACK", async () => {
    // Don't advance the 20ms timer: recovery of a slow cumulative ACK has to
    // be driven by its completion, not a later packet or periodic tick.
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const acked: number[] = [];
    let channel: Channel<unknown> | null = null;
    let finishFirstAck: ((stats: VideoIpcFlowStats) => void) | null = null;
    mockIPC((cmd, args) => {
      const payload = args as Record<string, unknown>;
      if (cmd === "video_attach_channel") {
        channel = payload.onFrame as Channel<unknown>;
        return 7;
      }
      if (cmd === "video_ack_channel") {
        const consumed = payload.consumed as number;
        acked.push(consumed);
        expect(payload.subscription).toBe(7);
        if (acked.length === 1) {
          return new Promise<VideoIpcFlowStats>((resolve) => { finishFirstAck = resolve; });
        }
        return ackStats(consumed);
      }
    });

    const received = vi.fn();
    const detach = await ipcClient.attachVideoChannel(received, 4);
    try {
      expect(channel).not.toBeNull();
      const push = () => (channel as unknown as Channel<unknown>).onmessage(new Uint8Array([1]));
      push();
      push();
      expect(acked).toEqual([2]);
      push();
      push();
      push();
      expect(acked).toEqual([2]);
      expect(received).toHaveBeenCalledTimes(5);
      (finishFirstAck as unknown as (stats: VideoIpcFlowStats) => void)(ackStats(2));
      // Promise and microtask chain drain without advancing the periodic timer.
      for (let i = 0; i < 10; i++) await Promise.resolve();
      expect(acked).toEqual([2, 5]);
    } finally {
      detach();
    }
  });

  it("a rejected ACK does not spin a retry microtask loop", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    let count = 0;
    let channel: Channel<unknown> | null = null;
    mockIPC((cmd, args) => {
      const payload = args as Record<string, unknown>;
      if (cmd === "video_attach_channel") {
        channel = payload.onFrame as Channel<unknown>;
        return 1;
      }
      if (cmd === "video_ack_channel") {
        count++;
        return Promise.reject(new Error("detached"));
      }
    });
    const detach = await ipcClient.attachVideoChannel(() => {}, 1);
    try {
      const push = () => (channel as unknown as Channel<unknown>).onmessage(new Uint8Array([1]));
      push();
      push();
      for (let i = 0; i < 10; i++) await Promise.resolve();
      expect(count).toBe(1);
      await vi.advanceTimersByTimeAsync(20);
      expect(count).toBe(2);
    } finally {
      detach();
    }
  });
});
