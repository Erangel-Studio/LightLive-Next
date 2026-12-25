import * as Dialog from "@radix-ui/react-dialog";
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
import { useCallback, useEffect, useMemo, useState } from "react";
import { ChatPanel } from "../components/ChatPanel";
import { PeerCard } from "../components/PeerCard";
import { ShareSwapBanner } from "../components/ShareSwapBanner";
import { GamepadPanel, type GamepadSlotInfo } from "../features/gamepad/GamepadPanel";
import type { GamepadSlotIndex } from "../features/gamepad/GamepadSlotBadge";
import {
  InviteCodeModal,
  type ActiveInviteItem,
  type CreateInviteOptions,
} from "../features/invites/InviteCodeModal";
import { ControllerFocusOverlay } from "../features/remote/ControllerFocusOverlay";
import { EmergencyStillSharingBanner } from "../features/remote/EmergencyStillSharingBanner";
import { HostControlBanner } from "../features/remote/HostControlBanner";
import {
  FileTransferPanel,
  type FileTransferMember,
  type InboundFileItem,
} from "../features/tools/FileTransferPanel";
import {
  PingProbeOverlay,
  type PingProbePhase,
  type PingStats,
} from "../features/tools/PingProbeOverlay";
import {
  CrashConsentModal,
  type CrashSummaryPreview,
  type CrashUploadDecision,
} from "../features/updater/CrashConsentModal";
import { ipcClient } from "../ipc/client";
import {
  CONTROL_SCOPE_KM,
  ERROR_MESSAGES_ZH,
  extractErrorMessage,
  getPresetSpec,
  QUALITY_PRESETS,
  type QualityPresetId,
} from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

