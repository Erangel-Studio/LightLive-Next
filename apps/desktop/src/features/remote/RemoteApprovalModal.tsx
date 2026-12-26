import * as Dialog from "@radix-ui/react-dialog";
import { Gamepad2, Monitor, MousePointer2, ShieldAlert } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { ipcClient, isTauriRuntime } from "../../ipc/client";
import {
  CONTROL_SCOPE_GAMEPAD,
  CONTROL_SCOPE_KM,
  CONTROL_SCOPE_NONE,
  extractErrorMessage,
  type CaptureSourceInfo,
} from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";
import { getEmergencyHotkeyLabel } from "./utils";
import { NativeControlReadinessNotice, useNativeControlReadiness } from "./NativeControlReadiness";

export function RemoteApprovalModal() {
  const snapshot = useAppStore((s) => s.snapshot);
  const platform = useAppStore((s) => s.platform);
  const showToast = useAppStore((s) => s.showToast);

  const pending = snapshot.coord?.control.pendingRequest ?? null;
  const selfPeerId = snapshot.selfPeerId;
  const isIncomingForSelf = Boolean(
    pending &&
      selfPeerId &&
      pending.targetPeerId === selfPeerId &&
      (snapshot.localControl.viewMode === "incoming_approval" ||
        snapshot.coord?.control.status === "pending"),
  );

  const requestedScope = pending?.requestedScope ?? CONTROL_SCOPE_NONE;
  const kmRequested = (requestedScope & CONTROL_SCOPE_KM) !== 0;
  const gamepadRequested = (requestedScope & CONTROL_SCOPE_GAMEPAD) !== 0;

  const [allowKm, setAllowKm] = useState(kmRequested);
  const [allowGamepad, setAllowGamepad] = useState(gamepadRequested);
  const [blockFuture, setBlockFuture] = useState(false);
  const [displays, setDisplays] = useState<CaptureSourceInfo[]>([]);
  const [selectedDisplayId, setSelectedDisplayId] = useState<string>("");
  const [submitting, setSubmitting] = useState(false);
  const [nowMs, setNowMs] = useState(() => Date.now());

  const rejectBtnRef = useRef<HTMLButtonElement | null>(null);

  const share = snapshot.coord?.share;
  const existingDisplayId =
    share?.status === "active" && share.sourceKind === "display"
      ? share.sourceDisplayId
      : null;

  const nativeRuntime = isTauriRuntime();
  const readiness = useNativeControlReadiness(isIncomingForSelf && nativeRuntime);
  const canNativeApprove = !nativeRuntime || Boolean(snapshot.phase === "active" && existingDisplayId && share?.sharerPeerId === selfPeerId && readiness.ready);

  // Reset scope checkboxes (strictly bounded by requestedScope) when a new request arrives
  useEffect(() => {
    if (!isIncomingForSelf || !pending) return;
    setAllowKm((pending.requestedScope & CONTROL_SCOPE_KM) !== 0);
    setAllowGamepad(!isTauriRuntime() && (pending.requestedScope & CONTROL_SCOPE_GAMEPAD) !== 0);
    setBlockFuture(false);
    setSubmitting(false);
    setNowMs(Date.now());
  }, [isIncomingForSelf, pending?.requestId, pending?.requestedScope]);

  // Explicit initial keyboard focus on the Reject button (safety requirement)
  useEffect(() => {
    if (!isIncomingForSelf) return;
    rejectBtnRef.current?.focus();
    const raf =
      typeof requestAnimationFrame === "function"
        ? requestAnimationFrame(() => rejectBtnRef.current?.focus())
        : null;
    return () => {
      if (raf !== null && typeof cancelAnimationFrame === "function") {
        cancelAnimationFrame(raf);
      }
    };
  }, [isIncomingForSelf, pending?.requestId]);

  // Live 30s countdown timer
  useEffect(() => {
    if (!isIncomingForSelf || !pending) return;
    const timer = setInterval(() => setNowMs(Date.now()), 250);
    return () => clearInterval(timer);
  }, [isIncomingForSelf, pending?.requestId]);

  // Load displays when host isn't already sharing a full display
  useEffect(() => {
    if (!isIncomingForSelf) return;
    if (existingDisplayId || isTauriRuntime()) {
      setSelectedDisplayId(existingDisplayId ?? "");
      return;
    }
    let cancelled = false;
    void ipcClient.shareListSources().then((sources) => {
      if (cancelled) return;
      const displayList = sources.filter((src) => src.kind === "display");
      setDisplays(displayList);
      const primary = displayList.find((d) => d.isPrimary) ?? displayList[0];
      setSelectedDisplayId(primary?.id ?? "");
    }).catch((err) => { if (!cancelled) showToast(extractErrorMessage(err), "warn"); });
    return () => {
      cancelled = true;
    };
  }, [isIncomingForSelf, existingDisplayId]);

  const requesterName = useMemo(() => {
    if (!pending || !snapshot.coord) return "好友";
    return (
      snapshot.coord.peers.find((p) => p.peerId === pending.requesterPeerId)
        ?.nickname ?? "好友"
    );
  }, [pending, snapshot.coord]);

  if (!isIncomingForSelf || !pending) {
    return null;
  }

  const remainingSec = Math.max(
    0,
    Math.ceil((pending.expiresAtMs - nowMs) / 1000),
  );
  const hotkey = getEmergencyHotkeyLabel(platform);

  // Structurally impossible to escalate beyond requestedScope
  const effectiveScope =
    ((allowKm && kmRequested ? CONTROL_SCOPE_KM : 0) |
      (!isTauriRuntime() && allowGamepad && gamepadRequested ? CONTROL_SCOPE_GAMEPAD : 0)) &
    requestedScope;

  const isDowngradedToShareOnly = effectiveScope === CONTROL_SCOPE_NONE;
  const activeDisplayId = existingDisplayId ?? (selectedDisplayId || null);

  const handleReject = async () => {
    setSubmitting(true);
    try {
      await ipcClient.ctrlDecide({
        requestId: pending.requestId,
        decision: "reject",
        grantedScope: CONTROL_SCOPE_NONE,
        blockFuture,
      });
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      setSubmitting(false);
    }
  };

  const handleDowngradeShareOnly = async () => {
    if (isTauriRuntime()) return;
    setSubmitting(true);
    try {
      await ipcClient.ctrlDecide({
        requestId: pending.requestId,
        decision: "downgrade_share_only",
        grantedScope: CONTROL_SCOPE_NONE,
        displayId: activeDisplayId,
      });
      showToast("已降级为仅共享观看，未开放远程控制权限", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      setSubmitting(false);
    }
  };

  const handleApprove = async () => {
    if (!canNativeApprove || remainingSec <= 0 || submitting) return;
    if (isDowngradedToShareOnly) {
      await handleDowngradeShareOnly();
      return;
    }
    setSubmitting(true);
    try {
      await ipcClient.ctrlDecide({
        requestId: pending.requestId,
        decision: "approve",
        grantedScope: effectiveScope,
        displayId:
          (effectiveScope & CONTROL_SCOPE_KM) !== 0 ? activeDisplayId : null,
      });
    } catch (err) {
      showToast(extractErrorMessage(err), "error");
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Dialog.Root
      open={isIncomingForSelf}
      onOpenChange={(open) => {
        if (!open && !submitting) {
          void handleReject();
        }
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content
          className="ll-modal-content"
          data-testid="remote-approval-modal"
          onOpenAutoFocus={(e) => {
            e.preventDefault();
            rejectBtnRef.current?.focus();
          }}
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            if (!submitting) {
              void handleReject();
            }
          }}
        >
          <div className="ll-modal-header">
            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              <MousePointer2
                size={16}
                strokeWidth={1.75}
                style={{ color: "var(--ll-control-accent)" }}
                aria-hidden="true"
              />
              <Dialog.Title className="ll-modal-title">
                远程控制权限申请
              </Dialog.Title>
            </div>
            <span
              className="ll-pill warn tabular-nums mono"
              data-testid="approval-countdown"
            >
              剩余 {remainingSec}s
            </span>
          </div>

          <div className="ll-modal-body">
            <Dialog.Description style={{ margin: 0, color: "var(--ll-ink)" }}>
              <strong>{requesterName}</strong> 请求远程控制你的电脑。你只能保留或缩减权限，也可直接降级为「仅共享观看」。
            </Dialog.Description>
            {nativeRuntime && <NativeControlReadinessNotice readiness={readiness} platform={platform}
              onError={(message) => showToast(message, "warn")} />}
            {nativeRuntime && (!existingDisplayId || share?.sharerPeerId !== selfPeerId) &&
              <div role="note" className="ll-field-error">原生键鼠控制仅支持自己共享完整显示器，不能在语音房或窗口分享时授权。</div>}

            <div className="ll-approval-warning" role="note">
              <div style={{ display: "flex", alignItems: "flex-start", gap: "8px" }}>
                <ShieldAlert
                  size={16}
                  strokeWidth={1.75}
                  style={{ flex: "none", marginTop: "2px" }}
                  aria-hidden="true"
                />
                <span>
                  授权后对方可查看并操作锁定显示器上的内容，请先收起密码、聊天或支付窗口。期间房间密钥将自动隐藏，随时可按{" "}
                  <strong className="mono">{hotkey}</strong> 立即急停并释放全部按键。
                </span>
              </div>
            </div>

            <div style={{ display: "flex", flexDirection: "column", gap: "8px" }}>
              <div className="ll-field-label">可授予的权限（仅支持按申请范围降权）</div>

              <label
                className={`ll-scope-option${!kmRequested ? " is-disabled" : ""}`}
              >
                <input
                  type="checkbox"
                  checked={kmRequested && allowKm}
                  disabled={!kmRequested || submitting}
                  onChange={(e) => {
                    if (!kmRequested) return;
                    setAllowKm(e.target.checked);
                  }}
                />
                <div style={{ display: "flex", flexDirection: "column", gap: "2px" }}>
                  <span
                    style={{
                      display: "inline-flex",
                      alignItems: "center",
                      gap: "6px",
                      fontWeight: "var(--ll-weight-medium)",
                    }}
                  >
                    <MousePointer2 size={14} strokeWidth={1.75} aria-hidden="true" />
                    <span>键鼠远程控制</span>
                  </span>
                  <span style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-muted)" }}>
                    {kmRequested
                      ? "允许对方在锁定的完整显示器内操作鼠标与键盘"
                      : "对方未申请键鼠权限（不可向上勾选提权）"}
                  </span>
                </div>
              </label>

              <label
                className={`ll-scope-option${!gamepadRequested ? " is-disabled" : ""}`}
              >
                <input
                  type="checkbox"
                  checked={!isTauriRuntime() && gamepadRequested && allowGamepad}
                  disabled={isTauriRuntime() || !gamepadRequested || submitting}
                  onChange={(e) => {
                    if (!gamepadRequested) return;
                    setAllowGamepad(e.target.checked);
                  }}
                />
                <div style={{ display: "flex", flexDirection: "column", gap: "2px" }}>
                  <span
                    style={{
                      display: "inline-flex",
                      alignItems: "center",
                      gap: "6px",
                      fontWeight: "var(--ll-weight-medium)",
                    }}
                  >
                    <Gamepad2 size={14} strokeWidth={1.75} aria-hidden="true" />
                    <span>手柄远程控制</span>
                  </span>
                  <span style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-muted)" }}>
                    {gamepadRequested
                      ? "允许对方接入虚拟手柄参与游戏操作"
                      : "对方未申请手柄权限（不可向上勾选提权）"}
                  </span>
                </div>
              </label>
            </div>

            {kmRequested && allowKm && !existingDisplayId && displays.length > 0 && (
              <div className="ll-field">
                <label className="ll-field-label" htmlFor="approval-display-select">
                  锁定共享显示器（键鼠控制仅限单块完整屏幕）
                </label>
                <select
                  id="approval-display-select"
                  className="ll-select"
                  value={selectedDisplayId}
                  onChange={(e) => setSelectedDisplayId(e.target.value)}
                >
                  {displays.map((d) => (
                    <option key={d.id} value={d.id}>
                      {d.name}
                    </option>
                  ))}
                </select>
              </div>
            )}

            <label
              style={{
                display: "inline-flex",
                alignItems: "center",
                gap: "8px",
                cursor: "pointer",
                fontSize: "var(--ll-text-sm)",
                color: "var(--ll-ink-secondary)",
              }}
            >
              <input
                type="checkbox"
                checked={blockFuture}
                disabled={submitting}
                onChange={(e) => setBlockFuture(e.target.checked)}
              />
              <span>本次入房不再接收该成员申请</span>
            </label>
          </div>

          <div className="ll-modal-footer">
            <button
              ref={rejectBtnRef}
              type="button"
              className="ll-btn danger"
              disabled={submitting}
              onClick={() => void handleReject()}
            >
              拒绝
            </button>
            <button
              type="button"
              className="ll-btn"
              disabled={submitting || isTauriRuntime()} title="远程授权安全闭环未通过验收"
              onClick={() => void handleDowngradeShareOnly()}
            >
              <Monitor size={15} strokeWidth={1.75} aria-hidden="true" />
              <span>仅共享观看</span>
            </button>
            <button
              type="button"
              className="ll-btn control"
              disabled={
                submitting || !canNativeApprove || remainingSec <= 0 || (isTauriRuntime() && isDowngradedToShareOnly) ||
                (!isDowngradedToShareOnly &&
                  (effectiveScope & CONTROL_SCOPE_KM) !== 0 &&
                  !activeDisplayId)
              }
              onClick={() => void handleApprove()}
            >
              {isDowngradedToShareOnly ? "仅共享观看（不开放控制）" : "同意授权"}
            </button>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
