import { Activity } from "lucide-react";
import type { MediaStatsPayload } from "../ipc/types";

export function formatRate(kbps: number | null | undefined): string {
  if (kbps == null || !Number.isFinite(kbps) || kbps < 0) return "--";
  return kbps >= 1000 ? `${(kbps / 1000).toFixed(2)} Mbps` : `${Math.round(kbps)} kbps`;
}

export function encoderName(stats: MediaStatsPayload | null): string {
  const encoder = stats?.encoderDetails;
  switch (encoder?.encoderImplementation) {
    case "video_toolbox": return encoder.powerEfficientEncoder === true ? "VideoToolbox · 硬编" : "VideoToolbox";
    case "media_foundation": return encoder.powerEfficientEncoder === true ? "Media Foundation · 硬编" : "Media Foundation";
    case "open_h264": return "OpenH264 · 软编";
    case "other": return "其他编码器";
    default: return "--";
  }
}

export function formatLoss(stats: MediaStatsPayload | null): string {
  return stats && Number.isFinite(stats.lossPct) ? `${stats.lossPct.toFixed(1)}%` : "--";
}

/** Prefer the sender's one-second encoder sample over adaptation-smoothed RTP fps. */
export function displayVideoFps(stats: MediaStatsPayload | null, isSharer: boolean): number | null {
  const encoded = stats?.encoderDetails?.encodedFps;
  if (isSharer && encoded != null && Number.isFinite(encoded) && encoded > 0) return encoded;
  return stats?.fps ?? null;
}

/** Selected ICE path throughput, not whole-device internet speed. */
export function LiveMediaMetrics({ stats, onDetails }: { stats: MediaStatsPayload | null; onDetails: () => void }) {
  return (
    <button type="button" className="ll-btn sm ghost ll-live-metrics tabular-nums mono"
      aria-label="实时网络与编码诊断" title="查看实时网络与编码诊断（连接路径的上下行速率）" onClick={onDetails}>
      <Activity size={14} strokeWidth={1.75} aria-hidden="true" />
      <span>↑ {formatRate(stats?.iceRouteDetails?.txKbps)}</span>
      <span>↓ {formatRate(stats?.iceRouteDetails?.rxKbps)}</span>
      <span>丢包 {formatLoss(stats)}</span>
      {stats?.encoderDetails?.encoderImplementation && <span>{encoderName(stats)}</span>}
    </button>
  );
}
