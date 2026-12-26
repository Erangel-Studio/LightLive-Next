import { Monitor } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { ipcClient } from "../ipc/client";
import { extractErrorMessage, type AppUiSnapshot } from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

export function canRequestShareSwap(snapshot: AppUiSnapshot): boolean {
  const share = snapshot.coord?.share;
  return Boolean(snapshot.phase === "active" && snapshot.selfPeerId &&
    share?.status === "active" && share.sharerPeerId &&
    share.sharerPeerId !== snapshot.selfPeerId && !share.pendingSwap);
}

// A single request lock is shared by the toolbar and dock buttons.
export function useShareSwapRequest() {
  const snapshot = useAppStore((s) => s.snapshot);
  const [busy, setBusy] = useState(false);
  const lock = useRef(false);

  const request = async () => {
    const current = useAppStore.getState().snapshot;
    if (lock.current || !canRequestShareSwap(current) || !current.coord) return;
    lock.current = true;
    setBusy(true);
    try {
      await ipcClient.shareSwapRequest(current.coord.share.shareEpoch);
      useAppStore.getState().showToast("已申请换你共享屏幕，等待对方确认", "info");
    } catch (err) {
      useAppStore.getState().showToast(extractErrorMessage(err), "warn");
    } finally {
      lock.current = false;
      setBusy(false);
    }
  };

  return { canRequest: !busy && canRequestShareSwap(snapshot), request };
}

export function ShareSwapBanner() {
  const snapshot = useAppStore((s) => s.snapshot);
  const openModal = useAppStore((s) => s.openModal);
  const showToast = useAppStore((s) => s.showToast);

  const share = snapshot.coord?.share;
  const pendingSwap = share?.pendingSwap ?? null;
  const [nowMs, setNowMs] = useState(() => Date.now());
  const [busy, setBusy] = useState(false);
  const lock = useRef(false);

  useEffect(() => {
    if (!pendingSwap) return;
    setNowMs(Date.now());
    const timer = setInterval(() => setNowMs(Date.now()), 500);
    return () => clearInterval(timer);
  }, [pendingSwap?.swapId]);

  if (share?.status !== "active" || !pendingSwap) return null;

  const remainingSec = Math.max(0, Math.ceil((pendingSwap.expiresAtMs - Math.max(nowMs, Date.now())) / 1000));
  const actionable = snapshot.phase === "active" && remainingSec > 0 && !busy;
  const isCurrentSharer = share.sharerPeerId === snapshot.selfPeerId;
  const isRequester = pendingSwap.requesterPeerId === snapshot.selfPeerId;
  const requesterName =
    snapshot.coord?.peers.find((p) => p.peerId === pendingSwap.requesterPeerId)
      ?.nickname ?? "好友";

  const currentPending = () => {
    const latest = useAppStore.getState().snapshot;
    const currentShare = latest.coord?.share;
    const swap = currentShare?.pendingSwap;
    return latest.phase === "active" && currentShare?.status === "active" &&
      latest.selfPeerId === snapshot.selfPeerId && currentShare.shareEpoch === share.shareEpoch &&
      swap?.swapId === pendingSwap.swapId && swap.expiresAtMs > Date.now()
      ? { latest, currentShare, swap } : null;
  };

  const handleDecide = async (decision: "approve" | "reject") => {
    const current = currentPending();
    if (lock.current || !current || current.currentShare.sharerPeerId !== current.latest.selfPeerId || current.swap.approved) return;
    lock.current = true;
    setBusy(true);
    try {
      await ipcClient.shareSwapDecide(pendingSwap.swapId, decision);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      lock.current = false;
      setBusy(false);
    }
  };

  const handleCancelSwap = async () => {
    const current = currentPending();
    if (lock.current || !current || current.swap.requesterPeerId !== current.latest.selfPeerId) return;
    lock.current = true;
    setBusy(true);
    try {
      await ipcClient.shareSwapCancel(pendingSwap.swapId);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      lock.current = false;
      setBusy(false);
    }
  };

  const chooseSource = () => {
    const current = currentPending();
    if (!current || !current.swap.approved || current.swap.requesterPeerId !== current.latest.selfPeerId) return;
    openModal("source_picker", {
      sourcePickerMode: "swap_commit",
      swapId: pendingSwap.swapId,
    });
  };

  if (isCurrentSharer && !pendingSwap.approved) {
    return (
      <div className="ll-banner warn" role="region" aria-label="切换分享者审批">
        <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
          <Monitor size={16} strokeWidth={1.75} aria-hidden="true" />
          <span>
            <strong>{requesterName}</strong> 想换他分享屏幕
            <span className="tabular-nums">（剩余 {remainingSec}s）</span>
          </span>
        </div>
        <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
          <button
            type="button"
            className="ll-btn sm primary"
            disabled={!actionable}
            onClick={() => void handleDecide("approve")}
          >
            同意换他共享
          </button>
          <button
            type="button"
            className="ll-btn sm"
            disabled={!actionable}
            onClick={() => void handleDecide("reject")}
          >
            继续我来共享
          </button>
        </div>
      </div>
    );
  }

  if (isRequester && pendingSwap.approved) {
    return (
      <div className="ll-banner accent" role="region" aria-label="等待选择共享画面">
        <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
          <Monitor size={16} strokeWidth={1.75} aria-hidden="true" />
          <span>
            对方已同意换你共享屏幕，请选择要共享的画面（取消不会中断原画面）
            <span className="tabular-nums"> · {remainingSec}s</span>
          </span>
        </div>
        <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
          <button
            type="button"
            className="ll-btn sm primary"
            disabled={!actionable}
            onClick={chooseSource}
          >
            选择共享画面
          </button>
          <button
            type="button"
            className="ll-btn sm"
            disabled={!actionable}
            onClick={() => void handleCancelSwap()}
          >
            取消
          </button>
        </div>
      </div>
    );
  }

  if (isRequester && !pendingSwap.approved) {
    return (
      <div className="ll-banner accent" role="status">
        <span>
          已向当前分享者发送切换申请，等待对方确认
          <span className="tabular-nums">（剩余 {remainingSec}s）</span>
        </span>
        <button
          type="button"
          className="ll-btn sm"
          disabled={!actionable}
            onClick={() => void handleCancelSwap()}
        >
          取消申请
        </button>
      </div>
    );
  }

  return null;
}
