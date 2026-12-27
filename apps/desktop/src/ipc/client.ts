import { Channel, invoke } from "@tauri-apps/api/core";
import { getControllerInputDiagnostics } from "../features/remote/controllerInputDiagnostics";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import {
  CONTROL_SCOPE_KM,
  CONTROL_SCOPE_NONE,
  DEFAULT_LOCAL_SETTINGS,
  ERROR_MESSAGES_ZH,
  getPresetSpec,
  INITIAL_UI_SNAPSHOT,
  type AppUiSnapshot,
  type AudioDeviceList,
  type AudioLevelsPayload,
  type BootstrapPayload,
  type CaptureSourceInfo,
  type ControlDecision,
  type CtrlInputEvent,
  type ErrorCode,
  type EntryWaitingPayload,
  type EntryRequestPayload,
  type EntryRejectedPayload,
  type EntryResolvedPayload,
  type NativeV3Status,
  type LlError,
  type LocalSettings,
  type LocalSettingsPatch,
  type MediaStatsPayload,
  type MicTestStatus,
  type PermissionsState,
  type QualityPresetId,
  type ShareSourceKind,
  type UpdateChannel,
} from "./types";

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export interface ControllerFocusStamp {
  roomSessionId: string;
  shareEpoch: number;
  controlEpoch: number;
  focusGeneration: number;
}

/** Capture the grant at the action site, not from a later store during IPC. */
export function controllerFocusStamp(snapshot: AppUiSnapshot): ControllerFocusStamp | null {
  if (!snapshot.imgBaseUrl || !snapshot.coord) return null;
  return {
    roomSessionId: snapshot.imgBaseUrl,
    shareEpoch: snapshot.coord.share.shareEpoch,
    controlEpoch: snapshot.coord.control.controlEpoch,
    focusGeneration: snapshot.localControl.focusGeneration ?? 0,
  };
}

export function sameControllerGrant(a: ControllerFocusStamp | null, b: ControllerFocusStamp | null): boolean {
  return !!a && !!b && a.roomSessionId === b.roomSessionId
    && a.shareEpoch === b.shareEpoch && a.controlEpoch === b.controlEpoch;
}

function makeError(code: ErrorCode): LlError {
  return {
    code,
    severity:
      code === "LL_E_KEY_HIDDEN_IN_SHARE" || code === "LL_E_UPDATE_UNCONFIGURED"
        ? "info"
        : code === "LL_E_KEY_TOO_SHORT" ||
            code === "LL_E_CHAT_TEXT_TOO_LONG" ||
            code === "LL_E_CHAT_IMAGE_TOO_LARGE" ||
            code === "LL_E_CHAT_UNSUPPORTED_TYPE"
          ? "warn"
          : "error",
    message: ERROR_MESSAGES_ZH[code],
  };
}

function generateLocalRandomKey(): string {
  const alphabet = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
  const groups: string[] = [];
  for (let g = 0; g < 4; g += 1) {
    let seg = "";
    for (let i = 0; i < 4; i += 1) {
      seg += alphabet[Math.floor(Math.random() * alphabet.length)];
    }
    groups.push(seg);
  }
  return groups.join("-");
}

type SnapshotListener = (snapshot: AppUiSnapshot) => void;
type AudioLevelsListener = (levels: AudioLevelsPayload) => void;
type MediaStatsListener = (stats: MediaStatsPayload) => void;
/** Tauri raw IPC responses arrive as ArrayBuffer (or a typed-array view).
 * Accept old JSON arrays only when every byte is valid. Never coerce objects or
 * numbers into empty/zero-filled frames. Exported for boundary regression tests. */
export function normalizeVideoChannelPacket(raw: unknown): Uint8Array | null {
  if (raw instanceof ArrayBuffer) return new Uint8Array(raw);
  if (ArrayBuffer.isView(raw)) return new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength);
  if (Array.isArray(raw) && raw.every((byte) => Number.isInteger(byte) && byte >= 0 && byte <= 255)) {
    return Uint8Array.from(raw);
  }
  return null;
}

type VideoPacketListener = (packet: Uint8Array) => void;
export interface VideoIpcFlowStats {
  consumed: number;
  inFlight: number;
  pendingBytes: number;
  oldestPendingMs: number | null;
  maxAckAgeMs: number;
  droppedFrames: number;
  droppedWindow: number;
  droppedBytes: number;
  droppedAge: number;
  droppedWaitingKeyframe: number;
  droppedPoisoned: number;
  queued: number;
  maxDispatchUs: number;
  awaitingKeyframe: boolean;
  needsReattach: boolean;
}

// Release slots promptly even if a frame arrives just after its predecessor's ACK.
const VIDEO_ACK_INTERVAL_MS = 20;
const VIDEO_TELEMETRY_INTERVAL_MS = 250;
const VIDEO_IDLE_POLL_MS = 250;
const VIDEO_REATTACH_COOLDOWN_MS = 1_000;
const VIDEO_MAX_AUTO_REATTACH = 2;

class MockDesktopBackend {
  private settings: LocalSettings = structuredClone(DEFAULT_LOCAL_SETTINGS);
  private permissions: PermissionsState = {
    mic: "granted",
    screen: "granted",
    accessibility: "unknown",
  };
  private snapshot: AppUiSnapshot = structuredClone(INITIAL_UI_SNAPSHOT);
  private rawKey = "";
  private activeShareSource: { sourceKind: ShareSourceKind; sourceId: string; withAudio: boolean } | null = null;
  private snapshotListeners = new Set<SnapshotListener>();
  private audioListeners = new Set<AudioLevelsListener>();
  private statsListeners = new Set<MediaStatsListener>();
  private videoListeners = new Set<VideoPacketListener>();
  private joinTimer: ReturnType<typeof setTimeout> | null = null;
  private blockedRequesters = new Set<string>();
  private inputLog: CtrlInputEvent[] = [];

  private emitSnapshot() {
    const copy = structuredClone(this.snapshot);
    for (const fn of this.snapshotListeners) fn(copy);
  }

  onSnapshot(fn: SnapshotListener): UnlistenFn {
    this.snapshotListeners.add(fn);
    return () => this.snapshotListeners.delete(fn);
  }

  onAudioLevels(fn: AudioLevelsListener): UnlistenFn {
    this.audioListeners.add(fn);
    return () => this.audioListeners.delete(fn);
  }

  onMediaStats(fn: MediaStatsListener): UnlistenFn {
    this.statsListeners.add(fn);
    return () => this.statsListeners.delete(fn);
  }

  attachVideo(fn: VideoPacketListener): UnlistenFn {
    this.videoListeners.add(fn);
    return () => this.videoListeners.delete(fn);
  }

