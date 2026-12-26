import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { PeerCard } from "../components/PeerCard";
import { ControllerFocusOverlay } from "../features/remote/ControllerFocusOverlay";
import { getControllerInputDiagnostics } from "../features/remote/controllerInputDiagnostics";
import { EmergencyStillSharingBanner } from "../features/remote/EmergencyStillSharingBanner";
import { HostControlBanner } from "../features/remote/HostControlBanner";
import { HostGrantModal } from "../features/remote/HostGrantModal";
import { MiniPill } from "../features/remote/MiniPill";
import { RemoteApprovalModal } from "../features/remote/RemoteApprovalModal";
import { ipcClient } from "../ipc/client";
import {
  CONTROL_SCOPE_GAMEPAD,
  CONTROL_SCOPE_KM,
  CONTROL_SCOPE_NONE,
  INITIAL_UI_SNAPSHOT,
  type AppUiSnapshot,
  type PeerSummary,
} from "../ipc/types";
import { useAppStore } from "../store/useAppStore";
import { FullscreenStage } from "../views/FullscreenStage";

const SELF_PEER: PeerSummary = {
  peerId: "peer-self",
  avatarSlot: 0,
  nickname: "本机用户",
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
};

const FRIEND_PEER: PeerSummary = {
  peerId: "peer-friend",
  avatarSlot: 1,
  nickname: "好友阿明",
  platform: "windows",
  capabilities: {
    canShareAudio: true,
    canBeControlledKm: true,
    canBeControlledGamepad: false,
    canDecodeHevc: true,
    appVersion: "1.0.0",
  },
  voiceMuted: false,
  joinedAtMs: 2000,
};

function makeSnapshot(overrides: Partial<AppUiSnapshot> = {}): AppUiSnapshot {
  const base: AppUiSnapshot = {
    ...structuredClone(INITIAL_UI_SNAPSHOT),
    phase: "active",
    selfPeerId: SELF_PEER.peerId,
    roomKeyMasked: "••••-••••",
    canRevealKey: false,
    imgBaseUrl: "ll-img://localhost/test-nonce",
    coord: {
      protoVersion: 1,
      stateEpoch: 2,
      coordinatorPeerId: SELF_PEER.peerId,
      peers: [structuredClone(SELF_PEER), structuredClone(FRIEND_PEER)],
      share: {
        status: "active",
        shareEpoch: 1,
        sharerPeerId: FRIEND_PEER.peerId,
        presetId: "high_1440p60",
        sourceKind: "display",
        sourceDisplayId: "display-1",
        displayWidth: 2560,
        displayHeight: 1440,
        hasAudio: true,
        pendingSwap: null,
      },
      control: {
        status: "none",
        controlEpoch: 0,
        hostPeerId: null,
        controllerPeerId: null,
        grantedScope: CONTROL_SCOPE_NONE,
        gamepadSlots: [],
        pendingRequest: null,
      },
    },
    chat: {
      canSend: true,
      messages: [],
    },
  };
  return {
    ...base,
    ...overrides,
    coord: overrides.coord !== undefined ? overrides.coord : base.coord,
    localControl: {
      ...base.localControl,
      ...(overrides.localControl ?? {}),
    },
  };
}

