import * as Popover from "@radix-ui/react-popover";
import {
  Activity,
  ChevronDown,
  Copy,
  Eye,
  EyeOff,
  FileUp,
  Gamepad2,
  Gauge,
  HelpCircle,
  KeyRound,
  Ellipsis,
  LogOut,
  Maximize2,
  MessageSquare,
  Mic,
  MicOff,
  Monitor,
  MonitorOff,
  MousePointer2,
  PanelRightClose,
  PanelRightOpen,
  ShieldAlert,
  SlidersHorizontal,
  Ticket,
  Volume2,
  X,
} from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { moveDirectionalFocus } from "../components/keyboardNavigation";
import { ChatPanel } from "../components/ChatPanel";
import { displayVideoFps, LiveMediaMetrics } from "../components/LiveMediaMetrics";
import { PeerCard } from "../components/PeerCard";
import { ShareSwapBanner, useShareSwapRequest } from "../components/ShareSwapBanner";
import {
  InviteCodeModal,
  type ActiveInviteItem,
  type CreateInviteOptions,
} from "../features/invites/InviteCodeModal";
import { EntryApprovalBanner } from "../features/invites/EntryApprovalBanner";
import { ControllerFocusOverlay } from "../features/remote/ControllerFocusOverlay";
import { EmergencyStillSharingBanner } from "../features/remote/EmergencyStillSharingBanner";
import { HostControlBanner } from "../features/remote/HostControlBanner";
import {
  CrashConsentModal,
  type CrashSummaryPreview,
  type CrashUploadDecision,
} from "../features/updater/CrashConsentModal";
import { ipcClient, isTauriRuntime } from "../ipc/client";
import {
  ERROR_MESSAGES_ZH,
  extractErrorMessage,
  getPresetSpec,
  QUALITY_PRESETS,
  type QualityPresetId,
} from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

