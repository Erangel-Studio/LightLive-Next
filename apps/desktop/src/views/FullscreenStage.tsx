import {
  Activity,
  MessageSquare,
  Mic,
  MicOff,
  Minimize2,
  Monitor,
  MonitorOff,
  Volume2,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ChatPanel } from "../components/ChatPanel";
import { ipcClient } from "../ipc/client";
import { extractErrorMessage, getPresetSpec } from "../ipc/types";
import { WebCodecsCanvas } from "../renderer/WebCodecsCanvas";
import { useAppStore } from "../store/useAppStore";

const HUD_IDLE_HIDE_MS = 2_500;

export function FullscreenStage() {
  const snapshot = useAppStore((s) => s.snapshot);
  const audioLevels = useAppStore((s) => s.audioLevels);
  const mediaStats = useAppStore((s) => s.mediaStats);
  const setFullscreen = useAppStore((s) => s.setFullscreen);
  const fullscreenChatOpen = useAppStore((s) => s.fullscreenChatOpen);
  const setFullscreenChatOpen = useAppStore((s) => s.setFullscreenChatOpen);
  const fullscreenStatsOpen = useAppStore((s) => s.fullscreenStatsOpen);
  const setFullscreenStatsOpen = useAppStore((s) => s.setFullscreenStatsOpen);
  const unreadChatCount = useAppStore((s) => s.unreadChatCount);
  const showToast = useAppStore((s) => s.showToast);

  const [hudVisible, setHudVisible] = useState(true);
  const hudHoveredRef = useRef(false);
  const hideTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const share = snapshot.coord?.share;
  const peers = snapshot.coord?.peers ?? [];
  const isSharer = share?.sharerPeerId === snapshot.selfPeerId;
  const isControlFocused = snapshot.localControl.viewMode === "l3b_active";

  const scheduleHudHide = useCallback(() => {
    if (hideTimerRef.current !== null) {
      clearTimeout(hideTimerRef.current);
      hideTimerRef.current = null;
    }
    if (hudHoveredRef.current || fullscreenChatOpen || fullscreenStatsOpen) {
      return;
    }
    hideTimerRef.current = setTimeout(() => {
      hideTimerRef.current = null;
      if (!hudHoveredRef.current) {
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
  const hudResolution =
    mediaStats && mediaStats.width > 0
      ? `${mediaStats.height}p${mediaStats.fps} · ${mediaStats.rttMs}ms`
      : `${getPresetSpec(share?.presetId ?? "office_1080p30").shortLabel}`;

  const handleToggleMic = async () => {
    try {
      await ipcClient.audioSetMuted(!snapshot.localVoice.muted);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleStopOrSwap = async () => {
    try {
      if (isSharer) {
        await ipcClient.shareStop();
      } else if (share) {
        await ipcClient.shareSwapRequest(share.shareEpoch);
        showToast("已申请换你共享屏幕", "info");
      }
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  return (
    <div
      className="ll-fullscreen-root"
      data-theme="dark"
      data-testid="fullscreen-stage-root"
      onMouseMove={() => {
        // Suppress normal mouse-move HUD wake when actively controlling remote screen
        if (!isControlFocused) {
          wakeHud();
        }
      }}
    >
      {/* Top 6px hotzone always wakes HUD even during active control focus */}
      <div
        className="ll-fullscreen-hotzone"
        onMouseEnter={wakeHud}
        aria-hidden="true"
      />

      {/* 16:9 contain video canvas */}
      <WebCodecsCanvas
        shareEpoch={share?.shareEpoch ?? 0}
        isControlFocused={isControlFocused}
      />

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
          <span className="tabular-nums mono">
            {mediaStats ? `${mediaStats.fps} fps` : "--"}
          </span>
          <span className="tabular-nums mono">
            {mediaStats ? `${(mediaStats.bitrateKbps / 1000).toFixed(1)} Mbps` : "--"}
          </span>
          <span className="tabular-nums mono">
            {mediaStats ? `延迟 ${mediaStats.rttMs} ms` : "--"}
          </span>
          <span className="tabular-nums mono">
            {mediaStats ? `丢包 ${mediaStats.lossPct.toFixed(1)}%` : "--"}
          </span>
        </div>
      )}

      {/* 2.5s auto-hide floating HUD */}
      <div
        className={`ll-fullscreen-hud${hudVisible || fullscreenChatOpen || fullscreenStatsOpen ? "" : " is-hidden"}`}
        data-testid="fullscreen-hud"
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
          className={`ll-btn sm${!snapshot.localVoice.muted ? " primary" : ""}`}
          onClick={() => void handleToggleMic()}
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

        <button
          type="button"
          className={`ll-btn sm${fullscreenChatOpen ? " accent-soft" : ""}`}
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
