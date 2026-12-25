import { expect, test } from "@playwright/test";
import { readFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

// The native W0-1 loopback test writes the actual received Annex-B keyframe.
// A missing/stale fixture must fail the separate decode gate, not silently skip.
test("native libwebrtc Annex-B keyframe decodes into a real browser VideoFrame", async ({ page }) => {
  const dir = process.env.LL_WEBRTC_PROBE_DIR ?? tmpdir();
  const frame = await readFile(join(dir, "ll_w0_1_h264_keyframe.bin"));
  const codec = (await readFile(join(dir, "ll_w0_1_codec.txt"), "utf8")).trim();
  expect(frame.length).toBeGreaterThan(0);
  expect(codec).toMatch(/^avc1\.[0-9A-Fa-f]{6}$/);
  await page.goto("/");
  const decoded = await page.evaluate(async ({ bytes, codec }) => {
    const config: VideoDecoderConfig = { codec, optimizeForLatency: true };
    const support = await VideoDecoder.isConfigSupported(config);
    if (!support.supported) throw new Error("H264 unsupported in browser");
    let result: { width: number; height: number } | null = null;
    let failure: string | null = null;
    const decoder = new VideoDecoder({
      output(frame) {
        try {
          const canvas = document.createElement("canvas");
          canvas.width = frame.displayWidth;
          canvas.height = frame.displayHeight;
          const ctx = canvas.getContext("2d");
          if (!ctx) throw new Error("canvas context unavailable");
          ctx.drawImage(frame, 0, 0);
          result = { width: canvas.width, height: canvas.height };
        } finally {
          frame.close();
        }
      },
      error(error) { failure = String(error); },
    });
    try {
      decoder.configure(config);
      decoder.decode(new EncodedVideoChunk({ type: "key", timestamp: 0, data: Uint8Array.from(bytes) }));
      await decoder.flush();
      if (failure) throw new Error(failure);
      if (!result) throw new Error("no decoded VideoFrame");
      return result;
    } finally { if (decoder.state !== "closed") decoder.close(); }
  }, { bytes: Array.from(frame), codec });
  expect(decoded).toEqual({ width: 640, height: 360 });
});
