import * as Dialog from "@radix-ui/react-dialog";
import { moveDirectionalFocus } from "../keyboardNavigation";
import { Monitor, X } from "lucide-react";
import { useLayoutEffect, useRef, useState } from "react";
import { ipcClient } from "../../ipc/client";
import {
  extractErrorMessage,
  getPresetSpec,
  type AppUiSnapshot,
  type CaptureSourceInfo,
  type MacAppAudioSource,
} from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";
import { isScreenPermissionError, ScreenPermissionRecovery } from "./ScreenPermissionRecovery";

function approvedSwap(snapshot: AppUiSnapshot, swapId: string | null, nowMs: number): boolean {
  const share = snapshot.coord?.share;
  const swap = share?.pendingSwap;
  return Boolean(snapshot.phase === "active" && snapshot.selfPeerId && swapId &&
    share?.status === "active" && share.sharerPeerId && share.sharerPeerId !== snapshot.selfPeerId &&
    swap?.swapId === swapId && swap.approved && swap.requesterPeerId === snapshot.selfPeerId &&
    swap.expiresAtMs > nowMs);
}

export function SourcePickerModal() {
  const open = useAppStore((s) => s.activeModal === "source_picker");
  const mode = useAppStore((s) => s.sourcePickerMode);
  const swapId = useAppStore((s) => s.sourcePickerSwapId);
  const snapshot = useAppStore((s) => s.snapshot);
  const [nowMs, setNowMs] = useState(Date.now);
  useLayoutEffect(() => {
    if (!open || mode !== "swap_commit") return;
    setNowMs(Date.now());
    const timer = setInterval(() => setNowMs(Date.now()), 250);
    return () => clearInterval(timer);
  }, [open, mode, swapId]);
  const swapAllowed = mode !== "swap_commit" || approvedSwap(snapshot, swapId, Math.max(nowMs, Date.now()));
  const roomCanMutate = snapshot.phase === "active" &&
    (mode === "start" ? snapshot.coord?.share.status !== "active" :
      mode !== "switch" || (snapshot.coord?.share.status === "active" && snapshot.coord.share.sharerPeerId === snapshot.selfPeerId));
  const selectedPreset = useAppStore((s) => s.selectedPreset);
  const platform = useAppStore((s) => s.platform);
  const isMac = platform === "macos";
  const canShareAudio = useAppStore((s) => s.snapshot.coord?.peers.find((p) => p.peerId === s.snapshot.selfPeerId)?.capabilities.canShareAudio === true);
  const closeModal = useAppStore((s) => s.closeModal);
  const showToast = useAppStore((s) => s.showToast);
  const setPermissions = useAppStore((s) => s.setPermissions);

  const [sources, setSources] = useState<CaptureSourceInfo[]>([]);
  type SourceIdentity = Pick<CaptureSourceInfo, "kind" | "id">;
  const [selectedIdentity, setSelectedIdentity] = useState<SourceIdentity | null>(null);
  // undefined = never selected in this picker session; null = require an
  // explicit reselection after losing a prior source or permission.
  const selectionIntent = useRef<SourceIdentity | null | undefined>(undefined);
  useLayoutEffect(() => {
    selectionIntent.current = undefined;
  }, [open, mode, swapId]);
  const [withAudio, setWithAudio] = useState<boolean>(false);
  const [macApps, setMacApps] = useState<MacAppAudioSource[]>([]);
  const [macAppPid, setMacAppPid] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const submitLock = useRef(false);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [screenPermission, setScreenPermission] = useState<"unknown" | "granted" | "denied">("unknown");
  const [requestingPermission, setRequestingPermission] = useState(false);
  const requestLock = useRef(false);

  const handleRequestPermission = async () => {
    if (submitLock.current || requestLock.current) return;
    requestLock.current = true;
    setRequestingPermission(true);
    try {
      await ipcClient.permRequestScreen();
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      requestLock.current = false;
      setRequestingPermission(false);
      // A fresh preflight, not merely the request result, is authoritative.
      setRefresh((n) => n + 1);
    }
  };

  useLayoutEffect(() => {
    if (!open) return;
    let active = true;
    setSources([]);
    setSelectedIdentity(null);
    setScreenPermission("unknown");
    setLoading(true);
    setWithAudio(false);
    setLoadError(null);
    setMacApps([]);
    setMacAppPid("");
    const refreshOnFocus = () => {
      if (!requestLock.current && !submitLock.current) setRefresh((n) => n + 1);
    };
    if (isMac) window.addEventListener("focus", refreshOnFocus);
    // Don't enumerate while an explicit OS permission request is in flight.
    // The effect is restarted after it resolves or after a fresh focus event.
    if (!requestingPermission) {
      void (async () => {
        if (isMac) {
          const next = await ipcClient.permCheckAll();
          if (!active) return;
          setPermissions(next);
          setScreenPermission(next.screen);
          if (next.screen !== "granted") {
            if (selectionIntent.current !== undefined) selectionIntent.current = null;
            return;
          }
          if (canShareAudio) void ipcClient.audioListDevices().then((list) => { if (active) setMacApps(list.macApps); }).catch(() => { if (active) setMacApps([]); });
        }
        const list = await ipcClient.shareListSources();
        if (!active) return;
        setSources(list);
        const previous = selectionIntent.current;
        const chosen = previous === undefined
          ? list[0]
          : previous === null
            ? undefined
            : list.find((source) => source.kind === previous.kind && source.id === previous.id);
        // Never silently fall back to another source (especially a full
        // display) after the intended window disappears or changes identity.
        const identity = chosen ? { kind: chosen.kind, id: chosen.id } : null;
        if (previous !== undefined || chosen) selectionIntent.current = identity;
        setSelectedIdentity(identity);
      })().catch((err) => {
        if (!active) return;
        if (isMac && isScreenPermissionError(err)) {
          if (selectionIntent.current !== undefined) selectionIntent.current = null;
          setScreenPermission("denied");
          setPermissions({ ...useAppStore.getState().permissions, screen: "denied" });
        } else {
          setLoadError(extractErrorMessage(err));
        }
      }).finally(() => {
        if (active) setLoading(false);
      });
    }
    return () => {
      active = false;
      if (isMac) window.removeEventListener("focus", refreshOnFocus);
      setSources([]);
      setSelectedIdentity(null);
      setLoading(true);
    };
  }, [open, refresh, mode, swapId, isMac, canShareAudio, requestingPermission, setPermissions]);

  const screenAllowed = !isMac || screenPermission === "granted";
  const selectedSource = !screenAllowed || loading || loadError || !selectedIdentity
    ? null
    : sources.find((s) => s.kind === selectedIdentity.kind && s.id === selectedIdentity.id) ?? null;
  const audioAvailable = canShareAudio && (!isMac || macApps.length > 0);
  const audioSelected = withAudio && audioAvailable && (!isMac || macApps.some((app) => String(app.pid) === macAppPid));
  const presetSpec = getPresetSpec(selectedPreset);

  const handleConfirm = async () => {
    if (!roomCanMutate || useAppStore.getState().snapshot.phase !== "active") return;
    if (!selectedSource || (withAudio && !audioSelected) || submitLock.current || (mode === "swap_commit" && !approvedSwap(useAppStore.getState().snapshot, swapId, Date.now()))) return;
    submitLock.current = true;
    setSubmitting(true);
    try {
      if (mode === "switch") {
        await ipcClient.shareSwitchSource({
          sourceKind: selectedSource.kind,
          sourceId: selectedSource.id,
          withAudio: audioSelected,
          macAppPid: audioSelected && isMac ? Number(macAppPid) : null,
        });
        showToast("已切换共享画面", "success");
      } else if (mode === "swap_commit" && swapId) {
        await ipcClient.shareSwapCommit({
          swapId,
          presetId: selectedPreset,
          sourceKind: selectedSource.kind,
          sourceId: selectedSource.id,
          withAudio: audioSelected,
          macAppPid: audioSelected && isMac ? Number(macAppPid) : null,
        });
        showToast("已开始共享你的画面", "success");
      } else {
        await ipcClient.shareStart({
          presetId: selectedPreset,
          sourceKind: selectedSource.kind,
          sourceId: selectedSource.id,
          withAudio: audioSelected,
          macAppPid: audioSelected && isMac ? Number(macAppPid) : null,
        });
        showToast("屏幕共享已开启", "success");
      }
      closeModal();
    } catch (err) {
      const code = typeof err === "string" ? err : (err as { code?: string })?.code;
      if (useAppStore.getState().snapshot.phase === "reconnecting" &&
          (code === "LL_E_SIGNALING_TIMEOUT" || code === "LL_E_INVALID_STATE" || code === "LL_E_SHARE_START_TIMEOUT")) {
        showToast("正在重连，连接恢复后即可共享屏幕", "info");
        return;
      }
      if (code === "LL_E_SIGNALING_TIMEOUT") {
        showToast("房间连接暂不可用，请在连接恢复后重新确认共享", "warn");
        return;
      }
      if (code === "LL_E_INVALID_STATE" && mode !== "swap_commit") {
        showToast("暂时无法共享，请确认房间连接和当前共享状态后重试", "warn");
        return;
      }
      if (isMac && isScreenPermissionError(err)) {
        // Permission can be revoked between enumeration and actual capture.
        selectionIntent.current = null;
        setScreenPermission("denied");
        setPermissions({ ...useAppStore.getState().permissions, screen: "denied" });
        setSources([]);
        setSelectedIdentity(null);
      } else {
        showToast(extractErrorMessage(err), "error");
      }
    } finally {
      submitLock.current = false;
      setSubmitting(false);
    }
  };

  const handleCancel = async () => {
    if (submitLock.current) return;
    if (mode === "swap_commit" && swapId && approvedSwap(useAppStore.getState().snapshot, swapId, Date.now())) {
      try {
        await ipcClient.shareSwapCancel(swapId);
      } catch (err) {
        showToast(extractErrorMessage(err), "warn");
      }
    }
    closeModal();
  };

  const title =
    mode === "switch"
      ? "切换共享画面"
      : mode === "swap_commit"
        ? "选择画面以接替共享"
        : "选择要共享的屏幕或窗口";

  return (
    <Dialog.Root
      open={open}
      onOpenChange={(v) => (!v ? void handleCancel() : undefined)}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content
          className="ll-modal-content wide"
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            void handleCancel();
          }}
        >
          <div className="ll-modal-header">
            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              <Monitor size={16} strokeWidth={1.75} aria-hidden="true" />
              <Dialog.Title className="ll-modal-title">{title}</Dialog.Title>
            </div>
            <button
              type="button"
              className="ll-btn sm icon-only ghost"
              onClick={() => void handleCancel()}
              disabled={submitting}
              aria-label="关闭选屏窗口"
              title="关闭"
            >
              <X size={16} strokeWidth={1.75} aria-hidden="true" />
            </button>
          </div>

          <div className="ll-modal-body">
            <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-secondary)" }}>
              <span>发送画质预设：{presetSpec.labelZh}</span>
              <span>共享完整显示器时将自动隐藏本机镜像回显</span>
            </div>

            {!swapAllowed && <div role="alert">切换申请已过期或失效，原共享保持不变。请重新申请。</div>}
            {!roomCanMutate && <div role="status">{snapshot.phase === "reconnecting"
              ? "正在重连，连接恢复后请重新确认共享。"
              : "房间或共享状态已变化，请关闭窗口后重新选择。"}</div>}
            {loading && <div role="status">{requestingPermission ? "正在等待系统权限申请…" : isMac && screenPermission === "unknown" ? "正在检测屏幕录制权限…" : "正在获取可共享画面…"}</div>}
            {isMac && !screenAllowed && (!loading || requestingPermission) && <ScreenPermissionRecovery
              requesting={requestingPermission} disabled={submitting}
              onRequest={() => void handleRequestPermission()}
              onRefresh={() => setRefresh((n) => n + 1)}
              onError={(message) => showToast(message, "warn")}
            />}
            {loadError && <div role="alert" className="ll-field-error">无法获取共享画面：{loadError}</div>}
            {screenAllowed && !loading && !loadError && sources.length === 0 && <div role="status">暂无可共享画面，请检查录屏权限。</div>}
            {screenAllowed && !loading && !loadError && sources.length > 0 && !selectedSource &&
              <div role="status">原选画面不可用，请明确重新选择要共享的画面。</div>}
            {screenAllowed && !loading && <button className="ll-btn sm" type="button" disabled={submitting} onClick={() => setRefresh((n) => n + 1)}>重新获取画面列表</button>}
            {screenAllowed && <div className="ll-source-grid" role="radiogroup" aria-label="可共享的画面列表"
              onKeyDown={(e) => moveDirectionalFocus(e, '[role="radio"]', true)}>
              {sources.map((src, index) => {
                const selected = src.kind === selectedSource?.kind && src.id === selectedSource?.id;
                return (
                  <button
                    key={`${src.kind}:${src.id}`}
                    type="button"
                    role="radio"
                    aria-checked={selected}
                    tabIndex={selected || (!selectedSource && index === 0) ? 0 : -1}
                    disabled={submitting}
                    className={`ll-source-item${selected ? " is-selected" : ""}`}
                    onClick={() => {
                      const identity = { kind: src.kind, id: src.id };
                      selectionIntent.current = identity;
                      setSelectedIdentity(identity);
                    }}
                  >
                    <div className="ll-source-thumb">
                      {src.thumbDataUrl ? (
                        <img
                          src={src.thumbDataUrl}
                          alt={src.name}
                          style={{ width: "100%", height: "100%", objectFit: "contain" }}
                        />
                      ) : (
                        <Monitor size={28} strokeWidth={1.75} aria-hidden="true" />
                      )}
                    </div>
                    <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: "6px" }}>
                      <span className="truncate" style={{ fontWeight: "var(--ll-weight-semibold)", fontSize: "var(--ll-text-sm)" }} title={src.name}>
                        {src.name}
                      </span>
                      <span className="ll-pill">
                        {src.kind === "display" ? "整屏" : "窗口"}
                      </span>
                    </div>
                  </button>
                );
              })}
            </div>}

            {screenAllowed && <label style={{ display: "inline-flex", alignItems: "center", gap: "8px", fontSize: "var(--ll-text-base)", cursor: "pointer" }}>
              <input
                type="checkbox"
                checked={withAudio && audioAvailable}
                disabled={!audioAvailable || submitting}
                onChange={(e) => setWithAudio(e.target.checked)}
              />
              <span>{audioAvailable ? "同时共享画面声音" : "本机共享画面声音暂不可用"}</span>
            </label>}
            {screenAllowed && withAudio && audioAvailable && isMac && <div className="ll-field">
              <label className="ll-field-label" htmlFor="source-share-app">选择要捕获声音的应用</label>
              <select id="source-share-app" className="ll-select" value={macAppPid} onChange={(e) => setMacAppPid(e.target.value)} disabled={submitting}>
                <option value="">请选择应用</option>
                {macApps.map((app) => <option key={app.pid} value={String(app.pid)}>{app.name}</option>)}
              </select>
            </div>}
          </div>

          <div className="ll-modal-footer">
            <button
              type="button"
              className="ll-btn"
              disabled={submitting}
              onClick={() => void handleCancel()}
            >
              取消
            </button>
            <button
              type="button"
              className="ll-btn primary"
              disabled={!roomCanMutate || !selectedSource || (withAudio && !audioSelected) || submitting || loading || !swapAllowed}
              onClick={() => void handleConfirm()}
            >
              {mode === "switch" ? "确认切换" : "开始共享"}
            </button>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
