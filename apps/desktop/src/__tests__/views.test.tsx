import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { NativeRoomTools } from "../features/tools/NativeRoomTools";
import { ipcClient } from "../ipc/client";
import { ChatPanel } from "../components/ChatPanel";
import { ShareSwapBanner } from "../components/ShareSwapBanner";
import { SourcePickerModal } from "../components/modals/SourcePickerModal";
import { ShareDetailsModal } from "../components/modals/ShareDetailsModal";
import { INITIAL_UI_SNAPSHOT, type AppUiSnapshot, type NativeV3Status, type PeerSummary, type MediaStatsPayload } from "../ipc/types";
import { useAppStore } from "../store/useAppStore";
import { FullscreenStage } from "../views/FullscreenStage";
import { LobbyView } from "../views/LobbyView";
import { RoomWorkbench } from "../views/RoomWorkbench";

function buildRoomSnapshot(opts: {
  solo?: boolean;
  sharing?: boolean;
  sharerIsSelf?: boolean;
  hideLocalMirror?: boolean;
}): AppUiSnapshot {
  const peers: PeerSummary[] = [
    {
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
    },
  ];
  if (!opts.solo) {
    peers.push({
      peerId: "peer-friend",
      avatarSlot: 1,
      nickname: "好友阿明",
      platform: "windows" as const,
      capabilities: {
        canShareAudio: true,
        canBeControlledKm: true,
        canBeControlledGamepad: false,
        canDecodeHevc: true,
        appVersion: "1.0.0",
      },
      voiceMuted: false,
      joinedAtMs: 2000,
    });
  }

  return {
    ...structuredClone(INITIAL_UI_SNAPSHOT),
    phase: "active",
    selfPeerId: "peer-self",
    roomKeyMasked: "••••-••••",
    canRevealKey: !opts.sharing,
    imgBaseUrl: "ll-img://localhost/test-nonce",
    coord: {
      protoVersion: 1,
      stateEpoch: 1,
      coordinatorPeerId: "peer-self",
      peers,
      share: opts.sharing
        ? {
            status: "active",
            shareEpoch: 3,
            sharerPeerId: opts.sharerIsSelf ? "peer-self" : "peer-friend",
            presetId: "high_1440p60",
            sourceKind: "display",
            sourceDisplayId: "display-1",
            displayWidth: 2560,
            displayHeight: 1440,
            hasAudio: true,
            pendingSwap: null,
          }
        : {
            status: "idle",
            shareEpoch: 0,
            sharerPeerId: null,
            presetId: "office_1080p30",
            sourceKind: null,
            sourceDisplayId: null,
            displayWidth: 0,
            displayHeight: 0,
            hasAudio: false,
            pendingSwap: null,
          },
      control: {
        status: "none",
        controlEpoch: 0,
        hostPeerId: null,
        controllerPeerId: null,
        grantedScope: 0,
        gamepadSlots: [],
        pendingRequest: null,
      },
    },
    localShare: {
      hideLocalMirror: Boolean(opts.hideLocalMirror),
      viewerMaxPreset: null,
      coordAnomaly: false,
    },
    chat: {
      canSend: !opts.solo,
      messages: [],
    },
  };
}