export function RoomWorkbench() {
  const snapshot = useAppStore((s) => s.snapshot);
  const entryRequests = useAppStore((s) => s.entryRequests);
  const handleEntryDecision = async (requestId: string, decision: "approve" | "deny") => {
    try { await ipcClient.roomEntryDecide(requestId, decision); }
    catch (err) { useAppStore.getState().showToast(extractErrorMessage(err), "warn"); }
  };
  const audioLevels = useAppStore((s) => s.audioLevels);
  const mediaStats = useAppStore((s) => s.mediaStats);
  const videoFrameAvailable = useAppStore((s) => s.videoFrameAvailable);
  const sidebarOpen = useAppStore((s) => s.sidebarOpen);
  const toggleSidebar = useAppStore((s) => s.toggleSidebar);
  const setFullscreen = useAppStore((s) => s.setFullscreen);
  const openModal = useAppStore((s) => s.openModal);
  const selectedPreset = useAppStore((s) => s.selectedPreset);
  const setSelectedPreset = useAppStore((s) => s.setSelectedPreset);
  const sharePresetMenuOpen = useAppStore((s) => s.sharePresetMenuOpen);
  const setSharePresetMenuOpen = useAppStore((s) => s.setSharePresetMenuOpen);
  const unreadChatCount = useAppStore((s) => s.unreadChatCount);
  const localPreviewExpanded = useAppStore((s) => s.localPreviewExpanded);
  const setLocalPreviewExpanded = useAppStore((s) => s.setLocalPreviewExpanded);
  const revealedKey = useAppStore((s) => s.revealedKey);
  const revealedKeyExpiresAtMs = useAppStore((s) => s.revealedKeyExpiresAtMs);
  const setRevealedKey = useAppStore((s) => s.setRevealedKey);
  const clearRevealedKey = useAppStore((s) => s.clearRevealedKey);
  const showToast = useAppStore((s) => s.showToast);

  const [nowMs, setNowMs] = useState(() => Date.now());
  const [toolsOpen, setToolsOpen] = useState(false);
  const [changingSenderPreset, setChangingSenderPreset] = useState(false);

  // Wave 3 extension panels state
  const activeModal = useAppStore((s) => s.activeModal);
  const closeModal = useAppStore((s) => s.closeModal);
  const [invites, setInvites] = useState<ActiveInviteItem[]>([]);
  const [entryApprovalEnabled, setEntryApprovalEnabled] = useState(false);
  const [crashReports, setCrashReports] = useState<CrashSummaryPreview[]>([]);

  const coord = snapshot.coord;
  const peers = coord?.peers ?? [];
  const share = coord?.share;
  const control = coord?.control;
  const isSharing = share?.status === "active";
  const isSharer = isSharing && share?.sharerPeerId === snapshot.selfPeerId;
  const isSolo = peers.length <= 1;
  const hostKmEligible = !isTauriRuntime() || Boolean(share?.status === "active" && share.sourceKind === "display" && share.sourceDisplayId &&
    peers.find((p) => p.peerId === share.sharerPeerId)?.capabilities.canBeControlledKm);
  const isReconnecting = snapshot.phase === "reconnecting";
  // Share start requires an authoritative live room snapshot. The workbench
  // remains visible while reconnecting, but the native command deliberately
  // rejects share_start until the signaling gate is restored. Keep the picker
  // closed instead of presenting a source dialog that can only end in the
  // generic LL_E_INVALID_STATE toast.
  const canStartShare = snapshot.phase === "active";
  const isControlActive = control?.status === "active" || control?.status === "paused";
  const isSelfController =
    isControlActive && control?.controllerPeerId === snapshot.selfPeerId;
  const pendingCtrlReq = control?.pendingRequest ?? null;
  const requestBusy = useAppStore((s) => s.controlSubmission !== null);
  const isRequestingSharer = Boolean(
    pendingCtrlReq &&
      snapshot.selfPeerId &&
      pendingCtrlReq.requesterPeerId === snapshot.selfPeerId &&
      share?.sharerPeerId &&
      pendingCtrlReq.targetPeerId === share.sharerPeerId,
  );

  useEffect(() => {
    if ((!revealedKey || !revealedKeyExpiresAtMs) && !isRequestingSharer) return;
    setNowMs(Date.now());
    const t = setInterval(() => setNowMs(Date.now()), 250);
    return () => clearInterval(t);
  }, [revealedKey, revealedKeyExpiresAtMs, isRequestingSharer]);

  const requestRemainingSec =
    isRequestingSharer && pendingCtrlReq
      ? Math.max(0, Math.ceil((pendingCtrlReq.expiresAtMs - nowMs) / 1000))
      : 0;

  useEffect(() => {
    let active = true;
    let unlisten: (() => void) | null = null;
    void ipcClient
      .onInviteState((payload) => {
        if (!active) return;
        setEntryApprovalEnabled(payload.entryApprovalEnabled);
        setInvites(payload.invites);
      })
      .then((fn) => {
        if (active) unlisten = fn;
        else fn();
      });
    return () => {
      active = false;
      unlisten?.();
    };
  }, []);

  const handleOpenInvite = () => {
    openModal("invite");
    void ipcClient.inviteList().catch((err) => showToast(extractErrorMessage(err), "warn"));
  };

  const handleCreateInvite = async (opts: CreateInviteOptions) => {
    try {
      await ipcClient.inviteCreate(opts);
      // Only accept the authoritative invite_state event from signaling.
      showToast("已提交生成邀请码请求，等待服务端返回", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
      return undefined;
    }
  };

  const handleRevokeInvite = async (code: string) => {
    try {
      await ipcClient.inviteRevoke(code);
      showToast("已提交撤销请求，等待服务端确认", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleToggleEntryApproval = async (enabled: boolean) => {
    try {
      await ipcClient.roomApprovalConfig(enabled);
      showToast("已提交审批设置请求，等待服务端确认", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleOpenCrashConsent = async () => {
    const roomIdentity = snapshot.imgBaseUrl;
    try {
      const list = await ipcClient.crashListReports();
      if (useAppStore.getState().snapshot.imgBaseUrl !== roomIdentity) return;
      setCrashReports(list);
      if (list.length === 0) { showToast("本地暂无未处理的崩溃摘要", "info"); return; }
      openModal("crash");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleCrashDecision = (decision: CrashUploadDecision) => {
    closeModal();
    if (decision === "deny") showToast("本地保留，不上传崩溃摘要", "info");
    else showToast("崩溃摘要上传服务未开放，未上传任何内容", "warn");
  };

  const handleClearCrashReports = async () => {
    try {
      await ipcClient.crashClearReports();
      setCrashReports([]);
      closeModal();
      showToast("已清空本地崩溃摘要记录", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const sharerName = useMemo(() => {
    if (!share?.sharerPeerId) return "";
    return peers.find((p) => p.peerId === share.sharerPeerId)?.nickname ?? "成员";
  }, [peers, share?.sharerPeerId]);

  const activeSpeakers = useMemo(() => {
    const names: string[] = [];
    for (const peer of peers) {
      const speaking =
        peer.peerId === snapshot.selfPeerId
          ? !snapshot.localVoice.muted && audioLevels.selfSpeaking
          : Boolean(audioLevels.peerSpeaking[peer.peerId]);
      if (speaking) {
        names.push(peer.nickname);
      }
    }
    return names;
  }, [peers, snapshot.selfPeerId, snapshot.localVoice.muted, audioLevels]);

  const revealCountdownSec =
    revealedKey && revealedKeyExpiresAtMs
      ? Math.max(0, Math.ceil((revealedKeyExpiresAtMs - nowMs) / 1000))
      : 0;

  const handleToggleRevealKey = async () => {
    if (!snapshot.canRevealKey) {
      showToast(ERROR_MESSAGES_ZH.LL_E_KEY_HIDDEN_IN_SHARE, "info");
      return;
    }
    if (revealedKey) {
      clearRevealedKey();
      return;
    }
    try {
      const plain = await ipcClient.roomRevealKey();
      setRevealedKey(plain, 10_000);
    } catch (err) {
      showToast(extractErrorMessage(err), "info");
    }
  };

  const handleCopyKey = async () => {
    try {
      const plain = revealedKey ?? (await ipcClient.roomRevealKey());
      if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(plain);
      }
      showToast("房间密钥已复制到剪贴板", "success");
    } catch (err) {
      showToast(extractErrorMessage(err), "info");
    }
  };

  const handleToggleMic = async () => {
    try {
      await ipcClient.audioSetMuted(!snapshot.localVoice.muted);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleStopShare = async () => {
    try {
      await ipcClient.shareStop();
      showToast("已停止共享屏幕，语音保持畅通", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "error");
    }
  };

  const shareSwap = useShareSwapRequest();

  const handleSenderPresetChange = async (presetId: QualityPresetId) => {
    if (!isSharer || isReconnecting || changingSenderPreset || presetId === share?.presetId) return;
    setChangingSenderPreset(true);
    try {
      await ipcClient.shareSetSenderPreset(presetId);
      setSelectedPreset(presetId);
      showToast(`已切换发送画质：${getPresetSpec(presetId).shortLabel}`, "success");
    } catch (err) {
      showToast(extractErrorMessage(err), "error");
    } finally {
      setChangingSenderPreset(false);
    }
  };

  const handleViewerPresetChange = async (presetId: QualityPresetId) => {
    try {
      await ipcClient.shareSetViewerPreset(presetId);
      showToast(`已调整观看清晰度为 ${getPresetSpec(presetId).shortLabel}`, "success");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleRequestSharerControl = () => {
    if (!share?.sharerPeerId || !hostKmEligible || isReconnecting || isControlActive || pendingCtrlReq) return;
    void useAppStore.getState().submitControlRequest(share.sharerPeerId);
  };

  const handleCancelControlRequest = () => {
    if (!pendingCtrlReq || !isRequestingSharer) return;
    void useAppStore.getState().cancelControlRequest(pendingCtrlReq.requestId);
  };

  const presetSpec = getPresetSpec(selectedPreset);
  const activityLabel = isControlActive
    ? "远程控制中"
    : isSharing
      ? "屏幕共享中"
      : "语音通话";

  const connPillText = isReconnecting ? "重连中…" : mediaStats
    ? `${mediaStats.connectionType === "relay" ? "中继" : mediaStats.connectionType === "direct" ? "直连" : "连接检测中"}${mediaStats.rttMs > 0 ? ` · ${mediaStats.rttMs} ms` : ""}`
    : "已连接";

  const displayFps = displayVideoFps(mediaStats, isSharer);
  const resolutionText =
    isSharer && peers.length <= 1 ? "本机共享 · 暂无观众" :
    mediaStats && mediaStats.width > 2 && mediaStats.height > 2 && displayFps != null && displayFps > 0 && (isSharer || videoFrameAvailable)
      ? `${mediaStats.width}×${mediaStats.height} · ${displayFps}fps`
      : isSharer ? "本机共享 · 等待发送统计" : "等待有效画面";

  const showMirrorGuard =
    isSharer && snapshot.localShare.hideLocalMirror && !localPreviewExpanded;

  return (
    <div className="ll-shell">
      {/* 52px Top Status Bar */}
      <header className="ll-topbar ll-room-topbar">
        <div className="ll-topbar-group ll-room-status">
          <span
            className={`ll-dot${isReconnecting ? " warn ll-pulse-dot" : ""}`}
            aria-label={isReconnecting ? "网络重连中" : "房间已连接"}
          />
          <span className={`ll-pill tabular-nums${isReconnecting ? " warn" : " accent"}`}>
            {connPillText}
          </span>
          <span className={`ll-pill${isControlActive ? " control" : ""}`}>
            {activityLabel}
          </span>

          {/* Masked room key capsule */}
          <div className="ll-pill ll-room-key-pill">
            <KeyRound size={13} strokeWidth={1.75} aria-hidden="true" />
            <span className="mono tabular-nums truncate" data-testid="room-key-display"
              title={revealedKey && snapshot.canRevealKey ? revealedKey : undefined}>
              {revealedKey && snapshot.canRevealKey
                ? `${revealedKey} (${revealCountdownSec}s)`
                : snapshot.roomKeyMasked ?? "••••-••••"}
            </span>
            <button
              type="button"
              className="ll-btn sm icon-only ghost"
              disabled={!snapshot.canRevealKey}
              onClick={() => void handleToggleRevealKey()}
              aria-label={
                !snapshot.canRevealKey
                  ? "共享期间已隐藏房间密钥"
                  : revealedKey
                    ? "隐藏房间密钥"
                    : "显示房间密钥（10秒后自动隐藏）"
              }
              title={
                !snapshot.canRevealKey
                  ? ERROR_MESSAGES_ZH.LL_E_KEY_HIDDEN_IN_SHARE
                  : revealedKey
                    ? "隐藏房间密钥"
                    : "显示密钥（10秒后自动隐藏）"
              }
            >
              {revealedKey && snapshot.canRevealKey ? (
                <EyeOff size={13} strokeWidth={1.75} aria-hidden="true" />
              ) : (
                <Eye size={13} strokeWidth={1.75} aria-hidden="true" />
              )}
            </button>
            <button
              type="button"
              className="ll-btn sm icon-only ghost"
              disabled={!snapshot.canRevealKey}
              onClick={() => void handleCopyKey()}
              aria-label="复制房间密钥"
              title={
                snapshot.canRevealKey
                  ? "复制房间密钥"
                  : ERROR_MESSAGES_ZH.LL_E_KEY_HIDDEN_IN_SHARE
              }
            >
              <Copy size={13} strokeWidth={1.75} aria-hidden="true" />
            </button>
          </div>
        </div>

        <div className="ll-topbar-group ll-room-actions">
          <Popover.Root open={toolsOpen} onOpenChange={setToolsOpen}>
            <Popover.Trigger asChild>
              <button type="button" className="ll-btn sm ghost" aria-label="房间工具" title="房间工具">
                <Ellipsis size={15} strokeWidth={1.75} aria-hidden="true" />
                <span>房间工具</span>
              </button>
            </Popover.Trigger>
            <Popover.Portal>
              <Popover.Content className="ll-popover-menu ll-room-tools-menu" sideOffset={8} align="end"
                aria-label="房间工具" onEscapeKeyDown={(e) => { e.preventDefault(); setToolsOpen(false); }}>
                <button
                  type="button"
                  className="ll-menu-item"
                  data-testid="topbar-invite-btn"
                  disabled={isReconnecting || (isTauriRuntime() && coord?.coordinatorPeerId !== snapshot.selfPeerId)}
                  title="仅房间协调者可管理邀请和入房审批"
                  onClick={() => { setToolsOpen(false); handleOpenInvite(); }}
                >
                  <Ticket size={14} strokeWidth={1.75} aria-hidden="true" />
                  <span>邀请</span>
                </button>
                <button
                  type="button"
                  className="ll-menu-item"
                  data-testid="topbar-gamepad-btn"
                  disabled title="虚拟手柄驱动尚未通过验收，暂未开放"
                >
                  <Gamepad2 size={14} strokeWidth={1.75} aria-hidden="true" />
                  <span>手柄（未开放）</span>
                </button>
                <button
                  type="button"
                  className="ll-menu-item"
                  data-testid="topbar-file-transfer-btn"
                  disabled={!isTauriRuntime() || isReconnecting} title="双方开启后可互传小文件"
                  onClick={() => { setToolsOpen(false); openModal("file_transfer"); }}
                >
                  <FileUp size={14} strokeWidth={1.75} aria-hidden="true" />
                  <span>传文件</span>
                </button>
                <button
                  type="button"
                  className="ll-menu-item"
                  data-testid="topbar-ping-probe-btn"
                  disabled={!isTauriRuntime() || isReconnecting} title="需双方同意的点对点延迟探测"
                  onClick={() => { setToolsOpen(false); openModal("ping_probe"); }}
                >
                  <Gauge size={14} strokeWidth={1.75} aria-hidden="true" />
                  <span>测延迟</span>
                </button>
                <button
                  type="button"
                  className="ll-menu-item"
                  data-testid="topbar-crash-reports-btn"
                  onClick={() => { setToolsOpen(false); void handleOpenCrashConsent(); }}
                >
                  <ShieldAlert size={14} strokeWidth={1.75} aria-hidden="true" />
                  <span>崩溃摘要</span>
                </button>
              </Popover.Content>
            </Popover.Portal>
          </Popover.Root>
          <button
            type="button"
            className="ll-btn sm ghost"
            onClick={() => openModal("details")}
          >
            <Activity size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>详情与排障</span>
          </button>
          <button
            type="button"
            className="ll-btn sm ghost"
            onClick={() => openModal("settings", { settingsTab: "appearance" })}
          >
            <HelpCircle size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>设置与帮助</span>
          </button>
        </div>
      </header>

      <EntryApprovalBanner requests={entryRequests}
        onApprove={(id) => handleEntryDecision(id, "approve")}
        onDeny={(id) => handleEntryDecision(id, "deny")}
      />
      {/* Reconnecting banner */}
      {isReconnecting && (
        <div className="ll-banner warn" role="status">
          <span>正在自动重连，恢复后可重新发起共享。聊天记录已保留，麦克风将保持关闭。</span>
          <button
            type="button"
            className="ll-btn sm"
            onClick={() => openModal("details")}
          >
            查看排障
          </button>
        </div>
      )}

      {/* Emergency Still-Sharing Anti-Fool Banner (never auto-hides) */}
      <EmergencyStillSharingBanner />

      {/* Host-side Active / Paused Remote Control Banner */}
      <HostControlBanner />

      {/* Share Swap Approval Banner */}
      <ShareSwapBanner />

      {/* Main Content Area: Stage + 320px Right Sidebar */}
      <div className="ll-workbench-body">
        <section
          className={`ll-stage-col${isSharing ? " is-sharing" : ""}`}
          aria-label={isSharing ? "共享画面舞台" : "语音成员舞台"}
        >
          {/* Floating speaker pill when sidebar is collapsed */}
          {!sidebarOpen && activeSpeakers.length > 0 && (
            <div className="ll-speaker-pill" aria-live="polite">
              <Volume2 size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>正在说话：{activeSpeakers.join("、")}</span>
            </div>
          )}

          {!isSharing ? (
            <>
              {isSolo && (
                <div className="ll-solo-card" data-testid="solo-wait-card">
                  <div>
                    <div style={{ fontWeight: "var(--ll-weight-semibold)", fontSize: "var(--ll-text-md)" }}>
                      等待好友加入房间（当前 1 人）
                    </div>
                    <div style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-secondary)", marginTop: "2px" }}>
                      把房间密钥发给好友，输入相同密钥即可一起语音与共享屏幕
                    </div>
                  </div>
                  <button
                    type="button"
                    className="ll-btn primary"
                    onClick={() => void handleCopyKey()}
                  >
                    <Copy size={15} strokeWidth={1.75} aria-hidden="true" />
                    <span>一键复制密钥</span>
                  </button>
                </div>
              )}

              <div className="ll-voice-grid" data-testid="voice-peer-grid">
                {peers.map((peer) => {
                  const isSelf = peer.peerId === snapshot.selfPeerId;
                  const isSpeaking = isSelf
                    ? !snapshot.localVoice.muted && audioLevels.selfSpeaking
                    : Boolean(audioLevels.peerSpeaking[peer.peerId]);
                  return (
                    <PeerCard
                      key={peer.peerId}
                      peer={peer}
                      isSelf={isSelf}
                      isSpeaking={isSpeaking}
                      selfPickupActive={
                        isSelf &&
                        !snapshot.localVoice.muted &&
                        (audioLevels.selfSpeaking || audioLevels.selfRms > 0.004)
                      }
                    />
                  );
                })}
              </div>
            </>
          ) : (
            <div className="ll-video-shell" data-testid="share-stage">
              <div className="ll-video-bar">
                <div style={{ display: "flex", alignItems: "center", gap: "8px", minWidth: 0 }}>
                  <Monitor size={15} strokeWidth={1.75} style={{ color: "var(--ll-accent)" }} aria-hidden="true" />
                  <span className="truncate" style={{ fontWeight: "var(--ll-weight-semibold)" }}>
                    {isSharer ? "我正在共享屏幕" : `${sharerName} 正在共享屏幕`}
                  </span>
                  <span className="ll-pill tabular-nums mono" title={isSharer ? "编码帧率" : "原生接收帧率（非 Canvas 绘制帧率）"}>{resolutionText}</span>
                  <LiveMediaMetrics stats={isReconnecting || peers.length <= 1 ? null : mediaStats} onDetails={() => openModal("details")} />
                </div>

                <div style={{ display: "flex", alignItems: "center", gap: "6px" }}>
                  {isSharer ? (
                    <>
                      <button
                        type="button"
                        className="ll-btn sm"
                        disabled={isReconnecting}
                        onClick={() => openModal("source_picker", { sourcePickerMode: "switch" })}
                      >
                        切换画面
                      </button>
                      <button
                        type="button"
                        className="ll-btn sm control"
                        disabled={snapshot.phase !== "active" || !share || share.sourceKind !== "display" || !share.sourceDisplayId || peers.length <= 1 || isControlActive} title="需共享整屏并具备键鼠权限"
                        onClick={() => openModal("host_grant")}
                      >
                        <MousePointer2 size={14} strokeWidth={1.75} aria-hidden="true" />
                        <span>授权控制</span>
                      </button>
                    </>
                  ) : (
                    <>
                      <button
                        type="button"
                        className="ll-btn sm"
                        disabled={!shareSwap.canRequest}
                        onClick={() => void shareSwap.request()}
                      >
                        换我共享屏幕
                      </button>
                      {!isSelfController &&
                        (isRequestingSharer ? (
                          <button
                            type="button"
                            className="ll-btn sm warn-soft"
                            disabled={requestBusy || isReconnecting}
                            onClick={() => void handleCancelControlRequest()}
                          >
                            <X size={13} strokeWidth={1.75} aria-hidden="true" />
                            <span className="tabular-nums">
                              {requestBusy ? "等待房间确认…" : `取消请求 (${requestRemainingSec}s)`}
                            </span>
                          </button>
                        ) : (
                          <button
                            type="button"
                            className="ll-btn sm control-soft"
                            disabled={!hostKmEligible || isReconnecting || requestBusy || isControlActive || Boolean(pendingCtrlReq)} title="需对方共享整屏并具备键鼠权限"
                            onClick={() => void handleRequestSharerControl()}
                          >
                            <MousePointer2 size={14} strokeWidth={1.75} aria-hidden="true" />
                            <span>{requestBusy ? "等待房间确认…" : "请求远程控制"}</span>
                          </button>
                        ))}
                    </>
                  )}
                  <button
                    type="button"
                    className="ll-btn sm"
                    onClick={() => setFullscreen(true)}
                  >
                    <Maximize2 size={14} strokeWidth={1.75} aria-hidden="true" />
                    <span>画面全屏 (F)</span>
                  </button>
                </div>
              </div>

              <div className="ll-video-viewport">
                {showMirrorGuard ? (
                  <div className="ll-mirror-guard" data-testid="mirror-guard-card">
                    <Monitor size={28} strokeWidth={1.75} aria-hidden="true" />
                    <div style={{ fontSize: "var(--ll-text-md)", fontWeight: "var(--ll-weight-semibold)" }}>
                      正在向房间共享你的完整屏幕
                    </div>
                    <p>
                      已自动隐藏本机回显，避免出现无限镜像套娃；你仍可正常与好友语音和聊天。
                    </p>
                    <button
                      type="button"
                      className="ll-btn sm"
                      onClick={() => setLocalPreviewExpanded(true)}
                    >
                      展开本机预览
                    </button>
                  </div>
                ) : (
                  <>
                    <ControllerFocusOverlay shareEpoch={share?.shareEpoch ?? 0} />
                    {isSharer && snapshot.localShare.hideLocalMirror && localPreviewExpanded && (
                      <button
                        type="button"
                        className="ll-btn sm"
                        style={{ position: "absolute", top: "12px", left: "12px" }}
                        onClick={() => setLocalPreviewExpanded(false)}
                      >
                        收起本机预览
                      </button>
                    )}
                  </>
                )}
              </div>

              <div className="ll-video-footer">
                <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
                  {!isSharer ? (
                    <>
                      <span>观看清晰度（仅影响你本机）：</span>
                      <select
                        className="ll-select"
                        style={{ width: "auto", height: "28px", fontSize: "var(--ll-text-xs)", padding: "0 8px" }}
                        aria-label="观看清晰度偏好"
                        value={snapshot.localShare.viewerMaxPreset ?? share?.presetId ?? "office_1080p30"}
                        onChange={(e) =>
                          void handleViewerPresetChange(e.target.value as QualityPresetId)
                        }
                      >
                        {QUALITY_PRESETS.map((p) => (
                          <option key={p.id} value={p.id}>
                            {p.labelZh}
                          </option>
                        ))}
                      </select>
                    </>
                  ) : (
                    <>
                      <span>发送画质：</span>
                      <select
                        className="ll-select"
                        style={{ width: "auto", height: "28px", fontSize: "var(--ll-text-xs)", padding: "0 8px" }}
                        aria-label="当前发送画质"
                        title="切换会短暂重新启动屏幕共享，保持同一画面来源"
                        disabled={changingSenderPreset || isReconnecting}
                        value={share?.presetId ?? selectedPreset}
                        onChange={(e) => void handleSenderPresetChange(e.target.value as QualityPresetId)}
                      >
                        {QUALITY_PRESETS.map((p) => <option key={p.id} value={p.id}>{p.labelZh}</option>)}
                      </select>
                      {changingSenderPreset && <span role="status">正在切换…</span>}
                    </>
                  )}
                </div>

                <button
                  type="button"
                  className="ll-btn sm ghost"
                  onClick={() => openModal("details")}
                >
                  画面详情 / 排障 ›
                </button>
              </div>
            </div>
          )}
        </section>

        {/* 320px Right Collaboration Sidebar */}
        {sidebarOpen && (
          <aside className="ll-sidebar" aria-label="右侧协作栏">
            {isSharing && (
              <div className="ll-compact-peers" data-testid="compact-peer-list">
                {peers.map((peer) => {
                  const isSelf = peer.peerId === snapshot.selfPeerId;
                  const isSpeaking = isSelf
                    ? !snapshot.localVoice.muted && audioLevels.selfSpeaking
                    : Boolean(audioLevels.peerSpeaking[peer.peerId]);
                  return (
                    <PeerCard
                      key={peer.peerId}
                      peer={peer}
                      isSelf={isSelf}
                      isSpeaking={isSpeaking}
                      selfPickupActive={
                        isSelf &&
                        !snapshot.localVoice.muted &&
                        (audioLevels.selfSpeaking || audioLevels.selfRms > 0.004)
                      }
                      compact
                    />
                  );
                })}
              </div>
            )}
            <ChatPanel />
          </aside>
        )}
      </div>

      {/* 60px 3-Section Fixed Bottom Bar */}
      <footer className="ll-dock">
        <div className="ll-dock-left">
          <button
            type="button"
            className={`ll-btn${!snapshot.localVoice.muted ? " primary" : ""}${
              !snapshot.localVoice.muted &&
              (audioLevels.selfSpeaking || audioLevels.selfRms > 0.004)
                ? " ll-pickup-ring"
                : ""
            }`}
            onClick={() => void handleToggleMic()}
            aria-pressed={!snapshot.localVoice.muted}
          >
            {snapshot.localVoice.muted ? (
              <MicOff size={16} strokeWidth={1.75} aria-hidden="true" />
            ) : (
              <Mic size={16} strokeWidth={1.75} aria-hidden="true" />
            )}
            <span>{snapshot.localVoice.muted ? "已闭麦 (M)" : "已开麦 (M)"}</span>
            {!snapshot.localVoice.muted && (
              <span className="ll-mic-meter" aria-hidden="true">
                {[0.004, 0.015, 0.04].map((threshold, idx) => (
                  <span
                    key={threshold}
                    className={`ll-mic-meter-bar${
                      audioLevels.selfRms >= threshold || (idx === 0 && audioLevels.selfSpeaking)
                        ? " is-lit"
                        : ""
                    }`}
                  />
                ))}
              </span>
            )}
          </button>

          <button
            type="button"
            className="ll-btn"
            onClick={() => openModal("audio")}
          >
            <SlidersHorizontal size={15} strokeWidth={1.75} aria-hidden="true" />
            <span>音频设备</span>
          </button>
        </div>

        <div className="ll-dock-center">
          {!isSharing ? (
            <div className="ll-split-group">
              <button
                type="button"
                className="ll-btn primary ll-split-main"
                disabled={changingSenderPreset || !canStartShare}
                onClick={() => openModal("source_picker", { sourcePickerMode: "start" })}
              >
                <Monitor size={16} strokeWidth={1.75} aria-hidden="true" />
                <span>{isReconnecting ? "共享屏幕 · 正在重连" : `共享屏幕 · ${presetSpec.shortLabel}`}</span>
              </button>

              <Popover.Root
                open={canStartShare && sharePresetMenuOpen}
                onOpenChange={setSharePresetMenuOpen}
              >
                <Popover.Trigger asChild>
                  <button
                    type="button"
                    className="ll-btn primary ll-split-caret"
                    disabled={!canStartShare}
                    aria-label="选择发送画质预设"
                    title="选择发送画质预设"
                  >
                    <ChevronDown size={15} strokeWidth={1.75} aria-hidden="true" />
                  </button>
                </Popover.Trigger>
                <Popover.Portal>
                  <Popover.Content
                    className="ll-popover-menu"
                    side="top"
                    sideOffset={8}
                    align="center"
                    onEscapeKeyDown={(e) => {
                      e.preventDefault();
                      setSharePresetMenuOpen(false);
                    }}
                  >
                    <div style={{ padding: "6px 10px", fontSize: "var(--ll-text-xs)", color: "var(--ll-ink-muted)", fontWeight: "var(--ll-weight-semibold)" }}>
                      选择发送画质预设
                    </div>
                    <div className="ll-preset-menu" role="menu" aria-label="发送画质预设" onKeyDown={(e) => moveDirectionalFocus(e, '[role="menuitemradio"]', false)}>
                    {QUALITY_PRESETS.map((preset) => {
                      const active = preset.id === selectedPreset;
                      return (
                        <button
                          key={preset.id}
                          type="button"
                          role="menuitemradio"
                          aria-checked={active}
                          tabIndex={active ? 0 : -1}
                          className={`ll-menu-item${active ? " is-selected" : ""}`}
                          onClick={() => {
                            setSelectedPreset(preset.id);
                            setSharePresetMenuOpen(false);
                            showToast(`已切换发送预设：${preset.labelZh}`, "info");
                          }}
                        >
                          <span>{preset.labelZh}</span>
                          <span className="tabular-nums" style={{ fontSize: "var(--ll-text-xs)", opacity: 0.8 }}>
                            {(preset.maxBitrateKbps / 1000).toFixed(1)}M
                          </span>
                        </button>
                      );
                    })}
                    </div>
                  </Popover.Content>
                </Popover.Portal>
              </Popover.Root>
            </div>
          ) : isSharer ? (
            <button
              type="button"
              className="ll-btn stop"
              onClick={() => void handleStopShare()}
            >
              <MonitorOff size={16} strokeWidth={1.75} aria-hidden="true" />
              <span>停止共享</span>
            </button>
          ) : (
            <button
              type="button"
              className="ll-btn"
              disabled={!shareSwap.canRequest}
                        onClick={() => void shareSwap.request()}
            >
              <Monitor size={16} strokeWidth={1.75} aria-hidden="true" />
              <span>换我共享屏幕</span>
            </button>
          )}
        </div>

        <div className="ll-dock-right">
          <button
            type="button"
            className="ll-btn"
            onClick={toggleSidebar}
            aria-label={sidebarOpen ? "收起右侧协作栏" : "展开右侧协作栏"}
            title={sidebarOpen ? "收起右侧协作栏" : "展开右侧协作栏"}
          >
            {sidebarOpen ? (
              <PanelRightClose size={16} strokeWidth={1.75} aria-hidden="true" />
            ) : (
              <PanelRightOpen size={16} strokeWidth={1.75} aria-hidden="true" />
            )}
            <MessageSquare size={15} strokeWidth={1.75} aria-hidden="true" />
            <span>{sidebarOpen ? "收起聊天" : "聊天"}</span>
            {!sidebarOpen && unreadChatCount > 0 && (
              <span className="ll-unread-dot tabular-nums">{unreadChatCount}</span>
            )}
          </button>

          <button
            type="button"
            className="ll-btn danger"
            onClick={() => openModal("exit")}
          >
            <LogOut size={16} strokeWidth={1.75} aria-hidden="true" />
            <span>退出房间</span>
          </button>
        </div>
      </footer>

      {/* Invite & Entry Approval Modal */}
      <InviteCodeModal
        open={activeModal === "invite"}
        onOpenChange={(open) => { if (!open) closeModal(); }}
        invites={invites}
        entryApprovalEnabled={entryApprovalEnabled}
        onCreateInvite={handleCreateInvite}
        onRevokeInvite={handleRevokeInvite}
        onToggleEntryApproval={handleToggleEntryApproval}
      />

      {/* Privacy-First Sanitized Crash Consent Modal */}
      <CrashConsentModal
        open={activeModal === "crash"}
        summary={crashReports[0] ?? null}
        localReports={crashReports}
        localReportCount={crashReports.length}
        uploadAvailable={false}
        onDecision={handleCrashDecision}
        onClearLocalLogs={() => void handleClearCrashReports()}
        onClose={closeModal}
      />
    </div>
  );
}
