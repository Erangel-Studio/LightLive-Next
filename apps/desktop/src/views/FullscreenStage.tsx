import {
  Activity,
  MessageSquare,
  Mic,
  MicOff,
  Minimize2,
  Monitor,
  MonitorOff,
  MousePointer2,
  Volume2,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ChatPanel } from "../components/ChatPanel";
import { ShareSwapBanner, useShareSwapRequest } from "../components/ShareSwapBanner";
import { displayVideoFps, LiveMediaMetrics, formatRate } from "../components/LiveMediaMetrics";
import { ControllerFocusOverlay } from "../features/remote/ControllerFocusOverlay";
import { HostControlBanner } from "../features/remote/HostControlBanner";
import { EmergencyStillSharingBanner } from "../features/remote/EmergencyStillSharingBanner";
import { ipcClient, isTauriRuntime } from "../ipc/client";
import {
  extractErrorMessage,
} from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

const HUD_IDLE_HIDE_MS = 2_500;

export function FullscreenStage() {
  const snapshot = useAppStore((s) => s.snapshot);
  const audioLevels = useAppStore((s) => s.audioLevels);
  const mediaStats = useAppStore((s) => s.mediaStats);
  const videoFrameAvailable = useAppStore((s) => s.videoFrameAvailable);
  const localPreviewExpanded = useAppStore((s) => s.localPreviewExpanded);
  const setLocalPreviewExpanded = useAppStore((s) => s.setLocalPreviewExpanded);
  const setFullscreen = useAppStore((s) => s.setFullscreen);
  const fullscreenChatOpen = useAppStore((s) => s.fullscreenChatOpen);
  const setFullscreenChatOpen = useAppStore((s) => s.setFullscreenChatOpen);
  const fullscreenStatsOpen = useAppStore((s) => s.fullscreenStatsOpen);
  const setFullscreenStatsOpen = useAppStore((s) => s.setFullscreenStatsOpen);
  const unreadChatCount = useAppStore((s) => s.unreadChatCount);
  const showToast = useAppStore((s) => s.showToast);

  const share = snapshot.coord?.share;
  const control = snapshot.coord?.control;
  const peers = snapshot.coord?.peers ?? [];
  const hostKmEligible = !isTauriRuntime() || Boolean(snapshot.phase === "active" && share?.status === "active" &&
    share.sourceKind === "display" && share.sourceDisplayId && peers.find((p) => p.peerId === share.sharerPeerId)?.capabilities.canBeControlledKm);
  const isSharer = share?.sharerPeerId === snapshot.selfPeerId;
  const isControlFocused = snapshot.localControl.viewMode === "l3b_active";
  const isSelfController =
    (control?.status === "active" || control?.status === "paused") &&
    control.controllerPeerId === snapshot.selfPeerId;

  const pendingRequest = control?.pendingRequest;
  const isRequesting = Boolean(pendingRequest && pendingRequest.requesterPeerId === snapshot.selfPeerId && pendingRequest.targetPeerId === share?.sharerPeerId);
  const controlActive = control?.status === "active" || control?.status === "paused";
  const requestBusy = useAppStore((s) => s.controlSubmission !== null);
  const [nowMs, setNowMs] = useState(Date.now);
  useEffect(() => {
    if (!isRequesting) return;
    setNowMs(Date.now());
    const timer = setInterval(() => setNowMs(Date.now()), 250);
    return () => clearInterval(timer);
  }, [isRequesting]);
  const remainingSec = pendingRequest && isRequesting ? Math.max(0, Math.ceil((pendingRequest.expiresAtMs - nowMs) / 1000)) : 0;

  const [hudVisible, setHudVisible] = useState(!isControlFocused);
  const hudHoveredRef = useRef(false);
  const hudKeyboardFocusRef = useRef(false);
  const hideTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const prevControlFocusedRef = useRef(isControlFocused);

  const scheduleHudHide = useCallback(() => {
    if (hideTimerRef.current !== null) {
      clearTimeout(hideTimerRef.current);
      hideTimerRef.current = null;
    }
    if (hudHoveredRef.current || hudKeyboardFocusRef.current || fullscreenChatOpen || fullscreenStatsOpen) {
      return;
    }
    hideTimerRef.current = setTimeout(() => {
      hideTimerRef.current = null;
      if (!hudHoveredRef.current && !hudKeyboardFocusRef.current) {
        setHudVisible(false);
      }
    }, HUD_IDLE_HIDE_MS);
  }, [fullscreenChatOpen, fullscreenStatsOpen]);

  useEffect(() => {
    scheduleHudHide();
    return () => {
      if (hideTimerRef.current !== null) {
        clearTimeout(hideTimerRef.current);
        hideTimerRef.current = null;
      }
    };
  }, [scheduleHudHide]);

  const wakeHud = useCallback(() => {
    setHudVisible(true);
    scheduleHudHide();
  }, [scheduleHudHide]);

  // Hide HUD immediately when entering active control focus; wake HUD when focus is released
  useEffect(() => {
    const wasFocused = prevControlFocusedRef.current;
    prevControlFocusedRef.current = isControlFocused;
    if (isControlFocused) {
      hudKeyboardFocusRef.current = false;
      if (hideTimerRef.current !== null) {
        clearTimeout(hideTimerRef.current);
        hideTimerRef.current = null;
      }
      setHudVisible(false);
    } else if (wasFocused && !isControlFocused) {
      wakeHud();
    }
  }, [isControlFocused, wakeHud]);

  // Fallback Escape handler when FullscreenStage is mounted without App shell
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      if (e.repeat) { e.preventDefault(); return; }
      const res = useAppStore.getState().handleEscapeKey();
      if (res.handled) {
        e.preventDefault();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  const activeSpeakers = useMemo(() => {
    const names: string[] = [];
    for (const peer of peers) {
      const speaking =
        peer.peerId === snapshot.selfPeerId
          ? !snapshot.localVoice.muted && audioLevels.selfSpeaking
          : Boolean(audioLevels.peerSpeaking[peer.peerId]);
      if (speaking) names.push(peer.nickname);
    }
    return names;
  }, [peers, snapshot.selfPeerId, snapshot.localVoice.muted, audioLevels]);

  const recvPct = Math.round(snapshot.localVoice.recvShareGain * 100);
  const displayFps = displayVideoFps(mediaStats, isSharer);
  const hudResolution =
    isSharer && peers.length <= 1 ? "本机共享 · 暂无观众" :
    mediaStats && mediaStats.width > 2 && mediaStats.height > 2 && displayFps != null && displayFps > 0 && (isSharer || videoFrameAvailable)
      ? `${mediaStats.height}p${displayFps}${mediaStats.rttMs > 0 ? ` · ${mediaStats.rttMs}ms` : ""}`
      : isSharer ? "本机共享 · 等待发送统计" : "等待有效画面";

  const handleToggleMic = async () => {
    try {
      await ipcClient.audioSetMuted(!snapshot.localVoice.muted);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const shareSwap = useShareSwapRequest();
  const handleStopOrSwap = async () => {
    try {
      if (isSharer) {
        await ipcClient.shareStop();
      } else {
        await shareSwap.request();
      }
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleRequestControl = () => {
    if (!share?.sharerPeerId || !hostKmEligible || controlActive || pendingRequest) return;
    void useAppStore.getState().submitControlRequest(share.sharerPeerId);
  };

  const handleCancelRequest = () => {
    if (!pendingRequest || !isRequesting) return;
    void useAppStore.getState().cancelControlRequest(pendingRequest.requestId);
  };

  return (
    <div
      className={`ll-fullscreen-root${fullscreenChatOpen ? " has-chat" : ""}`}
      data-theme="dark"
      data-testid="fullscreen-stage-root"
      onMouseMove={() => {
        // Suppress normal mouse-move HUD wake when actively controlling remote screen
        if (!isControlFocused) {
          wakeHud();
        }
      }}
    >
      {/* Persistent red emergency banner at top when active */}
      <EmergencyStillSharingBanner fullscreen />
      <div style={{position: "absolute", top: 8, left: 8, right: 8, zIndex: "var(--ll-z-hud)"}} data-remote-chrome="true">
        <HostControlBanner />
        <ShareSwapBanner />
      </div>

      {/* Top 6px hotzone always wakes HUD even during active control focus */}
      <div
        className="ll-fullscreen-hotzone"
        data-testid="fullscreen-top-hotzone"
        onMouseEnter={wakeHud}
        aria-hidden="true"
      />

      {/* 16:9 contain video canvas wrapped with controller focus overlay */}
      {isSharer && snapshot.localShare.hideLocalMirror && !localPreviewExpanded ? (
        <div className="ll-mirror-guard">
          <Monitor size={28} aria-hidden="true" />
          <span>正在分享完整屏幕 · 已隐藏本机回显以避免无限镜像</span>
          <button type="button" className="ll-btn sm" onClick={() => setLocalPreviewExpanded(true)}>展开本机预览</button>
        </div>
      ) : <ControllerFocusOverlay shareEpoch={share?.shareEpoch ?? 0} inFullscreen />}
      {isSharer && snapshot.localShare.hideLocalMirror && localPreviewExpanded && (
        <button type="button" className="ll-btn sm"
          style={{ position: "absolute", top: "12px", left: "12px", zIndex: "var(--ll-z-hud)" }}
          onClick={() => setLocalPreviewExpanded(false)}>收起本机预览</button>
      )}

      {/* Pointer-events-none active speaker pill */}
      {activeSpeakers.length > 0 && (
        <div className="ll-speaker-pill" aria-live="polite" data-testid="fullscreen-speaker-pill">
          <Volume2 size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>{activeSpeakers.join("、")}</span>
        </div>
      )}

      {/* Optional mini stats overlay */}
      {fullscreenStatsOpen && (
        <div className="ll-fullscreen-mini-stats" role="region" aria-label="实时画质指标">
          <span className="tabular-nums mono">
            {mediaStats ? `${mediaStats.width}×${mediaStats.height}` : "--"}
          </span>
          <span className="tabular-nums mono" title={isSharer ? "编码帧率" : "原生接收帧率（非 Canvas 绘制帧率）"}>
            {mediaStats && displayFps != null ? `${displayFps} fps` : "--"}
          </span>
          <span className="tabular-nums mono">视频 {formatRate(mediaStats?.bitrateKbps)}</span>
          <span className="tabular-nums mono">
            {mediaStats && mediaStats.rttMs > 0 ? `延迟 ${mediaStats.rttMs} ms` : "延迟 --"}
          </span>
          <LiveMediaMetrics stats={peers.length <= 1 ? null : mediaStats} onDetails={() => useAppStore.getState().openModal("details")} />
        </div>
      )}

      {/* 2.5s auto-hide floating HUD */}
      <div
        className={`ll-fullscreen-hud${hudVisible || fullscreenChatOpen || fullscreenStatsOpen ? "" : " is-hidden"}`}
        data-testid="fullscreen-hud"
        inert={isControlFocused && !hudVisible && !fullscreenChatOpen && !fullscreenStatsOpen}
        onFocusCapture={(e) => {
          // A keyboard user tabbing to an idle HUD must never operate invisible controls.
          if ((e.target as HTMLElement).matches(":focus-visible")) {
            hudKeyboardFocusRef.current = true;
            wakeHud();
          }
        }}
        onBlurCapture={(e) => {
          if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
            hudKeyboardFocusRef.current = false;
            scheduleHudHide();
          }
        }}
        onMouseEnter={() => {
          hudHoveredRef.current = true;
          if (hideTimerRef.current !== null) {
            clearTimeout(hideTimerRef.current);
            hideTimerRef.current = null;
          }
          setHudVisible(true);
        }}
        onMouseLeave={() => {
          hudHoveredRef.current = false;
          scheduleHudHide();
        }}
      >
        <button
          type="button"
          className={`ll-btn sm${!snapshot.localVoice.muted ? " primary" : ""}${
            !snapshot.localVoice.muted &&
            (audioLevels.selfSpeaking || audioLevels.selfRms > 0.004)
              ? " ll-pickup-ring"
              : ""
          }`}
          onClick={() => void handleToggleMic()}
          aria-pressed={!snapshot.localVoice.muted}
        >
          {snapshot.localVoice.muted ? (
            <MicOff size={14} strokeWidth={1.75} aria-hidden="true" />
          ) : (
            <Mic size={14} strokeWidth={1.75} aria-hidden="true" />
          )}
          <span>{snapshot.localVoice.muted ? "闭麦 (M)" : "开麦 (M)"}</span>
        </button>

        {/* Quick share-audio volume slider */}
        <div style={{ display: "inline-flex", alignItems: "center", gap: "6px", padding: "0 4px" }}>
          <Volume2 size={14} strokeWidth={1.75} aria-hidden="true" />
          <input
            type="range"
            className="ll-range"
            style={{ width: "76px" }}
            min={0}
            max={100}
            step={5}
            value={recvPct}
            aria-label="画面声音音量"
            onChange={(e) =>
              void ipcClient.audioSetGains({
                recvShareGain: Number(e.target.value) / 100,
              })
            }
          />
          <span className="tabular-nums" style={{ fontSize: "var(--ll-text-xs)", minWidth: "32px" }}>
            {recvPct}%
          </span>
        </div>

        <button
          type="button"
          className={`ll-btn sm${isSharer ? " stop" : ""}`}
          disabled={!isSharer && !shareSwap.canRequest}
          onClick={() => void handleStopOrSwap()}
        >
          {isSharer ? (
            <>
              <MonitorOff size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>停止共享</span>
            </>
          ) : (
            <>
              <Monitor size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>换我共享屏幕</span>
            </>
          )}
        </button>

        {!isSharer && !isSelfController && (
          <button
            type="button"
            className="ll-btn sm control-soft"
            disabled={requestBusy || (isRequesting ? snapshot.phase !== "active" : !hostKmEligible || controlActive || Boolean(pendingRequest) || snapshot.phase !== "active")} title="需对方共享整屏并具备键鼠权限"
            onClick={() => void (isRequesting ? handleCancelRequest() : handleRequestControl())}
          >
            <MousePointer2 size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>{requestBusy ? "等待房间确认…" : isRequesting ? `取消请求 (${remainingSec}s)` : "请求远程控制"}</span>
          </button>
        )}

        <button
          type="button"
          className={`ll-btn sm${fullscreenChatOpen ? " accent-soft" : ""}`}
          aria-expanded={fullscreenChatOpen}
          onClick={() => setFullscreenChatOpen(!fullscreenChatOpen)}
        >
          <MessageSquare size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>聊天</span>
          {!fullscreenChatOpen && unreadChatCount > 0 && (
            <span className="ll-unread-dot tabular-nums">{unreadChatCount}</span>
          )}
        </button>

        <button
          type="button"
          className="ll-btn sm ghost"
          aria-expanded={fullscreenStatsOpen}
          onClick={() => setFullscreenStatsOpen(!fullscreenStatsOpen)}
          title="切换实时画质指标"
        >
          <Activity size={14} strokeWidth={1.75} aria-hidden="true" />
          <span className="tabular-nums mono">{hudResolution}</span>
        </button>

        <button
          type="button"
          className="ll-btn sm"
          onClick={() => setFullscreen(false)}
        >
          <Minimize2 size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>退出全屏 (F)</span>
        </button>
      </div>

      {/* 320px dark slide-out chat drawer (inherits data-theme="dark" from root) */}
      {fullscreenChatOpen && (
        <aside
          className="ll-fullscreen-drawer"
          aria-label="全屏临时聊天抽屉"
          data-testid="fullscreen-chat-drawer"
        >
          <ChatPanel
            headerRight={
              <button
                type="button"
                className="ll-btn sm icon-only ghost"
                onClick={() => setFullscreenChatOpen(false)}
                aria-label="关闭聊天抽屉"
                title="关闭 (Esc)"
              >
                <X size={15} strokeWidth={1.75} aria-hidden="true" />
              </button>
            }
          />
        </aside>
      )}
    </div>
  );
}