describe("V1 Views smoke tests", () => {
  beforeEach(() => {
    useAppStore.getState().resetForTests();
  });

  afterEach(() => {
    cleanup();
  });

  it("renders LobbyView with theme selector and inline <6 char key validation", () => {
    render(<LobbyView />);

    expect(screen.getByText("随系统")).toBeInTheDocument();
    expect(screen.getByText("白肤")).toBeInTheDocument();
    expect(screen.getByText("黑肤")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "进入房间" })).toBeInTheDocument();

    const keyInput = screen.getByLabelText(/^房间密钥/);
    fireEvent.change(keyInput, { target: { value: "123" } });
    fireEvent.click(screen.getByRole("button", { name: "进入房间" }));

    expect(screen.getByRole("alert")).toHaveTextContent("房间密钥至少需要 6 位字符");
  });

  it("locks join immediately before a backend connecting event, including repeated submit", async () => {
    let finish!: () => void;
    const join = vi.spyOn(ipcClient, "roomJoin").mockImplementation(() => new Promise<void>((resolve) => { finish = resolve; }));
    render(<LobbyView />);
    const button = screen.getByRole("button", { name: "进入房间" });
    fireEvent.submit(button.closest("form")!);
    fireEvent.submit(button.closest("form")!);
    expect(join).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("button", { name: "连接中…" })).toBeDisabled();
    await act(async () => finish());
    join.mockRestore();
  });

  it("does not submit IME confirmation, retains failed draft across view remount, clears on leave", async () => {
    useAppStore.getState().setSnapshot(buildRoomSnapshot({}));
    const send = vi.spyOn(ipcClient, "chatSendText").mockRejectedValue(new Error("offline"));
    const first = render(<ChatPanel />);
    const input = screen.getByRole("textbox", { name: "聊天消息输入框" });
    fireEvent.change(input, { target: { value: "你好" } });
    fireEvent.keyDown(input, { key: "Enter", isComposing: true });
    expect(send).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "发送" }));
    await waitFor(() => expect(send).toHaveBeenCalledWith("你好"));
    expect(input).toHaveValue("你好");
    first.unmount();
    render(<ChatPanel />);
    expect(screen.getByRole("textbox", { name: "聊天消息输入框" })).toHaveValue("你好");
    act(() => useAppStore.getState().setSnapshot(structuredClone(INITIAL_UI_SNAPSHOT)));
    expect(screen.getByRole("textbox", { name: "聊天消息输入框" })).toHaveValue("");
    send.mockRestore();
  });

  it("retains same-room historical chat names and own marker after a fresh peer identity, without leaking across rooms", () => {
    const initial = buildRoomSnapshot({});
    initial.chat.messages = [
      { msgId: "old-self", senderPeerId: "peer-self", sentAtMs: 1, kind: "text", text: "my marker", status: "sent" },
      { msgId: "old-peer", senderPeerId: "peer-friend", sentAtMs: 2, kind: "text", text: "friend marker", status: "sent" },
    ];
    useAppStore.getState().setSnapshot(initial);
    render(<ChatPanel />);
    expect(screen.getByText("本机用户（我）")).toBeInTheDocument();
    expect(screen.getByText("好友阿明")).toBeInTheDocument();
    act(() => useAppStore.getState().setChatDraft("保留草稿"));
    act(() => useAppStore.getState().setSnapshot({ ...initial, phase: "reconnecting" }));
    const resumed = { ...initial, selfPeerId: "peer-self-new", coord: { ...initial.coord!, peers: initial.coord!.peers.map((p) => ({...p, peerId: p.peerId + "-new"})) } };
    act(() => useAppStore.getState().setSnapshot(resumed));
    expect(screen.getByText("本机用户（我）")).toBeInTheDocument();
    expect(screen.getByText("好友阿明")).toBeInTheDocument();
    expect(screen.getByRole("textbox", { name: "聊天消息输入框" })).toHaveValue("保留草稿");
    // A new room nonce cannot read any of the previous room's sender labels.
    act(() => useAppStore.getState().setSnapshot({ ...resumed, imgBaseUrl: "ll-img://localhost/different-room" }));
    expect(screen.queryByText("本机用户（我）")).not.toBeInTheDocument();
    expect(screen.queryByText("好友阿明")).not.toBeInTheDocument();
    expect(screen.getAllByText("房间成员")).toHaveLength(2);
    expect(screen.getByRole("textbox", { name: "聊天消息输入框" })).toHaveValue("");
    act(() => useAppStore.getState().setSnapshot(structuredClone(INITIAL_UI_SNAPSHOT)));
    expect(useAppStore.getState().chatSenderLabels.size).toBe(0);
  });

  it("blocks new and already open share requests during reconnect, then requires confirmation", async () => {
    const room = buildRoomSnapshot({});
    const setPhase = (phase: "active" | "reconnecting") =>
      act(() => useAppStore.getState().setSnapshot({ ...room, phase }));
    const list = vi.spyOn(ipcClient, "shareListSources").mockResolvedValue([
      { id: "fixture", name: "测试屏幕", kind: "display", isPrimary: true, bounds: { x: 0, y: 0, width: 800, height: 600, coordSpace: "mac_global_pt" }, scaleFactorPct: 100, thumbDataUrl: null },
    ]);
    const start = vi.spyOn(ipcClient, "shareStart").mockResolvedValue(undefined);
    try {
      setPhase("reconnecting");
      render(<><RoomWorkbench /><SourcePickerModal /></>);
      const entry = screen.getByRole("button", { name: /共享屏幕 · 正在重连/ });
      expect(entry).toBeDisabled();
      fireEvent.click(entry);
      expect(list).not.toHaveBeenCalled();
      setPhase("active");
      fireEvent.click(entry);
      await screen.findByRole("radio", { name: /测试屏幕/ });
      const confirm = screen.getByRole("button", { name: "开始共享" });
      expect(confirm).toBeEnabled();
      setPhase("reconnecting");
      expect(screen.getByText(/连接恢复后请重新确认共享/)).toBeVisible();
      expect(confirm).toBeDisabled();
      fireEvent.click(confirm);
      setPhase("active");
      expect(confirm).toBeEnabled();
      expect(start).not.toHaveBeenCalled();
      fireEvent.click(confirm);
      await waitFor(() => expect(start).toHaveBeenCalledTimes(1));
    } finally {
      list.mockRestore();
      start.mockRestore();
    }
  });

  it("does not reuse stale share sources after a failed enumeration", async () => {
    const list = vi.spyOn(ipcClient, "shareListSources")
      .mockResolvedValueOnce([{ id: "synthetic", name: "测试窗口", kind: "window", isPrimary: false, bounds: {x: 0, y: 0, width: 800, height: 600, coordSpace: "mac_global_pt"}, scaleFactorPct: 100, thumbDataUrl: null }])
      .mockRejectedValueOnce(new Error("enumeration failed"));
    useAppStore.getState().openModal("source_picker");
    render(<SourcePickerModal />);
    await screen.findByRole("radio", { name: /测试窗口/ });
    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    act(() => useAppStore.getState().openModal("source_picker"));
    expect(screen.getByRole("button", { name: "开始共享" })).toBeDisabled();
    await screen.findByRole("alert");
    expect(screen.queryByRole("radio", { name: /测试窗口/ })).not.toBeInTheDocument();
    list.mockRestore();
  });

  it("never reports stable video while the active share has no frames", () => {
    useAppStore.getState().setSnapshot(buildRoomSnapshot({ sharing: true }));
    useAppStore.getState().setMediaStats({ connectionType: "direct", rttMs: 1, lossPct: 0, width: 2, height: 2, fps: 0, bitrateKbps: 0, qualityState: "stable" });
    useAppStore.getState().openModal("details");
    render(<ShareDetailsModal />);
    expect(screen.queryByText(/流畅稳定/)).not.toBeInTheDocument();
    expect(screen.getByText(/等待有效画面/)).toBeInTheDocument();
  });

  it("does not label the stream stable when frames arrive but local decoding and drawing stall", () => {
    const snapshot = buildRoomSnapshot({ sharing: true });
    useAppStore.getState().setSnapshot(snapshot);
    useAppStore.getState().setMediaStats({ roomSessionId: snapshot.imgBaseUrl, shareEpoch: 3, connectionType: "direct", rttMs: 35, lossPct: 0, width: 2560, height: 1440, fps: 48, bitrateKbps: 4592, qualityState: "stable" });
    useAppStore.getState().setVideoFrameAvailable(3, true);
    render(<div data-testid="video-renderer" data-video-share-epoch="3" data-video-input-fps="31" data-video-decoded-fps="6" data-video-rendered-fps="6" data-video-decode-drops="192" data-video-decoder-resets="13" data-video-decode-to-output-p95-ms="9" data-video-canvas-draw-p95-ms="0" />);
    useAppStore.getState().openModal("details");
    render(<ShareDetailsModal />);
    expect(screen.getByText("接收中 · 解码/绘制波动")).toBeVisible();
    expect(screen.queryByText("流畅稳定")).not.toBeInTheDocument();
    expect(screen.getByText("解码丢帧")).toBeVisible();
    expect(screen.getByText("192")).toBeVisible();
    expect(screen.getByText("13")).toBeVisible();
    expect(screen.getByText("9 ms")).toBeVisible();
  });

  it("shows real ICE rates and sender metrics from the FPS-adjacent diagnostic button", () => {
    const snapshot = buildRoomSnapshot({ sharing: true, sharerIsSelf: true, hideLocalMirror: true });
    useAppStore.getState().setSnapshot(snapshot);
    const stats: MediaStatsPayload = {
      roomSessionId: snapshot.imgBaseUrl, shareEpoch: 3, connectionType: "direct", rttMs: 30, lossPct: 0.3,
      width: 3456, height: 2232, fps: 57, bitrateKbps: 6320, qualityState: "stable",
      iceRouteDetails: { protocol: "udp", localCandidateType: "srflx", remoteCandidateType: "srflx", relayProtocol: "unknown", txKbps: 6420, rxKbps: 0, availableOutgoingKbps: 12000 },
      encoderDetails: { encoderImplementation: "video_toolbox", powerEfficientEncoder: true, qualityLimitationReason: "none", sourceWidth: 3456, sourceHeight: 2234, sourceFps: 60, encodedFps: 57, meanEncodeMs: 3.42, senderTargetFps: 60, senderAllocationKbps: 12000, encoderTargetKbps: 9800 },
    };
    useAppStore.getState().setMediaStats(stats);
    render(<><RoomWorkbench /><ShareDetailsModal /></>);
    const button = screen.getByRole("button", { name: "实时网络与编码诊断" });
    expect(button).toHaveTextContent("↑ 6.42 Mbps");
    expect(button).toHaveTextContent("↓ 0 kbps");
    expect(button).toHaveTextContent("丢包 0.3%");
    expect(button).toHaveTextContent("VideoToolbox · 硬编");
    fireEvent.click(button);
    expect(screen.getByRole("dialog", { name: "连接详情与排障" })).toBeVisible();
    expect(screen.getByText("3.42 ms")).toBeVisible();
    expect(screen.getByText("srflx → srflx")).toBeVisible();
    expect(screen.getByText("9.80 Mbps")).toBeVisible();
    act(() => useAppStore.getState().setMediaStats({ ...stats, encoderDetails: { ...stats.encoderDetails!, encoderImplementation: "media_foundation", powerEfficientEncoder: true } }));
    expect(button).toHaveTextContent("Media Foundation · 硬编");
    act(() => useAppStore.getState().setMediaStats({ ...stats, encoderDetails: { ...stats.encoderDetails!, encoderImplementation: "media_foundation", powerEfficientEncoder: false } }));
    expect(button).toHaveTextContent("Media Foundation");
    expect(button).not.toHaveTextContent("Media Foundation · 硬编");
    act(() => useAppStore.getState().setMediaStats({ ...stats, iceRouteDetails: null, encoderDetails: null }));
    expect(screen.queryByText("3.42 ms")).not.toBeInTheDocument();
    expect(screen.queryByText("6.42 Mbps")).not.toBeInTheDocument();
  });

  it("keeps fullscreen network diagnostics available and does not invent remote encoder metrics", () => {
    useAppStore.getState().setSnapshot(buildRoomSnapshot({ sharing: true }));
    useAppStore.getState().setFullscreen(true);
    useAppStore.getState().setFullscreenStatsOpen(true);
    render(<><FullscreenStage /><ShareDetailsModal /></>);
    const button = screen.getByRole("button", { name: "实时网络与编码诊断" });
    expect(button).toHaveTextContent("↑ --");
    expect(button).toHaveTextContent("↓ --");
    fireEvent.click(button);
    expect(screen.queryByRole("region", { name: "实时编码指标" })).not.toBeInTheDocument();
    expect(screen.getByRole("region", { name: "实时网络指标" })).toBeVisible();
  });

  it("routes a solo self-share to local preview, never remote video or fake sending stats", async () => {
    const remote = vi.spyOn(ipcClient, "attachVideoChannel");
    const local = vi.spyOn(ipcClient, "localPreview").mockResolvedValue(null);
    const snap = buildRoomSnapshot({ solo: true, sharing: true, sharerIsSelf: true });
    useAppStore.getState().setSnapshot(snap);
    render(<RoomWorkbench />);
    expect(screen.getByTestId("local-preview")).toBeInTheDocument();
    expect(screen.getByText("本机共享 · 暂无观众")).toBeInTheDocument();
    await waitFor(() => expect(local).toHaveBeenCalledWith(3));
    expect(remote).not.toHaveBeenCalled();
    remote.mockRestore();
    local.mockRestore();
  });

  it("renders RoomWorkbench in solo voice-only state with 1-click copy key & empty chat", () => {
    useAppStore.getState().setSnapshot(buildRoomSnapshot({ solo: true, sharing: false }));
    render(<RoomWorkbench />);

    expect(screen.getByTestId("solo-wait-card")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "一键复制密钥" })).toBeInTheDocument();
    expect(screen.getByTestId("voice-peer-grid")).toBeInTheDocument();
    expect(
      screen.getByText("暂无消息 · 仅支持文字与图片 · 退出房间即清空"),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /共享屏幕/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "退出房间" })).toBeInTheDocument();
  });

  it("renders RoomWorkbench in screen-share state with mirror guard, compact peers, and disabled key reveal", () => {
    useAppStore.getState().setSnapshot(
      buildRoomSnapshot({
        solo: false,
        sharing: true,
        sharerIsSelf: true,
        hideLocalMirror: true,
      }),
    );
    render(<RoomWorkbench />);

    expect(screen.getByTestId("share-stage")).toBeInTheDocument();
    expect(screen.getByTestId("mirror-guard-card")).toBeInTheDocument();
    expect(screen.getByTestId("compact-peer-list")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "切换画面" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "停止共享" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /画面全屏/ })).toBeInTheDocument();

    // Key reveal button must be disabled while sharing
    expect(screen.getByRole("button", { name: "共享期间已隐藏房间密钥" })).toBeDisabled();
  });

  it("fullscreen mirror guard can be deliberately expanded and collapsed, and re-hides on source change", () => {
    const snap = buildRoomSnapshot({ sharing: true, sharerIsSelf: true, hideLocalMirror: true });
    useAppStore.getState().setSnapshot(snap);
    render(<FullscreenStage />);
    expect(screen.queryByTestId("local-preview")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "展开本机预览" }));
    expect(screen.getByTestId("local-preview")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "收起本机预览" }));
    expect(screen.queryByTestId("local-preview")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "展开本机预览" }));
    const changed = structuredClone(snap);
    changed.coord!.share.shareEpoch += 1;
    changed.coord!.share.sourceDisplayId = "display-another";
    act(() => useAppStore.getState().setSnapshot(changed));
    expect(screen.queryByTestId("local-preview")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "展开本机预览" })).toBeInTheDocument();
  });

  it("renders FullscreenStage with mandatory data-theme='dark', HUD, speaker pill, and dark chat drawer", () => {
    useAppStore.getState().setSnapshot(
      buildRoomSnapshot({
        solo: false,
        sharing: true,
        sharerIsSelf: false,
      }),
    );
    useAppStore.getState().setAudioLevels({
      selfRms: 0,
      selfSpeaking: false,
      peerSpeaking: { "peer-friend": true },
    });
    useAppStore.getState().setFullscreen(true);
    useAppStore.getState().setFullscreenChatOpen(true);

    render(<FullscreenStage />);

    const root = screen.getByTestId("fullscreen-stage-root");
    expect(root).toHaveAttribute("data-theme", "dark");
    expect(screen.getByTestId("fullscreen-hud")).toBeInTheDocument();
    expect(screen.getByTestId("fullscreen-speaker-pill")).toHaveTextContent("好友阿明");
    expect(screen.getByTestId("fullscreen-chat-drawer")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /退出全屏/ })).toBeInTheDocument();
  });

  it("uses only authoritative invite_state records and does not synthesize a second invite", async () => {
    let update!: Parameters<typeof ipcClient.onInviteState>[0];
    const listener = vi.spyOn(ipcClient, "onInviteState").mockImplementation(async (cb) => { update = cb; return () => {}; });
    const create = vi.spyOn(ipcClient, "inviteCreate").mockImplementation(async () => {
      update({ entryApprovalEnabled: false, invites: [{code:"ABCDE-12345", createdAtMs:Date.now(), expiresAtMs:Date.now()+60_000, maxUses:1, uses:0, requireApproval:true}] });
    });
    try {
      useAppStore.getState().setSnapshot(buildRoomSnapshot({}));
      render(<RoomWorkbench />);
      fireEvent.click(screen.getByRole("button", { name: "房间工具" }));
      fireEvent.click(screen.getByTestId("topbar-invite-btn"));
      fireEvent.click(screen.getByRole("button", { name: "生成邀请码" }));
      await screen.findByText("生效中的邀请码（1）");
      expect(screen.queryByText(/^INV-/)).not.toBeInTheDocument();
      expect(create).toHaveBeenCalledTimes(1);
    } finally { listener.mockRestore(); create.mockRestore(); }
  });

  it("native viewer can request a handoff from both workbench and fullscreen, but not during pending or reconnect", async () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
    const request = vi.spyOn(ipcClient, "shareSwapRequest").mockResolvedValue(undefined);
    const listener = vi.spyOn(ipcClient, "onInviteState").mockResolvedValue(() => {});
    try {
      const room = buildRoomSnapshot({ sharing: true });
      useAppStore.getState().setSnapshot(room);
      const view = render(<RoomWorkbench />);
      const buttons = screen.getAllByRole("button", { name: "换我共享屏幕" });
      expect(buttons.length).toBe(2);
      expect(buttons[0]).toBeEnabled();
      fireEvent.click(buttons[0]);
      await waitFor(() => expect(request).toHaveBeenCalledWith(3));
      const pending = structuredClone(room);
      pending.coord!.stateEpoch += 1;
      pending.coord!.share.pendingSwap = { swapId: "swap-1", requesterPeerId: "peer-self", approved: false, expiresAtMs: Date.now() + 30000 };
      act(() => useAppStore.getState().setSnapshot(pending));
      for (const button of screen.getAllByRole("button", { name: "换我共享屏幕" })) expect(button).toBeDisabled();
      view.unmount();
      // The fullscreen action and banner are not hidden behind the old native gate.
      const clear = structuredClone(room);
      clear.coord!.stateEpoch += 2;
      act(() => useAppStore.getState().setSnapshot(clear));
      render(<FullscreenStage />);
      fireEvent.click(screen.getByRole("button", { name: "换我共享屏幕" }));
      await waitFor(() => expect(request).toHaveBeenCalledTimes(2));
      act(() => useAppStore.getState().setSnapshot({ ...clear, phase: "reconnecting" }));
      expect(screen.getByRole("button", { name: "换我共享屏幕" })).toBeDisabled();
    } finally {
      Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
      request.mockRestore(); listener.mockRestore();
    }
  });

  it("allows local host to open authorization readiness despite its stale hello capability", () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
    const listener = vi.spyOn(ipcClient, "onInviteState").mockResolvedValue(() => {});
    try {
      const room = buildRoomSnapshot({ sharing: true, sharerIsSelf: true });
      room.coord!.peers[0]!.capabilities.canBeControlledKm = false;
      useAppStore.getState().setSnapshot(room);
      render(<RoomWorkbench />);
      const grant = screen.getByRole("button", { name: "授权控制" });
      expect(grant).toBeEnabled();
      fireEvent.click(grant);
      expect(useAppStore.getState().activeModal).toBe("host_grant");
      const windowShare = structuredClone(room);
      windowShare.coord!.stateEpoch += 1;
      windowShare.coord!.share.sourceKind = "window";
      windowShare.coord!.share.sourceDisplayId = null;
      act(() => useAppStore.getState().setSnapshot(windowShare));
      expect(screen.getByRole("button", { name: "授权控制" })).toBeDisabled();
    } finally {
      Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
      listener.mockRestore();
    }
  });

  it("native approved swap requires current requester consent before starting capture", async () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
    const decide = vi.spyOn(ipcClient, "shareSwapDecide").mockResolvedValue(undefined);
    const commit = vi.spyOn(ipcClient, "shareSwapCommit").mockResolvedValue(undefined);
    const cancel = vi.spyOn(ipcClient, "shareSwapCancel").mockResolvedValue(undefined);
    const check = vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue({ mic: "granted", screen: "granted", accessibility: "denied" });
    const list = vi.spyOn(ipcClient, "shareListSources").mockResolvedValue([{
      id: "display-fixture", name: "合成屏幕", kind: "display", isPrimary: true,
      bounds: { x: 0, y: 0, width: 640, height: 360, coordSpace: "mac_global_pt" },
      scaleFactorPct: 100, thumbDataUrl: null,
    }]);
    // Source picker only lists Mac app audio sources when the current peer supports sharing it.
    const apps = vi.spyOn(ipcClient, "audioListDevices").mockResolvedValue({ inputs: [], outputs: [], macApps: [], permState: "granted" });
    try {
      const host = buildRoomSnapshot({ sharing: true, sharerIsSelf: true });
      host.coord!.share.pendingSwap = { swapId: "swap-host", requesterPeerId: "peer-friend", approved: false, expiresAtMs: Date.now() + 30000 };
      useAppStore.getState().setSnapshot(host);
      const banner = render(<ShareSwapBanner />);
      fireEvent.click(screen.getByRole("button", { name: "同意换他共享" }));
      await waitFor(() => expect(decide).toHaveBeenCalledWith("swap-host", "approve"));
      banner.unmount();

      const requester = buildRoomSnapshot({ sharing: true });
      requester.coord!.share.pendingSwap = { swapId: "swap-self", requesterPeerId: "peer-self", approved: true, expiresAtMs: Date.now() + 30000 };
      requester.coord!.stateEpoch += 1;
      act(() => useAppStore.getState().setSnapshot(requester));
      render(<><ShareSwapBanner /><SourcePickerModal /></>);
      fireEvent.click(screen.getByRole("button", { name: "选择共享画面" }));
      expect(await screen.findByText("合成屏幕")).toBeInTheDocument();
      const expired = structuredClone(requester);
      expired.coord!.stateEpoch += 1;
      expired.coord!.share.pendingSwap!.expiresAtMs = Date.now() - 1;
      act(() => useAppStore.getState().setSnapshot(expired));
      expect(screen.getByRole("button", { name: "开始共享" })).toBeDisabled();
      fireEvent.click(screen.getByRole("button", { name: "开始共享" }));
      expect(commit).not.toHaveBeenCalled();

      const valid = structuredClone(requester);
      valid.coord!.stateEpoch += 2;
      act(() => useAppStore.getState().setSnapshot(valid));
      await waitFor(() => expect(screen.getByRole("button", { name: "开始共享" })).toBeEnabled());
      fireEvent.click(screen.getByRole("button", { name: "开始共享" }));
      await waitFor(() => expect(commit).toHaveBeenCalledWith(expect.objectContaining({
        swapId: "swap-self", sourceId: "display-fixture", sourceKind: "display"
      })));
      expect(cancel).not.toHaveBeenCalled();
    } finally {
      Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
      decide.mockRestore(); commit.mockRestore(); cancel.mockRestore();
      check.mockRestore(); list.mockRestore(); apps.mockRestore();
    }
  });

  it("native room tools use server-derived dual consent and actual ping request state, never fake stats", async () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
    let update!: () => void;
    const nativeStatus: NativeV3Status = {peers: {"peer-friend": { localEnabled:false, remoteEnabled:false }}, inbound:[], outbound:[], ping:{state:{state:"idle"}, incoming:null, stats:{sampleCount:0,currentRttMs:0,minRttMs:0,avgRttMs:0,p95RttMs:0,jitterMs:0,lossPct:0}}};
    const sub = vi.spyOn(ipcClient, "onV3Changed").mockImplementation(async(cb) => { update=cb; return () => {}; });
    const getStatus = vi.spyOn(ipcClient,"toolsV3Status").mockImplementation(async() => structuredClone(nativeStatus));
    const setConsent = vi.spyOn(ipcClient,"toolsSetFileTransferEnabled").mockResolvedValue(true);
    const request = vi.spyOn(ipcClient,"toolsPingRequest").mockResolvedValue(undefined);
    try {
      useAppStore.getState().setSnapshot(buildRoomSnapshot({}));
      useAppStore.getState().openModal("file_transfer");
      render(<NativeRoomTools />);
      const toggle = await screen.findByTestId("file-optin-toggle");
      fireEvent.click(toggle);
      await waitFor(() => expect(setConsent).toHaveBeenCalledWith("peer-friend",true));
      expect(toggle).toHaveAttribute("aria-checked","false");
      expect(screen.getByTestId("file-pick-button")).toBeDisabled();
      nativeStatus.peers["peer-friend"] = {localEnabled:true, remoteEnabled:false};
      act(() => update());
      await waitFor(() => expect(toggle).toHaveAttribute("aria-checked","true"));
      expect(screen.getByTestId("file-pick-button")).toBeDisabled();
      nativeStatus.peers["peer-friend"].remoteEnabled = true;
      act(() => update());
      await waitFor(() => expect(screen.getByTestId("file-pick-button")).not.toBeDisabled());
      act(() => useAppStore.getState().openModal("ping_probe"));
      fireEvent.click(screen.getByRole("button",{name:"发起延迟探测"}));
      await waitFor(() => expect(request).toHaveBeenCalledWith("peer-friend"));
      expect(screen.queryByTestId("ping-probe-overlay")).not.toBeInTheDocument();
      nativeStatus.ping.state={state:"requested",targetPeerId:"peer-friend",requestedAtMs:Date.now()};
      act(() => update());
      await screen.findByTestId("ping-probe-requested-banner");
      nativeStatus.ping.state={state:"active",peerId:"peer-friend",sessionId:1,startedAtMs:Date.now()};
      act(() => update());
      const overlay = await screen.findByTestId("ping-probe-overlay");
      expect(overlay).not.toHaveTextContent("0.0 ms");
      nativeStatus.ping.stats={sampleCount:3,currentRttMs:21,minRttMs:13,avgRttMs:16,p95RttMs:21,jitterMs:4,lossPct:0};
      act(() => update());
      await waitFor(() => expect(overlay).toHaveTextContent("21.0 ms"));
    } finally {
      Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
      sub.mockRestore(); getStatus.mockRestore(); setConsent.mockRestore(); request.mockRestore();
    }
  });

  it("exposes unfinished V3 entries as unavailable and never creates fake crash summaries", async () => {
    useAppStore.getState().setSnapshot(buildRoomSnapshot({ solo: false, sharing: false }));
    render(<RoomWorkbench />);

    // 1. Invite modal
    fireEvent.click(screen.getByRole("button", { name: "房间工具" }));
    fireEvent.click(screen.getByTestId("topbar-invite-btn"));
    expect(screen.getByTestId("invite-code-modal")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "关闭邀请弹窗" }));

    fireEvent.click(screen.getByRole("button", { name: "房间工具" }));
    expect(screen.getByTestId("topbar-gamepad-btn")).toBeDisabled();
    expect(screen.getByTestId("topbar-file-transfer-btn")).toBeDisabled();
    expect(screen.getByTestId("topbar-ping-probe-btn")).toBeDisabled();
    expect(screen.queryByTestId("ping-probe-overlay")).not.toBeInTheDocument();

    fireEvent.click(screen.getByTestId("topbar-crash-reports-btn"));
    await waitFor(() => expect(useAppStore.getState().toast?.message).toContain("暂无未处理"));
    expect(screen.queryByTestId("crash-consent-modal")).not.toBeInTheDocument();
  });
});
