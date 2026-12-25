import * as Dialog from "@radix-ui/react-dialog";
import { SlidersHorizontal, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { ipcClient, isTauriRuntime } from "../../ipc/client";
import { extractErrorMessage, type AudioDeviceList } from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";

export function AudioDeviceModal() {
  const open = useAppStore((s) => s.activeModal === "audio");
  const closeModal = useAppStore((s) => s.closeModal);
  const platform = useAppStore((s) => s.platform);
  const settings = useAppStore((s) => s.settings);
  const localVoice = useAppStore((s) => s.snapshot.localVoice);
  const audioLevels = useAppStore((s) => s.audioLevels);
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
    if (deviceLock.current || !devices?.inputs.some((d) => d.id === id)) return;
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
    if (deviceLock.current || !devices?.outputs.some((d) => d.id === id)) return;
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

  const sendPct = Math.round(localVoice.sendShareGain * 100);
  const recvPct = Math.round(localVoice.recvShareGain * 100);
  // Map RMS (0.001..0.15) to a responsive 0..100% visual meter bar.
  const micLevelPct = localVoice.muted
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
                disabled={!devices || deviceBusy || !devices.inputs.length}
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
                    className={`ll-mic-level-fill${audioLevels.selfSpeaking ? " is-speaking" : ""}`}
                    style={{ width: `${micLevelPct}%` }}
                  />
                </div>
                <span className="ll-mic-level-label tabular-nums">
                  {localVoice.muted
                    ? "当前已闭麦（开麦后可测拾音）"
                    : audioLevels.selfSpeaking
                      ? `正在拾音 · ${micLevelPct}%`
                      : `已开麦待拾音 · ${micLevelPct}%`}
                </span>
              </div>
            </div>

            <div className="ll-field">
              <label className="ll-field-label" htmlFor="ll-audio-output">
                扬声器 / 耳机输出设备（语音与共享声音同步切换）
              </label>
              <select
                id="ll-audio-output"
                disabled={!devices || deviceBusy || !devices.outputs.length}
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
