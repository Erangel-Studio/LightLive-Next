import { describe, expect, it } from "vitest";
import { parseLocalPreview } from "../renderer/LocalPreviewCanvas";

describe("local preview raw packet safety", () => {
  it("validates the dimensions, epoch, and exact RGBA byte count", () => {
    const packet = Uint8Array.from([3,0,0,0,2,0,0,0,1,0,0,0,255,1,2,255,8,9,10,255]);
    expect(parseLocalPreview(packet, 3)).toEqual({ width: 2, height: 1, rgba: new Uint8ClampedArray(packet.slice(12)) });
    expect(parseLocalPreview(packet, 4)).toBeNull();
    expect(parseLocalPreview(packet.slice(0, -1), 3)).toBeNull();
    packet[4] = 0;
    expect(parseLocalPreview(packet, 3)).toBeNull();
    packet[4] = 255;
    packet[5] = 255;
    expect(parseLocalPreview(packet, 3)).toBeNull();
  });
});