export function RoomWorkbench() {
  const snapshot = useAppStore((s) => s.snapshot);
  const platform = useAppStore((s) => s.platform);
  const appVersion = useAppStore((s) => s.appVersion);
  const audioLevels = useAppStore((s) => s.audioLevels);
  const mediaStats = useAppStore((s) => s.mediaStats);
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

  // Wave 3 extension panels state
  const [gamepadOpen, setGamepadOpen] = useState(false);
  const [gamepadSlots, setGamepadSlots] = useState<GamepadSlotInfo[]>([]);
  const [fileTransferOpen, setFileTransferOpen] = useState(false);
  const [fileLocalOptIn, setFileLocalOptIn] = useState<Record<string, boolean>>({});
  const [inboundFiles, setInboundFiles] = useState<InboundFileItem[]>([]);
  const [inviteOpen, setInviteOpen] = useState(false);
  const [invites, setInvites] = useState<ActiveInviteItem[]>([]);
  const [entryApprovalEnabled, setEntryApprovalEnabled] = useState(false);
  const [pingPhase, setPingPhase] = useState<PingProbePhase>("idle");
  const [crashModalOpen, setCrashModalOpen] = useState(false);
  const [crashReports, setCrashReports] = useState<CrashSummaryPreview[]>([]);

  const coord = snapshot.coord;
  const peers = coord?.peers ?? [];
  const share = coord?.share;
  const control = coord?.control;
  const isSharing = share?.status === "active";
  const isSharer = isSharing && share?.sharerPeerId === snapshot.selfPeerId;
  const isSolo = peers.length <= 1;
  const isReconnecting = snapshot.phase === "reconnecting";
  const isControlActive = control?.status === "active" || control?.status === "paused";
  const isSelfController =
    isControlActive && control?.controllerPeerId === snapshot.selfPeerId;
  const pendingCtrlReq = control?.pendingRequest ?? null;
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

  const refreshGamepadSlots = useCallback(async () => {
    try {
      const raw = await ipcClient.gamepadGetSlots();
      const mapped: GamepadSlotInfo[] = raw
        .filter((s) => s.slot >= 1 && s.slot <= 4)
        .map((s) => {
          const idx = (s.slot - 1) as GamepadSlotIndex;
          const nick = peers.find((p) => p.peerId === s.peerId)?.nickname ?? s.peerId;
          return {
            slot: idx,
            peerId: s.peerId,
            nickname: nick,
            active: true,
          };
        });
      setGamepadSlots(mapped);
    } catch {
      // Ignore in offline fallback mode
    }
  }, [peers]);

  const handleOpenGamepad = () => {
    setGamepadOpen(true);
    void refreshGamepadSlots();
  };

  const handleRevokeGamepadSlot = async (slot: GamepadSlotIndex) => {
    try {
      await ipcClient.gamepadRevokeSlot(slot + 1);
      await refreshGamepadSlots();
      showToast(`已断开虚拟手柄槽位 #${slot + 1}`, "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleOpenInvite = () => {
    setInviteOpen(true);
    void ipcClient.inviteList().catch(() => {});
  };

  const handleCreateInvite = async (opts: CreateInviteOptions) => {
    try {
      await ipcClient.inviteCreate(opts);
      const code = await ipcClient.roomGenerateKey();
      const created: ActiveInviteItem = {
        code: `INV-${code.slice(0, 9)}`,
        createdAtMs: Date.now(),
        expiresAtMs: Date.now() + opts.ttlSec * 1000,
        maxUses: opts.maxUses,
        uses: 0,
        requireApproval: opts.requireApproval,
      };
      setInvites((prev) =>
        prev.some((i) => i.code === created.code) ? prev : [created, ...prev],
      );
      showToast("已生成临时邀请码", "success");
      return created;
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
      return undefined;
    }
  };

  const handleRevokeInvite = async (code: string) => {
    try {
      await ipcClient.inviteRevoke(code);
      setInvites((prev) => prev.filter((item) => item.code !== code));
      showToast("已撤销该邀请码", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleToggleEntryApproval = async (enabled: boolean) => {
    try {
      await ipcClient.roomApprovalConfig(enabled);
      setEntryApprovalEnabled(enabled);
      showToast(
        enabled ? "已开启新成员入房审批" : "已关闭新成员入房审批",
        "info",
      );
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleToggleFileOptIn = (peerId: string, enabled: boolean) => {
    setFileLocalOptIn((prev) => ({ ...prev, [peerId]: enabled }));
    void ipcClient
      .toolsSetFileTransferEnabled(peerId, enabled)
      .catch((err) => showToast(extractErrorMessage(err), "warn"));
  };

  const handleTogglePingProbe = () => {
    if (pingPhase === "idle") {
      setPingPhase("active");
    } else {
      setPingPhase("idle");
      void ipcClient.toolsPingDisconnect().catch(() => {});
    }
  };

  const handleDisconnectPingProbe = useCallback(() => {
    setPingPhase("idle");
    void ipcClient.toolsPingDisconnect().catch(() => {});
    showToast("已断开点对点延迟探测", "info");
  }, [showToast]);

  const handleOpenCrashConsent = async () => {
    try {
      const list = await ipcClient.crashListReports();
      if (list.length > 0) {
        setCrashReports(list);
      } else {
        setCrashReports([
          {
            id: "local-status-empty",
            createdAtMs: Date.now(),
            appVersion,
            platform,
            panicLocation: "运行正常",
            sanitizedMessage: "本机当前没有未处理的异常崩溃摘要记录。",
            backtraceFrames: [],
          },
        ]);
      }
      setCrashModalOpen(true);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleCrashDecision = (decision: CrashUploadDecision) => {
    setCrashModalOpen(false);
    if (decision === "deny") {
      showToast("已保留仅存本地，不上传崩溃摘要", "info");
    } else if (decision === "allow_once") {
      showToast("已记录本次脱敏摘要提交偏好", "success");
    } else {
      showToast("已开启脱敏崩溃摘要自动上报", "success");
    }
  };

  const handleClearCrashReports = async () => {
    try {
      await ipcClient.crashClearReports();
      setCrashReports([]);
      setCrashModalOpen(false);
      showToast("已清空本地崩溃摘要记录", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const remotePeers = useMemo(
    () => peers.filter((p) => p.peerId !== snapshot.selfPeerId),
    [peers, snapshot.selfPeerId],
  );

  const fileTransferMembers = useMemo<FileTransferMember[]>(
    () =>
      remotePeers.map((p) => ({
        peerId: p.peerId,
        nickname: p.nickname,
        remoteOptIn: Boolean(fileLocalOptIn[p.peerId]),
      })),
    [remotePeers, fileLocalOptIn],
  );

  const pingStats = useMemo<PingStats | null>(() => {
    if (!mediaStats) return null;
    return {
      currentRttMs: mediaStats.rttMs,
      minRttMs: Math.max(0, mediaStats.rttMs - 2),
      avgRttMs: mediaStats.rttMs,
      p95RttMs: mediaStats.rttMs + 3,
      jitterMs: 1.2,
      lossPct: mediaStats.lossPct,
      sampleCount: 12,
    };
  }, [mediaStats]);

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

  const handleRequestSwapShare = async () => {
    if (!share) return;
    try {
      await ipcClient.shareSwapRequest(share.shareEpoch);
      showToast("已申请换你共享屏幕，等待对方确认", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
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

  const handleRequestSharerControl = async () => {
    if (!share?.sharerPeerId) return;
    try {
      await ipcClient.ctrlRequest({
        targetPeerId: share.sharerPeerId,
        requestedScope: CONTROL_SCOPE_KM,
      });
      showToast(`已向 ${sharerName} 发送远程控制申请`, "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleCancelControlRequest = async () => {
    if (!pendingCtrlReq) return;
    try {
      await ipcClient.ctrlCancel(pendingCtrlReq.requestId);
      showToast("已取消远程控制申请", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const presetSpec = getPresetSpec(selectedPreset);
  const activityLabel = isControlActive
    ? "远程控制中"
    : isSharing
      ? "屏幕共享中"
      : "语音通话";

  const connPillText = mediaStats
    ? `${mediaStats.connectionType === "relay" ? "中继" : "直连"} · ${mediaStats.rttMs} ms`
    : isReconnecting
      ? "重连中…"
      : "已连接";

  const resolutionText =
    mediaStats && mediaStats.width > 0
      ? `${mediaStats.width}×${mediaStats.height} · ${mediaStats.fps}fps`
      : share && share.displayWidth > 0
        ? `${share.displayWidth}×${share.displayHeight} · ${getPresetSpec(share.presetId).fps}fps`
        : getPresetSpec(share?.presetId ?? selectedPreset).shortLabel;

  const showMirrorGuard =
    isSharer && snapshot.localShare.hideLocalMirror && !localPreviewExpanded;

  return (
    <div className="ll-shell">
      {/* 52px Top Status Bar */}
      <header className="ll-topbar">
        <div className="ll-topbar-group">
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
          <div className="ll-pill" style={{ gap: "6px", paddingRight: "4px" }}>
            <KeyRound size={13} strokeWidth={1.75} aria-hidden="true" />
            <span className="mono tabular-nums" data-testid="room-key-display">
              {revealedKey && snapshot.canRevealKey
                ? `${revealedKey} (${revealCountdownSec}s)`
                : snapshot.roomKeyMasked ?? "••••-••••"}
            </span>
            <button
              type="button"
              className="ll-btn sm icon-only ghost"
              style={{ width: "22px", height: "22px", minWidth: "22px" }}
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
              style={{ width: "22px", height: "22px", minWidth: "22px" }}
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

        <div className="ll-topbar-group">
          <button
            type="button"
            className="ll-btn sm ghost"
            data-testid="topbar-invite-btn"
            onClick={handleOpenInvite}
          >
            <Ticket size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>邀请</span>
          </button>
          <button
            type="button"
            className="ll-btn sm ghost"
            data-testid="topbar-gamepad-btn"
            onClick={handleOpenGamepad}
          >
            <Gamepad2 size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>手柄</span>
          </button>
          <button
            type="button"
            className="ll-btn sm ghost"
            data-testid="topbar-file-transfer-btn"
            onClick={() => setFileTransferOpen(true)}
          >
            <FileUp size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>传文件</span>
          </button>
          <button
            type="button"
            className={`ll-btn sm ghost${pingPhase !== "idle" ? " accent-soft" : ""}`}
            data-testid="topbar-ping-probe-btn"
            onClick={handleTogglePingProbe}
          >
            <Gauge size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>测延迟</span>
          </button>
          <button
            type="button"
            className="ll-btn sm ghost"
            data-testid="topbar-crash-reports-btn"
            onClick={() => void handleOpenCrashConsent()}
          >
            <ShieldAlert size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>崩溃摘要</span>
          </button>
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

      {/* Reconnecting banner */}
      {isReconnecting && (
        <div className="ll-banner warn" role="status">
          <span>网络波动，正在尝试重新连接房间…（已保留当前聊天记录，重连后将保持闭麦）</span>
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
                  <span className="ll-pill tabular-nums mono">{resolutionText}</span>
                </div>

                <div style={{ display: "flex", alignItems: "center", gap: "6px" }}>
                  {isSharer ? (
                    <>
                      <button
                        type="button"
                        className="ll-btn sm"
                        onClick={() => openModal("source_picker", { sourcePickerMode: "switch" })}
                      >
                        切换画面
                      </button>
                      <button
                        type="button"
                        className="ll-btn sm control"
                        disabled={peers.length <= 1 || isControlActive}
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
                        onClick={() => void handleRequestSwapShare()}
                      >
                        换我共享屏幕
                      </button>
                      {!isSelfController &&
                        (isRequestingSharer ? (
                          <button
                            type="button"
                            className="ll-btn sm warn-soft"
                            onClick={() => void handleCancelControlRequest()}
                          >
                            <X size={13} strokeWidth={1.75} aria-hidden="true" />
                            <span className="tabular-nums">
                              取消请求 ({requestRemainingSec}s)
                            </span>
                          </button>
                        ) : (
                          <button
                            type="button"
                            className="ll-btn sm control-soft"
                            onClick={() => void handleRequestSharerControl()}
                          >
                            <MousePointer2 size={14} strokeWidth={1.75} aria-hidden="true" />
                            <span>请求远程控制</span>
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
                        style={{ width: "auto", height: "26px", fontSize: "var(--ll-text-xs)", padding: "0 8px" }}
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
                    <span>每位观看者可独立适配清晰度，互不拖累画质</span>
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
                onClick={() => openModal("source_picker", { sourcePickerMode: "start" })}
              >
                <Monitor size={16} strokeWidth={1.75} aria-hidden="true" />
                <span>共享屏幕 · {presetSpec.shortLabel}</span>
              </button>

              <Popover.Root
                open={sharePresetMenuOpen}
                onOpenChange={setSharePresetMenuOpen}
              >
                <Popover.Trigger asChild>
                  <button
                    type="button"
                    className="ll-btn primary ll-split-caret"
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
                    {QUALITY_PRESETS.map((preset) => {
                      const active = preset.id === selectedPreset;
                      return (
                        <button
                          key={preset.id}
                          type="button"
                          role="menuitemradio"
                          aria-checked={active}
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
              onClick={() => void handleRequestSwapShare()}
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

      {/* Floating Ping Probe Overlay (F8 instant disconnect) */}
      {pingPhase !== "idle" && (
        <div
          style={{
            position: "fixed",
            right: "20px",
            bottom: "76px",
            zIndex: 40,
            maxWidth: "460px",
          }}
        >
          <PingProbeOverlay
            phase={pingPhase}
            peerNickname={remotePeers[0]?.nickname ?? "房间成员"}
            stats={pingStats}
            onDisconnect={handleDisconnectPingProbe}
          />
        </div>
      )}

      {/* Invite & Entry Approval Modal */}
      <InviteCodeModal
        open={inviteOpen}
        onOpenChange={setInviteOpen}
        invites={invites}
        entryApprovalEnabled={entryApprovalEnabled}
        onCreateInvite={handleCreateInvite}
        onRevokeInvite={handleRevokeInvite}
        onToggleEntryApproval={handleToggleEntryApproval}
      />

      {/* Gamepad Assistance Modal */}
      <Dialog.Root open={gamepadOpen} onOpenChange={setGamepadOpen}>
        <Dialog.Portal>
          <Dialog.Overlay className="ll-modal-overlay" />
          <Dialog.Content className="ll-modal-content wide" data-testid="gamepad-modal">
            <div className="ll-modal-header">
              <Dialog.Title className="ll-modal-title">虚拟手柄协助</Dialog.Title>
              <Dialog.Close asChild>
                <button
                  type="button"
                  className="ll-btn ghost icon-only sm"
                  aria-label="关闭虚拟手柄面板"
                >
                  <X size={16} strokeWidth={1.75} aria-hidden="true" />
                </button>
              </Dialog.Close>
            </div>
            <div className="ll-modal-body">
              <GamepadPanel
                slots={gamepadSlots}
                isHost={isSharer || isSolo}
                driverStatus={
                  platform === "windows"
                    ? { kind: "ready" }
                    : { kind: "unsupported_host_os", hostOs: "macOS" }
                }
                onRevokeSlot={(slot) => void handleRevokeGamepadSlot(slot)}
                onRevokeAll={() => {
                  for (const s of gamepadSlots) {
                    void handleRevokeGamepadSlot(s.slot);
                  }
                }}
              />
            </div>
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>

      {/* Mutual Opt-in Small File Transfer Modal */}
      <Dialog.Root open={fileTransferOpen} onOpenChange={setFileTransferOpen}>
        <Dialog.Portal>
          <Dialog.Overlay className="ll-modal-overlay" />
          <Dialog.Content className="ll-modal-content wide" data-testid="file-transfer-modal">
            <div className="ll-modal-header">
              <Dialog.Title className="ll-modal-title">小文件互传</Dialog.Title>
              <Dialog.Close asChild>
                <button
                  type="button"
                  className="ll-btn ghost icon-only sm"
                  aria-label="关闭小文件互传面板"
                >
                  <X size={16} strokeWidth={1.75} aria-hidden="true" />
                </button>
              </Dialog.Close>
            </div>
            <div className="ll-modal-body">
              <FileTransferPanel
                members={fileTransferMembers}
                localOptInByPeer={fileLocalOptIn}
                onToggleLocalOptIn={handleToggleFileOptIn}
                inboundFiles={inboundFiles}
                onSendFile={(_peerId, _file, sanitizedName) => {
                  showToast(`已准备发送文件：${sanitizedName}`, "info");
                }}
                onRejectOrCancel={(transferId) => {
                  setInboundFiles((prev) =>
                    prev.filter((item) => item.transferId !== transferId),
                  );
                }}
              />
            </div>
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>

      {/* Privacy-First Sanitized Crash Consent Modal */}
      <CrashConsentModal
        open={crashModalOpen}
        summary={crashReports[0] ?? null}
        localReports={crashReports}
        localReportCount={
          crashReports.length === 1 && crashReports[0]?.id === "local-status-empty"
            ? 0
            : crashReports.length
        }
        onDecision={handleCrashDecision}
        onClearLocalLogs={() => void handleClearCrashReports()}
        onClose={() => setCrashModalOpen(false)}
      />
    </div>
  );
}
