import { useEffect, useState } from "react";
import { ToastBar } from "./components/ToastBar";
import { AudioDeviceModal } from "./components/modals/AudioDeviceModal";
import { ExitRoomModal } from "./components/modals/ExitRoomModal";
import { ImageLightboxModal } from "./components/modals/ImageLightboxModal";
import { SettingsHelpModal } from "./components/modals/SettingsHelpModal";
import { ShareDetailsModal } from "./components/modals/ShareDetailsModal";
import { SourcePickerModal } from "./components/modals/SourcePickerModal";
import { HostGrantModal } from "./features/remote/HostGrantModal";
import { NativeRoomTools } from "./features/tools/NativeRoomTools";
import { MiniPill } from "./features/remote/MiniPill";
import { RemoteApprovalModal } from "./features/remote/RemoteApprovalModal";
import { ipcClient } from "./ipc/client";
import { extractErrorMessage } from "./ipc/types";
import { useAppStore } from "./store/useAppStore";
import { FullscreenStage } from "./views/FullscreenStage";
import { LobbyView } from "./views/LobbyView";
import { RoomWorkbench } from "./views/RoomWorkbench";

function checkIsMiniPillRoute(): boolean {
  if (typeof window === "undefined") return false;
  if (window.location.hash === "#mini-pill") return true;
  const params = new URLSearchParams(window.location.search);
  return params.get("view") === "mini-pill";
}

function isTypingTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  return (
    tag === "INPUT" ||
    tag === "TEXTAREA" ||
    tag === "SELECT" ||
    target.isContentEditable
  );
}

export function App() {
  const phase = useAppStore((s) => s.snapshot.phase);
  const theme = useAppStore((s) => s.settings.theme);
  const isFullscreen = useAppStore((s) => s.isFullscreen);
  const shareActive = useAppStore((s) => s.snapshot.coord?.share.status === "active");
  const [isMiniPill, setIsMiniPill] = useState<boolean>(() => checkIsMiniPillRoute());

  useEffect(() => {
    const onHashChange = () => setIsMiniPill(checkIsMiniPillRoute());
    window.addEventListener("hashchange", onHashChange);
    return () => window.removeEventListener("hashchange", onHashChange);
  }, []);

  // Sync root data-theme attribute
  useEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
  }, [theme]);

  // Bootstrap and subscribe to Rust core events
  useEffect(() => {
    let active = true;
    const unlisteners: Array<() => void> = [];

    void ipcClient.appGetBootstrap().then((payload) => {
      if (!active) return;
      useAppStore.getState().applyBootstrap(payload);
    });

    void ipcClient
      .onStateSnapshot((snap) => {
        if (active) useAppStore.getState().setSnapshot(snap);
      })
      .then((fn) => {
        if (active) unlisteners.push(fn);
        else fn();
      });

    void ipcClient
      .onAudioLevels((levels) => {
        if (active) useAppStore.getState().setAudioLevels(levels);
      })
      .then((fn) => {
        if (active) unlisteners.push(fn);
        else fn();
      });

    void ipcClient
      .onMediaStats((stats) => {
        if (active) useAppStore.getState().setMediaStats(stats);
      })
      .then((fn) => {
        if (active) unlisteners.push(fn);
        else fn();
      });

    void ipcClient.onWindowFullscreen((actual) => {
      if (active) useAppStore.getState().syncFullscreen(actual);
    }).then((fn) => { if (active) unlisteners.push(fn); else fn(); });

    void ipcClient.onEntryEvents({
      waiting: (entry) => { if (active) useAppStore.getState().setWaitingEntry(entry); },
      request: (entry) => { if (active) useAppStore.getState().addEntryRequest(entry); },
      rejected: (entry) => {
        if (!active) return;
        const state = useAppStore.getState();
        if (state.waitingEntry?.requestId !== entry.requestId) return;
        const reasons: Record<string, string> = { denied: "入房申请已被拒绝", timeout: "入房审批已超时", room_full: "房间已满", invite_invalid: "邀请码无效或已过期", room_closed: "房间已关闭" };
        state.setWaitingEntry(null);
        state.setLobbyError(reasons[entry.reason] ?? "入房申请未获批准");
      },
      resolved: (entry) => { if (active) useAppStore.getState().removeEntryRequest(entry.requestId); },
      error: (err) => {
        if (!active) return;
        const state = useAppStore.getState();
        // The persistent reconnect banner covers repeated transport timeouts.
        if (state.snapshot.phase === "reconnecting" && err.code === "LL_E_SIGNALING_TIMEOUT") return;
        state.showToast(extractErrorMessage({ code: err.code }), "warn");
      },
    }).then((fn) => { if (active) unlisteners.push(fn); else fn(); })
      .catch((err) => { if (active) useAppStore.getState().showToast(extractErrorMessage(err), "warn"); });

    return () => {
      active = false;
      for (const fn of unlisteners) fn();
    };
  }, []);

  // Global keyboard shortcuts: 4-level Escape stack + M (mic) + F (fullscreen)
  useEffect(() => {
    if (isMiniPill) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.defaultPrevented) return;
      if (e.key === "Escape") {
        if (e.repeat) { e.preventDefault(); return; }
        const res = useAppStore.getState().handleEscapeKey();
        if (res.handled) {
          e.preventDefault();
        }
        return;
      }

      if (e.metaKey || e.ctrlKey || e.altKey || isTypingTarget(e.target)) {
        return;
      }

      const state = useAppStore.getState();
      if (state.activeModal !== null || state.lightboxMsgId !== null) {
        return;
      }
      if (state.snapshot.phase !== "active" && state.snapshot.phase !== "reconnecting") {
        return;
      }
      // During active remote control focus, M/F pass through to remote host
      if (state.snapshot.localControl.viewMode === "l3b_active") {
        return;
      }

      const lower = e.key.toLowerCase();
      if (lower === "m") {
        e.preventDefault();
        void ipcClient
          .audioSetMuted(!state.snapshot.localVoice.muted)
          .catch((err) => state.showToast(extractErrorMessage(err), "warn"));
      } else if (lower === "f" && state.snapshot.coord?.share.status === "active") {
        e.preventDefault();
        state.setFullscreen(!state.isFullscreen);
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [isMiniPill]);

  if (isMiniPill) {
    return (
      <>
        <MiniPill />
        <ToastBar />
      </>
    );
  }

  const inRoom = phase === "active" || phase === "reconnecting";

  return (
    <>
      {!inRoom ? (
        <LobbyView />
      ) : isFullscreen && shareActive ? (
        <FullscreenStage />
      ) : (
        <RoomWorkbench />
      )}

      <NativeRoomTools />
      <AudioDeviceModal />
      <SourcePickerModal />
      <ShareDetailsModal />
      <SettingsHelpModal />
      <ExitRoomModal />
      <ImageLightboxModal />
      <RemoteApprovalModal />
      <HostGrantModal />
      <ToastBar />
    </>
  );
}

export default App;
