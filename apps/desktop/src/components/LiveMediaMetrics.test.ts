import { describe, expect, it } from "vitest";
import type { MediaStatsPayload } from "../ipc/types";
import { displayVideoFps } from "./LiveMediaMetrics";

const stats = (fps: number, encodedFps: number | null): MediaStatsPayload => ({
  fps,
  encoderDetails: encodedFps == null ? null : { encodedFps },
} as MediaStatsPayload);

describe("displayVideoFps", () => {
  it("uses the sampled encoder fps for the sharer", () => {
    expect(displayVideoFps(stats(22, 52), true)).toBe(52);
  });

  it("keeps the RTP fps for viewers", () => {
    expect(displayVideoFps(stats(22, 52), false)).toBe(22);
  });

  it("falls back to RTP fps while encoder sampling is unavailable", () => {
    expect(displayVideoFps(stats(22, null), true)).toBe(22);
  });
});
