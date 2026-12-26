import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ipcClient } from "../ipc/client";
import { INITIAL_UI_SNAPSHOT, type AppUiSnapshot } from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

function makeActiveSnapshot(overrides: Partial<AppUiSnapshot> = {}): AppUiSnapshot {
  return {
    ...structuredClone(INITIAL_UI_SNAPSHOT),
    phase: "active",
    selfPeerId: "peer-1",
    roomKeyMasked: "••••-••••",
    canRevealKey: true,
    coord: {
      protoVersion: 1,
      stateEpoch: 1,
      coordinatorPeerId: "peer-1",
      peers: [
        {
          peerId: "peer-1",
          avatarSlot: 0,
          nickname: "我",
          platform: "macos",
          capabilities: {
            canShareAudio: true,
            canBeControlledKm: true,
            canBeControlledGamepad: false,
            canDecodeHevc: true,
            appVersion: "1.0.0",
          },
          voiceMuted: true,
          joinedAtMs: 1000,
        },
      ],
      share: {
        status: "active",
        shareEpoch: 1,
        sharerPeerId: "peer-2",
        presetId: "office_1080p30",
        sourceKind: "display",
        sourceDisplayId: "disp-1",
        displayWidth: 1920,
        displayHeight: 1080,
        hasAudio: true,
        pendingSwap: null,
      },
      control: {
        status: "active",
        controlEpoch: 1,
        hostPeerId: "peer-2",
        controllerPeerId: "peer-1",
        grantedScope: 1,
        gamepadSlots: [],
        pendingRequest: null,
      },
    },
    ...overrides,
  };
}

