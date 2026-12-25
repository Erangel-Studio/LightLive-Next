import * as Dialog from "@radix-ui/react-dialog";
import { Check, Clock, Copy, KeyRound, ShieldCheck, Trash2, X } from "lucide-react";
import { useEffect, useState } from "react";

export interface ActiveInviteItem {
  code: string;
  createdAtMs: number;
  expiresAtMs: number;
  maxUses: number;
  uses: number;
  requireApproval: boolean;
}

export interface CreateInviteOptions {
  ttlSec: number;
  maxUses: number;
  requireApproval: boolean;
}

export interface InviteCodeModalProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  invites: ActiveInviteItem[];
  entryApprovalEnabled: boolean;
  onCreateInvite: (
    opts: CreateInviteOptions,
  ) => Promise<ActiveInviteItem | void> | ActiveInviteItem | void;
  onRevokeInvite: (code: string) => Promise<void> | void;
  onToggleEntryApproval: (enabled: boolean) => Promise<void> | void;
  onCopyCode?: (code: string) => Promise<void> | void;
  nowMs?: number;
}

const TTL_OPTIONS: ReadonlyArray<{ value: number; label: string }> = [
  { value: 600, label: "10分钟" },
  { value: 1800, label: "30分钟" },
  { value: 3600, label: "1小时" },
];

const MAX_USES_OPTIONS: ReadonlyArray<{ value: number; label: string }> = [
  { value: 1, label: "一次性" },
  { value: 2, label: "最多2人" },
];

function formatRemainingTime(expiresAtMs: number, nowMs: number): string {
  const remainingSec = Math.max(0, Math.ceil((expiresAtMs - nowMs) / 1000));
  if (remainingSec <= 0) return "即将失效";
  const mins = Math.floor(remainingSec / 60);
  const secs = remainingSec % 60;
  if (mins >= 60) {
    const hrs = Math.floor(mins / 60);
    const remMins = mins % 60;
    return remMins > 0 ? `剩余 ${hrs}小时${remMins}分` : `剩余 ${hrs}小时`;
  }
  if (mins > 0) {
    return `剩余 ${mins}分${String(secs).padStart(2, "0")}秒`;
  }
  return `剩余 ${secs}秒`;
}

