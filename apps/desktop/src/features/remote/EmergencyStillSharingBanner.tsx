import { MonitorOff, ShieldAlert } from "lucide-react";
import { useState } from "react";
import { ipcClient } from "../../ipc/client";
import { extractErrorMessage } from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";

export interface EmergencyStillSharingBannerProps {
  fullscreen?: boolean;
}

/**
 * Persistent non-auto-hiding safety banner shown after emergency hotkey stop.
 * Never auto-dismisses on timers; only clears via explicit user action.
 */
export function EmergencyStillSharingBanner({
  fullscreen = false,
}: EmergencyStillSharingBannerProps) {
  const visible = useAppStore(
    (s) => s.snapshot.localControl.emergencyStillSharingBanner,
  );
  const showToast = useAppStore((s) => s.showToast);
  const [busy, setBusy] = useState(false);

  if (!visible) {
    return null;
  }

  const handleStopAll = async () => {
    setBusy(true);
    try {
      await ipcClient.ctrlStopAll();
    } catch (err) {
      showToast(extractErrorMessage(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleKeepSharing = async () => {
    setBusy(true);
    try {
      await ipcClient.ctrlDismissEmergencyBanner();
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      setBusy(false);
    }
  };

  return (
    <div
      className={`ll-emergency-banner${fullscreen ? " is-fullscreen" : ""}`}
      role="alert"
      aria-live="assertive"
      data-testid="emergency-still-sharing-banner"
    >
      <div style={{ display: "flex", alignItems: "center", gap: "8px", minWidth: 0 }}>
        <ShieldAlert
          size={17}
          strokeWidth={1.75}
          style={{ flex: "none" }}
          aria-hidden="true"
        />
        <span style={{ fontWeight: "var(--ll-weight-semibold)" }}>
          已紧急停止远程控制并释放按键 · 注意：当前仍在向房间共享屏幕
        </span>
      </div>

      <div style={{ display: "flex", alignItems: "center", gap: "8px", flex: "none" }}>
        <button
          type="button"
          className="ll-btn sm danger"
          disabled={busy}
          onClick={() => void handleStopAll()}
        >
          <MonitorOff size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>立即停止共享</span>
        </button>

        <button
          type="button"
          className="ll-btn sm"
          disabled={busy}
          onClick={() => void handleKeepSharing()}
        >
          <span>保持共享画面</span>
        </button>
      </div>
    </div>
  );
}