  async bootstrap(): Promise<BootstrapPayload> {
    const platform =
      typeof navigator !== "undefined" && /Mac/i.test(navigator.platform)
        ? "macos"
        : "windows";
    return {
      version: "1.0.0",
      platform,
      osVersion: platform === "macos" ? "15.2" : "11",
      settings: structuredClone(this.settings),
      permissions: structuredClone(this.permissions),
      uiSnapshot: structuredClone(this.snapshot),
    };
  }

  async updateSettings(patch: LocalSettingsPatch): Promise<LocalSettings> {
    this.settings = {
      ...this.settings,
      ...patch,
      audio: {
        ...this.settings.audio,
        ...(patch.audio ?? {}),
        voiceProcessing: patch.audio?.voiceProcessing
          ? {
              ...patch.audio.voiceProcessing,
              inputGainPercent: Math.min(200, Math.max(0, Math.round(patch.audio.voiceProcessing.inputGainPercent))),
            }
          : this.settings.audio.voiceProcessing,
      },
      advanced: { ...this.settings.advanced, ...(patch.advanced ?? {}) },
      updater: { ...this.settings.updater, ...(patch.updater ?? {}) },
    };
    return structuredClone(this.settings);
  }

  async generateKey(): Promise<string> {
    return generateLocalRandomKey();
  }

