import { useEffect, useRef, useState } from "react";
import { MacControlPermissionRecovery, macControlRequestLabel } from "./MacControlPermissions";
import { ipcClient } from "../../ipc/client";
import { ERROR_MESSAGES_ZH, extractErrorMessage, type PermissionsState } from "../../ipc/types";

/**
 * Room capabilities describe supported protocol features, not current consent.
 * Require a fresh local permission and safety preflight before an approval UI
 * becomes actionable. The native grant handler independently rechecks it.
 */
export function useNativeControlReadiness(open: boolean) {
  const [permissions, setPermissions] = useState<PermissionsState | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [requesting, setRequesting] = useState(false);
  const [revision, setRevision] = useState(0);
  const requestLock = useRef(false);
  const checkLock = useRef(false);
  const refresh = () => {
    if (!requestLock.current) {
      setPermissions(null);
      setError(null);
      setRevision((n) => n + 1);
    }
  };

  useEffect(() => {
    if (!open || requesting) return;
    let active = true;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const schedule = (delay: number) => {
      if (!active) return;
      if (timer !== null) clearTimeout(timer);
      timer = setTimeout(() => { if (document.visibilityState === "visible") void check(); }, delay);
    };
    const check = async () => {
      timer = null;
      if (!active || requestLock.current) return;
      // A stale preflight may still be resolving after focus or manual refresh.
      // Wait until it settles instead of overlapping native permission checks.
      if (checkLock.current) {
        schedule(100);
        return;
      }
      checkLock.current = true;
      let ready = false;
      try {
        const next = await ipcClient.permCheckAll();
        if (active) {
          setPermissions(next);
          setError(null);
          ready = next.remoteControlReady === true;
        }
      } catch (err) {
        if (active) setError(extractErrorMessage(err));
      } finally {
        checkLock.current = false;
        // Only while the approval modal is open and visible, recheck missing
        // readiness. The public preflight does not prompt or grant permission.
        if (active && !ready && !requestLock.current && document.visibilityState === "visible") schedule(1500);
      }
    };
    setPermissions(null);
    setError(null);
    void check();
    const onFocus = () => refresh();
    const onVisible = () => { if (document.visibilityState === "visible") refresh(); };
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      active = false;
      if (timer !== null) clearTimeout(timer);
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [open, requesting, revision]);

  const requestAccessibility = async () => {
    if (requestLock.current) return;
    requestLock.current = true;
    setPermissions(null);
    setRequesting(true);
    try {
      await ipcClient.permRequestAccessibility();
    } finally {
      // The result of the OS prompt is not a grant. Always repeat preflight.
      requestLock.current = false;
      setRequesting(false);
      refresh();
    }
  };

  return {
    ready: open && permissions?.remoteControlReady === true && !requesting,
    permissions,
    error,
    requesting,
    refresh,
    requestAccessibility,
  };
}

export function NativeControlReadinessNotice({
  readiness, platform, onError,
}: {
  readiness: ReturnType<typeof useNativeControlReadiness>;
  platform: string;
  onError: (message: string) => void;
}) {
  if (readiness.ready) return null;
  const { permissions, requesting, error } = readiness;
  const blocker = permissions?.remoteControlBlocker;
  const missingAccessibility = platform === "macos" && permissions != null &&
    (permissions.accessibility !== "granted" || blocker === "LL_E_CTRL_ACCESSIBILITY_DENIED");
  const missingScreen = permissions != null && permissions.screen !== "granted";
  const explanation = requesting
    ? "正在等待系统权限申请…"
    : error
      ? `权限检测失败：${error}`
      : !permissions
        ? "正在检测当前应用的远程控制权限与安全条件…"
        : blocker
          ? ERROR_MESSAGES_ZH[blocker] ?? blocker
          : "当前安全条件未通过检测，不能授权远程控制";
  return (
    <div role="alert" className="ll-field-error" style={{ display: "flex", flexDirection: "column", gap: 8 }}>
      <strong>{explanation}</strong>
      {missingAccessibility && <MacControlPermissionRecovery permissions={permissions} />}
      {blocker === "LL_E_CTRL_HOTKEY_CONFLICT" && <span>请先确认紧急停止快捷键可用、系统未锁屏，且控制提示窗口与安全监控已就绪。如果持续失败，可完全退出 LightLive 后重新打开。</span>}
      <div style={{ display: "flex", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
        {missingAccessibility && <>
          <button type="button" className="ll-btn sm" disabled={requesting}
            onClick={() => void readiness.requestAccessibility().catch((err) => onError(extractErrorMessage(err)))}>
            {macControlRequestLabel(permissions)}
          </button>
          <button type="button" className="ll-btn sm" disabled={requesting}
            onClick={() => void ipcClient.permOpenSettings("accessibility").catch((err) => onError(extractErrorMessage(err)))}>
            前往系统设置
          </button>
        </>}
        {!missingAccessibility && missingScreen && platform === "macos" &&
          <button type="button" className="ll-btn sm" disabled={requesting}
            onClick={() => void ipcClient.permOpenSettings("screen").catch((err) => onError(extractErrorMessage(err)))}>
            前往系统设置
          </button>}
        <button type="button" className="ll-btn sm" disabled={requesting} onClick={readiness.refresh}>
          重新检测权限
        </button>
      </div>
    </div>
  );
}
