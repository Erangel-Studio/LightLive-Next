import {
  MonitorOff,
  MousePointer2,
  Pause,
  Play,
  ShieldAlert,
} from "lucide-react";
import { useMemo, useState } from "react";
import { ipcClient } from "../../ipc/client";
import { extractErrorMessage } from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";
import { formatScopeLabel, getEmergencyHotkeyLabel } from "./utils";

export function HostControlBanner() {
  const snapshot = useAppStore((s) => s.snapshot);
  const platform = useAppStore((s) => s.platform);
  const showToast = useAppStore((s) => s.showToast);

  const [busy, setBusy] = useState(false);

  const viewMode = snapshot.localControl.viewMode;
  const control = snapshot.coord?.control;
  const isHostControlled =
    viewMode === "host_active" || viewMode === "host_paused";
  const isPaused = viewMode === "host_paused" || control?.status === "paused";

  const controllerName = useMemo(() => {
    const id = control?.controllerPeerId;
    if (!id || !snapshot.coord) return "对方";
    return snapshot.coord.peers.find((p) => p.peerId === id)?.nickname ?? "对方";
  }, [control?.controllerPeerId, snapshot.coord]);

  if (!isHostControlled) {
    return null;
  }

  const scopeLabel = formatScopeLabel(control?.grantedScope ?? 1);
  const hotkey = getEmergencyHotkeyLabel(platform);

  const runAction = async (fn: () => Promise<unknown>) => {
    setBusy(true);
    try {
      await fn();
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      setBusy(false);
    }
  };

  const runEmergency = async (fn: () => Promise<unknown>) => {
    try { await fn(); } catch (err) { showToast(extractErrorMessage(err), "warn"); }
  };

  return (
    <div
      className={`ll-banner ${isPaused ? "host-paused" : "control"}`}
      role="region"
      aria-label="远程控制状态栏"
      data-testid="host-control-banner"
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
        {isPaused ? (
          <Pause size={16} strokeWidth={1.75} aria-hidden="true" />
        ) : (
          <MousePointer2 size={16} strokeWidth={1.75} aria-hidden="true" />
        )}
        <span style={{ fontWeight: "var(--ll-weight-semibold)" }}>
          {isPaused
            ? `已暂停 ${controllerName} 的远程操作（${scopeLabel}）`
            : `${controllerName} 正在操作你的电脑（${scopeLabel}）`}
        </span>
        <span className="ll-pill mono tabular-nums" title="任何窗口前台均可触发紧急停止">
          <ShieldAlert size={13} strokeWidth={1.75} aria-hidden="true" />
          <span>急停热键：{hotkey}</span>
        </span>
      </div>

      <div style={{ display: "flex", alignItems: "center", gap: "8px", flex: "none" }}>
        {isPaused ? (
          <button
            type="button"
            className="ll-btn sm warn-soft"
            disabled={busy}
            onClick={() => void runAction(() => ipcClient.ctrlResume())}
          >
            <Play size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>恢复操作</span>
          </button>
        ) : (
          <button
            type="button"
            className="ll-btn sm warn-soft"
            disabled={busy}
            onClick={() => void runAction(() => ipcClient.ctrlPause())}
          >
            <Pause size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>暂停操作</span>
          </button>
        )}

        <button
          type="button"
          className="ll-btn sm control"
          onClick={() => void runEmergency(() => ipcClient.ctrlRevokeOnly())}
        >
          <span>结束控制（继续共享）</span>
        </button>

        <button
          type="button"
          className="ll-btn sm stop"
          onClick={() => void runEmergency(() => ipcClient.ctrlStopAll())}
        >
          <MonitorOff size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>停止共享</span>
        </button>
      </div>
    </div>
  );
}