  async joinRoom(rawKeyInput: string, nickname?: string): Promise<void> {
    const trimmed = rawKeyInput.trim();
    if (trimmed.length > 0 && trimmed.length < 6) {
      throw makeError("LL_E_KEY_TOO_SHORT");
    }
    const key = trimmed.length === 0 ? generateLocalRandomKey() : trimmed;
    this.rawKey = key;
    this.snapshot = {
      ...structuredClone(INITIAL_UI_SNAPSHOT),
      phase: "connecting",
    };
    this.emitSnapshot();

    await new Promise<void>((resolve) => {
      this.joinTimer = setTimeout(() => {
        this.joinTimer = null;
        if (this.snapshot.phase !== "connecting") {
          resolve();
          return;
        }
        const selfId = "peer-self-01";
        const peerB = "peer-b-02";
        const selfName = nickname?.trim() || this.settings.selfNickname.trim() || "我";
        this.snapshot = {
          phase: "active",
          selfPeerId: selfId,
          roomKeyMasked: "••••-••••",
          canRevealKey: true,
          imgBaseUrl: "ll-img://localhost/mock-session",
          coord: {
            protoVersion: 1,
            stateEpoch: 1,
            coordinatorPeerId: selfId,
            peers: [
              {
                peerId: selfId,
                avatarSlot: 0,
                nickname: selfName,
                platform: "macos",
                capabilities: {
                  canShareAudio: true,
                  canBeControlledKm: true,
                  canBeControlledGamepad: false,
                  canDecodeHevc: true,
                  appVersion: "1.0.0",
                },
                voiceMuted: true,
                joinedAtMs: Date.now() - 5000,
              },
              {
                peerId: peerB,
                avatarSlot: 1,
                nickname: "阿明",
                platform: "windows",
                capabilities: {
                  canShareAudio: true,
                  canBeControlledKm: true,
                  canBeControlledGamepad: false,
                  canDecodeHevc: true,
                  appVersion: "1.0.0",
                },
                voiceMuted: false,
                joinedAtMs: Date.now() - 1000,
              },
            ],
            share: {
              status: "idle",
              shareEpoch: 0,
              sharerPeerId: null,
              presetId: this.settings.audio.defaultSharePreset,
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
          localVoice: {
            muted: true,
            micPerm: this.permissions.mic,
            processingDegraded: [],
            peerVolumes: {},
            peerMuted: {},
            sendShareGain: 1.0,
            recvShareGain: 1.0,
          },
          localShare: {
            hideLocalMirror: false,
            viewerMaxPreset: null,
            coordAnomaly: false,
          },
          localControl: {
            viewMode: "none",
            relativeMouseLocked: false,
            smartCrossOsMap: true,
            emergencyStillSharingBanner: false,
            miniPillVisible: false,
          },
          chat: {
            canSend: true,
            messages: [],
          },
          updater: this.snapshot.updater,
        };
        this.emitSnapshot();
        for (const fn of this.statsListeners) {
          fn({
            connectionType: "direct",
            rttMs: 22,
            lossPct: 0.1,
            width: 1920,
            height: 1080,
            fps: 30,
            bitrateKbps: 3800,
            qualityState: "stable",
          });
        }
        resolve();
      }, 60);
    });
  }

  async cancelJoin(): Promise<void> {
    if (this.joinTimer) {
      clearTimeout(this.joinTimer);
      this.joinTimer = null;
    }
    this.rawKey = "";
    this.snapshot = structuredClone(INITIAL_UI_SNAPSHOT);
    this.emitSnapshot();
  }

  async leaveRoom(keepKey: boolean): Promise<string | null> {
    const saved = keepKey ? this.rawKey : null;
    this.rawKey = "";
    this.snapshot = structuredClone(INITIAL_UI_SNAPSHOT);
    this.emitSnapshot();
    return saved;
  }

  async revealKey(): Promise<string> {
    if (!this.snapshot.canRevealKey) {
      throw makeError("LL_E_KEY_HIDDEN_IN_SHARE");
    }
    return this.rawKey || "ABCD-EFGH-JKLM-2345";
  }

  async setMuted(muted: boolean): Promise<void> {
    this.snapshot.localVoice.muted = muted;
    if (this.snapshot.coord && this.snapshot.selfPeerId) {
      const me = this.snapshot.coord.peers.find(
        (p) => p.peerId === this.snapshot.selfPeerId,
      );
      if (me) me.voiceMuted = muted;
    }
    this.emitSnapshot();
  }

  async listAudioDevices(): Promise<AudioDeviceList> {
    return {
      inputs: [
        { id: "default-mic", name: "系统默认麦克风", isDefault: true },
        { id: "usb-mic", name: "USB 桌面麦克风", isDefault: false },
      ],
      outputs: [
        { id: "default-spk", name: "系统默认扬声器", isDefault: true },
        { id: "headset", name: "头戴式耳机", isDefault: false },
      ],
      macApps: [
        { pid: 1001, name: "浏览器" },
        { pid: 1002, name: "音乐播放器" },
      ],
      permState: this.permissions.mic,
    };
  }

  async setGains(params: {
    peerVolumes?: Record<string, number>;
    peerMuted?: Record<string, boolean>;
    sendShareGain?: number;
    recvShareGain?: number;
  }): Promise<void> {
    if (params.peerVolumes) {
      this.snapshot.localVoice.peerVolumes = {
        ...this.snapshot.localVoice.peerVolumes,
        ...params.peerVolumes,
      };
    }
    if (params.peerMuted) {
      this.snapshot.localVoice.peerMuted = {
        ...this.snapshot.localVoice.peerMuted,
        ...params.peerMuted,
      };
    }
    if (typeof params.sendShareGain === "number") {
      this.snapshot.localVoice.sendShareGain = params.sendShareGain;
    }
    if (typeof params.recvShareGain === "number") {
      this.snapshot.localVoice.recvShareGain = params.recvShareGain;
    }
    this.emitSnapshot();
  }

  async listCaptureSources(): Promise<CaptureSourceInfo[]> {
    return [
      {
        id: "display-1",
        name: "主显示器 1 (2560×1440)",
        kind: "display",
        isPrimary: true,
        bounds: {
          x: 0,
          y: 0,
          width: 2560,
          height: 1440,
          coordSpace: "mac_global_pt",
        },
        scaleFactorPct: 200,
        thumbDataUrl: null,
      },
      {
        id: "win-1",
        name: "代码编辑器",
        kind: "window",
        isPrimary: false,
        bounds: {
          x: 120,
          y: 80,
          width: 1440,
          height: 900,
          coordSpace: "mac_global_pt",
        },
        scaleFactorPct: 200,
        thumbDataUrl: null,
      },
    ];
  }

  async startShare(params: {
    presetId: QualityPresetId;
    sourceKind: ShareSourceKind;
    sourceId: string;
    withAudio: boolean;
  }): Promise<void> {
    if (!this.snapshot.coord || !this.snapshot.selfPeerId) return;
    const source = (await this.listCaptureSources()).find((v) => v.id === params.sourceId && v.kind === params.sourceKind);
    const scale = source?.bounds.coordSpace === "mac_global_pt" ? source.scaleFactorPct / 100 : 1;
    const width = (source?.bounds.width ?? 2560) * scale;
    const height = (source?.bounds.height ?? 1440) * scale;
    const preset = getPresetSpec(params.presetId);
    const fit = Math.min(1, preset.width / width, preset.height / height);
    this.activeShareSource = { sourceKind: params.sourceKind, sourceId: params.sourceId, withAudio: params.withAudio };
    this.snapshot.canRevealKey = false;
    this.snapshot.localShare.hideLocalMirror = params.sourceKind === "display";
    this.snapshot.coord.share = {
      status: "active",
      shareEpoch: this.snapshot.coord.share.shareEpoch + 1,
      sharerPeerId: this.snapshot.selfPeerId,
      presetId: params.presetId,
      sourceKind: params.sourceKind,
      sourceDisplayId: params.sourceKind === "display" ? params.sourceId : null,
      displayWidth: Math.max(2, Math.floor(width * fit / 2) * 2),
      displayHeight: Math.max(2, Math.floor(height * fit / 2) * 2),
      hasAudio: params.withAudio,
      pendingSwap: null,
    };
    this.emitSnapshot();
    // Browser-only synthetic telemetry follows the selected mock source and
    // preset. Native telemetry always comes from the actual RTP statistics.
    const share = this.snapshot.coord.share;
    for (const fn of this.statsListeners) {
      fn({ shareEpoch: share.shareEpoch, connectionType: "direct", rttMs: 22, lossPct: 0,
        width: share.displayWidth, height: share.displayHeight, fps: preset.fps,
        bitrateKbps: preset.maxBitrateKbps, qualityState: "stable" });
    }
  }

  async setSenderPreset(presetId: QualityPresetId): Promise<void> {
    const source = this.activeShareSource;
    const share = this.snapshot.coord?.share;
    if (!source || share?.status !== "active" || share.sharerPeerId !== this.snapshot.selfPeerId) {
      throw makeError("LL_E_INVALID_STATE");
    }
    if (share.presetId === presetId) return;
    await this.stopShare();
    await this.startShare({ ...source, presetId });
  }

  async switchShareSource(params: { sourceKind: ShareSourceKind; sourceId: string; withAudio: boolean }): Promise<void> {
    const share = this.snapshot.coord?.share;
    if (share?.status !== "active" || share.sharerPeerId !== this.snapshot.selfPeerId) {
      throw makeError("LL_E_INVALID_STATE");
    }
    await this.startShare({ ...params, presetId: share.presetId });
  }

  async stopShare(): Promise<void> {
    if (!this.snapshot.coord) return;
    this.activeShareSource = null;
    this.snapshot.canRevealKey = true;
    this.snapshot.localShare.hideLocalMirror = false;
    this.snapshot.coord.share = {
      ...this.snapshot.coord.share,
      status: "idle",
      sharerPeerId: null,
      sourceKind: null,
      sourceDisplayId: null,
      displayWidth: 0,
      displayHeight: 0,
      hasAudio: false,
      pendingSwap: null,
    };
    this.emitSnapshot();
  }

  async sendChatText(text: string): Promise<string> {
    if (text.length > 2000) throw makeError("LL_E_CHAT_TEXT_TOO_LONG");
    const msgId = `msg-${Date.now()}-${Math.random().toString(16).slice(2, 6)}`;
    this.snapshot.chat.messages = [
      ...this.snapshot.chat.messages,
      {
        msgId,
        senderPeerId: this.snapshot.selfPeerId ?? "peer-self-01",
        sentAtMs: Date.now(),
        kind: "text",
        text,
        status: "sent",
      },
    ];
    this.emitSnapshot();
    return msgId;
  }

  async sendChatImage(bytes: Uint8Array, mime: string): Promise<string> {
    if (bytes.byteLength > 10 * 1024 * 1024) {
      throw makeError("LL_E_CHAT_IMAGE_TOO_LARGE");
    }
    if (!["image/png", "image/jpeg", "image/webp", "image/gif"].includes(mime)) {
      throw makeError("LL_E_CHAT_UNSUPPORTED_TYPE");
    }
    const msgId = `img-${Date.now()}-${Math.random().toString(16).slice(2, 6)}`;
    this.snapshot.chat.messages = [
      ...this.snapshot.chat.messages,
      {
        msgId,
        senderPeerId: this.snapshot.selfPeerId ?? "peer-self-01",
        sentAtMs: Date.now(),
        kind: "image",
        image: { width: 1280, height: 720, fullAvailable: true },
        status: "sent",
      },
    ];
    this.emitSnapshot();
    return msgId;
  }

  async retryOrDeleteChat(msgId: string, action: "retry" | "delete"): Promise<void> {
    if (action === "delete") {
      this.snapshot.chat.messages = this.snapshot.chat.messages.filter(
        (m) => m.msgId !== msgId,
      );
    } else {
      this.snapshot.chat.messages = this.snapshot.chat.messages.map((m) =>
        m.msgId === msgId ? { ...m, status: "sent" } : m,
      );
    }
    this.emitSnapshot();
  }

  async setFocus(
    focused: boolean,
    relativeMouse: boolean,
    smartCrossOsMap?: boolean,
  ): Promise<AppUiSnapshot> {
    if (this.snapshot.localControl.viewMode === "l3b_active" && !focused) {
      this.snapshot.localControl.viewMode = "l3a_standby";
      this.snapshot.localControl.relativeMouseLocked = false;
      if (typeof smartCrossOsMap === "boolean") {
        this.snapshot.localControl.smartCrossOsMap = smartCrossOsMap;
      }
      this.emitSnapshot();
    } else if (
      (this.snapshot.localControl.viewMode === "l3a_standby" ||
        this.snapshot.localControl.viewMode === "l3b_active") &&
      focused
    ) {
      this.snapshot.localControl.viewMode = "l3b_active";
      this.snapshot.localControl.relativeMouseLocked = relativeMouse;
      if (relativeMouse) {
        this.snapshot.localControl.smartCrossOsMap = false;
      } else if (typeof smartCrossOsMap === "boolean") {
        this.snapshot.localControl.smartCrossOsMap = smartCrossOsMap;
      }
      this.emitSnapshot();
    }
    return structuredClone(this.snapshot);
  }

  async ctrlRequest(params: {
    targetPeerId: string;
    requestedScope: number;
  }): Promise<AppUiSnapshot> {
    const coord = this.snapshot.coord;
    const selfId = this.snapshot.selfPeerId;
    if (!coord || !selfId) throw makeError("LL_E_INVALID_STATE");
    if (
      coord.share.status === "active" &&
      coord.share.sharerPeerId !== params.targetPeerId
    ) {
      throw makeError("LL_E_CTRL_CONFLICT_SHARER");
    }
    coord.stateEpoch += 1;
    coord.control.status = "pending";
    coord.control.pendingRequest = {
      requestId: `req-${Date.now()}-${Math.random().toString(16).slice(2, 6)}`,
      requesterPeerId: selfId,
      targetPeerId: params.targetPeerId,
      requestedScope: params.requestedScope,
      expiresAtMs: Date.now() + 30_000,
    };
    this.snapshot.localControl.viewMode = "requesting";
    this.emitSnapshot();
    return structuredClone(this.snapshot);
  }

  async ctrlCancel(requestId: string): Promise<AppUiSnapshot> {
    const coord = this.snapshot.coord;
    if (coord && coord.control.pendingRequest?.requestId === requestId) {
      coord.stateEpoch += 1;
      coord.control.status = "none";
      coord.control.pendingRequest = null;
      this.snapshot.localControl.viewMode = "none";
      this.emitSnapshot();
    }
    return structuredClone(this.snapshot);
  }

  async ctrlDecide(params: {
    requestId: string;
    decision: ControlDecision;
    grantedScope: number;
    displayId?: string | null;
    blockFuture?: boolean;
  }): Promise<AppUiSnapshot> {
    const coord = this.snapshot.coord;
    const selfId = this.snapshot.selfPeerId;
    if (!coord || !selfId) throw makeError("LL_E_INVALID_STATE");
    const pending = coord.control.pendingRequest;
    if (!pending || pending.requestId !== params.requestId) {
      throw makeError("LL_E_INVALID_STATE");
    }

    if (params.decision === "reject") {
      if (params.blockFuture) {
        this.blockedRequesters.add(pending.requesterPeerId);
      }
      coord.control.status = "none";
      coord.control.pendingRequest = null;
      this.snapshot.localControl.viewMode = "none";
    } else if (params.decision === "downgrade_share_only") {
      coord.control.status = "none";
      coord.control.pendingRequest = null;
      this.snapshot.localControl.viewMode = "none";
      if (coord.share.status === "idle") {
        await this.startShare({
          presetId: this.settings.audio.defaultSharePreset,
          sourceKind: "display",
          sourceId: params.displayId ?? "display-1",
          withAudio: true,
        });
      }
    } else if (params.decision === "approve") {
      if (
        (params.grantedScope & ~pending.requestedScope) !== 0 ||
        params.grantedScope === CONTROL_SCOPE_NONE
      ) {
        throw makeError("LL_E_CTRL_PRIVILEGE_ESCALATION");
      }
      if ((params.grantedScope & CONTROL_SCOPE_KM) !== 0 && !params.displayId) {
        throw makeError("LL_E_CTRL_WINDOW_ONLY_DENY");
      }
      if (coord.share.status === "idle") {
        await this.startShare({
          presetId: this.settings.audio.defaultSharePreset,
          sourceKind: "display",
          sourceId: params.displayId ?? "display-1",
          withAudio: true,
        });
      }
      coord.control.status = "active";
      coord.control.controlEpoch += 1;
      coord.control.hostPeerId = selfId;
      coord.control.controllerPeerId = pending.requesterPeerId;
      coord.control.grantedScope = params.grantedScope;
      coord.control.pendingRequest = null;
      this.snapshot.canRevealKey = false;
      this.snapshot.localControl.viewMode = "host_active";
    }
    coord.stateEpoch += 1;
    this.emitSnapshot();
    return structuredClone(this.snapshot);
  }

  async ctrlGrantDirect(params: {
    controllerPeerId: string;
    grantedScope: number;
    displayId?: string | null;
  }): Promise<AppUiSnapshot> {
    if ((params.grantedScope & CONTROL_SCOPE_KM) !== 0 && !params.displayId) {
      throw makeError("LL_E_CTRL_WINDOW_ONLY_DENY");
    }
    const coord = this.snapshot.coord;
    const selfId = this.snapshot.selfPeerId;
    if (!coord || !selfId) throw makeError("LL_E_INVALID_STATE");
    coord.stateEpoch += 1;
    coord.control.status = "active";
    coord.control.controlEpoch += 1;
    coord.control.hostPeerId = selfId;
    coord.control.controllerPeerId = params.controllerPeerId;
    coord.control.grantedScope = params.grantedScope;
    coord.control.pendingRequest = null;
    this.snapshot.canRevealKey = false;
    this.snapshot.localControl.viewMode = "host_active";
    this.emitSnapshot();
    return structuredClone(this.snapshot);
  }

  async ctrlPause(): Promise<AppUiSnapshot> {
    const coord = this.snapshot.coord;
    if (!coord) throw makeError("LL_E_INVALID_STATE");
    if (coord.control.hostPeerId !== this.snapshot.selfPeerId) {
      throw makeError("LL_E_CTRL_HOST_ONLY");
    }
    coord.stateEpoch += 1;
    coord.control.controlEpoch += 1;
    coord.control.status = "paused";
    this.snapshot.localControl.viewMode = "host_paused";
    this.emitSnapshot();
    return structuredClone(this.snapshot);
  }

  async ctrlResume(): Promise<AppUiSnapshot> {
    const coord = this.snapshot.coord;
    if (!coord) throw makeError("LL_E_INVALID_STATE");
    if (coord.control.hostPeerId !== this.snapshot.selfPeerId) {
      throw makeError("LL_E_CTRL_HOST_ONLY");
    }
    coord.stateEpoch += 1;
    coord.control.controlEpoch += 1;
    coord.control.status = "active";
    this.snapshot.localControl.viewMode = "host_active";
    this.emitSnapshot();
    return structuredClone(this.snapshot);
  }

  async ctrlRevokeOnly(): Promise<AppUiSnapshot> {
    const coord = this.snapshot.coord;
    if (coord) {
      coord.stateEpoch += 1;
      coord.control = {
        status: "none",
        controlEpoch: coord.control.controlEpoch + 1,
        hostPeerId: null,
        controllerPeerId: null,
        grantedScope: CONTROL_SCOPE_NONE,
        gamepadSlots: [],
        pendingRequest: null,
      };
    }
    this.snapshot.localControl.viewMode = "none";
    this.snapshot.localControl.relativeMouseLocked = false;
    this.snapshot.localControl.miniPillVisible = false;
    this.emitSnapshot();
    return structuredClone(this.snapshot);
  }

  async ctrlStopAll(): Promise<AppUiSnapshot> {
    await this.ctrlRevokeOnly();
    await this.stopShare();
    this.snapshot.localControl.emergencyStillSharingBanner = false;
    this.emitSnapshot();
    return structuredClone(this.snapshot);
  }

  async ctrlDismissEmergencyBanner(): Promise<AppUiSnapshot> {
    this.snapshot.localControl.emergencyStillSharingBanner = false;
    this.emitSnapshot();
    return structuredClone(this.snapshot);
  }

  async setViewerPreset(maxPresetId: QualityPresetId): Promise<AppUiSnapshot> {
    this.snapshot.localShare.viewerMaxPreset = maxPresetId;
    this.emitSnapshot();
    return structuredClone(this.snapshot);
  }

  async sendCtrlInput(event: CtrlInputEvent): Promise<void> {
    this.inputLog.push(event);
    if (this.inputLog.length > 200) {
      this.inputLog.shift();
    }
  }

  async exportSanitizedDiag(): Promise<string> {
    return JSON.stringify(
      {
        schemaVersion: 1,
        generatedAtUtc: new Date().toISOString(),
        app: { version: "1.0.0", os: "macos", osVersion: "15.2", arch: "aarch64" },
        room: {
          inRoom: this.snapshot.phase === "active",
          peerCount: this.snapshot.coord?.peers.length ?? 0,
          shareActive: this.snapshot.coord?.share.status === "active",
        },
        timeline: [],
      },
      null,
      2,
    );
  }
}

const mockBackend = new MockDesktopBackend();

export const ipcClient = {
  // --- Events ---
  async onStateSnapshot(cb: SnapshotListener): Promise<UnlistenFn> {
    if (!isTauriRuntime()) return mockBackend.onSnapshot(cb);
    return listen<AppUiSnapshot>("ll://state_snapshot", (e) => cb(e.payload));
  },

  async onAudioLevels(cb: AudioLevelsListener): Promise<UnlistenFn> {
    if (!isTauriRuntime()) return mockBackend.onAudioLevels(cb);
    return listen<AudioLevelsPayload>("ll://audio_levels", (e) => cb(e.payload));
  },

  async onMediaStats(cb: MediaStatsListener): Promise<UnlistenFn> {
    if (!isTauriRuntime()) return mockBackend.onMediaStats(cb);
    return listen<MediaStatsPayload>("ll://media_stats", (e) => cb(e.payload));
  },

  async onEntryEvents(handlers: {
    waiting: (payload: EntryWaitingPayload) => void;
    request: (payload: EntryRequestPayload) => void;
    rejected: (payload: EntryRejectedPayload) => void;
    resolved: (payload: EntryResolvedPayload) => void;
    error: (payload: { code?: string }) => void;
  }): Promise<UnlistenFn> {
    if (!isTauriRuntime()) return () => {};
    const unlisteners: UnlistenFn[] = [];
    try {
      unlisteners.push(await listen<EntryWaitingPayload>("ll://entry_waiting", (e) => handlers.waiting(e.payload)));
      unlisteners.push(await listen<EntryRequestPayload>("ll://entry_request", (e) => handlers.request(e.payload)));
      unlisteners.push(await listen<EntryRejectedPayload>("ll://entry_rejected", (e) => handlers.rejected(e.payload)));
      unlisteners.push(await listen<EntryResolvedPayload>("ll://entry_resolved", (e) => handlers.resolved(e.payload)));
      unlisteners.push(await listen<{ code?: string }>("ll://signaling_error", (e) => handlers.error(e.payload)));
    } catch (err) {
      unlisteners.forEach((fn) => fn());
      throw err;
    }
    return () => unlisteners.forEach((fn) => fn());
  },

  async roomEntryDecide(requestId: string, decision: "approve" | "deny"): Promise<void> {
    if (!isTauriRuntime()) throw new Error("入房审批需要真实房间");
    await invoke("room_entry_decide", { requestId, decision });
  },

  // --- Bootstrap & Settings ---
  async appGetBootstrap(): Promise<BootstrapPayload> {
    if (!isTauriRuntime()) return mockBackend.bootstrap();
    return invoke<BootstrapPayload>("app_get_bootstrap");
  },

  async settingsUpdate(patch: LocalSettingsPatch): Promise<LocalSettings> {
    if (!isTauriRuntime()) return mockBackend.updateSettings(patch);
    return invoke<LocalSettings>("settings_update", { patch });
  },

  async windowSetFullscreen(enabled: boolean): Promise<boolean> {
    if (!isTauriRuntime()) return enabled;
    return invoke<boolean>("window_set_fullscreen", { enabled });
  },

  async onWindowFullscreen(cb: (actual: boolean) => void): Promise<UnlistenFn> {
    if (!isTauriRuntime()) return () => {};
    return listen<boolean>("ll://window_fullscreen", (e) => cb(e.payload));
  },

  // --- Room & Key ---
  async roomGenerateKey(): Promise<string> {
    if (!isTauriRuntime()) return mockBackend.generateKey();
    return invoke<string>("room_generate_key");
  },

  async roomJoin(params: { rawKey: string; nickname?: string; inviteCode?: string }): Promise<void> {
    if (!isTauriRuntime()) {
      if (params.inviteCode) throw new Error("浏览器预览不支持真实邀请码");
      return mockBackend.joinRoom(params.rawKey, params.nickname);
    }
    await invoke("room_join", params);
  },

  async roomCancelJoin(): Promise<void> {
    if (!isTauriRuntime()) return mockBackend.cancelJoin();
    await invoke("room_cancel_join");
  },

  async roomLeave(keepKey: boolean): Promise<string | null> {
    if (!isTauriRuntime()) return mockBackend.leaveRoom(keepKey);
    const res = await invoke<{ uiSnapshot: AppUiSnapshot; keptKey?: string | null }>(
      "room_leave",
      { keepKey },
    );
    return res.keptKey ?? null;
  },

  async roomResetReconnect(): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("room_reset_reconnect");
  },

  async roomRevealKey(): Promise<string> {
    if (!isTauriRuntime()) return mockBackend.revealKey();
    const res = await invoke<{ rawKey: string; expiresInMs: number }>("room_reveal_key");
    return res.rawKey;
  },

  // --- Audio ---
  async audioSetMuted(muted: boolean): Promise<void> {
    if (!isTauriRuntime()) return mockBackend.setMuted(muted);
    await invoke("audio_set_muted", { muted });
  },

  async audioListDevices(): Promise<AudioDeviceList> {
    if (!isTauriRuntime()) return mockBackend.listAudioDevices();
    return invoke<AudioDeviceList>("audio_list_devices");
  },

  async audioSpeakerTest(): Promise<void> {
    if (!isTauriRuntime()) throw new Error("扬声器本地测试需要原生桌面应用");
    await invoke("audio_speaker_test");
  },

  async audioMicTestStart(): Promise<MicTestStatus> {
    if (!isTauriRuntime()) throw new Error("麦克风本地自测需要原生桌面应用");
    return invoke<MicTestStatus>("audio_mic_test_start");
  },

  async audioMicTestStop(): Promise<MicTestStatus> {
    if (!isTauriRuntime()) return { running: false, rms: 0, peak: 0, samples: 0 };
    return invoke<MicTestStatus>("audio_mic_test_stop");
  },

  async audioMicTestStatus(): Promise<MicTestStatus> {
    if (!isTauriRuntime()) return { running: false, rms: 0, peak: 0, samples: 0 };
    return invoke<MicTestStatus>("audio_mic_test_status");
  },

  async audioSetDevices(params: {
    inputId?: string | null;
    outputId?: string | null;
    macAppPid?: number | null;
  }): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("audio_set_devices", params);
  },

