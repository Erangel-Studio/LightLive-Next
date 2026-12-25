import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { INITIAL_UI_SNAPSHOT, type AppUiSnapshot, type PeerSummary } from "../ipc/types";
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

  it("exposes V3 extension entries in RoomWorkbench topbar and toggles panels cleanly", async () => {
    useAppStore.getState().setSnapshot(buildRoomSnapshot({ solo: false, sharing: false }));
    render(<RoomWorkbench />);

    // 1. Invite modal
    fireEvent.click(screen.getByTestId("topbar-invite-btn"));
    expect(screen.getByTestId("invite-code-modal")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "关闭邀请弹窗" }));

    // 2. Gamepad panel modal
    fireEvent.click(screen.getByTestId("topbar-gamepad-btn"));
    expect(screen.getByTestId("gamepad-panel")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "关闭虚拟手柄面板" }));

    // 3. File transfer modal
    fireEvent.click(screen.getByTestId("topbar-file-transfer-btn"));
    expect(screen.getByTestId("file-transfer-panel")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "关闭小文件互传面板" }));

    // 4. Ping probe floating overlay + F8 disconnect
    fireEvent.click(screen.getByTestId("topbar-ping-probe-btn"));
    expect(screen.getByTestId("ping-probe-overlay")).toBeInTheDocument();
    fireEvent.keyDown(window, { key: "F8" });
    expect(screen.queryByTestId("ping-probe-overlay")).not.toBeInTheDocument();

    // 5. Crash summary consent modal (safe default focus on 不上传)
    fireEvent.click(screen.getByTestId("topbar-crash-reports-btn"));
    expect(await screen.findByTestId("crash-consent-modal")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "不上传" })).toHaveFocus();
  });
});
