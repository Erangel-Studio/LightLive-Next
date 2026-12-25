import { Monitor } from "lucide-react";
import { useEffect, useState } from "react";
import { ipcClient, isTauriRuntime } from "../ipc/client";
import { extractErrorMessage } from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

export function ShareSwapBanner() {
  const snapshot = useAppStore((s) => s.snapshot);
  const openModal = useAppStore((s) => s.openModal);
  const showToast = useAppStore((s) => s.showToast);

  const share = snapshot.coord?.share;
  const pendingSwap = share?.pendingSwap ?? null;
  const [nowMs, setNowMs] = useState(() => Date.now());

  useEffect(() => {
    if (!pendingSwap) return;
    setNowMs(Date.now());
    const timer = setInterval(() => setNowMs(Date.now()), 500);
    return () => clearInterval(timer);
  }, [pendingSwap?.swapId]);

  if (!share || !pendingSwap) return null;

  const remainingSec = Math.max(0, Math.ceil((pendingSwap.expiresAtMs - nowMs) / 1000));
  const isCurrentSharer = share.sharerPeerId === snapshot.selfPeerId;
  const isRequester = pendingSwap.requesterPeerId === snapshot.selfPeerId;
  const requesterName =
    snapshot.coord?.peers.find((p) => p.peerId === pendingSwap.requesterPeerId)
      ?.nickname ?? "好友";

  const handleDecide = async (decision: "approve" | "reject") => {
    if (decision === "approve" && isTauriRuntime()) return;
    try {
      await ipcClient.shareSwapDecide(pendingSwap.swapId, decision);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleCancelSwap = async () => {
    try {
      await ipcClient.shareSwapCancel(pendingSwap.swapId);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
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
            disabled={isTauriRuntime() || remainingSec === 0} title="安全换主尚未通过验收"
            onClick={() => void handleDecide("approve")}
          >
            同意换他共享
          </button>
          <button
            type="button"
            className="ll-btn sm"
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
            disabled={isTauriRuntime() || remainingSec === 0} title="安全换主尚未通过验收"
            onClick={() =>
              openModal("source_picker", {
                sourcePickerMode: "swap_commit",
                swapId: pendingSwap.swapId,
              })
            }
          >
            选择共享画面
          </button>
          <button
            type="button"
            className="ll-btn sm"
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
          onClick={() => void handleCancelSwap()}
        >
          取消申请
        </button>
      </div>
    );
  }

  return null;
}