  async audioSetGains(params: {
    peerVolumes?: Record<string, number>;
    peerMuted?: Record<string, boolean>;
    sendShareGain?: number;
    recvShareGain?: number;
  }): Promise<void> {
    if (!isTauriRuntime()) return mockBackend.setGains(params);
    await invoke("audio_set_gains", params);
  },

  // --- Chat ---
  async chatSendText(text: string): Promise<string> {
    if (!isTauriRuntime()) return mockBackend.sendChatText(text);
    return invoke<string>("chat_send_text", { text });
  },

  async chatSendImage(params: {
    filePath?: string;
    bytes?: Uint8Array;
    mime: string;
  }): Promise<string> {
    if (!isTauriRuntime()) {
      return mockBackend.sendChatImage(params.bytes ?? new Uint8Array(0), params.mime);
    }
    return invoke<string>("chat_send_image", {
      filePath: params.filePath,
      bytes: params.bytes ? Array.from(params.bytes) : undefined,
      mime: params.mime,
    });
  },

  async chatRetryOrDelete(msgId: string, action: "retry" | "delete"): Promise<void> {
    if (!isTauriRuntime()) return mockBackend.retryOrDeleteChat(msgId, action);
    await invoke("chat_retry_or_delete", { msgId, action });
  },

  async chatSaveImage(msgId: string): Promise<string | null> {
    if (!isTauriRuntime()) return null;
    return invoke<string | null>("chat_save_image", { msgId });
  },