describe("useAppStore invariants", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    useAppStore.getState().resetForTests();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("drops media/audio from an old session and clears state on reconnect", () => {
    const store = useAppStore.getState();
    const snap = makeActiveSnapshot({ imgBaseUrl: "session-a" });
    store.setSnapshot(snap);
    const stats = { roomSessionId: "session-a", connectionType: "direct" as const, rttMs: 120, lossPct: 0, width: 1920, height: 1080, fps: 30, bitrateKbps: 2000, qualityState: "stable" as const, shareEpoch: 1 };
    store.setMediaStats(stats);
    store.setAudioLevels({ roomSessionId: "session-a", selfRms: .5, selfSpeaking: true, peerSpeaking: {} });
    expect(useAppStore.getState().mediaStats?.rttMs).toBe(120);
    store.setSnapshot({ ...snap, phase: "reconnecting" });
    expect(useAppStore.getState().mediaStats).toBeNull();
    expect(useAppStore.getState().audioLevels.selfSpeaking).toBe(false);
    store.setSnapshot({ ...snap, imgBaseUrl: "session-b" });
    store.setMediaStats(stats);
    store.setAudioLevels({ roomSessionId: "session-a", selfRms: .5, selfSpeaking: true, peerSpeaking: {} });
    expect(useAppStore.getState().mediaStats).toBeNull();
    expect(useAppStore.getState().audioLevels.selfSpeaking).toBe(false);
  });

  it("resets mirror expansion exactly at source, owner, room, epoch and guard transitions", () => {
    const store = useAppStore.getState();
    const base = makeActiveSnapshot({ imgBaseUrl: "session-a" });
    base.coord!.share.sharerPeerId = "peer-1";
    base.localShare.hideLocalMirror = true;

    const cases: Array<(snap: AppUiSnapshot) => void> = [
      (s) => { s.coord!.share.shareEpoch += 1; },
      (s) => { s.coord!.share.sharerPeerId = "peer-2"; },
      (s) => { s.coord!.share.sourceDisplayId = "disp-2"; },
      (s) => { s.coord!.share.sourceKind = "window"; },
      (s) => { s.imgBaseUrl = "session-b"; },
      (s) => { s.selfPeerId = "new-peer"; },
      (s) => { s.phase = "reconnecting"; },
      (s) => { s.coord!.share.status = "idle"; },
    ];
    for (const change of cases) {
      store.setSnapshot(structuredClone(base));
      store.setLocalPreviewExpanded(true);
      const next = structuredClone(base);
      change(next);
      store.setSnapshot(next);
      expect(useAppStore.getState().localPreviewExpanded).toBe(false);
    }
    const unguarded = structuredClone(base);
    unguarded.localShare.hideLocalMirror = false;
    store.setSnapshot(unguarded);
    store.setLocalPreviewExpanded(true);
    store.setSnapshot(base);
    expect(useAppStore.getState().localPreviewExpanded).toBe(false);

    store.setLocalPreviewExpanded(true);
    const sameSource = structuredClone(base);
    sameSource.coord!.stateEpoch += 1; // unrelated coordinator update
    store.setSnapshot(sameSource);
    expect(useAppStore.getState().localPreviewExpanded).toBe(true);
  });

  it("does not enter native fullscreen if IPC rejects and reflects actual OS state", async () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
    const setFullscreen = vi.spyOn(ipcClient, "windowSetFullscreen").mockRejectedValueOnce(new Error("not permitted")).mockResolvedValueOnce(true);
    try {
      const store = useAppStore.getState();
      store.setSnapshot(makeActiveSnapshot());
      store.setFullscreen(true);
      await Promise.resolve();
      await Promise.resolve();
      expect(useAppStore.getState().isFullscreen).toBe(false);
      store.setFullscreen(true);
      await Promise.resolve();
      expect(useAppStore.getState().isFullscreen).toBe(true);
      store.syncFullscreen(false);
      expect(useAppStore.getState().isFullscreen).toBe(false);
    } finally {
      Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
      setFullscreen.mockRestore();
    }
  });

  it("enforces strict 4-level Escape priority stack without fall-through", () => {
    const store = useAppStore.getState();

    // Load active sharing + active control focus + fullscreen + overlays + popovers
    const snap = makeActiveSnapshot({
      localControl: {
        viewMode: "l3b_active",
        relativeMouseLocked: true,
        smartCrossOsMap: true,
        emergencyStillSharingBanner: false,
        miniPillVisible: false,
      },
    });
    store.setSnapshot(snap);
    store.setFullscreen(true);
    store.setFullscreenChatOpen(true);
    store.setFullscreenStatsOpen(true);
    store.openModal("details");
    store.setLightboxMsgId("img-1");
    store.setOpenVolumePopoverPeerId("peer-2");
    store.setSharePresetMenuOpen(true);

    // 1a: Lightbox closes first (Level 1)
    expect(useAppStore.getState().handleEscapeKey()).toEqual({
      handled: true,
      level: 1,
      action: "close_lightbox",
    });
    expect(useAppStore.getState().lightboxMsgId).toBeNull();
    expect(useAppStore.getState().activeModal).toBe("details");

    // 1b: Modal closes next (Level 1)
    expect(useAppStore.getState().handleEscapeKey()).toEqual({
      handled: true,
      level: 1,
      action: "close_modal",
    });
    expect(useAppStore.getState().activeModal).toBeNull();

    // 1c: Fullscreen chat drawer closes next (Level 1)
    expect(useAppStore.getState().handleEscapeKey()).toEqual({
      handled: true,
      level: 1,
      action: "close_fullscreen_chat",
    });
    expect(useAppStore.getState().fullscreenChatOpen).toBe(false);

    // 1d: Fullscreen mini stats overlay closes next (Level 1)
    expect(useAppStore.getState().handleEscapeKey()).toEqual({
      handled: true,
      level: 1,
      action: "close_fullscreen_stats",
    });
    expect(useAppStore.getState().fullscreenStatsOpen).toBe(false);

    // 2: Control focus release (Level 2) — MUST stay in fullscreen!
    expect(useAppStore.getState().handleEscapeKey()).toEqual({
      handled: true,
      level: 2,
      action: "release_control_focus",
    });
    expect(useAppStore.getState().isFullscreen).toBe(true);

    // Simulate Rust snapshot downgrading viewMode to standby after focus release
    useAppStore.getState().setSnapshot({
      ...useAppStore.getState().snapshot,
      localControl: {
        ...useAppStore.getState().snapshot.localControl,
        viewMode: "l3a_standby",
        relativeMouseLocked: false,
      },
    });

    // 3: Exit fullscreen (Level 3)
    expect(useAppStore.getState().handleEscapeKey()).toEqual({
      handled: true,
      level: 3,
      action: "exit_fullscreen",
    });
    expect(useAppStore.getState().isFullscreen).toBe(false);

    // 4a: Volume popover closes (Level 4)
    expect(useAppStore.getState().handleEscapeKey()).toEqual({
      handled: true,
      level: 4,
      action: "close_volume_popover",
    });
    expect(useAppStore.getState().openVolumePopoverPeerId).toBeNull();

    // 4b: Share preset menu closes (Level 4)
    expect(useAppStore.getState().handleEscapeKey()).toEqual({
      handled: true,
      level: 4,
      action: "close_preset_menu",
    });
    expect(useAppStore.getState().sharePresetMenuOpen).toBe(false);

    // Nothing left to handle
    expect(useAppStore.getState().handleEscapeKey()).toEqual({ handled: false });
  });

  it("maintains a single non-stacking Toast that auto-dismisses after 3 seconds", () => {
    const store = useAppStore.getState();

    store.showToast("第一条提示", "info");
    expect(useAppStore.getState().toast?.message).toBe("第一条提示");
    const firstId = useAppStore.getState().toast?.id;

    // Advance 1.5s and trigger a second toast — must replace immediately and reset timer
    vi.advanceTimersByTime(1500);
    store.showToast("第二条提示", "success");
    expect(useAppStore.getState().toast?.message).toBe("第二条提示");
    expect(useAppStore.getState().toast?.id).not.toBe(firstId);

    // After another 2s (3.5s from first toast, 2s from second), second toast is STILL visible
    vi.advanceTimersByTime(2000);
    expect(useAppStore.getState().toast?.message).toBe("第二条提示");

    // After remaining 1s (3s from second toast), toast clears
    vi.advanceTimersByTime(1000);
    expect(useAppStore.getState().toast).toBeNull();
  });

  it("auto-hides revealed key after 10s AND clears it IMMEDIATELY when canRevealKey turns false", () => {
    const snap = makeActiveSnapshot({ canRevealKey: true });
    useAppStore.getState().setSnapshot(snap);

    useAppStore.getState().setRevealedKey("ABCD-EFGH-JKLM-2345");
    expect(useAppStore.getState().revealedKey).toBe("ABCD-EFGH-JKLM-2345");

    // Turning canRevealKey=false (e.g., screen share starts) MUST immediately clear revealed key
    useAppStore.getState().setSnapshot({ ...snap, canRevealKey: false });
    expect(useAppStore.getState().revealedKey).toBeNull();
    expect(useAppStore.getState().revealedKeyExpiresAtMs).toBeNull();

    // Attempting to reveal while canRevealKey=false must be refused
    useAppStore.getState().setRevealedKey("SHOULD-NOT-SHOW");
    expect(useAppStore.getState().revealedKey).toBeNull();

    // When canRevealKey=true again, 10s timer clears automatically
    useAppStore.getState().setSnapshot({ ...snap, canRevealKey: true });
    useAppStore.getState().setRevealedKey("WXYZ-1234-5678-9999");
    expect(useAppStore.getState().revealedKey).toBe("WXYZ-1234-5678-9999");

    vi.advanceTimersByTime(9999);
    expect(useAppStore.getState().revealedKey).toBe("WXYZ-1234-5678-9999");

    vi.advanceTimersByTime(1);
    expect(useAppStore.getState().revealedKey).toBeNull();
  });
});