export function InviteCodeModal({
  open,
  onOpenChange,
  invites,
  entryApprovalEnabled,
  onCreateInvite,
  onRevokeInvite,
  onToggleEntryApproval,
  onCopyCode,
  nowMs: externalNowMs,
}: InviteCodeModalProps) {
  const [ttlSec, setTtlSec] = useState<number>(600);
  const [maxUses, setMaxUses] = useState<number>(1);
  const [requireApproval, setRequireApproval] = useState<boolean>(false);
  const [creating, setCreating] = useState(false);
  const [togglingApproval, setTogglingApproval] = useState(false);
  const [revokingCode, setRevokingCode] = useState<string | null>(null);
  const [copiedCode, setCopiedCode] = useState<string | null>(null);
  const [internalNowMs, setInternalNowMs] = useState(() => Date.now());

  const nowMs = externalNowMs ?? internalNowMs;

  useEffect(() => {
    if (!open || externalNowMs !== undefined) return;
    setInternalNowMs(Date.now());
    const timer = setInterval(() => setInternalNowMs(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [open, externalNowMs]);

  useEffect(() => {
    if (!copiedCode) return;
    const timer = setTimeout(() => setCopiedCode(null), 2000);
    return () => clearTimeout(timer);
  }, [copiedCode]);

  const handleCreate = async () => {
    setCreating(true);
    try {
      await onCreateInvite({
        ttlSec,
        maxUses,
        requireApproval: entryApprovalEnabled || requireApproval,
      });
    } finally {
      setCreating(false);
    }
  };

  const handleRevoke = async (code: string) => {
    setRevokingCode(code);
    try {
      await onRevokeInvite(code);
    } finally {
      setRevokingCode(null);
    }
  };

  const handleToggleApproval = async (next: boolean) => {
    setTogglingApproval(true);
    try {
      await onToggleEntryApproval(next);
    } finally {
      setTogglingApproval(false);
    }
  };

  const handleCopy = async (code: string) => {
    if (onCopyCode) {
      await onCopyCode(code);
    } else if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(code);
    }
    setCopiedCode(code);
  };

  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content
          className="ll-modal-content"
          data-testid="invite-code-modal"
          style={{ maxWidth: "520px" }}
        >
          <div className="ll-modal-header">
            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              <KeyRound
                size={16}
                strokeWidth={1.75}
                style={{ color: "var(--ll-accent)" }}
                aria-hidden="true"
              />
              <Dialog.Title className="ll-modal-title">临时邀请与入房审批</Dialog.Title>
            </div>
            <Dialog.Close asChild>
              <button
                type="button"
                className="ll-btn ghost icon-only sm"
                aria-label="关闭邀请弹窗"
              >
                <X size={16} strokeWidth={1.75} aria-hidden="true" />
              </button>
            </Dialog.Close>
          </div>

          <div className="ll-modal-body" style={{ gap: "16px" }}>
            <Dialog.Description
              style={{
                margin: 0,
                color: "var(--ll-ink-secondary)",
                fontSize: "var(--ll-text-sm)",
              }}
            >
              生成一次性或限时邀请码分享给好友。好友需同时输入房间密钥与邀请码；房间关闭后所有未使用的邀请码将自动销毁。
            </Dialog.Description>

            {/* Room-level entry approval toggle */}
            <label
              style={{
                display: "flex",
                alignItems: "flex-start",
                gap: "10px",
                padding: "12px",
                borderRadius: "var(--ll-radius-sm)",
                border: "1px solid var(--ll-border)",
                background: "var(--ll-bg-subtle)",
                cursor: togglingApproval ? "not-allowed" : "pointer",
              }}
            >
              <input
                type="checkbox"
                checked={entryApprovalEnabled}
                disabled={togglingApproval}
                aria-label="新成员入房需房内成员审批"
                data-testid="entry-approval-toggle"
                onChange={(e) => void handleToggleApproval(e.target.checked)}
                style={{ marginTop: "3px" }}
              />
              <div style={{ display: "flex", flexDirection: "column", gap: "2px", minWidth: 0 }}>
                <span
                  style={{
                    display: "inline-flex",
                    alignItems: "center",
                    gap: "6px",
                    fontWeight: "var(--ll-weight-semibold)",
                    color: "var(--ll-ink)",
                  }}
                >
                  <ShieldCheck
                    size={15}
                    strokeWidth={1.75}
                    style={{ color: "var(--ll-accent)" }}
                    aria-hidden="true"
                  />
                  <span>新成员入房需房内成员审批</span>
                </span>
                <span
                  style={{
                    fontSize: "var(--ll-text-sm)",
                    color: "var(--ll-ink-muted)",
                  }}
                >
                  开启后，新访客会先进入等待大厅，在房内成员点击允许前不会接收任何音视频或房间信息。
                </span>
              </div>
            </label>

            {/* Invite creation controls */}
            <div
              style={{
                display: "flex",
                flexDirection: "column",
                gap: "12px",
                padding: "12px",
                borderRadius: "var(--ll-radius-sm)",
                border: "1px solid var(--ll-border)",
                background: "var(--ll-bg-surface)",
              }}
            >
              <div
                style={{
                  display: "grid",
                  gridTemplateColumns: "1fr 1fr",
                  gap: "12px",
                }}
              >
                <div className="ll-field">
                  <label className="ll-field-label" htmlFor="invite-ttl-select">
                    有效期
                  </label>
                  <select
                    id="invite-ttl-select"
                    className="ll-select"
                    value={ttlSec}
                    disabled={creating}
                    onChange={(e) => setTtlSec(Number(e.target.value))}
                  >
                    {TTL_OPTIONS.map((opt) => (
                      <option key={opt.value} value={opt.value}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                </div>

                <div className="ll-field">
                  <label className="ll-field-label" htmlFor="invite-max-uses-select">
                    可用次数
                  </label>
                  <select
                    id="invite-max-uses-select"
                    className="ll-select"
                    value={maxUses}
                    disabled={creating}
                    onChange={(e) => setMaxUses(Number(e.target.value))}
                  >
                    {MAX_USES_OPTIONS.map((opt) => (
                      <option key={opt.value} value={opt.value}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                </div>
              </div>

              <div
                style={{
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "space-between",
                  gap: "12px",
                  flexWrap: "wrap",
                }}
              >
                <label
                  style={{
                    display: "inline-flex",
                    alignItems: "center",
                    gap: "8px",
                    fontSize: "var(--ll-text-sm)",
                    color: "var(--ll-ink-secondary)",
                    cursor: entryApprovalEnabled || creating ? "not-allowed" : "pointer",
                  }}
                >
                  <input
                    type="checkbox"
                    checked={entryApprovalEnabled || requireApproval}
                    disabled={entryApprovalEnabled || creating}
                    onChange={(e) => setRequireApproval(e.target.checked)}
                  />
                  <span>此邀请码入房需审批</span>
                </label>

                <button
                  type="button"
                  className="ll-btn primary sm"
                  disabled={creating}
                  data-testid="create-invite-btn"
                  onClick={() => void handleCreate()}
                >
                  <KeyRound size={14} strokeWidth={1.75} aria-hidden="true" />
                  <span>{creating ? "生成中…" : "生成邀请码"}</span>
                </button>
              </div>
            </div>

            {/* Active invite codes list */}
            <div style={{ display: "flex", flexDirection: "column", gap: "8px" }}>
              <div
                style={{
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "space-between",
                }}
              >
                <span className="ll-field-label">生效中的邀请码（{invites.length}）</span>
              </div>

              {invites.length === 0 ? (
                <div
                  style={{
                    padding: "16px",
                    borderRadius: "var(--ll-radius-sm)",
                    border: "1px dashed var(--ll-border-strong)",
                    background: "var(--ll-bg-subtle)",
                    color: "var(--ll-ink-muted)",
                    fontSize: "var(--ll-text-sm)",
                    textAlign: "center",
                  }}
                >
                  暂无生效中的邀请码，点击上方「生成邀请码」即可创建。
                </div>
              ) : (
                <ul
                  style={{
                    listStyle: "none",
                    margin: 0,
                    padding: 0,
                    display: "flex",
                    flexDirection: "column",
                    gap: "8px",
                    maxHeight: "220px",
                    overflowY: "auto",
                  }}
                >
                  {invites.map((item) => {
                    const remainingUses = Math.max(0, item.maxUses - item.uses);
                    const isCopied = copiedCode === item.code;
                    const isRevoking = revokingCode === item.code;
                    return (
                      <li
                        key={item.code}
                        data-testid={`invite-item-${item.code}`}
                        style={{
                          display: "flex",
                          alignItems: "center",
                          justifyContent: "space-between",
                          gap: "10px",
                          padding: "10px 12px",
                          borderRadius: "var(--ll-radius-sm)",
                          border: "1px solid var(--ll-border)",
                          background: "var(--ll-bg-subtle)",
                        }}
                      >
                        <div
                          style={{
                            display: "flex",
                            flexDirection: "column",
                            gap: "4px",
                            minWidth: 0,
                          }}
                        >
                          <div style={{ display: "flex", alignItems: "center", gap: "8px", flexWrap: "wrap" }}>
                            <span
                              className="mono"
                              style={{
                                fontWeight: "var(--ll-weight-semibold)",
                                color: "var(--ll-ink)",
                                letterSpacing: "0.04em",
                              }}
                            >
                              {item.code}
                            </span>
                            {(item.requireApproval || entryApprovalEnabled) && (
                              <span className="ll-pill accent">需审批</span>
                            )}
                          </div>
                          <div
                            className="tabular-nums"
                            style={{
                              display: "inline-flex",
                              alignItems: "center",
                              gap: "10px",
                              fontSize: "var(--ll-text-xs)",
                              color: "var(--ll-ink-muted)",
                            }}
                          >
                            <span style={{ display: "inline-flex", alignItems: "center", gap: "4px" }}>
                              <Clock size={12} strokeWidth={1.75} aria-hidden="true" />
                              {formatRemainingTime(item.expiresAtMs, nowMs)}
                            </span>
                            <span>
                              剩余 {remainingUses}/{item.maxUses} 次
                            </span>
                          </div>
                        </div>

                        <div style={{ display: "flex", alignItems: "center", gap: "6px", flex: "none" }}>
                          <button
                            type="button"
                            className="ll-btn sm"
                            onClick={() => void handleCopy(item.code)}
                            aria-label={`复制邀请码 ${item.code}`}
                          >
                            {isCopied ? (
                              <>
                                <Check size={13} strokeWidth={1.75} aria-hidden="true" />
                                <span>已复制</span>
                              </>
                            ) : (
                              <>
                                <Copy size={13} strokeWidth={1.75} aria-hidden="true" />
                                <span>复制</span>
                              </>
                            )}
                          </button>

                          <button
                            type="button"
                            className="ll-btn sm danger"
                            disabled={isRevoking}
                            onClick={() => void handleRevoke(item.code)}
                            aria-label={`撤销邀请码 ${item.code}`}
                          >
                            <Trash2 size={13} strokeWidth={1.75} aria-hidden="true" />
                            <span>撤销</span>
                          </button>
                        </div>
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
          </div>

          <div className="ll-modal-footer">
            <Dialog.Close asChild>
              <button type="button" className="ll-btn sm">
                完成
              </button>
            </Dialog.Close>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
