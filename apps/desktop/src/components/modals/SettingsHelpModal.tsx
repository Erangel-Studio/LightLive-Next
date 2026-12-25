import * as Dialog from "@radix-ui/react-dialog";
import * as Tabs from "@radix-ui/react-tabs";
import { HelpCircle, RefreshCw, ShieldCheck, X } from "lucide-react";
import { ipcClient } from "../../ipc/client";
import {
  extractErrorMessage,
  QUALITY_PRESETS,
  type QualityPresetId,
  type UpdateChannel,
} from "../../ipc/types";
import { useAppStore, type SettingsTabKind } from "../../store/useAppStore";
import { ThemeSwitcher } from "../ThemeSwitcher";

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

  const handleDefaultPresetChange = async (preset: QualityPresetId) => {
    try {
      const next = await ipcClient.settingsUpdate({
        audio: {
          ...settings.audio,
          defaultSharePreset: preset,
        },
      });
      setSettings(next);
      showToast("默认共享画质已保存", "success");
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

  const handleRefreshPerms = async () => {
    try {
      const next = await ipcClient.permCheckAll();
      setPermissions(next);
      showToast("权限状态已刷新", "success");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  return (
    <Dialog.Root open={open} onOpenChange={(v) => (!v ? closeModal() : undefined)}>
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
                  <label className="ll-field-label" htmlFor="ll-default-preset">
                    默认屏幕共享画质预设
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
                    onClick={() => void handleRefreshPerms()}
                  >
                    <RefreshCw size={13} strokeWidth={1.75} aria-hidden="true" />
                    <span>重新检测权限</span>
                  </button>
                </div>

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
                    desc: "开启屏幕共享时需要系统授权",
                    status: permissions.screen,
                  },
                  {
                    kind: "accessibility" as const,
                    title: "辅助功能权限",
                    desc: "后续允许他人协助操控键鼠时按需开启",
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
                        {permLabel(item.status)}
                      </span>
                      <button
                        type="button"
                        className="ll-btn sm"
                        onClick={() => void ipcClient.permOpenSettings(item.kind)}
                      >
                        前往系统设置
                      </button>
                    </div>
                  </div>
                ))}
              </Tabs.Content>

              <Tabs.Content value="update" style={{ paddingTop: "16px", display: "flex", flexDirection: "column", gap: "14px" }}>
                <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between" }}>
                  <div>
                    <div style={{ fontWeight: "var(--ll-weight-semibold)" }}>
                      当前版本 <span className="mono">v{appVersion}</span>
                    </div>
                    <div style={{ fontSize: "var(--ll-text-xs)", color: "var(--ll-ink-muted)" }}>
                      所有更新包均经过签名与哈希完整性校验
                    </div>
                  </div>

                  <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
                    <select
                      className="ll-select"
                      style={{ width: "auto", height: "32px" }}
                      aria-label="更新通道"
                      value={settings.updater.channel}
                      onChange={(e) =>
                        void handleChannelChange(e.target.value as UpdateChannel)
                      }
                    >
                      <option value="stable">稳定版</option>
                      <option value="beta">抢先版</option>
                    </select>
                    <button
                      type="button"
                      className="ll-btn sm primary"
                      disabled={updater.status === "checking" || updater.status === "downloading"}
                      onClick={() =>
                        void ipcClient
                          .updaterCheck(settings.updater.channel)
                          .then(() => showToast("正在检查新版本…", "info"))
                          .catch((err) => showToast(extractErrorMessage(err), "warn"))
                      }
                    >
                      <ShieldCheck size={14} strokeWidth={1.75} aria-hidden="true" />
                      <span>{updater.status === "checking" ? "检查中…" : "检查更新"}</span>
                    </button>
                  </div>
                </div>

                {updater.status === "available" && (
                  <div
                    style={{
                      padding: "12px",
                      borderRadius: "var(--ll-radius-sm)",
                      background: "var(--ll-accent-soft)",
                      border: "1px solid var(--ll-accent-soft-border)",
                      display: "flex",
                      flexDirection: "column",
                      gap: "10px",
                    }}
                  >
                    <div style={{ fontWeight: "var(--ll-weight-semibold)", color: "var(--ll-accent-ink)" }}>
                      发现新版本 v{updater.latestVersion}
                      {updater.sizeBytes
                        ? ` · ${(updater.sizeBytes / (1024 * 1024)).toFixed(1)} MB`
                        : ""}
                    </div>
                    {updater.notesMd && (
                      <div style={{ fontSize: "var(--ll-text-sm)", whiteSpace: "pre-wrap" }}>
                        {updater.notesMd}
                      </div>
                    )}
                    <div style={{ display: "flex", gap: "8px" }}>
                      <button
                        type="button"
                        className="ll-btn sm primary"
                        onClick={() => void ipcClient.updaterDownload()}
                      >
                        立即下载
                      </button>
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
                  </div>
                )}

                {updater.status === "downloading" && (
                  <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: "12px" }}>
                    <span className="tabular-nums">
                      正在下载更新包… {updater.downloadPct ?? 0}%
                    </span>
                    <button
                      type="button"
                      className="ll-btn sm"
                      onClick={() => void ipcClient.updaterCancel()}
                    >
                      取消下载
                    </button>
                  </div>
                )}

                {updater.status === "ready" && (
                  <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: "12px" }}>
                    <span>更新包已完成安全校验，随时可安装重启。</span>
                    <button
                      type="button"
                      className="ll-btn sm primary"
                      onClick={() => void ipcClient.updaterInstall()}
                    >
                      立即安装并重启
                    </button>
                  </div>
                )}

                {updater.status === "unconfigured" && (
                  <div style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-muted)" }}>
                    当前安装包未配置更新服务地址，请手动获取新版本。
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
