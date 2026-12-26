import * as Dialog from "@radix-ui/react-dialog";
import { Gamepad2, MousePointer2, ShieldAlert, X } from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { ipcClient, isTauriRuntime } from "../../ipc/client";
import {
  CONTROL_SCOPE_GAMEPAD,
  CONTROL_SCOPE_KM,
  extractErrorMessage,
  type CaptureSourceInfo,
} from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";
import { getEmergencyHotkeyLabel } from "./utils";
import { NativeControlReadinessNotice, useNativeControlReadiness } from "./NativeControlReadiness";

export function HostGrantModal() {
  const open = useAppStore((s) => s.activeModal === "host_grant");
  const closeModal = useAppStore((s) => s.closeModal);
  const snapshot = useAppStore((s) => s.snapshot);
  const platform = useAppStore((s) => s.platform);
  const showToast = useAppStore((s) => s.showToast);

  const peers = snapshot.coord?.peers ?? [];
  const selfPeerId = snapshot.selfPeerId;
  const remotePeers = useMemo(
    () => peers.filter((p) => p.peerId !== selfPeerId),
    [peers, selfPeerId],
  );
  const selfPeer = useMemo(
    () => peers.find((p) => p.peerId === selfPeerId) ?? null,
    [peers, selfPeerId],
  );
  const share = snapshot.coord?.share;
  const existingDisplayId =
    share?.status === "active" && share.sourceKind === "display"
      ? share.sourceDisplayId
      : null;

  const [targetPeerId, setTargetPeerId] = useState<string>("");
  const [grantKm, setGrantKm] = useState(true);
  const [grantGamepad, setGrantGamepad] = useState(false);
  const [displays, setDisplays] = useState<CaptureSourceInfo[]>([]);
  const [selectedDisplayId, setSelectedDisplayId] = useState<string>("");
  const [submitting, setSubmitting] = useState(false);

  const canGamepad = !isTauriRuntime() && Boolean(selfPeer?.capabilities.canBeControlledGamepad);
  const nativeRuntime = isTauriRuntime();
  const readiness = useNativeControlReadiness(open && nativeRuntime);
  const canNativeGrant = !nativeRuntime || Boolean(snapshot.phase === "active" && existingDisplayId && share?.sharerPeerId === selfPeerId && readiness.ready);
  const hotkey = getEmergencyHotkeyLabel(platform);

  useEffect(() => {
    if (!open) return;
    setGrantKm(true);
    setGrantGamepad(false);
    setSubmitting(false);
  }, [open, snapshot.imgBaseUrl]);

  const remotePeerIds = remotePeers.map((p) => p.peerId).join("|");
  useEffect(() => {
    if (!open) { setTargetPeerId(""); return; }
    setTargetPeerId((current) => remotePeers.some((p) => p.peerId === current) ? current : remotePeers[0]?.peerId ?? "");
  }, [open, remotePeerIds]);

  useEffect(() => {
    if (!open) return;
    setDisplays([]);
    setSelectedDisplayId("");
    if (existingDisplayId || isTauriRuntime()) {
      setSelectedDisplayId(existingDisplayId ?? "");
      setDisplays([]);
      return;
    }

    let cancelled = false;
    void ipcClient.shareListSources().then((sources) => {
      if (cancelled) return;
      const list = sources.filter((s) => s.kind === "display");
      setDisplays(list);
      const primary = list.find((d) => d.isPrimary) ?? list[0];
      setSelectedDisplayId(primary?.id ?? "");
    }).catch((err) => { if (!cancelled) showToast(extractErrorMessage(err), "warn"); });
    return () => {
      cancelled = true;
    };
  }, [open, existingDisplayId, snapshot.imgBaseUrl]);

  const grantedScope =
    (grantKm ? CONTROL_SCOPE_KM : 0) |
    (grantGamepad && canGamepad ? CONTROL_SCOPE_GAMEPAD : 0);

  const displayId = existingDisplayId ?? (selectedDisplayId || null);
  const needsFullDisplay = (grantedScope & CONTROL_SCOPE_KM) !== 0 && !existingDisplayId;

  const handleConfirm = async () => {
    if (!remotePeers.some((p) => p.peerId === targetPeerId) || grantedScope === 0 || !canNativeGrant || submitting) return;
    setSubmitting(true);
    try {
      if (needsFullDisplay && displayId) {
        await ipcClient.shareSwitchSource({
          sourceKind: "display",
          sourceId: displayId,
          withAudio: share?.hasAudio ?? true,
        });
      }
      await ipcClient.ctrlGrantDirect({
        controllerPeerId: targetPeerId,
        grantedScope,
        displayId: (grantedScope & CONTROL_SCOPE_KM) !== 0 ? displayId : null,
      });
      const targetNick =
        remotePeers.find((p) => p.peerId === targetPeerId)?.nickname ?? "好友";
      showToast(`已向 ${targetNick} 授予远程控制权限`, "success");
      closeModal();
    } catch (err) {
      showToast(extractErrorMessage(err), "error");
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Dialog.Root open={open} onOpenChange={(v) => (!v ? closeModal() : undefined)}>
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content
          className="ll-modal-content"
          data-testid="host-grant-modal"
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            useAppStore.getState().handleEscapeKey();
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
              <Dialog.Title className="ll-modal-title">主动授权远程控制</Dialog.Title>
            </div>
            <Dialog.Close asChild>
              <button
                type="button"
                className="ll-btn sm icon-only ghost"
                aria-label="关闭弹窗"
                title="关闭"
              >
                <X size={16} strokeWidth={1.75} aria-hidden="true" />
              </button>
            </Dialog.Close>
          </div>

          <div className="ll-modal-body">
            <Dialog.Description style={{ margin: 0, fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-secondary)" }}>
              选择一位房内成员授予键鼠控制权限，你可随时暂停操作或按{" "}
              <strong className="mono">{hotkey}</strong> 紧急停止。
            </Dialog.Description>
            {nativeRuntime && <NativeControlReadinessNotice readiness={readiness} platform={platform}
              onError={(message) => showToast(message, "warn")} />}
            {nativeRuntime && (!existingDisplayId || share?.sharerPeerId !== selfPeerId) &&
              <div role="note" className="ll-field-error">原生键鼠控制仅支持自己共享完整显示器时授权，语音房或窗口分享不能授权。</div>}

            <div className="ll-field">
              <div className="ll-field-label">选择授权对象</div>
              {remotePeers.length === 0 ? (
                <div style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-muted)" }}>
                  当前房间暂无其他成员可授权
                </div>
              ) : (
                <div style={{ display: "flex", flexDirection: "column", gap: "6px" }}>
                  {remotePeers.map((peer) => {
                    const selected = peer.peerId === targetPeerId;
                    return (
                      <label
                        key={peer.peerId}
                        className={`ll-peer-select-item${selected ? " is-selected" : ""}`}
                      >
                        <input
                          type="radio"
                          name="host-grant-target"
                          checked={selected}
                          onChange={() => setTargetPeerId(peer.peerId)}
                        />
                        <span style={{ fontWeight: "var(--ll-weight-semibold)" }}>
                          {peer.nickname}
                        </span>
                        <span style={{ fontSize: "var(--ll-text-xs)", color: "var(--ll-ink-muted)" }}>
                          {peer.platform === "macos" ? "macOS" : "Windows"}
                        </span>
                      </label>
                    );
                  })}
                </div>
              )}
            </div>

            <div style={{ display: "flex", flexDirection: "column", gap: "8px" }}>
              <div className="ll-field-label">授权范围</div>
              <label className="ll-scope-option">
                <input
                  type="checkbox"
                  checked={grantKm}
                  disabled={submitting}
                  onChange={(e) => setGrantKm(e.target.checked)}
                />
                <div style={{ display: "flex", flexDirection: "column", gap: "2px" }}>
                  <span style={{ display: "inline-flex", alignItems: "center", gap: "6px", fontWeight: "var(--ll-weight-medium)" }}>
                    <MousePointer2 size={14} strokeWidth={1.75} aria-hidden="true" />
                    <span>键鼠远程控制（互斥唯一）</span>
                  </span>
                  <span style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-muted)" }}>
                    同一时间仅允许 1 位成员操作键鼠，并严格锁定单块显示器边界
                  </span>
                </div>
              </label>

              <label className={`ll-scope-option${!canGamepad ? " is-disabled" : ""}`}>
                <input
                  type="checkbox"
                  checked={canGamepad && grantGamepad}
                  disabled={!canGamepad || submitting}
                  onChange={(e) => setGrantGamepad(e.target.checked)}
                />
                <div style={{ display: "flex", flexDirection: "column", gap: "2px" }}>
                  <span style={{ display: "inline-flex", alignItems: "center", gap: "6px", fontWeight: "var(--ll-weight-medium)" }}>
                    <Gamepad2 size={14} strokeWidth={1.75} aria-hidden="true" />
                    <span>虚拟手柄控制</span>
                  </span>
                  <span style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-muted)" }}>
                    {canGamepad
                      ? "允许对方通过虚拟手柄输入"
                      : "当前环境暂未启用虚拟手柄驱动"}
                  </span>
                </div>
              </label>
            </div>

            {needsFullDisplay && (
              <div className="ll-approval-warning" role="note">
                <div style={{ display: "flex", alignItems: "flex-start", gap: "8px" }}>
                  <ShieldAlert size={16} strokeWidth={1.75} style={{ flex: "none", marginTop: "2px" }} aria-hidden="true" />
                  <div style={{ display: "flex", flexDirection: "column", gap: "8px", flex: 1 }}>
                    <span>当前仅共享单个窗口，开启键鼠控制前需切换为共享完整显示器：</span>
                    {displays.length > 0 && (
                      <select
                        className="ll-select"
                        aria-label="选择完整显示器"
                        value={selectedDisplayId}
                        onChange={(e) => setSelectedDisplayId(e.target.value)}
                      >
                        {displays.map((d) => (
                          <option key={d.id} value={d.id}>
                            {d.name}
                          </option>
                        ))}
                      </select>
                    )}
                  </div>
                </div>
              </div>
            )}
          </div>

          <div className="ll-modal-footer">
            <Dialog.Close asChild>
              <button type="button" className="ll-btn" disabled={submitting}>
                取消
              </button>
            </Dialog.Close>
            <button
              type="button"
              className="ll-btn control"
              disabled={
                submitting || !canNativeGrant ||
                !targetPeerId ||
                grantedScope === 0 ||
                ((grantedScope & CONTROL_SCOPE_KM) !== 0 && !displayId)
              }
              onClick={() => void handleConfirm()}
            >
              确认授权
            </button>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
