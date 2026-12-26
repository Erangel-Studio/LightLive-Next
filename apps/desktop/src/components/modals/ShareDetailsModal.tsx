import * as Dialog from "@radix-ui/react-dialog";
import { Activity, Copy, Download, RefreshCw, X } from "lucide-react";
import { ipcClient } from "../../ipc/client";
import { extractErrorMessage } from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";

export function ShareDetailsModal() {
  const open = useAppStore((s) => s.activeModal === "details");
  const closeModal = useAppStore((s) => s.closeModal);
  const mediaStats = useAppStore((s) => s.mediaStats);
  const videoFrameAvailable = useAppStore((s) => s.videoFrameAvailable);
  const isSharing = useAppStore((s) => s.snapshot.coord?.share.status === "active");
  const isReconnecting = useAppStore((s) => s.snapshot.phase === "reconnecting");
  const permissions = useAppStore((s) => s.permissions);
  const isSharer = useAppStore((s) => s.snapshot.coord?.share.sharerPeerId === s.snapshot.selfPeerId);
  const noViewers = useAppStore((s) => (s.snapshot.coord?.peers.length ?? 0) <= 1);
  const showToast = useAppStore((s) => s.showToast);

  const handleResetReconnect = async () => {
    try {
      await ipcClient.roomResetReconnect();
      showToast("已重置网络缓存并重新连接（默认保持闭麦）", "info");
      closeModal();
    } catch (err) {
      showToast(extractErrorMessage(err), "error");
    }
  };

  const handleExport = async (mode: "clipboard" | "saveFile") => {
    try {
      const result = await ipcClient.diagExportSanitized(mode);
      if (result === null) return;
      showToast(
        mode === "clipboard"
          ? "脱敏诊断信息已复制到剪贴板"
          : "脱敏诊断报告已导出",
        "success",
      );
    } catch (err) {
      showToast(extractErrorMessage(err), "error");
    }
  };

  const connLabel =
    mediaStats?.connectionType === "relay"
      ? "中继转发"
      : mediaStats?.connectionType === "direct"
        ? "点对点直连"
        : "等待连接";

  const hasVideo = Boolean(mediaStats && mediaStats.width > 2 && mediaStats.height > 2 && mediaStats.fps > 0 && mediaStats.bitrateKbps > 0 && (isSharer || videoFrameAvailable));
  const qualityLabel = isReconnecting ? "正在重连" : !isSharing ? "未共享画面" :
    isSharer && noViewers ? "本机共享中 · 暂无观众（无发送统计）" :
    !hasVideo ? (isSharer && permissions.screen !== "granted" ? "等待有效画面（请检查录屏权限）" : "等待有效画面或采集异常") :
    isSharer ? "发送中（未验证对端出画）" : mediaStats?.qualityState === "degraded"
      ? "弱网降档"
      : mediaStats?.qualityState === "recovered"
        ? "已恢复"
        : "流畅稳定";

  return (
    <Dialog.Root open={open} onOpenChange={(v) => (!v ? closeModal() : undefined)}>
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content
          className="ll-modal-content"
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            useAppStore.getState().handleEscapeKey();
          }}
        >
          <div className="ll-modal-header">
            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              <Activity size={16} strokeWidth={1.75} aria-hidden="true" />
              <Dialog.Title className="ll-modal-title">连接详情与排障</Dialog.Title>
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
            <div className="ll-stats-grid">
              <div className="ll-stat-box">
                <span className="ll-stat-label">连接路径</span>
                <span className="ll-stat-value">{connLabel}</span>
              </div>
              <div className="ll-stat-box">
                <span className="ll-stat-label">往返延迟</span>
                <span className="ll-stat-value tabular-nums mono">
                  {mediaStats && mediaStats.rttMs > 0 ? `${mediaStats.rttMs} ms` : "--"}
                </span>
              </div>
              <div className="ll-stat-box">
                <span className="ll-stat-label">丢包率</span>
                <span className="ll-stat-value tabular-nums mono">
                  {mediaStats ? `${mediaStats.lossPct.toFixed(1)}%` : "--"}
                </span>
              </div>
              <div className="ll-stat-box">
                <span className="ll-stat-label">画面分辨率</span>
                <span className="ll-stat-value tabular-nums mono">
                  {mediaStats && mediaStats.width > 0
                    ? `${mediaStats.width}×${mediaStats.height}`
                    : "--"}
                </span>
              </div>
              <div className="ll-stat-box">
                <span className="ll-stat-label">实时帧率</span>
                <span className="ll-stat-value tabular-nums mono">
                  {mediaStats ? `${mediaStats.fps} fps` : "--"}
                </span>
              </div>
              <div className="ll-stat-box">
                <span className="ll-stat-label">码率与状态</span>
                <span className="ll-stat-value tabular-nums mono">
                  {mediaStats
                    ? `${(mediaStats.bitrateKbps / 1000).toFixed(1)} Mbps · ${qualityLabel}`
                    : qualityLabel}
                </span>
              </div>
            </div>

            <div
              style={{
                padding: "12px",
                borderRadius: "var(--ll-radius-sm)",
                background: "var(--ll-bg-subtle)",
                border: "1px solid var(--ll-border-subtle)",
                fontSize: "var(--ll-text-sm)",
                color: "var(--ll-ink-secondary)",
              }}
            >
              脱敏诊断报告仅包含系统版本、网络指标与状态时间线，已自动剔除房间密钥、成员昵称、聊天内容、公网地址与本机路径。
            </div>

            <div style={{ display: "flex", flexWrap: "wrap", gap: "8px" }}>
              <button
                type="button"
                className="ll-btn"
                onClick={() => void handleResetReconnect()}
              >
                <RefreshCw size={15} strokeWidth={1.75} aria-hidden="true" />
                <span>重置网络并重连</span>
              </button>
              <button
                type="button"
                className="ll-btn"
                onClick={() => void handleExport("clipboard")}
              >
                <Copy size={15} strokeWidth={1.75} aria-hidden="true" />
                <span>复制脱敏诊断</span>
              </button>
              <button
                type="button"
                className="ll-btn"
                onClick={() => void handleExport("saveFile")}
              >
                <Download size={15} strokeWidth={1.75} aria-hidden="true" />
                <span>下载诊断文件</span>
              </button>
            </div>
          </div>

          <div className="ll-modal-footer">
            <Dialog.Close asChild>
              <button type="button" className="ll-btn primary">
                关闭
              </button>
            </Dialog.Close>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
