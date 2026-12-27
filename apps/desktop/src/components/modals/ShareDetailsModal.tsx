import * as Dialog from "@radix-ui/react-dialog";
import { Activity, Copy, Download, RefreshCw, X } from "lucide-react";
import { ipcClient } from "../../ipc/client";
import { getVideoRendererLatencyDiagnostics } from "../../renderer/WebCodecsCanvas";
import { extractErrorMessage } from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";
import { displayVideoFps, encoderName, formatLoss, formatRate } from "../LiveMediaMetrics";

function Metric({ label, value }: { label: string; value: string }) {
  return <div className="ll-stat-box"><span className="ll-stat-label">{label}</span><span className="ll-stat-value tabular-nums mono">{value}</span></div>;
}

const signaled = (value: boolean | null | undefined) => value == null ? "--" : value ? "开" : "关";
const optionalNumber = (value: number | null | undefined, unit: string, precision?: number) => value == null || !Number.isFinite(value) ? "--" : `${precision == null ? value : Number(value.toFixed(precision))} ${unit}`;


export function ShareDetailsModal() {
  const open = useAppStore((s) => s.activeModal === "details");
  const closeModal = useAppStore((s) => s.closeModal);
  const sampledStats = useAppStore((s) => s.mediaStats);
  const videoFrameAvailable = useAppStore((s) => s.videoFrameAvailable);
  const isSharing = useAppStore((s) => s.snapshot.coord?.share.status === "active");
  const shareEpoch = useAppStore((s) => s.snapshot.coord?.share.shareEpoch);
  const isReconnecting = useAppStore((s) => s.snapshot.phase === "reconnecting");
  const permissions = useAppStore((s) => s.permissions);
  const isSharer = useAppStore((s) => s.snapshot.coord?.share.sharerPeerId === s.snapshot.selfPeerId);
  const noViewers = useAppStore((s) => (s.snapshot.coord?.peers.length ?? 0) <= 1);
  const showToast = useAppStore((s) => s.showToast);
  const mediaStats = isReconnecting || noViewers ? null : sampledStats;
  const route = mediaStats?.iceRouteDetails;
  const voice = mediaStats?.voiceTransport;
  const encoder = isSharing && isSharer ? mediaStats?.encoderDetails : null;
  const displayFps = displayVideoFps(mediaStats, isSharer);
  // mediaStats ticks once per second; renderer telemetry is sampled locally
  // and expires on idle/epoch transitions. Keep native receive and draw FPS separate.
  const renderer = isSharing && !isReconnecting && !isSharer && shareEpoch != null
    ? getVideoRendererLatencyDiagnostics(shareEpoch)
    : null;
  const encoderLimitation = encoder ? ({ none: "无报告限制", cpu: "CPU", bandwidth: "带宽", other: "其他" }[encoder.qualityLimitationReason]) : "--";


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
      const share = useAppStore.getState().snapshot.coord?.share;
      const videoLatency = share?.status === "active" ? getVideoRendererLatencyDiagnostics(share.shareEpoch) : null;
      const result = await ipcClient.diagExportSanitized(mode, videoLatency);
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

  const hasVideo = Boolean(mediaStats && mediaStats.width > 2 && mediaStats.height > 2 && displayFps != null && displayFps > 0 && mediaStats.bitrateKbps > 0 && (isSharer || videoFrameAvailable));
  // Native arrival does not establish smooth rendering. Only flag local
  // pipeline pressure when there are actual input frames to compare; quiet
  // static scenes and unavailable samples must not look like dropped frames.
  const rendererInput = renderer?.inputFps;
  const rendererLimited = rendererInput != null && rendererInput >= 10 && (
    (renderer?.decodedFps != null && renderer.decodedFps < rendererInput / 2) ||
    (renderer?.renderedFps != null && renderer.renderedFps < rendererInput / 2)
  );
  const qualityLabel = isReconnecting ? "正在重连" : !isSharing ? "未共享画面" :
    isSharer && noViewers ? "本机共享中 · 暂无观众（无发送统计）" :
    !hasVideo ? (isSharer && permissions.screen !== "granted" ? "等待有效画面（请检查录屏权限）" : "等待有效画面或采集异常") :
    isSharer ? "发送中（未验证对端出画）" : rendererLimited ? "接收中 · 解码/绘制波动" : mediaStats?.qualityState === "degraded"
      ? "画质受限"
      : mediaStats?.qualityState === "recovered"
        ? "已恢复"
        : "流畅稳定";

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
            <section aria-label="实时网络指标">
              <h3 className="ll-diagnostic-heading">网络 · 当前 ICE 连接</h3>
              <div className="ll-stats-grid">
                <Metric label="连接路径" value={connLabel} />
                <Metric label="往返延迟 (RTT)" value={mediaStats && mediaStats.rttMs > 0 ? `${mediaStats.rttMs} ms` : "--"} />
                <Metric label="视频丢包率" value={formatLoss(mediaStats)} />
                <Metric label="实时上传 ↑" value={formatRate(route?.txKbps)} />
                <Metric label="实时下载 ↓" value={formatRate(route?.rxKbps)} />
                <Metric label="估计可用上行" value={formatRate(route?.availableOutgoingKbps)} />
                <Metric label="传输协议" value={route?.protocol && route.protocol !== "unknown" ? route.protocol.toUpperCase() : "--"} />
                <Metric label="本端 → 对端候选" value={route ? `${route.localCandidateType} → ${route.remoteCandidateType}` : "--"} />
                <Metric label="中继协议" value={route?.relayProtocol && route.relayProtocol !== "unknown" ? route.relayProtocol.toUpperCase() : "--"} />
              </div>
              <p className="ll-diagnostic-note">上下行为当前选定的对等连接速率，并非整台电脑的带宽测速；估计可用上行受 WebRTC 拥塞控制影响。</p>
            </section>
            <section aria-label="实时语音传输指标">
              <h3 className="ll-diagnostic-heading">语音 · 当前选定对端连接</h3>
              <div className="ll-stats-grid">
                <Metric label="语音发送码率" value={formatRate(voice?.txKbps)} />
                <Metric label="语音接收码率" value={formatRate(voice?.rxKbps)} />
                <Metric label="语音往返延迟" value={optionalNumber(voice?.txRttMs, "ms", 2)} />
                <Metric label="发送语音丢包（对端 RTCP）" value={voice?.txLossPct != null && Number.isFinite(voice.txLossPct) ? `${voice.txLossPct.toFixed(1)}%` : "--"} />
                <Metric label="接收语音丢包（区间采样）" value={voice?.rxLossPct != null && Number.isFinite(voice.rxLossPct) ? `${voice.rxLossPct.toFixed(1)}%` : "--"} />
                <Metric label="接收抖动" value={optionalNumber(voice?.rxJitterMs, "ms", 2)} />
                <Metric label="接收抖动缓冲（区间平均）" value={optionalNumber(voice?.rxJitterBufferMs, "ms", 2)} />
                <Metric label="接收缺失音频补偿（区间采样）" value={optionalNumber(voice?.rxConcealedSamples, "samples")} />
                <Metric label="收发编码" value={`${voice?.txCodec ?? "--"} / ${voice?.rxCodec ?? "--"}`} />
                <Metric label="Opus FEC（发送 / 接收协商）" value={`${signaled(voice?.txOpusFecSignaled)} / ${signaled(voice?.rxOpusFecSignaled)}`} />
                <Metric label="Opus DTX（发送 / 接收协商）" value={`${signaled(voice?.txOpusDtxSignaled)} / ${signaled(voice?.rxOpusDtxSignaled)}`} />
              </div>
              <p className="ll-diagnostic-note">仅当前对端的麦克风语音流，不含共享系统/应用声音，也不是多人语音总和。发送丢包来自对端最近一次 RTCP 报告，接收丢包和缓冲为本地采样区间，时间窗口可能不同；补偿单位为音频采样点（samples），不是丢包数量。FEC / DTX 表示协商结果，不代表每个包实际使用。不可用指标显示 --。</p>
            </section>
            <section aria-label="实时视频指标">
              <h3 className="ll-diagnostic-heading">视频 · {isSharer ? "本端发送" : "本端接收"}</h3>
              <div className="ll-stats-grid">
                <Metric label="画面分辨率" value={mediaStats && mediaStats.width > 2 && mediaStats.height > 2 ? `${mediaStats.width}×${mediaStats.height}` : "--"} />
                <Metric label={isSharer ? "编码帧率" : "原生接收帧率"} value={optionalNumber(displayFps, "fps")} />
                {!isSharer && <>
                  <Metric label="IPC 到达帧率" value={optionalNumber(renderer?.inputFps, "fps")} />
                  <Metric label="解码输出帧率" value={optionalNumber(renderer?.decodedFps, "fps")} />
                  <Metric label="Canvas 绘制帧率" value={optionalNumber(renderer?.renderedFps, "fps")} />
                  <Metric label="4K decoder support" value={renderer?.decoderSupport === "supported" ? "supported" : renderer?.decoderSupport === "unsupported" ? "unsupported" : renderer?.decoderSupport === "probe_failed" ? "probe failed" : "probing"} />
                  <Metric label="decoder acceleration" value={renderer?.decoderHardwareAcceleration === "prefer-hardware" ? "prefer-hardware" : renderer?.decoderHardwareAcceleration ?? "--"} />
                  <Metric label="IPC dropped" value={optionalNumber(renderer?.ipcDroppedFrames, "frames")} />
                  <Metric label="IPC in flight" value={optionalNumber(renderer?.ipcInFlight, "frames")} />
                  <Metric label="IPC oldest pending" value={optionalNumber(renderer?.ipcOldestPendingMs, "ms")} />
                  <Metric label="IPC max ack age" value={optionalNumber(renderer?.ipcMaxAckAgeMs, "ms")} />
                  <Metric label="decode drops" value={renderer?.decodeDrops?.toString() ?? "--"} />
                  <Metric label="decoder resets" value={renderer?.decoderResets?.toString() ?? "--"} />
                  <Metric label="decode P95" value={optionalNumber(renderer?.decodeToOutputP95Ms, "ms", 1)} />
                  <Metric label="draw P95" value={optionalNumber(renderer?.canvasDrawP95Ms, "ms", 1)} />
                </>}
                <Metric label="视频码率" value={formatRate(mediaStats?.bitrateKbps)} />
                <Metric label="当前状态" value={qualityLabel} />
              </div>
            </section>
            {isSharing && isSharer && <section aria-label="实时编码指标">
              <h3 className="ll-diagnostic-heading">编码 · 本端发送</h3>
              <div className="ll-stats-grid">
                <Metric label="编码器" value={encoderName(mediaStats)} />
                <Metric label="性能限制" value={encoderLimitation} />
                <Metric label="高效编码" value={encoder?.powerEfficientEncoder == null ? "--" : encoder.powerEfficientEncoder ? "是" : "否"} />
                <Metric label="采集分辨率" value={encoder?.sourceWidth && encoder.sourceHeight ? `${encoder.sourceWidth}×${encoder.sourceHeight}` : "--"} />
                <Metric label="采集帧率" value={optionalNumber(encoder?.sourceFps, "fps")} />
                <Metric label="编码帧率" value={optionalNumber(encoder?.encodedFps, "fps")} />
                <Metric label="目标帧率" value={optionalNumber(encoder?.senderTargetFps, "fps")} />
                <Metric label="平均编码耗时" value={encoder?.meanEncodeMs != null && Number.isFinite(encoder.meanEncodeMs) ? `${encoder.meanEncodeMs.toFixed(2)} ms` : "--"} />
                <Metric label="编码器目标码率" value={formatRate(encoder?.encoderTargetKbps)} />
                <Metric label="发送码率上限" value={formatRate(encoder?.senderAllocationKbps)} />
                <Metric label="主动缩放倍率" value={encoder?.senderScaleDown == null ? "--" : `${encoder.senderScaleDown.toFixed(2)}×`} />
                <Metric label="编码输入路径" value={encoder?.inputPath === "d3d11_nv12" ? "D3D11 → NV12（主路径）" : encoder?.inputPath === "cpu_i420" ? "CPU 回读 → I420（兼容路径）" : "--"} />
                <Metric label="4K60 回退状态" value={encoder?.fallbackActive ? `是 · ${encoder.fallbackReason ?? "未说明原因"}` : encoder?.fallbackActive === false ? "否 · 主路径" : "--"} />
              </div>
              {encoder?.fallbackActive && <p role="alert" className="ll-diagnostic-note" style={{ color: "var(--ll-danger, #b42318)" }}>当前没有走 4K60 GPU 原生输入主路径。{encoder.fallbackReason === "gpu_texture_input_unavailable" ? "采集纹理仍经过 CPU 回读和 I420 转换，这会显著影响 4K60 稳定性。" : "当前编码器处于兼容回退状态，可能导致 4K60 掉帧。"}请导出诊断信息。</p>}
              <p className="ll-diagnostic-note">静止画面可能自然减少帧数；对照采集、编码与目标帧率可判断是否掉帧。接收端不显示无法获取的远端编码器信息。编码输入路径和回退状态用于确认是否走到 4K60 兼容方案。</p>
            </section>}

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
                disabled={isReconnecting}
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
