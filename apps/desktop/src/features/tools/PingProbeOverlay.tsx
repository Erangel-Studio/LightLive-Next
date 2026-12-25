import { Activity, Check, Power, Radio, X } from "lucide-react";
import { useEffect } from "react";

export type PingProbePhase = "idle" | "requested" | "incoming_request" | "active";

export interface PingStats {
  currentRttMs: number;
  minRttMs: number;
  avgRttMs: number;
  p95RttMs: number;
  jitterMs: number;
  lossPct: number;
  sampleCount: number;
}

export interface PingProbeOverlayProps {
  phase: PingProbePhase;
  peerNickname?: string;
  stats?: PingStats | null;
  onRequestProbe?: () => void;
  onAcceptProbe?: () => void;
  onRejectProbe?: () => void;
  onDisconnect: () => void;
}

const ZERO_STATS: PingStats = {
  currentRttMs: 0,
  minRttMs: 0,
  avgRttMs: 0,
  p95RttMs: 0,
  jitterMs: 0,
  lossPct: 0,
  sampleCount: 0,
};

function formatMs(val: number): string {
  return `${val.toFixed(1)} ms`;
}

export function PingProbeOverlay({
  phase,
  peerNickname = "对方",
  stats,
  onRequestProbe,
  onAcceptProbe,
  onRejectProbe,
  onDisconnect,
}: PingProbeOverlayProps) {
  useEffect(() => {
    if (phase !== "active") return;
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "F8") {
        event.preventDefault();
        onDisconnect();
      }
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => {
      window.removeEventListener("keydown", handleKeyDown);
    };
  }, [phase, onDisconnect]);

  if (phase === "idle") {
    if (!onRequestProbe) {
      return null;
    }
    return (
      <div
        data-testid="ping-probe-idle"
        style={{
          display: "inline-flex",
          alignItems: "center",
          gap: "var(--ll-space-2)",
        }}
      >
        <button type="button" className="ll-btn sm" onClick={onRequestProbe}>
          <Activity size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>发起延迟探测</span>
        </button>
      </div>
    );
  }

  if (phase === "incoming_request") {
    return (
      <div
        role="region"
        aria-label="延迟探测申请"
        data-testid="ping-probe-incoming-banner"
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          gap: "var(--ll-space-3)",
          padding: "var(--ll-space-3) var(--ll-space-4)",
          borderRadius: "var(--ll-radius-md)",
          border: "1px solid var(--ll-accent-soft-border)",
          background: "var(--ll-accent-soft)",
          color: "var(--ll-accent-ink)",
          boxShadow: "var(--ll-shadow-popover)",
          flexWrap: "wrap",
        }}
      >
        <div style={{ display: "flex", alignItems: "center", gap: "var(--ll-space-2)" }}>
          <Radio size={16} strokeWidth={1.75} aria-hidden="true" />
          <span style={{ fontWeight: "var(--ll-weight-semibold)" }}>
            {peerNickname} 请求进行点对点延迟探测
          </span>
          <span style={{ fontSize: "var(--ll-text-xs)", color: "var(--ll-ink-secondary)" }}>
            双方同意后开始，随时可按 F8 断开
          </span>
        </div>

        <div style={{ display: "flex", alignItems: "center", gap: "var(--ll-space-2)" }}>
          <button
            type="button"
            className="ll-btn sm primary"
            onClick={onAcceptProbe}
            data-testid="ping-accept-button"
          >
            <Check size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>同意测速</span>
          </button>
          <button
            type="button"
            className="ll-btn sm"
            onClick={onRejectProbe}
            data-testid="ping-reject-button"
          >
            <X size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>拒绝</span>
          </button>
        </div>
      </div>
    );
  }

  if (phase === "requested") {
    return (
      <div
        role="region"
        aria-label="等待对方同意延迟探测"
        data-testid="ping-probe-requested-banner"
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          gap: "var(--ll-space-3)",
          padding: "var(--ll-space-3) var(--ll-space-4)",
          borderRadius: "var(--ll-radius-md)",
          border: "1px solid var(--ll-border)",
          background: "var(--ll-bg-surface)",
          color: "var(--ll-ink)",
          boxShadow: "var(--ll-shadow-popover)",
        }}
      >
        <div style={{ display: "flex", alignItems: "center", gap: "var(--ll-space-2)" }}>
          <Activity size={16} strokeWidth={1.75} aria-hidden="true" />
          <span style={{ fontWeight: "var(--ll-weight-medium)" }}>
            已向 {peerNickname} 发起延迟探测，等待对方同意…
          </span>
        </div>
        <button
          type="button"
          className="ll-btn sm"
          onClick={onDisconnect}
          data-testid="ping-cancel-request-button"
        >
          <X size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>取消</span>
        </button>
      </div>
    );
  }

  const effective = stats ?? ZERO_STATS;
  const hasSamples = effective.sampleCount > 0;
  const metrics: Array<{ label: string; value: string }> = [
    { label: "当前", value: formatMs(effective.currentRttMs) },
    { label: "平均", value: formatMs(effective.avgRttMs) },
    { label: "P95", value: formatMs(effective.p95RttMs) },
    { label: "抖动", value: formatMs(effective.jitterMs) },
    { label: "丢包", value: `${effective.lossPct.toFixed(1)}%` },
  ];

  return (
    <div
      role="region"
      aria-label="点对点延迟探测浮层"
      data-testid="ping-probe-overlay"
      style={{
        display: "flex",
        flexDirection: "column",
        gap: "var(--ll-space-3)",
        padding: "var(--ll-space-3) var(--ll-space-4)",
        borderRadius: "var(--ll-radius-md)",
        border: "1px solid var(--ll-border-strong)",
        background: "var(--ll-bg-surface)",
        color: "var(--ll-ink)",
        boxShadow: "var(--ll-shadow-popover)",
        minWidth: "280px",
      }}
    >
      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          gap: "var(--ll-space-3)",
        }}
      >
        <div style={{ display: "flex", alignItems: "center", gap: "var(--ll-space-2)" }}>
          <span className="ll-dot" aria-hidden="true" />
          <Activity size={15} strokeWidth={1.75} aria-hidden="true" />
          <span
            style={{
              fontSize: "var(--ll-text-sm)",
              fontWeight: "var(--ll-weight-semibold)",
            }}
          >
            延迟探测 · {peerNickname}
          </span>
        </div>

        <button
          type="button"
          className="ll-btn sm danger"
          onClick={onDisconnect}
          data-testid="ping-disconnect-button"
        >
          <Power size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>立即断开（F8）</span>
        </button>
      </div>

      <div
        style={{
          display: "grid",
          gridTemplateColumns: "repeat(5, minmax(0, 1fr))",
          gap: "var(--ll-space-2)",
        }}
      >
        {metrics.map((m) => (
          <div
            key={m.label}
            style={{
              display: "flex",
              flexDirection: "column",
              gap: "2px",
              padding: "var(--ll-space-2)",
              borderRadius: "var(--ll-radius-xs)",
              border: "1px solid var(--ll-border-subtle)",
              background: "var(--ll-bg-subtle)",
            }}
          >
            <span
              style={{
                fontSize: "var(--ll-text-xs)",
                color: "var(--ll-ink-muted)",
                fontWeight: "var(--ll-weight-medium)",
              }}
            >
              {m.label}
            </span>
            <span
              className="mono tabular-nums"
              style={{
                fontSize: "var(--ll-text-sm)",
                color: "var(--ll-ink)",
                fontWeight: "var(--ll-weight-semibold)",
              }}
            >
              {hasSamples ? m.value : "—"}
            </span>
          </div>
        ))}
      </div>
    </div>
  );
}
