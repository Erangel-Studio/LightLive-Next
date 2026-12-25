import { Clock, ShieldCheck } from "lucide-react";
import { useEffect, useState } from "react";

export interface WaitingLobbyViewProps {
  expiresAtMs: number;
  onCancel: () => void;
  statusMessage?: string;
  nowMs?: number;
}

export function WaitingLobbyView({
  expiresAtMs,
  onCancel,
  statusMessage = "正在等待房内成员同意加入…",
  nowMs: externalNowMs,
}: WaitingLobbyViewProps) {
  const [internalNowMs, setInternalNowMs] = useState(() => Date.now());
  const nowMs = externalNowMs ?? internalNowMs;

  useEffect(() => {
    if (externalNowMs !== undefined) return;
    setInternalNowMs(Date.now());
    const timer = setInterval(() => setInternalNowMs(Date.now()), 250);
    return () => clearInterval(timer);
  }, [expiresAtMs, externalNowMs]);

  const remainingSec = Math.max(0, Math.ceil((expiresAtMs - nowMs) / 1000));

  return (
    <main
      data-testid="waiting-lobby-view"
      aria-label="等待审批大厅"
      style={{
        width: "100%",
        height: "100%",
        display: "flex",
        alignItems: "center",
        justifyContent: "center",
        padding: "var(--ll-space-6)",
        background: "var(--ll-bg-canvas)",
      }}
    >
      <section
        style={{
          width: "100%",
          maxWidth: "420px",
          display: "flex",
          flexDirection: "column",
          alignItems: "center",
          textAlign: "center",
          gap: "var(--ll-space-4)",
          padding: "var(--ll-space-6)",
          borderRadius: "var(--ll-radius-lg)",
          border: "1px solid var(--ll-border)",
          background: "var(--ll-bg-surface)",
          boxShadow: "var(--ll-shadow-popover)",
        }}
      >
        <div
          style={{
            width: "48px",
            height: "48px",
            borderRadius: "var(--ll-radius-pill)",
            display: "flex",
            alignItems: "center",
            justifyContent: "center",
            background: "var(--ll-accent-soft)",
            border: "1px solid var(--ll-accent-soft-border)",
            color: "var(--ll-accent-ink)",
          }}
        >
          <ShieldCheck size={22} strokeWidth={1.75} aria-hidden="true" />
        </div>

        <div style={{ display: "flex", flexDirection: "column", gap: "var(--ll-space-2)" }}>
          <h1
            style={{
              margin: 0,
              fontSize: "var(--ll-text-lg)",
              fontWeight: "var(--ll-weight-semibold)",
              color: "var(--ll-ink)",
            }}
          >
            {statusMessage}
          </h1>
          <p
            style={{
              margin: 0,
              fontSize: "var(--ll-text-sm)",
              color: "var(--ll-ink-secondary)",
            }}
          >
            在房内成员同意前，当前页面不会加载或接收任何房间音视频及成员信息。
          </p>
        </div>

        <div
          className="ll-pill warn mono tabular-nums"
          data-testid="waiting-lobby-countdown"
          aria-live="polite"
        >
          <Clock size={13} strokeWidth={1.75} aria-hidden="true" />
          <span>
            {remainingSec > 0 ? `等待超时倒计时：${remainingSec}s` : "等待已超时，请重新尝试加入"}
          </span>
        </div>

        <button
          type="button"
          className="ll-btn"
          data-testid="waiting-lobby-cancel-btn"
          onClick={onCancel}
          style={{ minWidth: "140px" }}
        >
          取消等待
        </button>
      </section>
    </main>
  );
}
