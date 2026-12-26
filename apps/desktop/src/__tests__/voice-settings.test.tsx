import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AudioDeviceModal } from "../components/modals/AudioDeviceModal";
import { ShareDetailsModal } from "../components/modals/ShareDetailsModal";
import { ipcClient } from "../ipc/client";
import { LobbyView } from "../views/LobbyView";
import { DEFAULT_LOCAL_SETTINGS, INITIAL_UI_SNAPSHOT } from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

function openAudio(muted = true) {
  const snapshot = structuredClone(INITIAL_UI_SNAPSHOT);
  snapshot.phase = "active";
  snapshot.imgBaseUrl = "test-room-a";
  snapshot.localVoice.muted = muted;
  useAppStore.getState().setSnapshot(snapshot);
  useAppStore.getState().openModal("audio");
}

const emptyTest = { running: false, rms: 0, peak: 0, samples: 0 };

describe("voice preferences and local microphone test", () => {
  beforeEach(() => useAppStore.getState().resetForTests());
  afterEach(() => { cleanup(); vi.restoreAllMocks(); });

  it("offers a microphone test before joining, only after explicit user action", async () => {
    const start = vi.spyOn(ipcClient, "audioMicTestStart").mockResolvedValue({...emptyTest, running:true});
    const stop = vi.spyOn(ipcClient, "audioMicTestStop").mockResolvedValue(emptyTest);
    render(<><LobbyView /><AudioDeviceModal /></>);
    fireEvent.click(screen.getByRole("button", {name:"音频设备与麦克风自测"}));
    expect(start).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "复制语音诊断 JSON" })).toBeVisible();
    fireEvent.click(screen.getByRole("button", {name:"开始本地自测"}));
    await screen.findByRole("button", {name:"停止本地自测"});
    expect(start).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", {name:"关闭弹窗"}));
    await waitFor(() => expect(stop).toHaveBeenCalledTimes(1));
    expect(useAppStore.getState().snapshot.phase).toBe("lobby");
  });

  it("persists only microphone preferences and retains the current share preset", async () => {
    openAudio();
    useAppStore.getState().setSelectedPreset("ultra_4k60");
    const update = vi.spyOn(ipcClient, "settingsUpdate").mockImplementation(async (patch) => ({
      ...useAppStore.getState().settings,
      audio: { ...useAppStore.getState().settings.audio, ...patch.audio },
    }));
    render(<AudioDeviceModal />);
    expect(screen.getByRole("checkbox", { name: "背景降噪（NS）" })).toBeChecked();
    const gain = screen.getByLabelText("手动麦克风增益（自动增益关闭时使用）");
    expect(gain).toBeDisabled();
    fireEvent.click(screen.getByRole("checkbox", { name: "自动增益（AGC）" }));
    await waitFor(() => expect(gain).not.toBeDisabled());
    expect(update).toHaveBeenLastCalledWith({ audio: { voiceProcessing: {
      echoCancellation: true, noiseSuppression: true, automaticGain: false, inputGainPercent: 100,
    } } });
    fireEvent.change(gain, { target: { value: "150" } });
    await waitFor(() => expect(useAppStore.getState().settings.audio.voiceProcessing.inputGainPercent).toBe(150));
    expect(useAppStore.getState().selectedPreset).toBe("ultra_4k60");
    expect(useAppStore.getState().settings.audio.defaultSharePreset).toBe(DEFAULT_LOCAL_SETTINGS.audio.defaultSharePreset);
  });

  it("does not claim requested processing is active before real telemetry and hides old telemetry on mute", async () => {
    openAudio(false);
    render(<AudioDeviceModal />);
    await waitFor(() => expect(screen.queryByText("正在获取音频设备…")).not.toBeInTheDocument());
    expect(screen.getAllByText("等待实际状态")).toHaveLength(3);
    expect(screen.getByText("AEC 估计回声衰减（ERLE）").parentElement).toHaveTextContent("--");
    act(() => useAppStore.getState().setAudioLevels({
      roomSessionId: "test-room-a", selfRms: .05, selfSpeaking: true, peerSpeaking: {},
      voiceProcessing: { aecActive: true, nsActive: false, agcActive: true, rawRms: 0.1, processedRms: 0.05, processingMs: 1.24, degraded: true, captureDropped: 8, captureQueueFull: 2, captureStale: 3, captureInvalidPcm: 1, captureNativeSendFailed: 2, referenceDropped: 7, processorResets: 1, referenceGapMs: 20, estimatedErleDb: 27.83, estimatedEchoDelayMs: 36, estimatedErlDb: 10.83, playout: { mixerUnderrunEvents: 2, skippedClockTicks: 1, mixerOverflowSamples: 480, mixerClockDiscardedSamples: 960, deviceUnderrunSamples: 240, deviceOverflowSamples: 480, nativeReferenceDrops: 3 } },
    }));
    expect(screen.getAllByText("运行中")).toHaveLength(2);
    expect(screen.getByText("未运行（已请求开启）")).toBeInTheDocument();
    expect(screen.getByText("-20.0 dBFS")).toBeInTheDocument();
    expect(screen.getByText("-26.0 dBFS")).toBeInTheDocument();
    expect(screen.getByText("1.24 ms")).toBeInTheDocument();
    expect(screen.getByText("采集队列满 / 过期").parentElement).toHaveTextContent("2 / 3");
    expect(screen.getByText("无效 PCM / 发送失败").parentElement).toHaveTextContent("1 / 2");
    expect(screen.getByText("回声参考丢帧 / DSP 重置").parentElement).toHaveTextContent("7 / 1");
    expect(screen.getByText("最近回声参考间隔").parentElement).toHaveTextContent("20 ms");
    expect(screen.getByText("AEC 估计回声衰减（ERLE）").parentElement).toHaveTextContent("27.8 dB");
    expect(screen.getByText("AEC 估计延迟").parentElement).toHaveTextContent("36 ms");
    expect(screen.getByText("AEC 估计回声耦合损耗（ERL）").parentElement).toHaveTextContent("10.8 dB");
    expect(screen.getByText("设备补静音 / 丢弃（samples）").parentElement).toHaveTextContent("240 / 480");
    expect(screen.getByText("混音溢出 / 时钟丢弃（samples）").parentElement).toHaveTextContent("480 / 960");
    const snapshot = structuredClone(useAppStore.getState().snapshot);
    snapshot.localVoice.muted = true;
    act(() => useAppStore.getState().setSnapshot(snapshot));
    expect(screen.queryByText("运行中")).not.toBeInTheDocument();
    expect(screen.queryByText("1.24 ms")).not.toBeInTheDocument();
    expect(screen.queryByText("27.8 dB")).not.toBeInTheDocument();
  });

  it("exports only fresh, allowlisted voice diagnostic JSON and hides stale or muted processing", async () => {
    openAudio(false);
    const writeText = vi.fn().mockResolvedValue(undefined);
    const clipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    try {
      render(<AudioDeviceModal />);
      const voiceProcessing = {
        aecActive: true, renderReference: true, estimatedErleDb: 31, estimatedEchoDelayMs: 42, estimatedErlDb: 11,
        rawRms: Number.NaN, unexpectedDeviceId: "private-device-id", captureFrameAgeMs: 8,
        nativeCapture: { callbackCount: 20, inputSampleFrames: 9600, droppedSampleFrames: 0,
          maxCallbackSampleFrames: 480, sampleRate: 48000, unexpectedIdentifier: "private-capture-id" },
        playout: { mixerUnderrunEvents: 2, skippedClockTicks: 1, mixerOverflowSamples: 480,
          mixerClockDiscardedSamples: 960, deviceUnderrunSamples: 240, deviceOverflowSamples: 480,
          nativeReferenceDrops: 3, unexpectedIdentifier: "private-playout-id" },
      };
      act(() => useAppStore.getState().setAudioLevels({
        roomSessionId: "test-room-a", selfRms: .05, selfSpeaking: true, peerSpeaking: { "private-peer-name": true },
        voiceProcessing,
      }));
      fireEvent.click(screen.getByRole("button", { name: "复制语音诊断 JSON" }));
      await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
      const exported = JSON.parse(writeText.mock.calls[0][0]);
      expect(exported.captureStatus).toBe("fresh");
      expect(exported.voiceProcessing.estimatedErleDb).toBe(31);
      expect(exported.voiceProcessing.estimatedEchoDelayMs).toBe(42);
      expect(writeText.mock.calls[0][0]).not.toContain("private-peer-name");
      expect(writeText.mock.calls[0][0]).not.toContain("test-room-a");
      expect(writeText.mock.calls[0][0]).not.toContain("private-device-id");
      expect(writeText.mock.calls[0][0]).not.toContain("private-playout-id");
      expect(writeText.mock.calls[0][0]).not.toContain("private-capture-id");
      expect(exported.voiceProcessing.captureFrameAgeMs).toBe(8);
      expect(exported.voiceProcessing.nativeCapture).toEqual({ callbackCount: 20, inputSampleFrames: 9600,
        droppedSampleFrames: 0, maxCallbackSampleFrames: 480, sampleRate: 48000 });
      expect(exported.voiceProcessing.rawRms).toBeNull();
      expect(exported.voiceProcessing.playout.nativeReferenceDrops).toBe(3);
      // Click exports a current snapshot, not data retained by a stale render.
      const mockNow = vi.spyOn(Date, "now").mockReturnValue((useAppStore.getState().audioLevelsReceivedAt ?? 0) + 2001);
      fireEvent.click(screen.getByRole("button", { name: "复制语音诊断 JSON" }));
      mockNow.mockRestore();
      await waitFor(() => expect(writeText).toHaveBeenCalledTimes(2));
      const stale = JSON.parse(writeText.mock.calls[1][0]);
      expect(stale.captureStatus).toBe("unavailable");
      expect(stale.voiceProcessing).toBeNull();
      expect(stale.captureAgeMs).toBeNull();
      const snapshot = structuredClone(useAppStore.getState().snapshot);
      snapshot.localVoice.muted = true;
      act(() => useAppStore.getState().setSnapshot(snapshot));
      fireEvent.click(screen.getByRole("button", { name: "查看 JSON" }));
      const preview = JSON.parse((screen.getByRole("textbox", { name: "语音诊断 JSON" }) as HTMLTextAreaElement).value);
      expect(preview.captureStatus).toBe("muted");
      expect(preview.voiceProcessing).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: "收起 JSON" }));
      expect(screen.queryByRole("textbox", { name: "语音诊断 JSON" })).not.toBeInTheDocument();
      writeText.mockRejectedValueOnce(new Error("unavailable"));
      fireEvent.click(screen.getByRole("button", { name: "复制语音诊断 JSON" }));
      const fallback = await screen.findByRole("textbox", { name: "语音诊断 JSON" }) as HTMLTextAreaElement;
      expect(JSON.parse(fallback.value).captureStatus).toBe("muted");
      expect(fallback).toHaveAttribute("readonly");
      // Late results from a closed/reopened modal must not show an old snapshot.
      fireEvent.click(screen.getByRole("button", { name: "收起 JSON" }));
      let rejectClipboard!: (reason: Error) => void;
      writeText.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectClipboard = reject; }));
      fireEvent.click(screen.getByRole("button", { name: "复制语音诊断 JSON" }));
      fireEvent.click(screen.getByRole("button", { name: "关闭弹窗" }));
      act(() => useAppStore.getState().openModal("audio"));
      await act(async () => rejectClipboard(new Error("late clipboard rejection")));
      expect(screen.queryByRole("textbox", { name: "语音诊断 JSON" })).not.toBeInTheDocument();
    } finally {
      if (clipboard) Object.defineProperty(navigator, "clipboard", clipboard);
      else Reflect.deleteProperty(navigator, "clipboard");
    }
  });

  it("expires microphone processing telemetry when the capture path stops emitting", async () => {
    openAudio(false);
    render(<AudioDeviceModal />);
    await waitFor(() => expect(screen.queryByText("正在获取音频设备…")).not.toBeInTheDocument());
    vi.useFakeTimers();
    try {
      act(() => useAppStore.getState().setAudioLevels({
        roomSessionId: "test-room-a", selfRms: .05, selfSpeaking: true, peerSpeaking: {},
        voiceProcessing: { aecActive: true, nsActive: true, agcActive: true, rawRms: 0.1, processedRms: 0.05, processingMs: 1.24 },
      }));
      expect(screen.getAllByText("运行中")).toHaveLength(3);
      act(() => { vi.advanceTimersByTime(2001); });
      expect(screen.getAllByText("等待实际状态")).toHaveLength(3);
      expect(screen.queryByText("1.24 ms")).not.toBeInTheDocument();
    } finally { vi.useRealTimers(); }
  });

  it("starts only after clicking, polls actual meter and stops on close", async () => {
    openAudio();
    const start = vi.spyOn(ipcClient, "audioMicTestStart").mockResolvedValue({ ...emptyTest, running: true });
    const poll = vi.spyOn(ipcClient, "audioMicTestStatus").mockResolvedValue({ running: true, rms: .1, peak: .2, samples: 480 });
    const stop = vi.spyOn(ipcClient, "audioMicTestStop").mockResolvedValue(emptyTest);
    const mute = vi.spyOn(ipcClient, "audioSetMuted");
    render(<AudioDeviceModal />);
    expect(start).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "开始本地自测" }));
    await screen.findByRole("button", { name: "停止本地自测" });
    expect(start).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(poll).toHaveBeenCalled());
    await screen.findByText(/正在本地拾音 · -20.0 dBFS/);
    expect(mute).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "关闭弹窗" }));
    await waitFor(() => expect(stop).toHaveBeenCalledTimes(1));
    expect(useAppStore.getState().snapshot.localVoice.muted).toBe(true);
  });

  it("cancels a delayed device open after modal close without leaving the microphone test running", async () => {
    openAudio();
    let complete!: (status: typeof emptyTest) => void;
    const start = vi.spyOn(ipcClient, "audioMicTestStart").mockImplementation(() => new Promise((resolve) => { complete = resolve; }));
    const stop = vi.spyOn(ipcClient, "audioMicTestStop").mockResolvedValue(emptyTest);
    render(<AudioDeviceModal />);
    fireEvent.click(screen.getByRole("button", { name: "开始本地自测" }));
    expect(start).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "关闭弹窗" }));
    await waitFor(() => expect(stop).toHaveBeenCalledTimes(1));
    await act(async () => { complete({ ...emptyTest, running: true }); });
    await waitFor(() => expect(stop).toHaveBeenCalledTimes(2));
  });

  it("only plays the local speaker test after explicit action and blocks it while the mic is open", async () => {
    openAudio();
    const speaker = vi.spyOn(ipcClient, "audioSpeakerTest").mockResolvedValue();
    render(<AudioDeviceModal />);
    const button = screen.getByRole("button", { name: "测试扬声器 / 耳机" });
    expect(speaker).not.toHaveBeenCalled();
    await waitFor(() => expect(button).not.toBeDisabled());
    fireEvent.click(button);
    await waitFor(() => expect(speaker).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(button).not.toBeDisabled());
    const snapshot = structuredClone(useAppStore.getState().snapshot);
    snapshot.localVoice.muted = false;
    act(() => useAppStore.getState().setSnapshot(snapshot));
    expect(button).toBeDisabled();
    fireEvent.click(button);
    expect(speaker).toHaveBeenCalledTimes(1);
  });

  it("displays and exports separate voice RTP statistics without private identifiers", async () => {
    const snapshot = structuredClone(INITIAL_UI_SNAPSHOT);
    snapshot.phase = "active";
    snapshot.imgBaseUrl = "test-room-a";
    // Minimal fixture with a second member so details do not hide stats for solo rooms.
    snapshot.coord = {
      protoVersion: 1, stateEpoch: 1, coordinatorPeerId: "a", peers: ["a", "b"].map((peerId) => ({ peerId, avatarSlot: 0, nickname: peerId, platform: "macos", capabilities: { canShareAudio: true, canBeControlledKm: true, canBeControlledGamepad: false, canDecodeHevc: true, appVersion: "1" }, voiceMuted: true, joinedAtMs: 1 })),
      share: { status: "idle", shareEpoch: 0, sharerPeerId: null, presetId: "office_1080p30", sourceKind: null, sourceDisplayId: null, displayWidth: 0, displayHeight: 0, hasAudio: false, pendingSwap: null },
      control: { status: "none", controlEpoch: 0, hostPeerId: null, controllerPeerId: null, grantedScope: 0, gamepadSlots: [], pendingRequest: null },
    };
    useAppStore.getState().setSnapshot(snapshot);
    const voiceTransport = { txKbps: 47, txRttMs: 47.333, rxJitterMs: 0, rxJitterBufferMs: 135.3488372093, txLossPct: 1.5, rxLossPct: 0, rxConcealedSamples: 6601, txCodec: "opus" as const, txOpusFecSignaled: true, rxOpusFecSignaled: false, txOpusDtxSignaled: false, rxOpusDtxSignaled: null, privateTransportId: "do-not-export-this-id" };
    useAppStore.getState().setMediaStats({ roomSessionId: "test-room-a", connectionType: "direct", rttMs: 30, lossPct: 0, width: 0, height: 0, fps: 0, bitrateKbps: 0, qualityState: "stable", voiceTransport });
    useAppStore.getState().openModal("details");
    render(<><ShareDetailsModal /><AudioDeviceModal /></>);
    const voice = within(screen.getByRole("region", { name: "实时语音传输指标" }));
    expect(voice.getByText("47 kbps")).toBeInTheDocument();
    expect(voice.getByText("0 ms")).toBeInTheDocument();
    expect(voice.getByText("1.5%")).toBeInTheDocument();
    expect(voice.getByText("0.0%")).toBeInTheDocument();
    expect(voice.getByText("47.33 ms")).toBeInTheDocument();
    expect(voice.getByText("135.35 ms")).toBeInTheDocument();
    expect(voice.getByText("6601 samples")).toBeInTheDocument();
    expect(voice.getByText("发送语音丢包（对端 RTCP）")).toBeInTheDocument();
    expect(voice.getByText("接收语音丢包（区间采样）")).toBeInTheDocument();
    expect(voice.getByText("Opus FEC（发送 / 接收协商）").parentElement).toHaveTextContent("开 / 关");
    expect(voice.getByText("Opus DTX（发送 / 接收协商）").parentElement).toHaveTextContent("关 / --");
    expect(voice.getByText(/时间窗口可能不同/)).toBeInTheDocument();
    expect(voice.getAllByText("--").length).toBeGreaterThan(0);
    act(() => useAppStore.getState().openModal("audio"));
    fireEvent.click(await screen.findByRole("button", { name: "查看 JSON" }));
    const exported = (screen.getByRole("textbox", { name: "语音诊断 JSON" }) as HTMLTextAreaElement).value;
    const diagnostics = JSON.parse(exported);
    expect(diagnostics.lastSampledVoiceTransport).toMatchObject({ txKbps: 47, txCodec: "opus", rxLossPct: 0, rxOpusDtxSignaled: null });
    expect(exported).not.toContain("do-not-export-this-id");
    expect(exported).not.toContain("test-room-a");
    expect(diagnostics.voiceProcessing).toBeNull();
  });
});
