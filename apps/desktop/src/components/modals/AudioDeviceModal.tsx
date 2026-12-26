import * as Dialog from "@radix-ui/react-dialog";
import { Copy, SlidersHorizontal, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { ipcClient, isTauriRuntime } from "../../ipc/client";
import { extractErrorMessage, type AudioDeviceList, type MicTestStatus, type VoiceProcessingSettings } from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";

const AUDIO_TELEMETRY_MAX_AGE_MS = 2000;

function formatDbfs(rms: number | undefined): string {
  if (rms == null || !Number.isFinite(rms) || rms < 0 || rms > 1) return "--";
  if (rms === 0) return "−∞ dBFS";
  return `${(20 * Math.log10(rms)).toFixed(1)} dBFS`;
}

function processingStatus(requested: boolean, active: boolean | undefined, muted: boolean): string {
  if (muted) return requested ? "已设定 · 闭麦中" : "已关闭";
  if (active == null) return requested ? "等待实际状态" : "已设为关闭 · 待确认";
  if (active) return requested ? "运行中" : "运行中 · 已请求关闭";
  return requested ? "未运行（已请求开启）" : "已关闭";
}

// Only known scalar fields are exported. Never serialize the room snapshot,
// peerSpeaking map, device identifiers, or arbitrary future telemetry keys.
const DSP_DIAGNOSTIC_FIELDS = [
  "aecActive", "nsActive", "agcActive", "rawRms", "processedRms",
  "processingMs", "clippedSamples", "renderReference", "delayKnown",
  "captureDropped", "captureQueueFull", "captureStale", "captureInvalidPcm",
  "captureNativeSendFailed", "referenceDropped", "referenceGapMs",
  "processorResets", "estimatedErleDb", "estimatedEchoDelayMs",
  "estimatedErlDb", "captureFrameAgeMs", "degraded",
] as const;
const NATIVE_CAPTURE_DIAGNOSTIC_FIELDS = [
  "callbackCount", "inputSampleFrames", "droppedSampleFrames",
  "maxCallbackSampleFrames", "sampleRate",
] as const;
const PLAYOUT_DIAGNOSTIC_FIELDS = [
  "mixerUnderrunEvents", "mixerOverflowSamples", "mixerClockDiscardedSamples",
  "skippedClockTicks", "deviceUnderrunSamples", "deviceOverflowSamples",
  "nativeReferenceDrops",
] as const;
const TRANSPORT_DIAGNOSTIC_FIELDS = [
  "txKbps", "rxKbps", "txLossPct", "rxLossPct", "rxJitterMs", "rxJitterBufferMs",
  "rxConcealedSamples", "txCodec", "rxCodec", "txRttMs", "txOpusFecSignaled",
  "rxOpusFecSignaled", "txOpusDtxSignaled", "rxOpusDtxSignaled",
] as const;

function diagnosticScalars<T extends object, K extends keyof T>(source: T, keys: readonly K[]) {
  return Object.fromEntries(keys.map((key) => {
    const value = source[key];
    return [key, typeof value === "boolean" || (typeof value === "number" && Number.isFinite(value))
      || value === "opus" || value === "other" ? value : null];
  }));
}

function voiceDiagnosticJson(): string {
  const state = useAppStore.getState();
  const now = Date.now();
  const age = state.audioLevelsReceivedAt == null ? null : now - state.audioLevelsReceivedAt;
  const active = state.snapshot.phase === "active";
  const muted = state.snapshot.localVoice.muted;
  const fresh = active && !muted && age != null && age >= 0 && age < AUDIO_TELEMETRY_MAX_AGE_MS;
  const dsp = fresh ? state.audioLevels.voiceProcessing : undefined;
  const requested = state.settings.audio.voiceProcessing;
  const transport = active && (state.snapshot.coord?.peers.length ?? 0) > 1
    ? state.mediaStats?.voiceTransport : undefined;
  return JSON.stringify({
    schemaVersion: 1,
    appVersion: state.appVersion,
    platform: state.platform,
    osVersion: state.osVersion,
    generatedAtUtc: new Date(now).toISOString(),
    inRoom: active,
    muted,
    shareActive: active && state.snapshot.coord?.share.status === "active",
    requested: {
      echoCancellation: requested.echoCancellation,
      noiseSuppression: requested.noiseSuppression,
      automaticGain: requested.automaticGain,
      inputGainPercent: requested.inputGainPercent,
    },
    captureStatus: muted ? "muted" : !active ? "notInRoom" : dsp ? "fresh" : "unavailable",
    captureAgeMs: fresh ? age : null,
    voiceProcessing: dsp ? {
      ...diagnosticScalars(dsp, DSP_DIAGNOSTIC_FIELDS),
      nativeCapture: dsp.nativeCapture ? diagnosticScalars(dsp.nativeCapture, NATIVE_CAPTURE_DIAGNOSTIC_FIELDS) : null,
      playout: dsp.playout ? diagnosticScalars(dsp.playout, PLAYOUT_DIAGNOSTIC_FIELDS) : null,
    } : null,
    // This is the latest sampled RTP report, separate from the capture clock.
    lastSampledVoiceTransport: transport ? diagnosticScalars(transport, TRANSPORT_DIAGNOSTIC_FIELDS) : null,
  }, null, 2);
}

export function AudioDeviceModal() {
  const open = useAppStore((s) => s.activeModal === "audio");
  const closeModal = useAppStore((s) => s.closeModal);
  const platform = useAppStore((s) => s.platform);
  const settings = useAppStore((s) => s.settings);
  const localVoice = useAppStore((s) => s.snapshot.localVoice);
  const phase = useAppStore((s) => s.snapshot.phase);
  const sharing = useAppStore((s) => s.snapshot.coord?.share.status === "active");
  const roomSession = useAppStore((s) => s.snapshot.imgBaseUrl);
  const selfPeerId = useAppStore((s) => s.snapshot.selfPeerId);
  const setSettings = useAppStore((s) => s.setSettings);
  const audioLevels = useAppStore((s) => s.audioLevels);
  const audioLevelsReceivedAt = useAppStore((s) => s.audioLevelsReceivedAt);
  const showToast = useAppStore((s) => s.showToast);

  const [devices, setDevices] = useState<AudioDeviceList | null>(null);
  const [deviceError, setDeviceError] = useState<string | null>(null);
  const [deviceBusy, setDeviceBusy] = useState(false);
  const deviceLock = useRef(false);
  const [selectedInput, setSelectedInput] = useState<string>(
    settings.audio.preferredInputId ?? "",
  );
  const [selectedOutput, setSelectedOutput] = useState<string>(
    settings.audio.preferredOutputId ?? "",
  );
  const [selectedMacApp, setSelectedMacApp] = useState<string>("");
  const [processingBusy, setProcessingBusy] = useState(false);
  const processingLock = useRef(false);
  const [micTest, setMicTest] = useState<MicTestStatus | null>(null);
  const [micTestBusy, setMicTestBusy] = useState(false);
  const micTestLock = useRef(false);
  const micTestWanted = useRef(false);
  const micTestGeneration = useRef(0);
  const micTestAllowed = open && (phase === "active" || phase === "lobby") && localVoice.muted;
  const [speakerTestBusy, setSpeakerTestBusy] = useState(false);
  const speakerTestLock = useRef(false);
  const speakerTestAllowed = micTestAllowed && !sharing;
  const voiceProcessing = settings.audio.voiceProcessing;
  const [expiredTelemetryAt, setExpiredTelemetryAt] = useState<number | null>(null);
  const [diagnosticPreview, setDiagnosticPreview] = useState<string | null>(null);
  const diagnosticGeneration = useRef(0);
  useEffect(() => {
    setDiagnosticPreview(null);
    // Invalidate async clipboard fallbacks when this room or mic context ends.
    return () => { ++diagnosticGeneration.current; };
  }, [open, roomSession, selfPeerId, phase, localVoice.muted]);
  const copyVoiceDiagnostic = async () => {
    const generation = ++diagnosticGeneration.current;
    const json = voiceDiagnosticJson();
    const stillCurrent = () => generation === diagnosticGeneration.current
      && useAppStore.getState().activeModal === "audio";
    try {
      if (!navigator.clipboard) throw new Error("Clipboard unavailable");
      await navigator.clipboard.writeText(json);
      if (stillCurrent()) showToast("语音诊断 JSON 已复制到剪贴板", "success");
    } catch {
      if (!stillCurrent()) return;
      setDiagnosticPreview(json);
      showToast("无法自动复制，请从下方手动复制诊断 JSON", "warn");
    }
  };
  const telemetryFresh = audioLevelsReceivedAt != null && expiredTelemetryAt !== audioLevelsReceivedAt
    && Date.now() - audioLevelsReceivedAt < AUDIO_TELEMETRY_MAX_AGE_MS;
  const voiceDiagnostics = localVoice.muted || phase !== "active" || !telemetryFresh ? undefined : audioLevels.voiceProcessing;

  useEffect(() => {
    if (!open || audioLevelsReceivedAt == null) return;
    const remaining = AUDIO_TELEMETRY_MAX_AGE_MS - (Date.now() - audioLevelsReceivedAt);
    if (remaining <= 0) return;
    const timer = setTimeout(() => setExpiredTelemetryAt(audioLevelsReceivedAt), remaining);
    return () => clearTimeout(timer);
  }, [open, audioLevelsReceivedAt]);

  const stopMicTest = useCallback(async () => {
    setMicTest(null);
    if (!micTestWanted.current) return;
    micTestWanted.current = false;
    ++micTestGeneration.current;
    // Cancel a pending native permission/start immediately; the backend fences
    // the request and a late success is additionally stopped by startMicTest.
    if (micTestLock.current) {
      try { await ipcClient.audioMicTestStop(); }
      catch (err) { showToast(extractErrorMessage(err), "warn"); }
      return;
    }
    micTestLock.current = true;
    setMicTestBusy(true);
    try {
      await ipcClient.audioMicTestStop();
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      micTestLock.current = false;
      setMicTestBusy(false);
    }
  }, [showToast]);

  useEffect(() => {
    if (!micTestAllowed) void stopMicTest();
    return () => { void stopMicTest(); };
  }, [micTestAllowed, roomSession, stopMicTest]);

  useEffect(() => {
    if (!micTestAllowed || !micTest?.running) return;
    let disposed = false;
    let nextPoll: ReturnType<typeof setTimeout>;
    const generation = micTestGeneration.current;
    const poll = async () => {
      try {
        const status = await ipcClient.audioMicTestStatus();
        if (disposed || generation !== micTestGeneration.current) return;
        setMicTest(status);
        if (status.running) nextPoll = setTimeout(() => void poll(), 200);
        else micTestWanted.current = false;
      } catch (err) {
        if (disposed || generation !== micTestGeneration.current) return;
        showToast(extractErrorMessage(err), "warn");
        void stopMicTest();
      }
    };
    nextPoll = setTimeout(() => void poll(), 200);
    return () => { disposed = true; clearTimeout(nextPoll); };
  }, [micTestAllowed, micTest?.running, showToast, stopMicTest]);

  const startMicTest = async () => {
    if (!micTestAllowed || micTestLock.current || micTestWanted.current || deviceLock.current || processingLock.current || speakerTestLock.current) return;
    micTestLock.current = true;
    micTestWanted.current = true;
    const generation = ++micTestGeneration.current;
    setMicTest(null);
    setMicTestBusy(true);
    try {
      const status = await ipcClient.audioMicTestStart();
      if (generation !== micTestGeneration.current || !micTestWanted.current) {
        await ipcClient.audioMicTestStop();
        return;
      }
      setMicTest(status);
      if (!status.running) micTestWanted.current = false;
    } catch (err) {
      if (generation === micTestGeneration.current) {
        micTestWanted.current = false;
        showToast(extractErrorMessage(err), "warn");
      }
    } finally {
      micTestLock.current = false;
      setMicTestBusy(false);
    }
  };

  const testSpeaker = async () => {
    if (!speakerTestAllowed || speakerTestLock.current || deviceLock.current || micTestLock.current || micTestWanted.current || processingLock.current) return;
    speakerTestLock.current = true;
    setSpeakerTestBusy(true);
    try {
      await ipcClient.audioSpeakerTest();
      showToast("本地测试音已播放", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      speakerTestLock.current = false;
      setSpeakerTestBusy(false);
    }
  };

  const changeVoiceProcessing = async (patch: Partial<VoiceProcessingSettings>) => {
    if (processingLock.current || deviceLock.current || micTestLock.current || micTestWanted.current || speakerTestLock.current) return;
    processingLock.current = true;
    setProcessingBusy(true);
    try {
      const current = useAppStore.getState().settings.audio.voiceProcessing;
      const next = await ipcClient.settingsUpdate({ audio: { voiceProcessing: { ...current, ...patch } } });
      setSettings(next);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      processingLock.current = false;
      setProcessingBusy(false);
    }
  };

  useEffect(() => {
    if (!open) return;
    let active = true;
    setDevices(null);
    setDeviceError(null);
    void ipcClient.audioListDevices().then((list) => {
      if (!active) return;
      setDevices(list);
      const currentAudio = useAppStore.getState().settings.audio;
      setSelectedInput(list.inputs.find((d) => d.id === currentAudio.preferredInputId)?.id ?? list.inputs.find((d) => d.isDefault)?.id ?? list.inputs[0]?.id ?? "");
      setSelectedOutput(list.outputs.find((d) => d.id === currentAudio.preferredOutputId)?.id ?? list.outputs.find((d) => d.isDefault)?.id ?? list.outputs[0]?.id ?? "");
    }).catch((err) => { if (active) setDeviceError(extractErrorMessage(err)); });
    return () => {
      active = false;
    };
  }, [open]);

  const handleInputChange = async (id: string) => {
    if (deviceLock.current || processingLock.current || micTestLock.current || micTestWanted.current || speakerTestLock.current || !devices?.inputs.some((d) => d.id === id)) return;
    deviceLock.current = true; setDeviceBusy(true);
    const prev = selectedInput;
    setSelectedInput(id);
    try {
      await ipcClient.audioSetDevices({ inputId: id || null });
      showToast("已切换麦克风输入设备", "success");
    } catch (err) {
      setSelectedInput(prev);
      showToast(extractErrorMessage(err), "warn");
    } finally { deviceLock.current = false; setDeviceBusy(false); }
  };

  const handleOutputChange = async (id: string) => {
    if (deviceLock.current || processingLock.current || micTestLock.current || micTestWanted.current || speakerTestLock.current || !devices?.outputs.some((d) => d.id === id)) return;
    deviceLock.current = true; setDeviceBusy(true);
    const prev = selectedOutput;
    setSelectedOutput(id);
    try {
      await ipcClient.audioSetDevices({ outputId: id || null });
      showToast("播放设备已切换", "success");
    } catch (err) {
      setSelectedOutput(prev);
      showToast(extractErrorMessage(err), "warn");
    } finally { deviceLock.current = false; setDeviceBusy(false); }
  };

  const handleMacAppChange = async (pidStr: string) => {
    if (deviceLock.current || isTauriRuntime()) return;
    deviceLock.current = true; setDeviceBusy(true);
    const prev = selectedMacApp;
    setSelectedMacApp(pidStr);
    try {
      await ipcClient.audioSetDevices({
        macAppPid: pidStr ? Number(pidStr) : null,
      });
    } catch (err) {
      setSelectedMacApp(prev);
      showToast(extractErrorMessage(err), "warn");
    } finally { deviceLock.current = false; setDeviceBusy(false); }
  };

  const audioSettingsBusy = deviceBusy || processingBusy || speakerTestBusy || micTestBusy || Boolean(micTest?.running);
  const sendPct = Math.round(localVoice.sendShareGain * 100);
  const recvPct = Math.round(localVoice.recvShareGain * 100);
  // Map RMS (0.001..0.15) to a responsive 0..100% visual meter bar.
  const micLevelPct = localVoice.muted || !telemetryFresh
    ? 0
    : Math.min(100, Math.round(Math.pow(Math.min(1, audioLevels.selfRms / 0.08), 0.6) * 100));

  return (
    <Dialog.Root open={open} onOpenChange={(v) => (!v ? closeModal() : undefined)}>
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content
          className="ll-modal-content"
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            useAppStore.getState().handleEscapeKey();
          }}
        >
          <div className="ll-modal-header">
            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              <SlidersHorizontal size={16} strokeWidth={1.75} aria-hidden="true" />
              <Dialog.Title className="ll-modal-title">音频设备与混音</Dialog.Title>
            </div>
            <Dialog.Close asChild>
              <button
                type="button"
                className="ll-btn sm icon-only ghost"
                aria-label="关闭弹窗"
                title="关闭"
              >
                <X size={16} strokeWidth={1.75} aria-hidden="true" />
              </button>
            </Dialog.Close>
          </div>

          <div className="ll-modal-body">
            {deviceError && <div role="alert" className="ll-field-error">无法枚举音频设备：{deviceError}</div>}
            {!devices && !deviceError && <div role="status">正在获取音频设备…</div>}
            <div className="ll-field">
              <label className="ll-field-label" htmlFor="ll-audio-input">
                麦克风输入设备
              </label>
              <select
                id="ll-audio-input"
                disabled={!devices || audioSettingsBusy || !devices.inputs.length}
                className="ll-select"
                value={selectedInput}
                onChange={(e) => void handleInputChange(e.target.value)}
              >
                {(devices?.inputs ?? []).map((dev) => (
                  <option key={dev.id} value={dev.id}>
                    {dev.name}
                    {dev.isDefault ? "（默认）" : ""}
                  </option>
                ))}
              </select>
              <div className="ll-mic-level-box" aria-live="off">
                <div className="ll-mic-level-track">
                  <div
                    className={`ll-mic-level-fill${telemetryFresh && !localVoice.muted && audioLevels.selfSpeaking ? " is-speaking" : ""}`}
                    style={{ width: `${micLevelPct}%` }}
                  />
                </div>
                <span className="ll-mic-level-label tabular-nums">
                  {localVoice.muted
                    ? "当前已闭麦（开麦后可测拾音）"
                    : telemetryFresh && audioLevels.selfSpeaking
                      ? `正在拾音 · ${micLevelPct}%`
                      : `已开麦待拾音 · ${micLevelPct}%`}
                </span>
              </div>
            </div>

            <section aria-label="麦克风增强" className="ll-field" style={{ padding: "12px", border: "1px solid var(--ll-border-subtle)", borderRadius: "var(--ll-radius-sm)" }}>
              <h3 className="ll-diagnostic-heading">麦克风增强（本机人声）</h3>
              <p className="ll-diagnostic-note" style={{ margin: 0 }}>默认开启自然语音处理。只影响麦克风，不改变共享应用/系统声音；设置保存在本机。</p>
              <div style={{ display: "flex", flexWrap: "wrap", gap: "8px" }}>
                <button type="button" className="ll-btn" onClick={() => void copyVoiceDiagnostic()}>
                  <Copy size={15} strokeWidth={1.75} aria-hidden="true" />
                  <span>复制语音诊断 JSON</span>
                </button>
                <button type="button" className="ll-btn" onClick={() => {
                  ++diagnosticGeneration.current;
                  setDiagnosticPreview(diagnosticPreview == null ? voiceDiagnosticJson() : null);
                }}>{diagnosticPreview == null ? "查看 JSON" : "收起 JSON"}</button>
              </div>
              <p className="ll-diagnostic-note" style={{ margin: 0 }}>仅导出处理状态、回声、设备队列和语音传输指标，不包含录音、成员昵称、房间密钥或设备标识。</p>
              {diagnosticPreview != null && <>
                <p className="ll-diagnostic-note" style={{ margin: 0 }}>当前显示的是生成时的诊断快照；如需最新数据，请重新复制或查看。</p>
                <textarea aria-label="语音诊断 JSON" className="ll-textarea mono" rows={8} readOnly value={diagnosticPreview} />
              </>}
              {([
                ["echoCancellation", "回声消除（AEC）", voiceDiagnostics?.aecActive],
                ["noiseSuppression", "背景降噪（NS）", voiceDiagnostics?.nsActive],
                ["automaticGain", "自动增益（AGC）", voiceDiagnostics?.agcActive],
              ] as const).map(([field, label, active]) => (
                <div key={field} style={{ display: "flex", alignItems: "center", gap: "8px", justifyContent: "space-between", flexWrap: "wrap" }}>
                  <label className="ll-field-label" style={{ display: "flex", alignItems: "center", gap: "6px" }}>
                    <input type="checkbox" checked={voiceProcessing[field]} disabled={audioSettingsBusy}
                      onChange={(e) => void changeVoiceProcessing({ [field]: e.target.checked })} />
                    {label}
                  </label>
                  <span className="ll-mic-level-label">{processingStatus(voiceProcessing[field], active, localVoice.muted)}</span>
                </div>
              ))}
              <label htmlFor="ll-voice-input-gain" className="ll-field-label">手动麦克风增益（自动增益关闭时使用）</label>
              <select id="ll-voice-input-gain" className="ll-select" value={voiceProcessing.inputGainPercent}
                disabled={audioSettingsBusy || voiceProcessing.automaticGain}
                onChange={(e) => void changeVoiceProcessing({ inputGainPercent: Number(e.target.value) })}>
                {[...new Set([...Array.from({ length: 41 }, (_, i) => i * 5), voiceProcessing.inputGainPercent])]
                  .sort((a, b) => a - b).map((percent) => <option key={percent} value={percent}>{percent}%</option>)}
              </select>
              <div className="ll-stats-grid" aria-label="麦克风实际处理指标">
                <div className="ll-stat-box"><span className="ll-stat-label">原始电平</span><span className="ll-stat-value tabular-nums mono">{formatDbfs(voiceDiagnostics?.rawRms)}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">处理后电平</span><span className="ll-stat-value tabular-nums mono">{formatDbfs(voiceDiagnostics?.processedRms)}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">处理耗时</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.processingMs != null && Number.isFinite(voiceDiagnostics.processingMs) && voiceDiagnostics.processingMs >= 0 ? `${voiceDiagnostics.processingMs.toFixed(2)} ms` : "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">回声参考 / 延迟</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.renderReference == null ? "--" : voiceDiagnostics.renderReference ? "已获取" : "缺失"} / {voiceDiagnostics?.delayKnown == null ? "--" : voiceDiagnostics.delayKnown ? "已测定" : "未知"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">AEC 估计回声衰减（ERLE）</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.estimatedErleDb != null && Number.isFinite(voiceDiagnostics.estimatedErleDb) ? `${voiceDiagnostics.estimatedErleDb.toFixed(1)} dB` : "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">AEC 估计延迟</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.estimatedEchoDelayMs != null ? `${voiceDiagnostics.estimatedEchoDelayMs} ms` : "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">AEC 估计回声耦合损耗（ERL）</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.estimatedErlDb != null && Number.isFinite(voiceDiagnostics.estimatedErlDb) ? `${voiceDiagnostics.estimatedErlDb.toFixed(1)} dB` : "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">削波（当前 10ms 帧）</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.clippedSamples != null ? `${voiceDiagnostics.clippedSamples} / 480` : "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">采集丢帧（累计）</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.captureDropped ?? "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">采集队列满 / 过期</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.captureQueueFull ?? "--"} / {voiceDiagnostics?.captureStale ?? "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">原生采集帧时效（DSP 入口）</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.captureFrameAgeMs != null ? `${voiceDiagnostics.captureFrameAgeMs} ms` : "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">设备回调最大长度 / 采样率</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.nativeCapture ? `${voiceDiagnostics.nativeCapture.maxCallbackSampleFrames} frames / ${voiceDiagnostics.nativeCapture.sampleRate} Hz` : "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">原生采集丢弃 / 输入（设备 sample frames）</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.nativeCapture ? `${voiceDiagnostics.nativeCapture.droppedSampleFrames} / ${voiceDiagnostics.nativeCapture.inputSampleFrames}` : "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">无效 PCM / 发送失败</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.captureInvalidPcm ?? "--"} / {voiceDiagnostics?.captureNativeSendFailed ?? "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">回声参考丢帧 / DSP 重置</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.referenceDropped ?? "--"} / {voiceDiagnostics?.processorResets ?? "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">最近回声参考间隔</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.referenceGapMs != null ? `${voiceDiagnostics.referenceGapMs} ms` : "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">混音欠载 / 跳过时钟（次数）</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.playout?.mixerUnderrunEvents ?? "--"} / {voiceDiagnostics?.playout?.skippedClockTicks ?? "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">混音溢出 / 时钟丢弃（samples）</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.playout?.mixerOverflowSamples ?? "--"} / {voiceDiagnostics?.playout?.mixerClockDiscardedSamples ?? "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">设备补静音 / 丢弃（samples）</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.playout?.deviceUnderrunSamples ?? "--"} / {voiceDiagnostics?.playout?.deviceOverflowSamples ?? "--"}</span></div>
                <div className="ll-stat-box"><span className="ll-stat-label">设备回声参考丢帧</span><span className="ll-stat-value tabular-nums mono">{voiceDiagnostics?.playout?.nativeReferenceDrops ?? "--"}</span></div>
              </div>
              {voiceDiagnostics?.degraded && <p role="status" className="ll-field-error" style={{ margin: 0 }}>部分语音增强未生效；请检查麦克风与播放设备。</p>}
              {localVoice.muted && <p className="ll-mic-level-label" style={{ margin: 0 }}>闭麦时不报告正在处理，请开麦检查实时增强状态。</p>}
              {!localVoice.muted && !telemetryFresh && <p className="ll-mic-level-label" style={{ margin: 0 }}>暂未收到新的麦克风采集数据；状态与电平不会使用过期值。</p>}
            </section>

            <section aria-label="本地麦克风自测" className="ll-field" style={{ padding: "12px", border: "1px solid var(--ll-border-subtle)", borderRadius: "var(--ll-radius-sm)" }}>
              <h3 className="ll-diagnostic-heading">本地麦克风自测</h3>
              <p className="ll-diagnostic-note" style={{ margin: 0 }}>在闭麦状态下手动测试拾音，最多 15 秒。仅显示本机电平，不录音、不发送给房间成员。</p>
              {!localVoice.muted && <p style={{ margin: 0 }} className="ll-mic-level-label">请先闭麦，再开始自测。</p>}
              <div className="ll-mic-level-box" aria-live="off">
                <div className="ll-mic-level-track"><div className="ll-mic-level-fill" style={{ width: `${micTest ? Math.round(Math.min(1, Math.max(0, micTest.rms / 0.08)) * 100) : 0}%` }} /></div>
                <span className="ll-mic-level-label tabular-nums">{micTest ? `${micTest.running ? "正在本地拾音" : "测试已结束"} · ${formatDbfs(micTest.rms)}${micTest.peak >= 0.98 ? " · 音量过高" : ""}${!micTest.running && micTest.samples === 0 ? " · 未收到采样" : ""}` : "尚未自测"}</span>
              </div>
              <button type="button" className="ll-btn" disabled={micTestBusy || (!micTest?.running && (!micTestAllowed || deviceBusy || processingBusy || speakerTestBusy))}
                onClick={() => micTest?.running ? void stopMicTest() : void startMicTest()}>
                {micTestBusy ? "处理中…" : micTest?.running ? "停止本地自测" : "开始本地自测"}
              </button>
            </section>

            <div className="ll-field">
              <label className="ll-field-label" htmlFor="ll-audio-output">
                扬声器 / 耳机输出设备（语音与共享声音同步切换）
              </label>
              <select
                id="ll-audio-output"
                disabled={!devices || audioSettingsBusy || !devices.outputs.length}
                className="ll-select"
                value={selectedOutput}
                onChange={(e) => void handleOutputChange(e.target.value)}
              >
                {(devices?.outputs ?? []).map((dev) => (
                  <option key={dev.id} value={dev.id}>
                    {dev.name}
                    {dev.isDefault ? "（默认）" : ""}
                  </option>
                ))}
              </select>
              <button type="button" className="ll-btn" disabled={!devices || !devices.outputs.length || !speakerTestAllowed || audioSettingsBusy}
                title="只在本机播放短测试音，不发送给房间成员；需闭麦且未共享" onClick={() => void testSpeaker()}>
                {speakerTestBusy ? "正在播放测试音…" : "测试扬声器 / 耳机"}
              </button>
              <p className="ll-diagnostic-note" style={{ margin: 0 }}>闭麦且未共享时可手动播放一段短测试音，仅本机听见，不上传。</p>
            </div>

            {platform === "macos" && (
              <div className="ll-field">
                <label className="ll-field-label" htmlFor="ll-mac-app-audio">
                  macOS 单应用声音采集（开始或切换共享时选择）
                </label>
                <select
                  id="ll-mac-app-audio"
                  disabled={isTauriRuntime() || !devices || deviceBusy} title="请在选屏窗口明确选择要采集声音的应用"
                  className="ll-select"
                  value={selectedMacApp}
                  onChange={(e) => void handleMacAppChange(e.target.value)}
                >
                  <option value="">自动匹配共享画面来源</option>
                  {(devices?.macApps ?? []).map((app) => (
                    <option key={app.pid} value={String(app.pid)}>
                      {app.name}
                    </option>
                  ))}
                </select>
              </div>
            )}

            <div className="ll-field">
              <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                <label className="ll-field-label" htmlFor="ll-send-share-gain">
                  发送端共享声音音量（仅影响你发出的桌面/应用声）
                </label>
                <span className="tabular-nums" style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-secondary)" }}>
                  {sendPct}%
                </span>
              </div>
              <input
                id="ll-send-share-gain"
                type="range"
                className="ll-range"
                min={0}
                max={100}
                step={5}
                value={sendPct}
                onChange={(e) =>
                  void ipcClient.audioSetGains({
                    sendShareGain: Number(e.target.value) / 100,
                  }).catch((err) => showToast(extractErrorMessage(err), "warn"))
                }
              />
            </div>

            <div className="ll-field">
              <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                <label className="ll-field-label" htmlFor="ll-recv-share-gain">
                  观看画面声音音量（独立于好友语音音量）
                </label>
                <span className="tabular-nums" style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-secondary)" }}>
                  {recvPct}%
                </span>
              </div>
              <input
                id="ll-recv-share-gain"
                type="range"
                className="ll-range"
                min={0}
                max={100}
                step={5}
                value={recvPct}
                onChange={(e) =>
                  void ipcClient.audioSetGains({
                    recvShareGain: Number(e.target.value) / 100,
                  }).catch((err) => showToast(extractErrorMessage(err), "warn"))
                }
              />
            </div>

            <p style={{ margin: 0, fontSize: "var(--ll-text-xs)", color: "var(--ll-ink-muted)" }}>
              本场音量偏好在切换画面或重开共享时保留，退出房间后恢复默认 100%。
            </p>
          </div>

          <div className="ll-modal-footer">
            <Dialog.Close asChild>
              <button type="button" className="ll-btn primary">
                完成
              </button>
            </Dialog.Close>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
