import { useEffect, useRef, useState } from "react";
import { useAppStore } from "../store/useAppStore";
import { ipcClient, type VideoIpcFlowStats } from "../ipc/client";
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

// IPC may deliver a few fresh frames in one burst. Do not discard the
// entire GOP just because the decoder has three immediately queued inputs.
const DECODE_QUEUE_BACKPRESSURE_LIMIT = 2;
const DECODE_QUEUE_PRESSURE_AGE_MS = 50;
const MAX_PENDING_DECODE = 8;
const MAX_DECODE_AGE_MS = 120;
const TELEMETRY_INTERVAL_MS = 250;
const DECODER_STALL_THRESHOLD_MS = 2_000;
const PLI_THROTTLE_MS = 400;

/** Snapshot last receiver-local sample only for the current video epoch. */
export function getVideoRendererLatencyDiagnostics(shareEpoch: number) {
  const node = document.querySelector<HTMLElement>(`[data-testid="video-renderer"][data-video-share-epoch="${shareEpoch}"]`);
  if (!node) return null;
  const number = (key: string) => {
    const raw = node.dataset[key];
    if (raw === undefined || raw === "") return null;
    const value = Number(raw);
    return Number.isFinite(value) && value >= 0 ? value : null;
  };
  return {
    decodeToOutputP95Ms: number("videoDecodeToOutputP95Ms"),
    canvasDrawP95Ms: number("videoCanvasDrawP95Ms"),
    decodePending: number("videoDecodePending"),
    decoderResets: number("videoDecoderResets"),
    decodeDrops: number("videoDecodeDrops"),
    staleOutputs: number("videoStaleOutputs"),
    ipcReattaches: number("videoIpcReattaches"),
    inputFps: number("videoInputFps"),
    decodedFps: number("videoDecodedFps"),
    renderedFps: number("videoRenderedFps"),
    receivedFrames: number("videoAccepted"),
    submittedFrames: number("videoSubmitted"),
    renderedFrames: number("videoRendered"),
    decoderSupport: node.dataset.videoDecoderSupport || null,
    decoderHardwareAcceleration: node.dataset.videoDecoderHardwareAcceleration || null,
    ipcDroppedFrames: number("videoIpcDropped"),
    ipcInFlight: number("videoIpcInFlight"),
    ipcOldestPendingMs: number("videoIpcOldestPendingMs"),
    ipcMaxAckAgeMs: number("videoIpcMaxAckAgeMs"),
  };
}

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
    const counters = { packets: 0, malformed: 0, stale: 0, accepted: 0, keyframes: 0, submitted: 0, rendered: 0, errors: 0, pli: 0, pliFailed: 0, decoderResets: 0, decodeDrops: 0, staleOutputs: 0, ipcReattaches: 0 };
    let stage = "attaching";
    let telemetryDirty = true;
    let hasDisplayedFrame = false;
    let hasFailure = false;
    let showingWaiting = false;
    let ipcFlow: VideoIpcFlowStats | null = null;
    let ipcRecoveryExhausted = false;
    let decoderSupport = "unknown";
    let decoderHardwareAcceleration = "prefer-hardware";
    const decodeTimes: number[] = [];
    const drawTimes: number[] = [];
    // Count actual receiver-path frames, not the sender target or dummy
    // native WebRTC decoding statistics. Older samples expire when idle.
    const inputFrames: number[] = [];
    const outputFrames: number[] = [];
    const drawnFrames: number[] = [];
    let contextCanvas: HTMLCanvasElement | null = null;
    let context: CanvasRenderingContext2D | null = null;
    const pruneFrames = (window: number[], now: number) => {
      while (window.length && now - window[0] >= 1000) window.shift();
    };
    const recordFrame = (window: number[], now: number) => {
      pruneFrames(window, now);
      if (window.length >= 240) window.shift();
      window.push(now);
    };
    const pendingDecode: { timestamp: number; at: number }[] = [];
    const sample = (window: number[], value: number) => {
      if (!Number.isFinite(value) || value < 0) return;
      if (window.length >= 60) window.shift();
      window.push(value);
    };
    const p95 = (window: number[]) => window.length
      ? [...window].sort((a, b) => a - b)[Math.ceil(window.length * .95) - 1].toFixed(1)
      : "";
    const publishTelemetry = (next: string) => {
      // Only remember the hot-path update; actual DOM mutations are batched
      // below so decode and pointer events do not fight for the UI thread.
      telemetryDirty = true;
      stage = next;
    };
    const flushTelemetry = () => {
      const node = telemetryRef.current;
      if (!node || disposed) return;
      const now = performance.now();
      for (const [label, frames] of [["Input", inputFrames], ["Decoded", outputFrames], ["Rendered", drawnFrames]] as const) {
        pruneFrames(frames, now);
        const key = "video" + label + "Fps";
        const value = String(frames.length);
        if (node.dataset[key] !== value) node.dataset[key] = value;
      }
      if (!telemetryDirty) return;
      telemetryDirty = false;
      node.dataset.videoShareEpoch = String(shareEpoch);
      for (const [key, count] of Object.entries(counters)) node.dataset["video" + key[0].toUpperCase() + key.slice(1)] = String(count);
      node.dataset.videoStage = stage;
      // These are receiver-local stage timings, not end-to-end video RTT.
      node.dataset.videoDecodeToOutputP95Ms = p95(decodeTimes);
      node.dataset.videoCanvasDrawP95Ms = p95(drawTimes);
      node.dataset.videoDecodePending = String(pendingDecode.length);
      node.dataset.videoDecoderQueueSize = decoderRef.decoder?.decodeQueueSize?.toString() ?? "";
      node.dataset.videoIpcInFlight = ipcFlow ? String(ipcFlow.inFlight) : "";
      node.dataset.videoIpcOldestPendingMs = ipcFlow?.oldestPendingMs?.toString() ?? "";
      node.dataset.videoIpcMaxAckAgeMs = ipcFlow ? String(ipcFlow.maxAckAgeMs) : "";
      node.dataset.videoIpcDropped = ipcFlow ? String(ipcFlow.droppedFrames) : "";
      node.dataset.videoDecoderSupport = decoderSupport;
      node.dataset.videoDecoderHardwareAcceleration = decoderHardwareAcceleration;
    };
    const fail = (stage: string, label: string) => {
      counters.errors += 1;
      publishTelemetry(stage);
      if (!disposed) { hasFailure = true; setFailure(label); }
    };
    const startedAt = Date.now();
    const updateFrameState = (available: boolean) => {
      if (!disposed) {
        if (available && !hasDisplayedFrame) {
          hasDisplayedFrame = true;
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
      backpressureActive: boolean;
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
      backpressureActive: false,
    };

    let disposed = false;
    let decoderGeneration = 0;
    publishTelemetry("attaching");
    flushTelemetry();
    if (typeof VideoDecoder === "undefined" || typeof EncodedVideoChunk === "undefined") {
      fail("webcodecs-unavailable", "当前系统 WebView 不支持视频解码");
    }
    const requestKeyframe = (minimumInterval = PLI_THROTTLE_MS) => {
      const now = Date.now();
      if (disposed || ipcRecoveryExhausted || expectedEpochRef.current !== shareEpoch || now - decoderRef.lastPliAtMs < minimumInterval) return;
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
      const previous = decoderRef.decoder;
      decoderGeneration++;
      decoderRef.decoder = null;
      pendingDecode.length = 0;
      if (previous) {
        try {
          if (previous.state !== "closed") {
            previous.close();
          }
        } catch {
          // ignore close errors during teardown
        }
      }
    };

    const resetForKeyframe = (reason: string) => {
      if (decoderRef.decoder) counters.decoderResets++;
      closeDecoder();
      decoderRef.awaitingKeyframe = true;
      publishTelemetry(reason);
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

      // Configure a new generation instead of reconfiguring a decoder that
      // may still have old GOP pictures queued in the platform codec.
      if (decoderRef.decoder) resetForKeyframe("decoder-reconfigured");
      if (decoderRef.decoder === null) {
        const generation = decoderGeneration;
        decoderRef.decoder = new VideoDecoder({
          output: (frame) => {
            try {
              if (disposed || expectedEpochRef.current !== shareEpoch || generation !== decoderGeneration) {
                if (!disposed) { counters.staleOutputs++; publishTelemetry("stale-decoder-output"); }
                return;
              }
              const outputAt = performance.now();
              recordFrame(outputFrames, outputAt);
              const index = pendingDecode.findIndex(entry => entry.timestamp === frame.timestamp);
              if (index >= 0) {
                const [entry] = pendingDecode.splice(index, 1);
                sample(decodeTimes, outputAt - entry.at);
              }
              const target = canvasRef.current;
              if (!target) return;
              const dw = frame.displayWidth || target.width;
              const dh = frame.displayHeight || target.height;
              // Reuse the GPU-friendly canvas context rather than looking it
              // up for every frame; keep synchronous drawing for lowest latency.
              if (contextCanvas !== target || !context) {
                contextCanvas = target;
                context = target.getContext("2d", { alpha: false, desynchronized: true });
              }
              if (!context || dw <= 2 || dh <= 2) return;
              // Resize only right before drawImage so the canvas never paints a blank cleared frame.
              if (target.width !== dw || target.height !== dh) {
                target.width = dw;
                target.height = dh;
              }
              const drawStarted = performance.now();
              context.drawImage(frame, 0, 0, dw, dh);
              const drawnAt = performance.now();
              recordFrame(drawnFrames, drawnAt);
              sample(drawTimes, drawnAt - drawStarted);
              counters.rendered += 1;
              publishTelemetry("rendered");
              if (hasFailure) { hasFailure = false; setFailure(null); }
              if (showingWaiting) { showingWaiting = false; setWaitingTooLong(false); }
              decoderRef.hasRendered = true;
              decoderRef.lastDecodedFrameAtMs = Date.now();
              decoderRef.stallReported = false;
              updateFrameState(true);
            } catch {
              fail("canvas-draw-error", "画面绘制失败 · 正在重试");
              updateFrameState(false);
              if (!decoderRef.hasRendered) {
                showingWaiting = true;
                setWaitingTooLong(true);
              }
            } finally {
              // Mandatory GPU texture release
              frame.close();
            }
          },
          error: () => {
            if (disposed || generation !== decoderGeneration || expectedEpochRef.current !== shareEpoch) return;
            fail("decoder-error", "视频解码失败 · 正在等待新关键帧");
            resetForKeyframe("decoder-error");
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

      // WebCodecs reports whether the selected WebView can satisfy the exact
      // 4K profile. This is capability evidence, not a claim that the browser
      // chose a hardware device, so expose both values in diagnostics.
      const supportProbe = (VideoDecoder as typeof VideoDecoder & {
        isConfigSupported?: (config: VideoDecoderConfig) => Promise<{ supported?: boolean }>;
      }).isConfigSupported;
      if (supportProbe) {
        void supportProbe({
          codec: codecStr,
          codedWidth: width,
          codedHeight: height,
          hardwareAcceleration: "prefer-hardware",
          optimizeForLatency: true,
        }).then((result) => {
          decoderSupport = result.supported === true ? "supported" : "unsupported";
          telemetryDirty = true;
        }).catch(() => {
          decoderSupport = "probe_failed";
          telemetryDirty = true;
        });
      } else {
        decoderSupport = "probe_unavailable";
      }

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
        resetForKeyframe("invalid-packet");
        requestKeyframe();
        return;
      }

      // Never render packets for a future owner/epoch before authoritative state.
      if (pkt.shareEpoch !== shareEpoch || expectedEpochRef.current !== shareEpoch) {
        counters.stale += 1;
        publishTelemetry("stale-packet");
        return;
      }
      counters.accepted += 1;
      recordFrame(inputFrames, performance.now());
      if (pkt.isKeyframe) counters.keyframes += 1;
      publishTelemetry(pkt.isKeyframe ? "keyframe-received" : "delta-received");

      if (decoderRef.awaitingKeyframe && !pkt.isKeyframe) {
        counters.decodeDrops++;
        return;
      }

      const current = decoderRef.decoder;
      const oldestPendingAge = pendingDecode.length > 0 ? performance.now() - pendingDecode[0].at : 0;
      const backlog = current && current.state === "configured" && (
        current.decodeQueueSize >= MAX_PENDING_DECODE ||
        pendingDecode.length >= MAX_PENDING_DECODE ||
        oldestPendingAge >= MAX_DECODE_AGE_MS ||
        (current.decodeQueueSize > DECODE_QUEUE_BACKPRESSURE_LIMIT && oldestPendingAge >= DECODE_QUEUE_PRESSURE_AGE_MS)
      );
      // Once a delta has been discarded, keep dropping deltas until the next
      // keyframe. Otherwise dependent frames cannot be decoded reliably even
      // after the queue temporarily drains.
      if (decoderRef.backpressureActive && !pkt.isKeyframe) {
        counters.decodeDrops++;
        requestKeyframe();
        return;
      }
      if (decoderRef.backpressureActive && pkt.isKeyframe) {
        resetForKeyframe("decoder-backpressure-keyframe");
        decoderRef.backpressureActive = false;
      }
      if (backlog) {
        // Do not reset a healthy decoder for every short burst. Resetting
        // immediately on a small queue creates a reset/PLI storm at 4K and
        // makes an already-slow hardware decoder even slower. Keep decoding
        // until a keyframe arrives; deltas are dropped while backpressured.
        if (!pkt.isKeyframe) {
          decoderRef.backpressureActive = true;
          counters.decodeDrops++;
          requestKeyframe();
          return;
        }
        // A keyframe is a safe recovery point once the queue has genuinely
        // stalled. Drop the old GOP only at that point.
        resetForKeyframe("decoder-backpressure-keyframe");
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
          resetForKeyframe("decoder-configure-error");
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
      }

      try {
        const chunk = new EncodedVideoChunk({
          type: pkt.isKeyframe ? "key" : "delta",
          timestamp: pkt.timestampUs,
          data: pkt.payload,
        });
        pendingDecode.push({ timestamp: pkt.timestampUs, at: performance.now() });
        decoder.decode(chunk);
        counters.submitted += 1;
        publishTelemetry("decode-submitted");
        if (pkt.isKeyframe) {
          decoderRef.awaitingKeyframe = false;
        }
      } catch {
        fail("decode-submit-error", "视频解码输入失败 · 正在重试");
        resetForKeyframe("decode-submit-error");
        requestKeyframe();
      }
    };

    let unlisten: (() => void) | null = null;
    void ipcClient.attachVideoChannel(handlePacket, shareEpoch, () => {
      counters.malformed += 1;
      fail("invalid-ipc-body", "视频传输格式异常");
      resetForKeyframe("invalid-ipc-body");
      requestKeyframe();
    }, (stats, recovery) => {
      if (disposed || expectedEpochRef.current !== shareEpoch) return;
      ipcFlow = stats;
      telemetryDirty = true;
      if (recovery === "exhausted") {
        ipcRecoveryExhausted = true;
        resetForKeyframe("ipc-recovery-exhausted");
        fail("ipc-recovery-exhausted", "画面传输卡住 · 请重新进入观看");
        hasDisplayedFrame = false;
        setHasFrame(false);
        updateFrameState(false);
      } else if (!stats) {
        counters.ipcReattaches++;
        resetForKeyframe("ipc-reattaching");
        // A frozen canvas is not a valid new-control focus target while the
        // subscription is being replaced. The next actual draw restores it.
        updateFrameState(false);
      } else if (stats.awaitingKeyframe) {
        // The native window discarded part of a GOP. It will deliver only
        // a fresh keyframe with CONFIG_RESET once capacity returns.
        requestKeyframe();
      }
    }, () => getVideoRendererLatencyDiagnostics(shareEpoch)).then((fn) => {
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
      showingWaiting = true;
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
          if (!showingWaiting) { showingWaiting = true; setWaitingTooLong(true); }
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
    const telemetryTimer = setInterval(flushTelemetry, TELEMETRY_INTERVAL_MS);

    return () => {
      disposed = true;
      useAppStore.getState().setVideoFrameAvailable(shareEpoch, false);
      clearInterval(stallTimer);
      clearInterval(telemetryTimer);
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
