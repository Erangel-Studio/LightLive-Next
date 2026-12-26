import { ipcClient } from "../../ipc/client";
import { extractErrorMessage } from "../../ipc/types";

export function isScreenPermissionError(err: unknown): boolean {
  return err === "LL_E_SCREEN_PERM_DENIED" ||
    (typeof err === "object" && err !== null &&
      (err as { code?: string }).code === "LL_E_SCREEN_PERM_DENIED");
}

export function ScreenPermissionRecovery({
  requesting,
  disabled = false,
  showRefresh = true,
  onRequest,
  onRefresh,
  onError,
}: {
  requesting: boolean;
  disabled?: boolean;
  showRefresh?: boolean;
  onRequest: () => void;
  onRefresh: () => void;
  onError: (message: string) => void;
}) {
  return (
    <div role="alert" className="ll-field-error" style={{ display: "flex", flexDirection: "column", gap: 8 }}>
      <strong>当前运行的 LightLive 未获得屏幕录制权限</strong>
      <span>仅开启权限不会自动开始共享。请申请权限，或在系统「隐私与安全性 → 屏幕与系统录音」中允许 LightLive，再重新检测。</span>
      <span>如果系统已显示开启，但此处仍未授权，可能是更新后的应用签名与原授权记录不一致。请确认授权的是当前安装的 LightLive，完全退出应用后重新打开，再检测权限。</span>
      <div style={{ display: "flex", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
        <button type="button" className="ll-btn sm" disabled={disabled || requesting} onClick={onRequest}>
          {requesting ? "正在申请权限…" : "申请屏幕录制权限"}
        </button>
        <button type="button" className="ll-btn sm" disabled={disabled || requesting}
          onClick={() => void ipcClient.permOpenSettings("screen").catch((err) => onError(extractErrorMessage(err)))}>
          前往系统设置
        </button>
        {showRefresh && <button type="button" className="ll-btn sm" disabled={disabled || requesting} onClick={onRefresh}>
          重新检测权限
        </button>}
      </div>
    </div>
  );
}
