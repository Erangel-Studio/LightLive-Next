import * as Dialog from "@radix-ui/react-dialog";
import { FileText, ShieldCheck, Trash2, Upload } from "lucide-react";
import { useEffect, useRef, useState } from "react";

export type CrashUploadDecision = "deny" | "allow_once" | "always_allow";

export interface CrashSummaryPreview {
  id: string;
  createdAtMs: number;
  appVersion: string;
  platform: string;
  panicLocation: string;
  sanitizedMessage: string;
  backtraceFrames: string[];
}

export interface CrashConsentModalProps {
  open: boolean;
  summary: CrashSummaryPreview | null;
  localReports?: CrashSummaryPreview[];
  localReportCount?: number;
  submitting?: boolean;
  uploadAvailable?: boolean;
  onDecision: (decision: CrashUploadDecision) => void;
  onViewLocalLogs?: () => void;
  onClearLocalLogs?: () => void;
  onClose?: () => void;
}

function formatTimestamp(ms: number): string {
  try {
    return new Date(ms).toLocaleString("zh-CN", { hour12: false });
  } catch {
    return String(ms);
  }
}

export function CrashConsentModal({
  open,
  summary,
  localReports = [],
  localReportCount,
  submitting = false,
  uploadAvailable = true,
  onDecision,
  onViewLocalLogs,
  onClearLocalLogs,
  onClose,
}: CrashConsentModalProps) {
  const denyBtnRef = useRef<HTMLButtonElement | null>(null);
  const [showLocalLogList, setShowLocalLogList] = useState(false);

  const count = localReportCount ?? Math.max(localReports.length, summary ? 1 : 0);

  // Enforce explicit default keyboard focus on「不上传」(safe privacy-first default).
  useEffect(() => {
    if (!open) {
      setShowLocalLogList(false);
      return;
    }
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
  }, [open, summary?.id]);

  if (!open || !summary) {
    return null;
  }

  const handleDismissAsDeny = () => {
    if (submitting) return;
    onDecision("deny");
    onClose?.();
  };

  return (
    <Dialog.Root
      open={open}
      onOpenChange={(nextOpen) => {
        if (!nextOpen) {
          handleDismissAsDeny();
        }
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content
          className="ll-modal-content wide"
          data-testid="crash-consent-modal"
          onOpenAutoFocus={(e) => {
            e.preventDefault();
            denyBtnRef.current?.focus();
          }}
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            handleDismissAsDeny();
          }}
        >
          <div className="ll-modal-header">
            <div style={{ display: "flex", alignItems: "center", gap: "var(--ll-space-2)" }}>
              <ShieldCheck
                size={16}
                strokeWidth={1.75}
                style={{ color: "var(--ll-accent)" }}
                aria-hidden="true"
              />
              <Dialog.Title className="ll-modal-title">
                {uploadAvailable ? "本地崩溃摘要 · 是否上报？" : "本地崩溃摘要（上传服务未开放）"}
              </Dialog.Title>
            </div>
            <span className="ll-pill accent">默认仅存本地</span>
          </div>

          <div
            className="ll-modal-body"
            style={{
              display: "flex",
              flexDirection: "column",
              gap: "var(--ll-space-3)",
            }}
          >
            <Dialog.Description
              style={{
                margin: 0,
                fontSize: "var(--ll-text-sm)",
                color: "var(--ll-ink-secondary)",
              }}
            >
              {uploadAvailable ? "轻播默认不会自动上传任何崩溃记录。你可以先预览下方脱敏内容，再决定是否提交以协助排查问题。" : "本版本仅保存本地崩溃摘要，尚未提供上传服务。"}
            </Dialog.Description>

            {/* Privacy Guarantee Banner */}
            <div
              data-testid="crash-sanitized-notice"
              style={{
                display: "flex",
                alignItems: "center",
                gap: "var(--ll-space-2)",
                padding: "var(--ll-space-2) var(--ll-space-3)",
                borderRadius: "var(--ll-radius-sm)",
                background: "var(--ll-accent-soft)",
                border: "1px solid var(--ll-accent-soft-border)",
                color: "var(--ll-accent-ink)",
                fontSize: "var(--ll-text-sm)",
                fontWeight: "var(--ll-weight-medium)",
              }}
            >
              <ShieldCheck size={15} strokeWidth={1.75} aria-hidden="true" />
              <span>已脱敏，不含房间密钥、昵称、聊天内容与本机路径</span>
            </div>

            {/* Sanitized Crash Summary Preview */}
            <div
              data-testid="crash-summary-preview"
              style={{
                display: "flex",
                flexDirection: "column",
                gap: "var(--ll-space-2)",
                padding: "var(--ll-space-3)",
                borderRadius: "var(--ll-radius-sm)",
                background: "var(--ll-bg-subtle)",
                border: "1px solid var(--ll-border-subtle)",
              }}
            >
              <div
                style={{
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "space-between",
                  gap: "var(--ll-space-2)",
                  flexWrap: "wrap",
                  fontSize: "var(--ll-text-xs)",
                  color: "var(--ll-ink-muted)",
                }}
              >
                <span className="mono">
                  v{summary.appVersion} · {summary.platform} · {summary.panicLocation}
                </span>
                <span className="tabular-nums">
                  {formatTimestamp(summary.createdAtMs)}
                </span>
              </div>

              <pre
                className="mono"
                style={{
                  margin: 0,
                  padding: "var(--ll-space-2)",
                  borderRadius: "var(--ll-radius-xs)",
                  background: "var(--ll-bg-surface)",
                  border: "1px solid var(--ll-border)",
                  color: "var(--ll-ink)",
                  fontSize: "var(--ll-text-xs)",
                  whiteSpace: "pre-wrap",
                  wordBreak: "break-word",
                  maxHeight: "160px",
                  overflowY: "auto",
                }}
              >
                {summary.sanitizedMessage}
                {summary.backtraceFrames.length > 0
                  ? `\n\n${summary.backtraceFrames.join("\n")}`
                  : ""}
              </pre>
            </div>

            {/* Local Log Count & Management Controls */}
            <div
              style={{
                display: "flex",
                alignItems: "center",
                justifyContent: "space-between",
                gap: "var(--ll-space-2)",
                flexWrap: "wrap",
                padding: "var(--ll-space-2) var(--ll-space-3)",
                borderRadius: "var(--ll-radius-sm)",
                background: "var(--ll-bg-surface)",
                border: "1px solid var(--ll-border-subtle)",
              }}
            >
              <span
                className="tabular-nums"
                data-testid="local-crash-count"
                style={{
                  fontSize: "var(--ll-text-sm)",
                  color: "var(--ll-ink-secondary)",
                }}
              >
                本地已保存 {count} 条脱敏崩溃摘要（上限 20 条）
              </span>

              <div style={{ display: "flex", alignItems: "center", gap: "var(--ll-space-2)" }}>
                <button
                  type="button"
                  className="ll-btn sm"
                  disabled={submitting}
                  onClick={() => {
                    setShowLocalLogList((prev) => !prev);
                    onViewLocalLogs?.();
                  }}
                >
                  <FileText size={13} strokeWidth={1.75} aria-hidden="true" />
                  <span>查看本地日志</span>
                </button>
                <button
                  type="button"
                  className="ll-btn sm ghost"
                  disabled={submitting || count === 0}
                  onClick={() => onClearLocalLogs?.()}
                >
                  <Trash2 size={13} strokeWidth={1.75} aria-hidden="true" />
                  <span>清空本地日志</span>
                </button>
              </div>
            </div>

            {/* Optional Expandable Local Log List */}
            {showLocalLogList && (
              <div
                data-testid="local-crash-log-list"
                style={{
                  display: "flex",
                  flexDirection: "column",
                  gap: "6px",
                  padding: "var(--ll-space-2) var(--ll-space-3)",
                  borderRadius: "var(--ll-radius-sm)",
                  background: "var(--ll-bg-subtle)",
                  border: "1px solid var(--ll-border-subtle)",
                  maxHeight: "120px",
                  overflowY: "auto",
                  fontSize: "var(--ll-text-xs)",
                  color: "var(--ll-ink-secondary)",
                }}
              >
                {localReports.length > 0 ? (
                  localReports.map((item) => (
                    <div
                      key={item.id}
                      style={{
                        display: "flex",
                        justifyContent: "space-between",
                        gap: "var(--ll-space-2)",
                      }}
                    >
                      <span className="truncate mono">
                        [{item.appVersion}] {item.panicLocation}: {item.sanitizedMessage}
                      </span>
                      <span className="tabular-nums" style={{ flex: "none" }}>
                        {formatTimestamp(item.createdAtMs)}
                      </span>
                    </div>
                  ))
                ) : (
                  <span>当前展示即为最新本地脱敏记录。</span>
                )}
              </div>
            )}
          </div>

          {/* Exact 3-Choice Opt-In Footer with Default Focus on「不上传」 */}
          <div
            className="ll-modal-footer"
            style={{
              display: "flex",
              alignItems: "center",
              justifyContent: "flex-end",
              gap: "var(--ll-space-2)",
              flexWrap: "wrap",
            }}
          >
            <button
              ref={denyBtnRef}
              type="button"
              className="ll-btn"
              disabled={submitting}
              onClick={() => onDecision("deny")}
            >
              不上传
            </button>
            <button
              type="button"
              className="ll-btn accent-soft"
              disabled={submitting || !uploadAvailable}
              onClick={() => onDecision("allow_once")}
            >
              <Upload size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>仅本次上传</span>
            </button>
            <button
              type="button"
              className="ll-btn primary"
              disabled={submitting || !uploadAvailable}
              onClick={() => onDecision("always_allow")}
            >
              始终允许自动上传
            </button>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