  // --- Screen Share & Video Channel ---
  async shareListSources(): Promise<CaptureSourceInfo[]> {
    if (!isTauriRuntime()) return mockBackend.listCaptureSources();
    return invoke<CaptureSourceInfo[]>("share_list_sources");
  },

  async shareStart(params: {
    presetId: QualityPresetId;
    sourceKind: ShareSourceKind;
    sourceId: string;
    withAudio: boolean;
    macAppPid?: number | null;
  }): Promise<void> {
    if (!isTauriRuntime()) return mockBackend.startShare(params);
    await invoke("share_start", params);
  },

  async shareSwitchSource(params: {
    sourceKind: ShareSourceKind;
    sourceId: string;
    withAudio: boolean;
    macAppPid?: number | null;
  }): Promise<void> {
    if (!isTauriRuntime()) {
      return mockBackend.switchShareSource(params);
    }
    await invoke("share_switch_source", params);
  },

  async shareSetSenderPreset(presetId: QualityPresetId): Promise<void> {
    if (!isTauriRuntime()) return mockBackend.setSenderPreset(presetId);
    await invoke("share_set_sender_preset", { presetId });
  },

  async shareStop(): Promise<void> {
    if (!isTauriRuntime()) return mockBackend.stopShare();
    await invoke("share_stop");
  },

