import { type PermissionsState } from "../../ipc/types";

export function macControlRequestLabel(permissions?: PermissionsState | null): string {
  const details = permissions?.macControlPermissions;
  if (details?.axTrusted && !details.postEventAllowed) return "申请键鼠事件发送权限";
  return "申请辅助功能权限";
}

/** Display exactly what the running process sees, never infer from a blue
 * system toggle or a successful call to the OS request API. */
export function MacControlPermissionDetails({ permissions }: { permissions?: PermissionsState | null }) {
  const details = permissions?.macControlPermissions;
  const label = (value: boolean | undefined) => value === undefined ? "未检测" : value ? "通过" : "未通过";
  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 4 }} aria-label="macOS 当前进程键鼠权限检测">
      <span>辅助功能进程信任（AX）：<strong>{label(details?.axTrusted)}</strong></span>
      <span>键鼠事件发送权限（CG）：<strong>{label(details?.postEventAllowed)}</strong></span>
    </div>
  );
}

export function MacControlPermissionRecovery({ permissions }: { permissions?: PermissionsState | null }) {
  const details = permissions?.macControlPermissions;
  return (
    <>
      <MacControlPermissionDetails permissions={permissions} />
      {details?.axTrusted && !details.postEventAllowed ? (
        <span>当前进程已获得 AX 信任，但 macOS 仍未允许它发送键鼠事件。请点击「申请键鼠事件发送权限」，再重新检测。</span>
      ) : (
        <span>系统设置中 LightLive 的开关已经开启，并不代表当前进程信任已生效。请先重新检测；仅系统授权不等于授予当前成员控制权限。</span>
      )}
      <span>若在「隐私与安全性 → 辅助功能 / 设备控制与数据访问 / 系统与 App 保护覆盖」开启后仍不通过，请在通话结束后用 ⌘Q 完全退出 LightLive，重新打开 Applications 的 LightLive，再检测。</span>
      <span>若重启仍无效，请仅移除系统列表里的旧 LightLive 记录，并手动重新添加当前 /Applications/LightLive.app、确认授权。不需要关闭系统保护或修改权限数据库。</span>
    </>
  );
}
