import { Check, Clock, ShieldAlert, UserPlus, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";

export interface PendingEntryGuest {
  requestId: string;
  nickname: string;
  platform: "windows" | "macos";
  expiresAtMs: number;
}

export interface EntryApprovalBannerProps {
  requests: PendingEntryGuest[];
  onApprove: (requestId: string) => Promise<void> | void;
  onDeny: (requestId: string) => Promise<void> | void;
  nowMs?: number;
}

function formatPlatformLabel(platform: "windows" | "macos"): string {
  return platform === "macos" ? "macOS" : "Windows";
}

export function EntryApprovalBanner({
  requests,
  onApprove,
  onDeny,
  nowMs: externalNowMs,
}: EntryApprovalBannerProps) {
  const [busyRequestId, setBusyRequestId] = useState<string | null>(null);
  const [internalNowMs, setInternalNowMs] = useState(() => Date.now());
  const denyBtnRef = useRef<HTMLButtonElement | null>(null);

  const current = requests[0] ?? null;
  const nowMs = externalNowMs ?? internalNowMs;

  // Explicit initial keyboard focus on the Deny button (safety default)
  useEffect(() => {
    if (!current) return;
    denyBtnRef.current?.focus();
    const raf =
      typeof requestAnimationFrame === "function"
        ? requestAnimationFrame(() => denyBtnRef.current?.focus())
        : null;
    return () => {
      if (raf !== null && typeof cancelAnimationFrame === "function") {
        cancelAnimationFrame(raf);
      }
    };
  }, [current?.requestId]);

  useEffect(() => {
    if (!current || externalNowMs !== undefined) return;
    setInternalNowMs(Date.now());
    const timer = setInterval(() => setInternalNowMs(Date.now()), 250);
    return () => clearInterval(timer);
  }, [current?.requestId, externalNowMs]);

  if (!current) {
    return null;
  }

  const remainingSec = Math.max(0, Math.ceil((current.expiresAtMs - nowMs) / 1000));
  const isBusy = busyRequestId === current.requestId || remainingSec === 0;
  const queuedMore = Math.max(0, requests.length - 1);

  const handleDeny = async () => {
    setBusyRequestId(current.requestId);
    try {
      await onDeny(current.requestId);
    } finally {
      setBusyRequestId(null);
    }
  };

  const handleApprove = async () => {
    setBusyRequestId(current.requestId);
    try {
      await onApprove(current.requestId);
    } finally {
      setBusyRequestId(null);
    }
  };

  return (
    <div
      className="ll-banner warn"
      role="region"
      aria-label="入房审批请求"
      data-testid="entry-approval-banner"
    >
      <div
        style={{
          display: "flex",
          alignItems: "center",
          gap: "10px",
          minWidth: 0,
          flexWrap: "wrap",
        }}
      >
        <UserPlus size={16} strokeWidth={1.75} aria-hidden="true" />
        <span style={{ fontWeight: "var(--ll-weight-semibold)" }}>
          {current.nickname} 申请加入房间
        </span>
        <span className="ll-pill" data-testid="entry-guest-platform">
          {formatPlatformLabel(current.platform)}
        </span>
        <span
          className="ll-pill warn mono tabular-nums"
          data-testid="entry-approval-countdown"
        >
          <Clock size={12} strokeWidth={1.75} aria-hidden="true" />
          <span>剩余 {remainingSec}s</span>
        </span>
        {queuedMore > 0 && (
          <span className="ll-pill">另有 {queuedMore} 人等待</span>
        )}
        <span
          style={{
            display: "inline-flex",
            alignItems: "center",
            gap: "4px",
            fontSize: "var(--ll-text-sm)",
            color: "var(--ll-warn-ink)",
          }}
        >
          <ShieldAlert size={13} strokeWidth={1.75} aria-hidden="true" />
          <span>批准前对方无法接收任何音视频或房间信息</span>
        </span>
      </div>

      <div style={{ display: "flex", alignItems: "center", gap: "8px", flex: "none" }}>
        <button
          ref={denyBtnRef}
          type="button"
          className="ll-btn sm danger"
          disabled={isBusy}
          data-testid="entry-deny-btn"
          onClick={() => void handleDeny()}
        >
          <X size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>拒绝</span>
        </button>

        <button
          type="button"
          className="ll-btn sm primary"
          disabled={isBusy}
          data-testid="entry-approve-btn"
          onClick={() => void handleApprove()}
        >
          <Check size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>允许进入</span>
        </button>
      </div>
    </div>
  );
}