  async shareSwapRequest(targetShareEpoch: number): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("share_swap_request", { targetShareEpoch });
  },

  async shareSwapDecide(swapId: string, decision: "approve" | "reject"): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("share_swap_decide", { swapId, decision });
  },

  async shareSwapCommit(params: {
    swapId: string;
    presetId: QualityPresetId;
    sourceKind: ShareSourceKind;
    sourceId: string;
    withAudio: boolean;
    macAppPid?: number | null;
  }): Promise<void> {
    if (!isTauriRuntime()) return mockBackend.startShare(params);
    await invoke("share_swap_commit", params);
  },

  async shareSwapCancel(swapId: string): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("share_swap_cancel", { swapId });
  },

  async shareTakeoverCoord(): Promise<void> {
    if (!isTauriRuntime()) return mockBackend.stopShare();
    await invoke("share_takeover_coord");
  },

  async shareSetViewerPreset(maxPresetId: QualityPresetId): Promise<void> {
    if (!isTauriRuntime()) {
      await mockBackend.setViewerPreset(maxPresetId);
      return;
    }
    await invoke("share_set_viewer_preset", { maxPresetId });
  },

  async attachVideoChannel(
    onPacket: VideoPacketListener,
    shareEpoch: number,
    onMalformed?: () => void,
    onFlow?: (stats: VideoIpcFlowStats | null, recovery?: "reattaching" | "exhausted") => void,
    getRendererSample?: () => ReturnType<typeof import("../renderer/WebCodecsCanvas").getVideoRendererLatencyDiagnostics>,
  ): Promise<UnlistenFn> {
    if (!isTauriRuntime()) {
      return mockBackend.attachVideo(onPacket);
    }
    interface Attachment {
      channel: Channel<unknown>;
      subscription: number | null;
      consumed: number;
      acknowledged: number;
      polling: boolean;
      lastPoll: number;
      lastTelemetry: number;
    }
    let active: Attachment | null = null;
    let disposed = false;
    let reconnecting = false;
    let recoveries = 0;
    let recoveryExhausted = false;
    let lastReconnectAt = 0;
    const detach = async (item: Attachment) => {
      item.channel.onmessage = () => {};
      if (item.subscription !== null) {
        await invoke("video_detach_channel", { subscription: item.subscription }).catch(() => {
          console.warn("Video IPC detach failed");
        });
      }
    };
    const open = async () => {
      const channel = new Channel<unknown>();
      const item: Attachment = { channel, subscription: null, consumed: 0, acknowledged: 0, polling: false, lastPoll: 0, lastTelemetry: 0 };
      active = item;
      channel.onmessage = (raw) => {
        if (disposed || active !== item) return;
        try {
          const bytes = normalizeVideoChannelPacket(raw);
          if (bytes) onPacket(bytes);
          else onMalformed?.();
        } catch {
          // Never let a consumer exception prevent Tauri from advancing its
          // strict Channel index, otherwise later frames cannot be delivered.
          try { onMalformed?.(); } catch { /* recovery is best effort */ }
        } finally {
          // Consume when parse/decoder admission finishes (including an
          // intentional discard), never wait for display of a delta frame.
          item.consumed++;
          if (item.consumed - item.acknowledged >= 2) void poll(item);
        }
      };
      try {
        item.subscription = await invoke<number>("video_attach_channel", { shareEpoch, onFrame: channel });
      } catch (error) {
        if (active === item) active = null;
        channel.onmessage = () => {};
        throw error;
      }
      if (disposed || active !== item) {
        await detach(item);
      } else if (item.consumed > item.acknowledged) {
        void poll(item);
      }
    };
    const reconnect = async () => {
      if (disposed || reconnecting || recoveryExhausted || Date.now() - lastReconnectAt < VIDEO_REATTACH_COOLDOWN_MS) return;
      if (recoveries >= VIDEO_MAX_AUTO_REATTACH) {
        // A missing fetch may leave a raw body in Tauri's WebView queue. Bound
        // the total number of abandoned subscriptions, not only each window.
        recoveryExhausted = true;
        const previous = active;
        active = null;
        if (previous) void detach(previous);
        onFlow?.(null, "exhausted");
        return;
      }
      reconnecting = true;
      recoveries++;
      lastReconnectAt = Date.now();
      const previous = active;
      active = null;
      onFlow?.(null, "reattaching"); // Fence old decoder outputs immediately.
      try {
        if (previous) await detach(previous);
        if (!disposed) await open();
      } catch {
        // The bounded timer may retry; never spin through channel recreation.
      } finally {
        reconnecting = false;
      }
    };
    async function poll(item: Attachment) {
      if (disposed || active !== item || item.polling || item.subscription === null) return;
      if (item.consumed === item.acknowledged && Date.now() - item.lastPoll < VIDEO_IDLE_POLL_MS) return;
      item.lastPoll = Date.now();
      item.polling = true;
      const consumed = item.consumed;
      let completed = false;
      try {
        const sampleDue = Date.now() - item.lastTelemetry >= VIDEO_TELEMETRY_INTERVAL_MS;
        const renderer = sampleDue ? getRendererSample?.() ?? null : null;
        const stats = await invoke<VideoIpcFlowStats>("video_ack_channel", { shareEpoch, subscription: item.subscription, consumed, renderer });
        if (disposed || active !== item) return;
        item.acknowledged = consumed;
        if (sampleDue) item.lastTelemetry = Date.now();
        completed = true;
        onFlow?.(stats);
        if (stats.needsReattach) void reconnect();
      } catch {
        // Old room/epoch or detached subscription: do not recreate on an
        // unverified authority transition. A valid ACK result drives recovery.
      } finally {
        item.polling = false;
        // A cumulative ACK can be in flight while several newer frames are
        // admitted. Flush those immediately on success instead of waiting for
        // another pair of packets or the periodic timer. Failed ACKs remain
        // timer-driven to avoid a tight retry loop.
        if (completed && !disposed && active === item && item.consumed > item.acknowledged) {
          queueMicrotask(() => { void poll(item); });
        }
      }
    }
    await open();
    const timer = setInterval(() => {
      if (recoveryExhausted) return;
      if (active) void poll(active);
      else if (!reconnecting) void reconnect();
    }, VIDEO_ACK_INTERVAL_MS);
    return () => {
      disposed = true;
      clearInterval(timer);
      const previous = active;
      active = null;
      if (previous) void detach(previous);
    };
  },

  async localPreview(shareEpoch: number): Promise<Uint8Array | null> {
    if (!isTauriRuntime()) return null;
    return normalizeVideoChannelPacket(await invoke<unknown>("video_local_preview", { shareEpoch }));
  },

  async videoRequestKeyframe(shareEpoch: number): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("video_request_keyframe", { shareEpoch });
  },

  // --- Safe Remote Control ---
  async ctrlRequest(params: {
    targetPeerId: string;
    requestedScope: number;
  }): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) return mockBackend.ctrlRequest(params);
    return invoke<AppUiSnapshot>("ctrl_request", params);
  },

  async ctrlCancel(requestId: string): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) return mockBackend.ctrlCancel(requestId);
    return invoke<AppUiSnapshot>("ctrl_cancel", { requestId });
  },

  async ctrlDecide(params: {
    requestId: string;
    decision: ControlDecision;
    grantedScope: number;
    displayId?: string | null;
    blockFuture?: boolean;
  }): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) return mockBackend.ctrlDecide(params);
    return invoke<AppUiSnapshot>("ctrl_decide", params);
  },

  async ctrlGrantDirect(params: {
    controllerPeerId: string;
    grantedScope: number;
    displayId?: string | null;
  }): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) return mockBackend.ctrlGrantDirect(params);
    return invoke<AppUiSnapshot>("ctrl_grant_direct", params);
  },

  async ctrlSetFocus(params: {
    focused: boolean;
    relativeMouse: boolean;
    smartCrossOsMap?: boolean;
    binding: ControllerFocusStamp | null;
  }): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) {
      return mockBackend.setFocus(
        params.focused,
        params.relativeMouse,
        params.smartCrossOsMap,
      );
    }
    return invoke<AppUiSnapshot>("ctrl_set_focus", params);
  },

  async ctrlPause(): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) return mockBackend.ctrlPause();
    return invoke<AppUiSnapshot>("ctrl_pause");
  },

  async ctrlResume(): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) return mockBackend.ctrlResume();
    return invoke<AppUiSnapshot>("ctrl_resume");
  },

  async ctrlRevokeOnly(): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) return mockBackend.ctrlRevokeOnly();
    return invoke<AppUiSnapshot>("ctrl_revoke_only");
  },

  async ctrlStopAll(): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) return mockBackend.ctrlStopAll();
    return invoke<AppUiSnapshot>("ctrl_stop_all");
  },

  async ctrlReportDecoderStall(stalledMs: number): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) return mockBackend.setFocus(false, false);
    return invoke<AppUiSnapshot>("ctrl_report_decoder_stall", { stalledMs });
  },

  async ctrlDismissEmergencyBanner(): Promise<AppUiSnapshot | void> {
    if (!isTauriRuntime()) return mockBackend.ctrlDismissEmergencyBanner();
    return invoke<AppUiSnapshot>("ctrl_dismiss_emergency_banner");
  },

  async ctrlSendInput(event: CtrlInputEvent): Promise<void> {
    if (!isTauriRuntime()) {
      return mockBackend.sendCtrlInput(event);
    }
    await invoke("ctrl_send_input", { event });
  },

  // --- Diagnostics, Permissions & Updater ---
  async diagExportSanitized(mode: "clipboard" | "saveFile", videoLatency?: ReturnType<typeof import("../renderer/WebCodecsCanvas").getVideoRendererLatencyDiagnostics>): Promise<string | null> {
    const res = isTauriRuntime()
      ? await invoke<{ json: string; savedPath?: string | null }>("diag_export_sanitized", { mode, frontendLatency: getControllerInputDiagnostics(), videoLatency: videoLatency ?? null })
      : { json: await mockBackend.exportSanitizedDiag(), savedPath: null };
    if (mode === "saveFile") return res.savedPath ?? null;
    if (typeof navigator === "undefined" || !navigator.clipboard) throw new Error("Clipboard unavailable");
    await navigator.clipboard.writeText(res.json);
    return res.json;
  },

  async permCheckAll(): Promise<PermissionsState> {
    if (!isTauriRuntime()) {
      return { mic: "granted", screen: "granted", accessibility: "unknown" };
    }
    return invoke<PermissionsState>("perm_check_all");
  },

  async permRequestScreen(): Promise<PermissionsState["screen"]> {
    if (!isTauriRuntime()) return "granted";
    return invoke<PermissionsState["screen"]>("perm_request_screen");
  },

  async permRequestAccessibility(): Promise<PermissionsState["accessibility"]> {
    if (!isTauriRuntime()) return "unknown";
    return invoke<PermissionsState["accessibility"]>("perm_request_accessibility");
  },

  async permOpenSettings(kind: "mic" | "screen" | "accessibility"): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("perm_open_settings", { kind });
  },

  async updaterCheck(channel?: UpdateChannel): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("updater_check", { channel });
  },

  async updaterDownload(): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("updater_download");
  },

  async updaterCancel(): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("updater_cancel");
  },

  async updaterInstall(confirmedInRoom = false): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("updater_install", { confirmedInRoom });
  },

  // --- Wave 3 Extensions (Gamepad, File Transfer, Ping Probe, Invites, Crash Reports) ---
  async gamepadGetSlots(): Promise<
    Array<{
      slot: number;
      peerId: string;
      controlEpoch: number;
      lastSeq?: number | null;
      lastActivityMs: number;
    }>
  > {
    if (!isTauriRuntime()) return [];
    return invoke("gamepad_get_slots");
  },

  async gamepadRevokeSlot(slot: number): Promise<
    Array<{
      slot: number;
      peerId: string;
      controlEpoch: number;
      lastSeq?: number | null;
      lastActivityMs: number;
    }>
  > {
    if (!isTauriRuntime()) return [];
    return invoke("gamepad_revoke_slot", { slot });
  },

  async toolsSetFileTransferEnabled(peerId: string, enabled: boolean): Promise<boolean> {
    if (!isTauriRuntime()) return false;
    return invoke<boolean>("tools_set_file_transfer_enabled", { peerId, enabled });
  },

  async toolsV3Status(): Promise<NativeV3Status | null> {
    if (!isTauriRuntime()) return null;
    return invoke<NativeV3Status>("tools_v3_status");
  },
  async onV3Changed(cb: () => void): Promise<UnlistenFn> {
    if (!isTauriRuntime()) return () => {};
    return listen("ll://v3_changed", cb);
  },
  async toolsFileOffer(peerId: string, anonymizeName: boolean): Promise<boolean> {
    if (!isTauriRuntime()) throw new Error("文件互传需要真实房间");
    return invoke<boolean>("tools_file_offer", { peerId, anonymizeName });
  },
  async toolsFileDecide(peerId: string, transferId: string, accept: boolean): Promise<void> {
    if (!isTauriRuntime()) throw new Error("文件互传需要真实房间");
    await invoke("tools_file_decide", { peerId, transferId, accept });
  },
  async toolsFileSave(peerId: string, transferId: string, warningAccepted: boolean): Promise<boolean> {
    if (!isTauriRuntime()) throw new Error("保存文件需要真实房间");
    return invoke<boolean>("tools_file_save", { peerId, transferId, warningAccepted });
  },
  async toolsPingRequest(peerId: string): Promise<void> {
    if (!isTauriRuntime()) throw new Error("延迟探测需要真实房间");
    await invoke("tools_ping_request", { peerId });
  },
  async toolsPingDecide(peerId: string, accept: boolean): Promise<void> {
    if (!isTauriRuntime()) throw new Error("延迟探测需要真实房间");
    await invoke("tools_ping_decide", { peerId, accept });
  },

  async toolsPingDisconnect(): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("tools_ping_disconnect");
  },

  async crashListReports(): Promise<
    Array<{
      id: string;
      createdAtMs: number;
      appVersion: string;
      platform: string;
      panicLocation: string;
      sanitizedMessage: string;
      backtraceFrames: string[];
    }>
  > {
    if (!isTauriRuntime()) return [];
    return invoke("crash_list_reports");
  },

  async crashClearReports(): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("crash_clear_reports");
  },

  async inviteList(): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("invite_list");
  },

  async inviteCreate(params: {
    ttlSec: number;
    maxUses: number;
    requireApproval: boolean;
  }): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("invite_create", params);
  },

  async inviteRevoke(code: string): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("invite_revoke", { code });
  },

  async roomApprovalConfig(enabled: boolean): Promise<void> {
    if (!isTauriRuntime()) return;
    await invoke("room_approval_config", { enabled });
  },

  async onInviteState(
    cb: (payload: {
      entryApprovalEnabled: boolean;
      invites: Array<{
        code: string;
        createdAtMs: number;
        expiresAtMs: number;
        maxUses: number;
        uses: number;
        requireApproval: boolean;
      }>;
    }) => void,
  ): Promise<UnlistenFn> {
    if (!isTauriRuntime()) return () => {};
    return listen("ll://invite_state", (e) =>
      cb(
        e.payload as {
          entryApprovalEnabled: boolean;
          invites: Array<{
            code: string;
            createdAtMs: number;
            expiresAtMs: number;
            maxUses: number;
            uses: number;
            requireApproval: boolean;
          }>;
        },
      ),
    );
  },
};
