import { useEffect, useRef, useState } from "react";
import { useAppStore } from "../store/useAppStore";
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
  const telemetryRef = useRef<HTMLDivElement | null>(null);
  const [hasFrame, setHasFrame] = useState(false);
  const [waitingTooLong, setWaitingTooLong] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);

  const expectedEpochRef = useRef(shareEpoch);
  expectedEpochRef.current = shareEpoch;

  const isControlFocusedRef = useRef(isControlFocused);
  isControlFocusedRef.current = isControlFocused;

  const onDecoderStallRef = useRef(onDecoderStall);
  onDecoderStallRef.current = onDecoderStall;

  useEffect(() => {
    setHasFrame(false);
    setWaitingTooLong(false);
    setFailure(null);
    const counters = { packets: 0, malformed: 0, stale: 0, accepted: 0, keyframes: 0, submitted: 0, rendered: 0, errors: 0, pli: 0, pliFailed: 0 };
    const publishTelemetry = (stage: string) => {
      const node = telemetryRef.current;
      if (!node || disposed) return;
      for (const [key, count] of Object.entries(counters)) node.dataset["video" + key[0].toUpperCase() + key.slice(1)] = String(count);
      node.dataset.videoStage = stage;
    };
    const fail = (stage: string, label: string) => {
      counters.errors += 1;
      publishTelemetry(stage);
      if (!disposed) setFailure(label);
    };
    const startedAt = Date.now();
    const updateFrameState = (available: boolean) => {
      if (!disposed) {
        if (available) {
          setHasFrame(true);
        }
        useAppStore.getState().setVideoFrameAvailable(shareEpoch, available);
      }
    };
    const decoderRef: {
      decoder: VideoDecoder | null;
      codec: string | null;
      width: number;
      height: number;
      shareEpoch: number;
      awaitingKeyframe: boolean;
      hasRendered: boolean;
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
      hasRendered: false,
      lastDecodedFrameAtMs: 0,
      stallReported: false,
      lastPliAtMs: 0,
    };

    let disposed = false;
    publishTelemetry("attaching");
    if (typeof VideoDecoder === "undefined" || typeof EncodedVideoChunk === "undefined") {
      fail("webcodecs-unavailable", "当前系统 WebView 不支持视频解码");
    }
    const requestKeyframe = (minimumInterval = PLI_THROTTLE_MS) => {
      const now = Date.now();
      if (disposed || expectedEpochRef.current !== shareEpoch || now - decoderRef.lastPliAtMs < minimumInterval) return;
      decoderRef.lastPliAtMs = now;
      counters.pli += 1;
      publishTelemetry("keyframe-request");
      void ipcClient.videoRequestKeyframe(shareEpoch).catch(() => {
        if (disposed) return;
        counters.pliFailed += 1;
        fail("keyframe-request-failed", "关键帧请求失败 · 正在重试");
      });
    };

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
        fail("webcodecs-unavailable", "当前系统 WebView 不支持视频解码");
        return null;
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
              if (disposed || expectedEpochRef.current !== shareEpoch) return;
              const target = canvasRef.current;
              if (!target) return;
              const dw = frame.displayWidth || target.width;
              const dh = frame.displayHeight || target.height;
              const ctx = target.getContext("2d");
              if (!ctx || dw <= 2 || dh <= 2) return;
              // Resize only right before drawImage so the canvas never paints a blank cleared frame.
              if (target.width !== dw || target.height !== dh) {
                target.width = dw;
                target.height = dh;
              }
              ctx.drawImage(frame, 0, 0, dw, dh);
              counters.rendered += 1;
              publishTelemetry("rendered");
              setFailure(null);
              decoderRef.hasRendered = true;
              decoderRef.lastDecodedFrameAtMs = Date.now();
              decoderRef.stallReported = false;
              updateFrameState(true);
              setWaitingTooLong(false);
            } catch {
              fail("canvas-draw-error", "画面绘制失败 · 正在重试");
              updateFrameState(false);
              if (!decoderRef.hasRendered) {
                setWaitingTooLong(true);
              }
            } finally {
              // Mandatory GPU texture release
              frame.close();
            }
          },
          error: () => {
            fail("decoder-error", "视频解码失败 · 正在等待新关键帧");
            decoderRef.awaitingKeyframe = true;
            updateFrameState(false);
            requestKeyframe();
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

      publishTelemetry("configured");
      decoderRef.codec = codecStr;
      decoderRef.width = width;
      decoderRef.height = height;
      return decoderRef.decoder;
    };

    const handlePacket = (raw: Uint8Array) => {
      if (disposed) return;
      counters.packets += 1;
      const pkt = parseVideoFramePacket(raw);
      if (!pkt) {
        counters.malformed += 1;
        publishTelemetry("invalid-packet");
        return;
      }

      // Never render packets for a future owner/epoch before authoritative state.
      if (pkt.shareEpoch !== shareEpoch || expectedEpochRef.current !== shareEpoch) {
        counters.stale += 1;
        publishTelemetry("stale-packet");
        return;
      }
      counters.accepted += 1;
      if (pkt.isKeyframe) counters.keyframes += 1;
      publishTelemetry(pkt.isKeyframe ? "keyframe-received" : "delta-received");

      if (decoderRef.awaitingKeyframe && !pkt.isKeyframe) {
        return;
      }

      let decoder: VideoDecoder | null;
      if (pkt.isKeyframe) {
        const codecStr = resolveCodecString(pkt.codec, pkt.payload) ?? decoderRef.codec;
        if (!codecStr) {
          fail("codec-missing", "关键帧缺少视频配置 · 正在重试");
          requestKeyframe();
          return;
        }
        try {
          decoder = ensureDecoder(codecStr, pkt.width, pkt.height, pkt.configReset);
        } catch {
          fail("decoder-configure-error", "当前视频格式无法解码 · 正在重试");
          decoderRef.awaitingKeyframe = true;
          updateFrameState(false);
          requestKeyframe();
          return;
        }
        if (!decoder || decoder.state !== "configured") {
          return;
        }
      } else {
        // Never reconfigure VideoDecoder on a delta frame (WebCodecs requires a keyframe after configure()).
        decoder = decoderRef.decoder;
        if (!decoder || decoder.state !== "configured") {
          decoderRef.awaitingKeyframe = true;
          requestKeyframe();
          return;
        }
        // Backpressure guard: drop delta frames when queue > 2 and wait for a fresh keyframe
        // so subsequent delta frames do not reference a dropped picture.
        if (decoder.decodeQueueSize > DECODE_QUEUE_BACKPRESSURE_LIMIT) {
          decoderRef.awaitingKeyframe = true;
          requestKeyframe();
          return;
        }
      }

      try {
        const chunk = new EncodedVideoChunk({
          type: pkt.isKeyframe ? "key" : "delta",
          timestamp: pkt.timestampUs,
          data: pkt.payload,
        });
        decoder.decode(chunk);
        counters.submitted += 1;
        publishTelemetry("decode-submitted");
        if (pkt.isKeyframe) {
          decoderRef.awaitingKeyframe = false;
        }
      } catch {
        fail("decode-submit-error", "视频解码输入失败 · 正在重试");
        decoderRef.awaitingKeyframe = true;
        requestKeyframe();
      }
    };

    let unlisten: (() => void) | null = null;
    void ipcClient.attachVideoChannel(handlePacket, shareEpoch, () => {
      counters.malformed += 1;
      fail("invalid-ipc-body", "视频传输格式异常");
    }).then((fn) => {
      if (disposed) {
        fn();
      } else {
        unlisten = fn;
        publishTelemetry("attached");
        // Request an immediate keyframe on attach only if a cached IDR was not already replayed.
        if (decoderRef.awaitingKeyframe) {
          requestKeyframe();
        }
      }
    }).catch(() => { if (!disposed) {
      fail("attach-error", "视频通道连接失败");
      setWaitingTooLong(true);
    } });

    // Periodic keyframe nudge while awaiting first IDR, plus 2,000 ms decoder stall detector
    const stallTimer = setInterval(() => {
      if (decoderRef.awaitingKeyframe) {
        requestKeyframe(1_200);
      }
      const stalledMs = Date.now() - (decoderRef.lastDecodedFrameAtMs || startedAt);
      if (stalledMs >= DECODER_STALL_THRESHOLD_MS) {
        updateFrameState(false);
        if (!decoderRef.hasRendered) {
          setWaitingTooLong(true);
          decoderRef.awaitingKeyframe = true;
        } else if (!decoderRef.decoder || decoderRef.decoder.state === "closed") {
          decoderRef.awaitingKeyframe = true;
        }
      }
      if (!isControlFocusedRef.current) {
        decoderRef.stallReported = false;
        return;
      }
      if (stalledMs >= DECODER_STALL_THRESHOLD_MS && !decoderRef.stallReported) {
        decoderRef.stallReported = true;
        onDecoderStallRef.current?.(stalledMs);
        void ipcClient.ctrlReportDecoderStall(stalledMs).catch(() => {});
      }
    }, 250);

    return () => {
      disposed = true;
      useAppStore.getState().setVideoFrameAvailable(shareEpoch, false);
      clearInterval(stallTimer);
      if (unlisten) unlisten();
      closeDecoder();
    };
  }, [shareEpoch]);

  return (
    <div ref={telemetryRef} data-testid="video-renderer" style={{ position: "relative", width: "100%", height: "100%" }}>
      <canvas
        ref={canvasRef}
        className={className}
        style={{ visibility: hasFrame ? "visible" : "hidden" }}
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
          <span style={{ fontSize: "var(--ll-text-sm)" }}>{failure ?? (waitingTooLong ? "暂无有效画面 · 请检查共享权限与连接" : "正在等待共享首帧…")}</span>
        </div>
      )}
    </div>
  );
}