describe("V2 Remote Control UI, Focus Control & Mini Pill", () => {
  beforeEach(() => {
    useAppStore.getState().resetForTests();
    window.location.hash = "";
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.useRealTimers();
    window.location.hash = "";
  });

  it("RemoteApprovalModal focuses 拒绝 initially, enforces downgrade-only scopes, and submits blockFuture", async () => {
    const decideSpy = vi.spyOn(ipcClient, "ctrlDecide").mockResolvedValue(undefined);
    vi.spyOn(ipcClient, "shareListSources").mockResolvedValue([
      {
        id: "display-1",
        name: "主显示器 1",
        kind: "display",
        isPrimary: true,
        bounds: { x: 0, y: 0, width: 2560, height: 1440, coordSpace: "mac_global_pt" },
        scaleFactorPct: 200,
        thumbDataUrl: null,
      },
    ]);

    const snap = makeSnapshot({
      localControl: {
        viewMode: "incoming_approval",
        relativeMouseLocked: false,
        smartCrossOsMap: true,
        emergencyStillSharingBanner: false,
        miniPillVisible: false,
      },
    });
    snap.coord!.share.sharerPeerId = SELF_PEER.peerId;
    snap.coord!.control = {
      status: "pending",
      controlEpoch: 1,
      hostPeerId: null,
      controllerPeerId: null,
      grantedScope: CONTROL_SCOPE_NONE,
      gamepadSlots: [],
      pendingRequest: {
        requestId: "req-101",
        requesterPeerId: FRIEND_PEER.peerId,
        targetPeerId: SELF_PEER.peerId,
        requestedScope: CONTROL_SCOPE_KM,
        expiresAtMs: Date.now() + 28_000,
      },
    };
    useAppStore.getState().setSnapshot(snap);

    render(<RemoteApprovalModal />);

    // 1. Initial keyboard focus MUST land on 「拒绝」
    const rejectBtn = screen.getByRole("button", { name: "拒绝" });
    await waitFor(() => {
      expect(document.activeElement).toBe(rejectBtn);
    });

    // 2. Requester nickname and countdown are visible
    expect(screen.getByText("好友阿明")).toBeInTheDocument();
    expect(screen.getByTestId("approval-countdown")).toHaveTextContent(/剩余 \d+s/);

    // 3. Downgrade-only scope checkboxes: KM checked & enabled, Gamepad unchecked & disabled
    const checkboxes = screen.getAllByRole("checkbox");
    const kmCheckbox = checkboxes[0] as HTMLInputElement;
    const gamepadCheckbox = checkboxes[1] as HTMLInputElement;
    const blockFutureCheckbox = checkboxes[2] as HTMLInputElement;

    expect(kmCheckbox.checked).toBe(true);
    expect(kmCheckbox.disabled).toBe(false);
    expect(gamepadCheckbox.checked).toBe(false);
    expect(gamepadCheckbox.disabled).toBe(true);

    // Attempting to click disabled gamepad checkbox cannot escalate scope
    fireEvent.click(gamepadCheckbox);
    expect(gamepadCheckbox.checked).toBe(false);

    // Unchecking KM downgrades approval to share-only
    fireEvent.click(kmCheckbox);
    expect(kmCheckbox.checked).toBe(false);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "仅共享观看（不开放控制）" }));
    });
    expect(decideSpy).toHaveBeenCalledWith(
      expect.objectContaining({
        requestId: "req-101",
        decision: "downgrade_share_only",
        grantedScope: CONTROL_SCOPE_NONE,
      }),
    );

    // Checking blockFuture and clicking 拒绝 passes blockFuture: true
    fireEvent.click(blockFutureCheckbox);
    expect(blockFutureCheckbox.checked).toBe(true);
    await act(async () => {
      fireEvent.click(rejectBtn);
    });
    expect(decideSpy).toHaveBeenLastCalledWith({
      requestId: "req-101",
      decision: "reject",
      grantedScope: CONTROL_SCOPE_NONE,
      blockFuture: true,
    });
  });

  it("EmergencyStillSharingBanner never auto-dismisses on timers and clears only on explicit actions", async () => {
    vi.useFakeTimers();
    const dismissSpy = vi
      .spyOn(ipcClient, "ctrlDismissEmergencyBanner")
      .mockResolvedValue(undefined);
    const stopAllSpy = vi.spyOn(ipcClient, "ctrlStopAll").mockResolvedValue(undefined);

    const snap = makeSnapshot({
      localControl: {
        viewMode: "none",
        relativeMouseLocked: false,
        smartCrossOsMap: true,
        emergencyStillSharingBanner: true,
        miniPillVisible: false,
      },
    });
    useAppStore.getState().setSnapshot(snap);

    render(<EmergencyStillSharingBanner />);

    const banner = screen.getByTestId("emergency-still-sharing-banner");
    expect(banner).toBeInTheDocument();
    expect(banner).toHaveTextContent(
      "已紧急停止远程控制并释放按键 · 注意：当前仍在向房间共享屏幕",
    );

    // Advance 60 seconds — MUST NOT auto-dismiss
    await act(async () => {
      vi.advanceTimersByTime(60_000);
    });
    expect(screen.getByTestId("emergency-still-sharing-banner")).toBeInTheDocument();
    expect(dismissSpy).not.toHaveBeenCalled();

    // Explicit 「保持共享画面」 calls ctrlDismissEmergencyBanner
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "保持共享画面" }));
    });
    expect(dismissSpy).toHaveBeenCalledTimes(1);

    // Explicit 「立即停止共享」 calls ctrlStopAll
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "立即停止共享" }));
    });
    expect(stopAllSpy).toHaveBeenCalledTimes(1);
  });

  it("FullscreenStage suppresses HUD wake on mousemove while focused and Esc releases focus while STAYING in fullscreen", () => {
    const focusSpy = vi.spyOn(ipcClient, "ctrlSetFocus").mockResolvedValue(undefined);

    const snap = makeSnapshot({
      localControl: {
        viewMode: "l3b_active",
        relativeMouseLocked: true,
        smartCrossOsMap: false,
        emergencyStillSharingBanner: true,
        miniPillVisible: false,
      },
    });
    snap.coord!.control = {
      status: "active",
      controlEpoch: 4,
      hostPeerId: FRIEND_PEER.peerId,
      controllerPeerId: SELF_PEER.peerId,
      grantedScope: CONTROL_SCOPE_KM,
      gamepadSlots: [],
      pendingRequest: null,
    };
    useAppStore.getState().setSnapshot(snap);
    useAppStore.getState().setFullscreen(true);

    render(<FullscreenStage />);

    // Emergency banner is visible at top of fullscreen
    expect(screen.getByTestId("emergency-still-sharing-banner")).toBeInTheDocument();

    // Bottom HUD starts hidden during active control focus
    const hud = screen.getByTestId("fullscreen-hud");
    expect(hud.className).toContain("is-hidden");

    // Normal mousemove across fullscreen root MUST NOT wake bottom HUD
    fireEvent.mouseMove(screen.getByTestId("fullscreen-stage-root"));
    expect(hud.className).toContain("is-hidden");

    // Top 6px hotzone DOES wake HUD
    fireEvent.mouseEnter(screen.getByTestId("fullscreen-top-hotzone"));
    expect(hud.className).not.toContain("is-hidden");

    // Pressing Escape releases control focus while STAYING in fullscreen
    fireEvent.keyDown(window, { key: "Escape" });
    expect(focusSpy).toHaveBeenCalledWith({ focused: false, relativeMouse: false, binding: { roomSessionId: snap.imgBaseUrl, shareEpoch: 1, controlEpoch: 4, focusGeneration: 0 } });
    expect(useAppStore.getState().isFullscreen).toBe(true);
  });

  it("MiniPill mounts in dark scope with operator info and triggers pause / end control", async () => {
    const pauseSpy = vi.spyOn(ipcClient, "ctrlPause").mockResolvedValue(undefined);
    const revokeSpy = vi.spyOn(ipcClient, "ctrlRevokeOnly").mockResolvedValue(undefined);

    const snap = makeSnapshot({
      localControl: {
        viewMode: "host_active",
        relativeMouseLocked: false,
        smartCrossOsMap: true,
        emergencyStillSharingBanner: false,
        miniPillVisible: true,
      },
    });
    snap.coord!.control = {
      status: "active",
      controlEpoch: 2,
      hostPeerId: SELF_PEER.peerId,
      controllerPeerId: FRIEND_PEER.peerId,
      grantedScope: CONTROL_SCOPE_KM,
      gamepadSlots: [],
      pendingRequest: null,
    };
    useAppStore.getState().setSnapshot(snap);

    render(<MiniPill />);

    const root = screen.getByTestId("mini-pill-root");
    expect(root).toHaveAttribute("data-theme", "dark");
    expect(root).toHaveTextContent("好友阿明");
    expect(root).toHaveTextContent("Ctrl+Opt+Shift+F10");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "暂停远程操作" }));
    });
    expect(pauseSpy).toHaveBeenCalledTimes(1);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "结束远程控制" }));
    });
    expect(revokeSpy).toHaveBeenCalledTimes(1);
  });

  it("App routes #mini-pill hash directly to MiniPill", async () => {
    vi.spyOn(ipcClient, "appGetBootstrap").mockResolvedValue({
      version: "1.0.0",
      platform: "windows",
      osVersion: "11",
      settings: useAppStore.getState().settings,
      permissions: useAppStore.getState().permissions,
      uiSnapshot: makeSnapshot(),
    });
    vi.spyOn(ipcClient, "onStateSnapshot").mockResolvedValue(() => {});
    vi.spyOn(ipcClient, "onAudioLevels").mockResolvedValue(() => {});
    vi.spyOn(ipcClient, "onMediaStats").mockResolvedValue(() => {});

    window.location.hash = "#mini-pill";
    await act(async () => {
      render(<App />);
    });

    expect(screen.getByTestId("mini-pill-root")).toBeInTheDocument();
  });

  it("ControllerFocusOverlay supports standby->focus, cross-OS Cmd↔Ctrl, input forwarding, window blur release, and 2s stall notice", () => {
    const focusSpy = vi.spyOn(ipcClient, "ctrlSetFocus").mockResolvedValue(undefined);
    const inputSpy = vi.spyOn(ipcClient, "ctrlSendInput").mockResolvedValue(undefined);

    const standbySnap = makeSnapshot({
      localControl: {
        viewMode: "l3a_standby",
        relativeMouseLocked: false,
        smartCrossOsMap: true,
        emergencyStillSharingBanner: false,
        miniPillVisible: false,
      },
    });
    standbySnap.coord!.control = {
      status: "active",
      controlEpoch: 7,
      hostPeerId: FRIEND_PEER.peerId,
      controllerPeerId: SELF_PEER.peerId,
      grantedScope: CONTROL_SCOPE_KM,
      gamepadSlots: [],
      pendingRequest: null,
    };
    useAppStore.getState().setSnapshot(standbySnap);

    const { rerender } = render(<ControllerFocusOverlay shareEpoch={1} />);

    // Standby prompt visible
    expect(screen.getByTestId("controller-standby-bar")).toHaveTextContent(
      "已获控制权 · 点击画面开始操作",
    );

    // Clicking overlay enters focus
    fireEvent.pointerDown(screen.getByTestId("controller-focus-overlay"));
    expect(focusSpy).toHaveBeenCalledWith({
      focused: true,
      relativeMouse: false,
      smartCrossOsMap: true,
      binding: { roomSessionId: standbySnap.imgBaseUrl, shareEpoch: 1, controlEpoch: 7, focusGeneration: 0 },
    });

    // Transition store to active focus
    const activeSnap = makeSnapshot({
      localControl: {
        viewMode: "l3b_active",
        relativeMouseLocked: false,
        smartCrossOsMap: true,
        emergencyStillSharingBanner: false,
        miniPillVisible: false,
      },
    });
    activeSnap.coord!.control = standbySnap.coord!.control;
    act(() => {
      useAppStore.getState().setSnapshot(activeSnap);
    });
    rerender(<ControllerFocusOverlay shareEpoch={1} />);

    const overlay = screen.getByTestId("controller-focus-overlay");
    expect(overlay.className).toContain("is-focused");
    // Cross-OS Cmd↔Ctrl button shown because self is macOS and host is Windows
    expect(screen.getByRole("button", { name: "Cmd↔Ctrl" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "游戏视角锁鼠标" })).toBeInTheDocument();

    // Keydown M is forwarded to remote host (shielded from local mic shortcut)
    fireEvent.keyDown(overlay, { key: "m", code: "KeyM" });
    expect(inputSpy).toHaveBeenCalledWith(
      expect.objectContaining({
        kind: "key",
        controlEpoch: 7,
        down: true,
        code: "KeyM",
        smartCrossOsMap: true,
      }),
    );

    // Window blur auto-releases focus
    fireEvent(window, new Event("blur"));
    expect(focusSpy).toHaveBeenLastCalledWith({
      focused: false,
      relativeMouse: false,
      binding: { roomSessionId: activeSnap.imgBaseUrl, shareEpoch: 1, controlEpoch: 7, focusGeneration: 0 },
    });

    // 2s decoder stall notice copy
    act(() => {
      useAppStore.getState().setDecoderStallNotice(true);
    });
    expect(screen.getByTestId("decoder-stall-notice")).toHaveTextContent(
      "画面暂停刷新，已自动释放操作聚焦，画面恢复后请重新点击画面继续",
    );
  });

  it("releases a captured mouse button outside the video and forwards IME commit without raw keys", async () => {
    const inputSpy = vi.spyOn(ipcClient, "ctrlSendInput").mockResolvedValue(undefined);
    vi.spyOn(ipcClient, "ctrlSetFocus").mockResolvedValue(undefined);
    const snap = makeSnapshot({ localControl: { viewMode: "l3b_active", relativeMouseLocked: false, smartCrossOsMap: true, emergencyStillSharingBanner: false, miniPillVisible: false } });
    snap.coord!.control = { status: "active", controlEpoch: 2, hostPeerId: FRIEND_PEER.peerId, controllerPeerId: SELF_PEER.peerId, grantedScope: CONTROL_SCOPE_KM, gamepadSlots: [], pendingRequest: null };
    useAppStore.getState().setSnapshot(snap);
    render(<ControllerFocusOverlay shareEpoch={1} />);
    const stage = screen.getByTestId("controller-focus-overlay");
    vi.spyOn(stage, "getBoundingClientRect").mockReturnValue({ x: 0, y: 0, left: 0, top: 0, width: 256, height: 144, right: 256, bottom: 144, toJSON: () => ({}) });
    Object.defineProperties(stage, { setPointerCapture: {value: vi.fn()}, hasPointerCapture: {value: () => true}, releasePointerCapture: {value: vi.fn()} });
    function pointer(type: string, x: number, y: number) {
      const e = new MouseEvent(type, { bubbles: true, button: 0, clientX: x, clientY: y });
      Object.defineProperty(e, "pointerId", { value: 1 });
      fireEvent(stage, e);
    }
    pointer("pointerdown", 128, 72);
    pointer("pointerup", 300, 180);
    expect(inputSpy).toHaveBeenCalledWith(expect.objectContaining({kind: "mouseBtn", down: true, xNorm: .5, yNorm: .5}));
    await waitFor(() => expect(inputSpy).toHaveBeenCalledWith(expect.objectContaining({kind: "mouseBtn", down: false, xNorm: .5, yNorm: .5})));
    inputSpy.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "输入文字" }));
    const ime = screen.getByRole("textbox", { name: "远程输入法提交桥接" });
    expect(ime).toHaveFocus();
    fireEvent.compositionStart(ime);
    fireEvent.keyDown(ime, {key: "Enter", isComposing: true});
    fireEvent.compositionEnd(ime, {data: "中文"});
    await waitFor(() => expect(inputSpy).toHaveBeenCalledTimes(1));
    expect(inputSpy).toHaveBeenCalledWith(expect.objectContaining({kind: "imeCommit", text: "中文"}));
  });

  it("blocks queued input immediately on Escape, and never forwards chrome keys or stale rejections", async () => {
    let rejectInput!: (err: Error) => void;
    const inputSpy = vi.spyOn(ipcClient, "ctrlSendInput").mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectInput = reject; })).mockResolvedValue(undefined);
    const focusSpy = vi.spyOn(ipcClient, "ctrlSetFocus").mockResolvedValue(undefined);
    const snap = makeSnapshot({ localControl: { viewMode: "l3b_active", relativeMouseLocked: false, smartCrossOsMap: true, emergencyStillSharingBanner: false, miniPillVisible: false, focusGeneration: 1 } });
    snap.coord!.control = { status: "active", controlEpoch: 9, hostPeerId: FRIEND_PEER.peerId, controllerPeerId: SELF_PEER.peerId, grantedScope: CONTROL_SCOPE_KM, gamepadSlots: [], pendingRequest: null };
    useAppStore.getState().setSnapshot(snap);
    render(<ControllerFocusOverlay shareEpoch={1} />);
    const overlay = screen.getByTestId("controller-focus-overlay");
    fireEvent.keyDown(screen.getByRole("button", { name: "释放聚焦" }), { key: " ", code: "Space" });
    expect(inputSpy).not.toHaveBeenCalled();
    fireEvent.keyDown(overlay, { key: "a", code: "KeyA" });
    fireEvent.keyUp(overlay, { key: "a", code: "KeyA" });
    expect(inputSpy).toHaveBeenCalledTimes(1);
    expect(inputSpy).toHaveBeenCalledWith(expect.objectContaining({ controlEpoch: 9, shareEpoch: 1, focusGeneration: 1, roomSessionId: snap.imgBaseUrl }));
    expect(useAppStore.getState().handleEscapeKey().action).toBe("release_control_focus");
    expect(focusSpy).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(overlay, { key: "b", code: "KeyB" });
    await act(async () => { rejectInput(new Error("stale send")); });
    expect(inputSpy).toHaveBeenCalledTimes(1);
    expect(focusSpy).toHaveBeenCalledTimes(1);
  });

  it("coalesces adjacent pointer moves without reordering reliable key transitions", async () => {
    let finish!: () => void;
    const inputSpy = vi.spyOn(ipcClient, "ctrlSendInput").mockImplementationOnce(() => new Promise(resolve => { finish = resolve; })).mockResolvedValue(undefined);
    const snap = makeSnapshot({ localControl: { viewMode: "l3b_active", relativeMouseLocked: false, smartCrossOsMap: true, emergencyStillSharingBanner: false, miniPillVisible: false, focusGeneration: 8 } });
    snap.coord!.control = { status: "active", controlEpoch: 5, hostPeerId: FRIEND_PEER.peerId, controllerPeerId: SELF_PEER.peerId, grantedScope: CONTROL_SCOPE_KM, gamepadSlots: [], pendingRequest: null };
    useAppStore.getState().setSnapshot(snap);
    render(<ControllerFocusOverlay shareEpoch={1} />);
    const overlay = screen.getByTestId("controller-focus-overlay");
    vi.spyOn(overlay, "getBoundingClientRect").mockReturnValue({ x: 0, y: 0, left: 0, top: 0, width: 256, height: 144, right: 256, bottom: 144, toJSON: () => ({}) });
    fireEvent.keyDown(overlay, { key: "a", code: "KeyA" });
    for (const x of [32, 64, 128]) fireEvent(overlay, new MouseEvent("pointermove", { bubbles: true, clientX: x, clientY: 72 }));
    fireEvent.keyUp(overlay, { key: "a", code: "KeyA" });
    expect(inputSpy).toHaveBeenCalledTimes(1);
    await act(async () => finish());
    await waitFor(() => expect(inputSpy).toHaveBeenCalledTimes(3));
    expect(inputSpy.mock.calls.map(([e]) => e.kind)).toEqual(["key", "absMove", "key"]);
    expect(inputSpy.mock.calls[1][0]).toEqual(expect.objectContaining({ xNorm: .5, yNorm: .5 }));
    expect(inputSpy.mock.calls[2][0]).toEqual(expect.objectContaining({ down: false }));
  });

  it("drops an expired absolute move without delaying reliable edges and records local queue timing", async () => {
    let now = 1000;
    vi.spyOn(performance, "now").mockImplementation(() => now);
    let finish!: () => void;
    const inputSpy = vi.spyOn(ipcClient, "ctrlSendInput").mockImplementationOnce(() => new Promise(resolve => { finish = resolve; })).mockResolvedValue(undefined);
    const focusSpy = vi.spyOn(ipcClient, "ctrlSetFocus").mockResolvedValue(undefined);
    const snap = makeSnapshot({ localControl: { viewMode: "l3b_active", relativeMouseLocked: false, smartCrossOsMap: true, emergencyStillSharingBanner: false, miniPillVisible: false, focusGeneration: 8 } });
    snap.coord!.control = { status: "active", controlEpoch: 5, hostPeerId: FRIEND_PEER.peerId, controllerPeerId: SELF_PEER.peerId, grantedScope: CONTROL_SCOPE_KM, gamepadSlots: [], pendingRequest: null };
    useAppStore.getState().setSnapshot(snap);
    render(<ControllerFocusOverlay shareEpoch={1} />);
    const overlay = screen.getByTestId("controller-focus-overlay");
    vi.spyOn(overlay, "getBoundingClientRect").mockReturnValue({ x: 0, y: 0, left: 0, top: 0, width: 256, height: 144, right: 256, bottom: 144, toJSON: () => ({}) });
    fireEvent.keyDown(overlay, { key: "a", code: "KeyA" });
    for (const x of [32, 64]) fireEvent(overlay, new MouseEvent("pointermove", { bubbles: true, clientX: x, clientY: 72 }));
    now += 80;
    fireEvent.keyUp(overlay, { key: "a", code: "KeyA" });
    now += 30;
    await act(async () => finish());
    await waitFor(() => expect(inputSpy).toHaveBeenCalledTimes(2));
    expect(inputSpy.mock.calls.map(([e]) => e.kind)).toEqual(["key", "key"]);
    expect(inputSpy.mock.calls[1][0]).toEqual(expect.objectContaining({ down: false }));
    expect(focusSpy).not.toHaveBeenCalled();
    expect(getControllerInputDiagnostics()).toMatchObject({
      enqueued: 4, ipcCompleted: 2, coalescedMotion: 1, staleMotionDropped: 1,
      staleReliableAborts: 0, queueDepth: 0, queueMaxDepth: 2,
      queueAgeMs: { count: 3, p99Ms: 110, maxMs: 110 }, ipcRoundtripMs: { count: 2, p99Ms: 110, maxMs: 110 },
    });
    expect(JSON.stringify(getControllerInputDiagnostics())).not.toMatch(/KeyA|xNorm|roomSessionId|peer-friend/);
    // A replacement room must not export the previous room's timing history,
    // even before an overlay re-render starts its own recorder.
    await act(async () => {
      useAppStore.getState().setSnapshot(structuredClone(INITIAL_UI_SNAPSHOT));
      expect(getControllerInputDiagnostics()).toBeNull();
    });
  });

  it("releases focus instead of replaying an expired reliable input transition", async () => {
    let now = 1000;
    vi.spyOn(performance, "now").mockImplementation(() => now);
    let finish!: () => void;
    const inputSpy = vi.spyOn(ipcClient, "ctrlSendInput").mockImplementationOnce(() => new Promise(resolve => { finish = resolve; })).mockResolvedValue(undefined);
    const focusSpy = vi.spyOn(ipcClient, "ctrlSetFocus").mockResolvedValue(undefined);
    const snap = makeSnapshot({ localControl: { viewMode: "l3b_active", relativeMouseLocked: false, smartCrossOsMap: true, emergencyStillSharingBanner: false, miniPillVisible: false, focusGeneration: 8 } });
    snap.coord!.control = { status: "active", controlEpoch: 5, hostPeerId: FRIEND_PEER.peerId, controllerPeerId: SELF_PEER.peerId, grantedScope: CONTROL_SCOPE_KM, gamepadSlots: [], pendingRequest: null };
    useAppStore.getState().setSnapshot(snap);
    render(<ControllerFocusOverlay shareEpoch={1} />);
    const overlay = screen.getByTestId("controller-focus-overlay");
    fireEvent.keyDown(overlay, { key: "a", code: "KeyA" });
    fireEvent.keyUp(overlay, { key: "a", code: "KeyA" });
    fireEvent.keyDown(overlay, { key: "b", code: "KeyB" });
    now += 501;
    await act(async () => finish());
    await waitFor(() => expect(focusSpy).toHaveBeenCalledTimes(1));
    expect(focusSpy).toHaveBeenCalledWith(expect.objectContaining({ focused: false }));
    expect(inputSpy).toHaveBeenCalledTimes(1);
    fireEvent.keyUp(overlay, { key: "b", code: "KeyB" });
    expect(inputSpy).toHaveBeenCalledTimes(1);
    expect(getControllerInputDiagnostics()).toMatchObject({
      ipcCompleted: 1, staleReliableAborts: 1, cancelledQueued: 1, queueDepth: 0,
      queueAgeMs: { maxMs: 501 }, ipcRoundtripMs: { maxMs: 501 },
    });
  });

  it("keeps recent focus diagnostics after Escape only for the same control grant", async () => {
    const inputSpy = vi.spyOn(ipcClient, "ctrlSendInput").mockResolvedValue(undefined);
    const focusSpy = vi.spyOn(ipcClient, "ctrlSetFocus").mockResolvedValue(undefined);
    const snap = makeSnapshot({ localControl: { viewMode: "l3b_active", relativeMouseLocked: false, smartCrossOsMap: true, emergencyStillSharingBanner: false, miniPillVisible: false, focusGeneration: 8 } });
    snap.coord!.control = { status: "active", controlEpoch: 5, hostPeerId: FRIEND_PEER.peerId, controllerPeerId: SELF_PEER.peerId, grantedScope: CONTROL_SCOPE_KM, gamepadSlots: [], pendingRequest: null };
    useAppStore.getState().setSnapshot(snap);
    render(<ControllerFocusOverlay shareEpoch={1} />);
    const overlay = screen.getByTestId("controller-focus-overlay");
    await act(async () => fireEvent.keyDown(overlay, { key: "a", code: "KeyA" }));
    expect(inputSpy).toHaveBeenCalledTimes(1);
    expect(getControllerInputDiagnostics()).toMatchObject({ active: true, enqueued: 1 });
    expect(useAppStore.getState().handleEscapeKey().action).toBe("release_control_focus");
    expect(focusSpy).toHaveBeenCalledTimes(1);
    const standby = structuredClone(snap);
    standby.localControl.viewMode = "l3a_standby";
    standby.localControl.focusGeneration = 9;
    await act(async () => useAppStore.getState().setSnapshot(standby));
    expect(getControllerInputDiagnostics()).toMatchObject({ active: false, enqueued: 1 });
    const nextFocus = structuredClone(snap);
    nextFocus.localControl.focusGeneration = 10;
    // Entering the next exact focus creates a fresh recorder, not a polluted
    // previous focus's timings. The actual focus callback clears explicit blur.
    await act(async () => fireEvent.pointerDown(overlay));
    await act(async () => useAppStore.getState().setSnapshot(nextFocus));
    expect(getControllerInputDiagnostics()).toMatchObject({ active: true, enqueued: 0 });
    const revoked = structuredClone(nextFocus);
    revoked.coord!.control.status = "none";
    revoked.coord!.control.grantedScope = CONTROL_SCOPE_NONE;
    revoked.localControl.viewMode = "l3a_standby";
    await act(async () => useAppStore.getState().setSnapshot(revoked));
    expect(getControllerInputDiagnostics()).toBeNull();
  });

  it("does not submit additional requests after IPC completion until the room confirms", async () => {
    const request = vi.spyOn(ipcClient, "ctrlRequest").mockResolvedValue(undefined);
    useAppStore.getState().setSnapshot(makeSnapshot());
    await act(async () => { await useAppStore.getState().submitControlRequest(FRIEND_PEER.peerId); });
    expect(useAppStore.getState().controlSubmission).not.toBeNull();
    await useAppStore.getState().submitControlRequest(FRIEND_PEER.peerId);
    expect(request).toHaveBeenCalledTimes(1);
    useAppStore.getState().setSnapshot(structuredClone(INITIAL_UI_SNAPSHOT));
    expect(useAppStore.getState().controlSubmission).toBeNull();
  });

  it("keeps end control and stop sharing available during a pending host resume", () => {
    vi.spyOn(ipcClient, "ctrlResume").mockImplementation(() => new Promise(() => {}));
    const revokeSpy = vi.spyOn(ipcClient, "ctrlRevokeOnly").mockResolvedValue(undefined);
    const snap = makeSnapshot({ localControl: { viewMode: "host_paused", relativeMouseLocked: false, smartCrossOsMap: false, emergencyStillSharingBanner: false, miniPillVisible: true } });
    snap.coord!.control = { status: "paused", controlEpoch: 9, hostPeerId: SELF_PEER.peerId, controllerPeerId: FRIEND_PEER.peerId, grantedScope: CONTROL_SCOPE_KM, gamepadSlots: [], pendingRequest: null };
    useAppStore.getState().setSnapshot(snap);
    render(<HostControlBanner />);
    fireEvent.click(screen.getByRole("button", { name: "恢复操作" }));
    const end = screen.getByRole("button", { name: "结束控制（继续共享）" });
    expect(end).not.toBeDisabled();
    expect(screen.getByRole("button", { name: "停止共享" })).not.toBeDisabled();
    fireEvent.click(end);
    expect(revokeSpy).toHaveBeenCalledOnce();
  });

  it("HostControlBanner, HostGrantModal, and PeerCard remote-control request/cancel work end-to-end", async () => {
    const reqSpy = vi.spyOn(ipcClient, "ctrlRequest").mockResolvedValue(undefined);
    const cancelSpy = vi.spyOn(ipcClient, "ctrlCancel").mockResolvedValue(undefined);
    const grantSpy = vi.spyOn(ipcClient, "ctrlGrantDirect").mockResolvedValue(undefined);

    // 1. PeerCard in voice state shows 请求远程控制
    const voiceSnap = makeSnapshot();
    voiceSnap.coord!.share.status = "idle";
    voiceSnap.coord!.share.sharerPeerId = null;
    useAppStore.getState().setSnapshot(voiceSnap);

    const { rerender } = render(
      <PeerCard peer={FRIEND_PEER} isSelf={false} isSpeaking={false} />,
    );
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "请求远程控制" }));
    });
    expect(reqSpy).toHaveBeenCalledWith({
      targetPeerId: FRIEND_PEER.peerId,
      requestedScope: CONTROL_SCOPE_KM,
    });

    // When requesting, shows 30s cancel button
    voiceSnap.coord!.control = {
      status: "pending",
      controlEpoch: 0,
      hostPeerId: null,
      controllerPeerId: null,
      grantedScope: CONTROL_SCOPE_NONE,
      gamepadSlots: [],
      pendingRequest: {
        requestId: "req-202",
        requesterPeerId: SELF_PEER.peerId,
        targetPeerId: FRIEND_PEER.peerId,
        requestedScope: CONTROL_SCOPE_KM,
        expiresAtMs: Date.now() + 25_000,
      },
    };
    act(() => {
      useAppStore.getState().setSnapshot(structuredClone(voiceSnap));
    });
    rerender(<PeerCard peer={FRIEND_PEER} isSelf={false} isSpeaking={false} />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: /取消请求/ }));
    });
    expect(cancelSpy).toHaveBeenCalledWith("req-202");

    cleanup();

    // 2. HostControlBanner renders host active text + hotkey
    const hostSnap = makeSnapshot({
      localControl: {
        viewMode: "host_active",
        relativeMouseLocked: false,
        smartCrossOsMap: true,
        emergencyStillSharingBanner: false,
        miniPillVisible: false,
      },
    });
    hostSnap.coord!.share.sharerPeerId = SELF_PEER.peerId;
    hostSnap.coord!.control = {
      status: "active",
      controlEpoch: 3,
      hostPeerId: SELF_PEER.peerId,
      controllerPeerId: FRIEND_PEER.peerId,
      grantedScope: CONTROL_SCOPE_KM | CONTROL_SCOPE_GAMEPAD,
      gamepadSlots: [],
      pendingRequest: null,
    };
    useAppStore.getState().setSnapshot(hostSnap);

    render(<HostControlBanner />);
    expect(screen.getByTestId("host-control-banner")).toHaveTextContent(
      "好友阿明 正在操作你的电脑（键鼠与手柄）",
    );
    expect(screen.getByRole("button", { name: "暂停操作" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "结束控制（继续共享）" })).toBeInTheDocument();

    cleanup();

    // 3. HostGrantModal grants direct KM control
    useAppStore.getState().openModal("host_grant");
    render(<HostGrantModal />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "确认授权" }));
    });
    expect(grantSpy).toHaveBeenCalledWith({
      controllerPeerId: FRIEND_PEER.peerId,
      grantedScope: CONTROL_SCOPE_KM,
      displayId: "display-1",
    });
  });
});
