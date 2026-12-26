import { useEffect, useRef, useState } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import * as Tabs from "@radix-ui/react-tabs";
import { HelpCircle, RefreshCw, X } from "lucide-react";
import { UpdateChannelCard } from "../../features/updater";
import { ipcClient } from "../../ipc/client";
import {
  extractErrorMessage,
  ERROR_MESSAGES_ZH,
  type ErrorCode,
  QUALITY_PRESETS,
  type QualityPresetId,
  type UpdateChannel,
} from "../../ipc/types";
import { useAppStore, type SettingsTabKind } from "../../store/useAppStore";
import { ThemeSwitcher } from "../ThemeSwitcher";
import { ScreenPermissionRecovery } from "./ScreenPermissionRecovery";
import { MacControlPermissionDetails, MacControlPermissionRecovery, macControlRequestLabel } from "../../features/remote/MacControlPermissions";

function permLabel(state: string): string {
  if (state === "granted") return "已授权";
  if (state === "permanently_denied" || state === "denied") return "未授权";
  return "按需申请";
}

export function SettingsHelpModal() {
  const open = useAppStore((s) => s.activeModal === "settings");
  const settingsTab = useAppStore((s) => s.settingsTab);
  const setSettingsTab = useAppStore((s) => s.setSettingsTab);
  const closeModal = useAppStore((s) => s.closeModal);
  const appVersion = useAppStore((s) => s.appVersion);
  const osVersion = useAppStore((s) => s.osVersion);
  const platform = useAppStore((s) => s.platform);
  const settings = useAppStore((s) => s.settings);
  const setSettings = useAppStore((s) => s.setSettings);
  const permissions = useAppStore((s) => s.permissions);
  const setPermissions = useAppStore((s) => s.setPermissions);
  const updater = useAppStore((s) => s.snapshot.updater);
  const showToast = useAppStore((s) => s.showToast);
  const [confirmInstall, setConfirmInstall] = useState(false);
  const [permissionRefresh, setPermissionRefresh] = useState(0);
  const [requestingPermission, setRequestingPermission] = useState<"screen" | "accessibility" | null>(null);
  const [checkStatus, setCheckStatus] = useState<"checking" | "complete" | "error">("checking");
  const permissionRequestLock = useRef(false);
  const phase = useAppStore((s) => s.snapshot.phase);
  const inRoom = phase !== "lobby";
  const handleInstall = async (confirmed = false) => {
    if (inRoom && !confirmed) { setConfirmInstall(true); return; }
    setConfirmInstall(false);
    try { await ipcClient.updaterInstall(confirmed); }
    catch (err) { showToast(extractErrorMessage(err), "error"); }
  };

  useEffect(() => {
    if (!open || settingsTab !== "permissions") return;
    let active = true;
    const refresh = () => {
      if (!permissionRequestLock.current) setPermissionRefresh((n) => n + 1);
    };
    const refreshOnVisible = () => {
      if (document.visibilityState === "visible") refresh();
    };
    if (!requestingPermission) {
      setCheckStatus("checking");
      void ipcClient.permCheckAll().then((next) => {
        if (active) {
          setPermissions(next);
          setCheckStatus("complete");
        }
      }).catch((err) => {
        if (active) {
          setCheckStatus("error");
          showToast(extractErrorMessage(err), "warn");
        }
      });
    }
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", refreshOnVisible);
    return () => {
      active = false;
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", refreshOnVisible);
    };
  }, [open, settingsTab, permissionRefresh, requestingPermission, setPermissions, showToast]);
  useEffect(() => { if (!open) setConfirmInstall(false); }, [open]);

  const handleDefaultPresetChange = async (preset: QualityPresetId) => {
    try {
      const next = await ipcClient.settingsUpdate({
        audio: { defaultSharePreset: preset },
      });
      setSettings(next);
      showToast("默认共享画质已保存", "success");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleVideoEncoderChange = async (videoEncoder: "hardware" | "software") => {
    try {
      const next = await ipcClient.settingsUpdate({ advanced: { videoEncoder } });
      setSettings(next);
      showToast(videoEncoder === "hardware" ? "Hardware encoding selected" : "Software encoding selected", "success");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleChannelChange = async (channel: UpdateChannel) => {
    try {
      const next = await ipcClient.settingsUpdate({
        updater: { ...settings.updater, channel },
      });
      setSettings(next);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleSkipVersion = async () => {
    if (!updater.latestVersion) return;
    const next = await ipcClient.settingsUpdate({
      updater: { ...settings.updater, skippedVersion: updater.latestVersion },
    });
    setSettings(next);
    showToast(`已跳过版本 ${updater.latestVersion}`, "info");
  };

  const handleSnooze24h = async () => {
    const next = await ipcClient.settingsUpdate({
      updater: { ...settings.updater, snoozeUntilMs: Date.now() + 24 * 60 * 60 * 1000 },
    });
    setSettings(next);
    showToast("将在 24 小时后再提醒更新", "info");
  };

  const handleRefreshPerms = () => {
    if (!permissionRequestLock.current) setPermissionRefresh((n) => n + 1);
  };

  const handleRequestPermission = async (kind: "screen" | "accessibility") => {
    if (permissionRequestLock.current) return;
    permissionRequestLock.current = true;
    setRequestingPermission(kind);
    try {
      if (kind === "screen") await ipcClient.permRequestScreen();
      else await ipcClient.permRequestAccessibility();
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      permissionRequestLock.current = false;
      setRequestingPermission(null);
      handleRefreshPerms();
    }
  };

  return (
    <Dialog.Root open={open} onOpenChange={(v) => { if (!v) { setConfirmInstall(false); closeModal(); } }}>
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content
          className="ll-modal-content wide"
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            useAppStore.getState().handleEscapeKey();
          }}
        >
          <div className="ll-modal-header">
            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              <HelpCircle size={16} strokeWidth={1.75} aria-hidden="true" />
              <Dialog.Title className="ll-modal-title">设置、帮助与版本更新</Dialog.Title>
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
            <Tabs.Root
              value={settingsTab}
              onValueChange={(v) => setSettingsTab(v as SettingsTabKind)}
            >
              <Tabs.List className="ll-tabs-list" aria-label="设置与帮助标签页">
                <Tabs.Trigger className="ll-tabs-trigger" value="appearance">
                  外观偏好
                </Tabs.Trigger>
                <Tabs.Trigger className="ll-tabs-trigger" value="help">
                  使用帮助
                </Tabs.Trigger>
                <Tabs.Trigger className="ll-tabs-trigger" value="permissions">
                  网络与权限
                </Tabs.Trigger>
                <Tabs.Trigger className="ll-tabs-trigger" value="update">
                  版本更新
                </Tabs.Trigger>
              </Tabs.List>

              <Tabs.Content value="appearance" style={{ paddingTop: "16px", display: "flex", flexDirection: "column", gap: "16px" }}>
                <div className="ll-field">
                  <span className="ll-field-label">主题模式（即时生效，不中断通话与共享）</span>
                  <div>
                    <ThemeSwitcher />
                  </div>
                </div>

                <div className="ll-field">
                  <label className="ll-field-label" htmlFor="ll-video-encoder">
                    Video encoder
                  </label>
                  <select
                    id="ll-video-encoder"
                    className="ll-select"
                    value={settings.advanced.videoEncoder}
                    onChange={(e) => void handleVideoEncoderChange(e.target.value as "hardware" | "software")}
                  >
                    <option value="hardware">Hardware (fail if unavailable)</option>
                    <option value="software">Software (OpenH264)</option>
                  </select>
                </div>

                <div className="ll-field">
                  <label className="ll-field-label" htmlFor="ll-default-preset">
                    默认屏幕共享画质预设（下次共享生效）
                  </label>
                  <select
                    id="ll-default-preset"
                    className="ll-select"
                    value={settings.audio.defaultSharePreset}
                    onChange={(e) =>
                      void handleDefaultPresetChange(e.target.value as QualityPresetId)
                    }
                  >
                    {QUALITY_PRESETS.map((preset) => (
                      <option key={preset.id} value={preset.id}>
                        {preset.labelZh}
                      </option>
                    ))}
                  </select>
                </div>
              </Tabs.Content>

              <Tabs.Content value="help" style={{ paddingTop: "16px", display: "flex", flexDirection: "column", gap: "12px" }}>
                <div style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-secondary)" }}>
                  轻播面向 2–3 人好友开黑与远程协作：相同房间密钥即可直连，退出房间自动清空聊天与内存密钥，关窗即彻底退出。
                </div>
                <div className="ll-stats-grid">
                  <div className="ll-stat-box">
                    <span className="ll-stat-label">开麦 / 闭麦</span>
                    <span className="ll-stat-value mono">M</span>
                  </div>
                  <div className="ll-stat-box">
                    <span className="ll-stat-label">画面沉浸全屏</span>
                    <span className="ll-stat-value mono">F</span>
                  </div>
                  <div className="ll-stat-box">
                    <span className="ll-stat-label">逐层返回 / 退全屏</span>
                    <span className="ll-stat-value mono">Esc</span>
                  </div>
                </div>
              </Tabs.Content>

              <Tabs.Content value="permissions" style={{ paddingTop: "16px", display: "flex", flexDirection: "column", gap: "12px" }}>
                <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between" }}>
                  <span style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-secondary)" }}>
                    当前系统：{platform === "macos" ? `macOS ${osVersion}` : `Windows ${osVersion}`}
                  </span>
                  <button
                    type="button"
                    className="ll-btn sm"
                    disabled={requestingPermission !== null}
                    aria-busy={checkStatus === "checking"}
                    onClick={handleRefreshPerms}
                  >
                    <RefreshCw size={13} strokeWidth={1.75} aria-hidden="true" />
                    <span>重新检测权限</span>
                  </button>
                </div>
                <span role="status" style={{ fontSize: "var(--ll-text-xs)", color: "var(--ll-ink-muted)" }}>
                  {requestingPermission ? "正在等待系统权限申请…" : checkStatus === "checking" ? "正在检测当前应用的实际权限…" : checkStatus === "complete" ? "权限检测完成" : "检测失败，请重试；上次结果仅供参考"}
                </span>

                {[
                  {
                    kind: "mic" as const,
                    title: "麦克风权限",
                    desc: "仅在首次点击开麦时按需申请，未授权也可正常收听",
                    status: permissions.mic,
                  },
                  {
                    kind: "screen" as const,
                    title: "屏幕录制权限",
                    desc: platform === "macos" ? "在当前运行的应用中检测屏幕录制授权，不会自动开始共享" : "Windows 屏幕捕获无需单独录屏授权，实际共享仍受系统窗口保护等限制",
                    status: permissions.screen,
                  },
                  {
                    kind: "accessibility" as const,
                    title: "辅助功能权限",
                    desc: platform === "macos" ? "允许 LightLive 发送系统键鼠事件；仅系统授权不等于已允许某位成员控制" : "Windows 键鼠控制无需单独系统授权；仍受安全热键、系统权限和本次明确同意限制",
                    status: permissions.accessibility,
                  },
                ].map((item) => (
                  <div
                    key={item.kind}
                    style={{
                      display: "flex",
                      alignItems: "center",
                      justifyContent: "space-between",
                      gap: "12px",
                      padding: "10px 12px",
                      borderRadius: "var(--ll-radius-sm)",
                      background: "var(--ll-bg-subtle)",
                      border: "1px solid var(--ll-border-subtle)",
                    }}
                  >
                    <div>
                      <div style={{ fontWeight: "var(--ll-weight-semibold)", fontSize: "var(--ll-text-base)" }}>
                        {item.title}
                      </div>
                      <div style={{ fontSize: "var(--ll-text-xs)", color: "var(--ll-ink-muted)" }}>
                        {item.desc}
                      </div>
                    </div>
                    <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
                      <span className={`ll-pill${item.status === "granted" ? " accent" : ""}`}>
                        {platform === "windows" && item.kind !== "mic" ? "无需单独授权" : permLabel(item.status)}
                      </span>
                      {!(platform === "windows" && item.kind !== "mic") &&
                        !(platform === "macos" && item.kind === "screen" && permissions.screen !== "granted") &&
                        !(platform === "macos" && item.kind === "accessibility" && permissions.accessibility !== "granted") && <button
                        type="button"
                        className="ll-btn sm"
                        onClick={() => void ipcClient.permOpenSettings(item.kind).catch((err) => showToast(extractErrorMessage(err), "warn"))}
                      >
                        前往系统设置
                      </button>}
                    </div>
                  </div>
                ))}
                {platform === "macos" && permissions.screen !== "granted" && <ScreenPermissionRecovery
                  requesting={requestingPermission === "screen"} disabled={requestingPermission !== null} showRefresh={false}
                  onRequest={() => void handleRequestPermission("screen")}
                  onRefresh={handleRefreshPerms}
                  onError={(message) => showToast(message, "warn")}
                />}
                {platform === "macos" && permissions.accessibility === "granted" &&
                  <MacControlPermissionDetails permissions={permissions} />}
                {platform === "macos" && permissions.accessibility !== "granted" && (
                  <div role="alert" className="ll-field-error" style={{ display: "flex", flexDirection: "column", gap: 8 }}>
                    <strong>当前运行的 LightLive 未获得完整键鼠控制系统权限</strong>
                    <MacControlPermissionRecovery permissions={permissions} />
                    <div style={{ display: "flex", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
                      <button type="button" className="ll-btn sm" disabled={requestingPermission !== null}
                        onClick={() => void handleRequestPermission("accessibility")}>
                        {requestingPermission === "accessibility" ? "正在申请权限…" : macControlRequestLabel(permissions)}
                      </button>
                      <button type="button" className="ll-btn sm" disabled={requestingPermission !== null}
                        onClick={() => void ipcClient.permOpenSettings("accessibility").catch((err) => showToast(extractErrorMessage(err), "warn"))}>
                        前往系统设置
                      </button>
                    </div>
                  </div>
                )}
              </Tabs.Content>

              <Tabs.Content value="update" style={{ paddingTop: "16px", display: "flex", flexDirection: "column", gap: "14px" }}>
                <UpdateChannelCard
                  currentVersion={appVersion}
                  channel={settings.updater.channel}
                  status={updater.status}
                  latestVersion={updater.latestVersion}
                  notesMd={updater.notesMd}
                  totalBytes={updater.sizeBytes ?? 0}
                  downloadPct={updater.downloadPct}
                  errorMessage={updater.errorCode ? ERROR_MESSAGES_ZH[updater.errorCode as ErrorCode] ?? updater.errorCode : updater.status === "unconfigured" ? ERROR_MESSAGES_ZH.LL_E_UPDATE_UNCONFIGURED : null}
                  onChannelChange={(ch) => void handleChannelChange(ch)}
                  onCheckUpdate={(ch) =>
                    void ipcClient
                      .updaterCheck(ch)
                      .then(() => showToast("正在检查新版本…", "info"))
                      .catch((err) => showToast(extractErrorMessage(err), "warn"))
                  }
                  onStartOrResumeDownload={() => void ipcClient.updaterDownload().catch((err) => showToast(extractErrorMessage(err), "error"))}
                  onCancelDownload={() => void ipcClient.updaterCancel().catch((err) => showToast(extractErrorMessage(err), "warn"))}
                  onInstallAndRestart={() => void handleInstall()}
                />

                {confirmInstall && inRoom && (
                  <div className="ll-banner warn" role="alert">
                    安装更新将结束当前通话并退出房间。
                    <button className="ll-btn" type="button" onClick={() => setConfirmInstall(false)}>取消安装</button>
                    <button className="ll-btn danger" type="button" onClick={() => void handleInstall(true)}>确认退出房间并安装</button>
                  </div>
                )}
                {updater.status === "available" && (
                  <div style={{ display: "flex", gap: "8px" }}>
                    <button
                      type="button"
                      className="ll-btn sm"
                      onClick={() => void handleSnooze24h()}
                    >
                      24 小时后提醒
                    </button>
                    <button
                      type="button"
                      className="ll-btn sm ghost"
                      onClick={() => void handleSkipVersion()}
                    >
                      跳过此版本
                    </button>
                  </div>
                )}
              </Tabs.Content>
            </Tabs.Root>
          </div>

          <div className="ll-modal-footer">
            <Dialog.Close asChild>
              <button type="button" className="ll-btn primary">
                完成
              </button>
            </Dialog.Close>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
