import { useEffect, useRef, useState } from "react";
import { ipcClient } from "../ipc/client";
import {
  parseVideoFramePacket,
  resolveCodecString,
} from "./annexb";

export interface WebCodecsCanvasProps {
  shareEpoch: number;
  isControlFocused?: boolean;
  onDecoderStall?: (stalledMs: number) => void;
  className?: string;
}

const DECODE_QUEUE_BACKPRESSURE_LIMIT = 2;
const DECODER_STALL_THRESHOLD_MS = 2_000;
const PLI_THROTTLE_MS = 400;

export function WebCodecsCanvas({
  shareEpoch,
  isControlFocused = false,
  onDecoderStall,
  className = "ll-video-canvas",
}: WebCodecsCanvasProps) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const [hasFrame, setHasFrame] = useState(false);

  const expectedEpochRef = useRef(shareEpoch);
  expectedEpochRef.current = shareEpoch;

  const isControlFocusedRef = useRef(isControlFocused);
  isControlFocusedRef.current = isControlFocused;

  const onDecoderStallRef = useRef(onDecoderStall);
  onDecoderStallRef.current = onDecoderStall;

  useEffect(() => {
    const decoderRef: {
      decoder: VideoDecoder | null;
      codec: string | null;
      width: number;
      height: number;
      shareEpoch: number;
      awaitingKeyframe: boolean;
      lastDecodedFrameAtMs: number;
      stallReported: boolean;
      lastPliAtMs: number;
    } = {
      decoder: null,
      codec: null,
      width: 0,
      height: 0,
      shareEpoch: expectedEpochRef.current,
      awaitingKeyframe: true,
      lastDecodedFrameAtMs: 0,
      stallReported: false,
      lastPliAtMs: 0,
    };

    let disposed = false;

    const closeDecoder = () => {
      if (decoderRef.decoder) {
        try {
          if (decoderRef.decoder.state !== "closed") {
            decoderRef.decoder.close();
          }
        } catch {
          // ignore close errors during teardown
        }
        decoderRef.decoder = null;
      }
    };

    const ensureDecoder = (codecStr: string, width: number, height: number, forceReconfigure: boolean) => {
      if (typeof VideoDecoder === "undefined" || typeof EncodedVideoChunk === "undefined") {
        return null;
      }

      const canvas = canvasRef.current;
      if (canvas && width > 0 && height > 0) {
        if (canvas.width !== width || canvas.height !== height) {
          canvas.width = width;
          canvas.height = height;
        }
      }

      const needsConfigure =
        forceReconfigure ||
        decoderRef.decoder === null ||
        decoderRef.decoder.state === "closed" ||
        decoderRef.codec !== codecStr ||
        decoderRef.width !== width ||
        decoderRef.height !== height;

      if (!needsConfigure) {
        return decoderRef.decoder;
      }

      if (decoderRef.decoder === null || decoderRef.decoder.state === "closed") {
        decoderRef.decoder = new VideoDecoder({
          output: (frame) => {
            try {
              const target = canvasRef.current;
              if (target) {
                const dw = frame.displayWidth || target.width;
                const dh = frame.displayHeight || target.height;
                if (dw > 0 && dh > 0 && (target.width !== dw || target.height !== dh)) {
                  target.width = dw;
                  target.height = dh;
                }
                const ctx = target.getContext("2d");
                if (ctx) {
                  ctx.drawImage(frame, 0, 0, target.width, target.height);
                }
              }
              decoderRef.lastDecodedFrameAtMs = Date.now();
              decoderRef.stallReported = false;
              if (!disposed) {
                setHasFrame(true);
              }
            } finally {
              // Mandatory GPU texture release
              frame.close();
            }
          },
          error: () => {
            decoderRef.awaitingKeyframe = true;
            void ipcClient.videoRequestKeyframe(decoderRef.shareEpoch);
          },
        });
      }

      // Annex-B mode: intentionally omit `description` for cross-WebView compatibility
      decoderRef.decoder.configure({
        codec: codecStr,
        codedWidth: width,
        codedHeight: height,
        hardwareAcceleration: "prefer-hardware",
        optimizeForLatency: true,
      });

      decoderRef.codec = codecStr;
      decoderRef.width = width;
      decoderRef.height = height;
      return decoderRef.decoder;
    };

    const handlePacket = (raw: Uint8Array) => {
      if (disposed) return;
      const pkt = parseVideoFramePacket(raw);
      if (!pkt) return;

      // Drop stale share_epoch packets
      if (pkt.shareEpoch < expectedEpochRef.current || pkt.shareEpoch < decoderRef.shareEpoch) {
        return;
      }

      if (pkt.shareEpoch > decoderRef.shareEpoch) {
        decoderRef.shareEpoch = pkt.shareEpoch;
        decoderRef.awaitingKeyframe = true;
      }

      if (decoderRef.awaitingKeyframe && !pkt.isKeyframe) {
        return;
      }

      let codecStr = decoderRef.codec;
      if (pkt.isKeyframe || pkt.configReset || codecStr === null) {
        const parsed = resolveCodecString(pkt.codec, pkt.payload);
        if (parsed) {
          codecStr = parsed;
        }
      }

      if (!codecStr) {
        return;
      }

      const decoder = ensureDecoder(
        codecStr,
        pkt.width,
        pkt.height,
        pkt.configReset,
      );
      if (!decoder || decoder.state !== "configured") {
        return;
      }

      // Backpressure guard: drop delta frames when queue > 2 and request PLI keyframe
      if (!pkt.isKeyframe && decoder.decodeQueueSize > DECODE_QUEUE_BACKPRESSURE_LIMIT) {
        const now = Date.now();
        if (now - decoderRef.lastPliAtMs >= PLI_THROTTLE_MS) {
          decoderRef.lastPliAtMs = now;
          void ipcClient.videoRequestKeyframe(pkt.shareEpoch);
        }
        return;
      }

      try {
        const chunk = new EncodedVideoChunk({
          type: pkt.isKeyframe ? "key" : "delta",
          timestamp: pkt.timestampUs,
          data: pkt.payload,
        });
        decoder.decode(chunk);
        if (pkt.isKeyframe) {
          decoderRef.awaitingKeyframe = false;
        }
      } catch {
        decoderRef.awaitingKeyframe = true;
        void ipcClient.videoRequestKeyframe(pkt.shareEpoch);
      }
    };

    let unlisten: (() => void) | null = null;
    void ipcClient.attachVideoChannel(handlePacket).then((fn) => {
      if (disposed) {
        fn();
      } else {
        unlisten = fn;
        // Request an immediate keyframe on attach in case the initial IDR arrived before mount.
        void ipcClient.videoRequestKeyframe(expectedEpochRef.current);
      }
    });

    // Periodic keyframe nudge while awaiting first IDR, plus 2,000 ms decoder stall detector
    const stallTimer = setInterval(() => {
      if (decoderRef.awaitingKeyframe) {
        const now = Date.now();
        if (now - decoderRef.lastPliAtMs >= 1_200) {
          decoderRef.lastPliAtMs = now;
          void ipcClient.videoRequestKeyframe(expectedEpochRef.current);
        }
      }
      if (!isControlFocusedRef.current) {
        decoderRef.stallReported = false;
        return;
      }
      if (decoderRef.lastDecodedFrameAtMs <= 0) {
        return;
      }
      const stalledMs = Date.now() - decoderRef.lastDecodedFrameAtMs;
      if (stalledMs >= DECODER_STALL_THRESHOLD_MS && !decoderRef.stallReported) {
        decoderRef.stallReported = true;
        onDecoderStallRef.current?.(stalledMs);
        void ipcClient.ctrlReportDecoderStall(stalledMs);
      }
    }, 250);

    return () => {
      disposed = true;
      clearInterval(stallTimer);
      if (unlisten) unlisten();
      closeDecoder();
    };
  }, []);

  return (
    <div style={{ position: "relative", width: "100%", height: "100%" }}>
      <canvas
        ref={canvasRef}
        className={className}
        aria-label="共享屏幕画面"
      />
      {!hasFrame && (
        <div
          style={{
            position: "absolute",
            inset: 0,
            display: "flex",
            flexDirection: "column",
            alignItems: "center",
            justifyContent: "center",
            gap: "8px",
            color: "var(--ll-ink-stage-muted)",
            pointerEvents: "none",
          }}
        >
          <span className="ll-dot ll-pulse-dot" />
          <span style={{ fontSize: "var(--ll-text-sm)" }}>正在缓冲共享画面…</span>
        </div>
      )}
    </div>
  );
}
