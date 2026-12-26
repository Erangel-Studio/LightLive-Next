import { MousePointer2, Pause, Play, ShieldAlert } from "lucide-react";
import { useMemo, useState } from "react";
import { ipcClient } from "../../ipc/client";
import { extractErrorMessage } from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";
import { getEmergencyHotkeyLabel } from "./utils";

/**
 * 34px topmost auxiliary pill rendered when URL route is `#mini-pill`.
 * Always mounted in dark scope (`data-theme="dark"`).
 */
export function MiniPill() {
  const snapshot = useAppStore((s) => s.snapshot);
  const platform = useAppStore((s) => s.platform);
  const showToast = useAppStore((s) => s.showToast);

  const [busy, setBusy] = useState(false);

  const control = snapshot.coord?.control;
  const isPaused =
    snapshot.localControl.viewMode === "host_paused" ||
    control?.status === "paused";

  const operatorName = useMemo(() => {
    const id = control?.controllerPeerId;
    if (!id || !snapshot.coord) return "对方";
    return snapshot.coord.peers.find((p) => p.peerId === id)?.nickname ?? "对方";
  }, [control?.controllerPeerId, snapshot.coord]);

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
      className="ll-mini-pill-shell"
      data-theme="dark"
      data-testid="mini-pill-root"
    >
      <div
        className={`ll-mini-pill${isPaused ? " is-paused" : ""}`}
        role="region"
        aria-label="后台远程控制迷你条"
      >
        <div
          style={{
            display: "inline-flex",
            alignItems: "center",
            gap: "6px",
            minWidth: 0,
          }}
        >
          <MousePointer2
            size={14}
            strokeWidth={1.75}
            style={{
              color: isPaused ? "var(--ll-warn)" : "var(--ll-control-accent)",
              flex: "none",
            }}
            aria-hidden="true"
          />
          <span
            className="truncate"
            style={{
              fontSize: "var(--ll-text-sm)",
              fontWeight: "var(--ll-weight-semibold)",
              maxWidth: "132px",
            }}
            title={operatorName}
          >
            {operatorName}
          </span>
          <span
            style={{
              fontSize: "var(--ll-text-xs)",
              color: isPaused ? "var(--ll-warn-ink)" : "var(--ll-ink-secondary)",
            }}
          >
            {isPaused ? "已暂停" : "操作中"}
          </span>
        </div>

        <div style={{ display: "inline-flex", alignItems: "center", gap: "4px", flex: "none" }}>
          <button
            type="button"
            className="ll-btn sm warn-soft ll-mini-pill-btn"
            disabled={busy}
            aria-label={isPaused ? "恢复远程操作" : "暂停远程操作"}
            title={isPaused ? "恢复远程操作" : "暂停远程操作"}
            onClick={() =>
              void runAction(() =>
                isPaused ? ipcClient.ctrlResume() : ipcClient.ctrlPause(),
              )
            }
          >
            {isPaused ? (
              <Play size={12} strokeWidth={1.75} aria-hidden="true" />
            ) : (
              <Pause size={12} strokeWidth={1.75} aria-hidden="true" />
            )}
            <span>{isPaused ? "恢复" : "暂停"}</span>
          </button>

          <button
            type="button"
            className="ll-btn sm control ll-mini-pill-btn"
            aria-label="结束远程控制"
            title="结束控制并继续共享屏幕"
            onClick={() => void runEmergency(() => ipcClient.ctrlRevokeOnly())}
          >
            <span>结束控制</span>
          </button>
        </div>

        <span
          className="mono tabular-nums"
          style={{
            display: "inline-flex",
            alignItems: "center",
            gap: "4px",
            fontSize: "var(--ll-text-xs)",
            color: "var(--ll-ink-muted)",
            flex: "none",
          }}
          title="全局紧急停止热键"
        >
          <ShieldAlert size={12} strokeWidth={1.75} aria-hidden="true" />
          <span>{hotkey}</span>
        </span>
      </div>
    </div>
  );
}
