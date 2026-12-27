export type PeerId = string;
export type Platform = "windows" | "macos";
export type ThemeMode = "system" | "light" | "dark";

export type QualityPresetId =
  | "office_1080p30"
  | "game_720p60"
  | "game_1080p60"
  | "high_1440p60"
  | "ultra_4k60"
  | "saver_720p30";

export interface QualityPresetSpec {
  id: QualityPresetId;
  labelZh: string;
  shortLabel: string;
  width: number;
  height: number;
  fps: number;
  maxBitrateKbps: number;
  minBitrateKbps: number;
}

export const QUALITY_PRESETS: readonly QualityPresetSpec[] = [
  {
    id: "office_1080p30",
    labelZh: "普通屏幕 · 1080p30",
    shortLabel: "1080p30",
    width: 1920,
    height: 1080,
    fps: 30,
    maxBitrateKbps: 6000,
    minBitrateKbps: 800,
  },
  {
    id: "game_720p60",
    labelZh: "游戏流畅 · 720p60",
    shortLabel: "720p60",
    width: 1280,
    height: 720,
    fps: 60,
    maxBitrateKbps: 4500,
    minBitrateKbps: 1000,
  },
  {
    id: "game_1080p60",
    labelZh: "游戏低延迟 · 1080p60",
    shortLabel: "1080p60",
    width: 1920,
    height: 1080,
    fps: 60,
    maxBitrateKbps: 8000,
    minBitrateKbps: 1500,
  },
  {
    id: "high_1440p60",
    labelZh: "高画质 · 1440p60",
    shortLabel: "1440p60",
    width: 2560,
    height: 1440,
    fps: 60,
    maxBitrateKbps: 10000,
    minBitrateKbps: 2000,
  },
  {
    id: "ultra_4k60",
    labelZh: "超清 · 4K60",
    shortLabel: "4K60",
    width: 3840,
    height: 2160,
    fps: 60,
    maxBitrateKbps: 12000,
    minBitrateKbps: 2500,
  },
  {
    id: "saver_720p30",
    labelZh: "弱网省流 · 720p30",
    shortLabel: "720p30",
    width: 1280,
    height: 720,
    fps: 30,
    maxBitrateKbps: 1200,
    minBitrateKbps: 350,
  },
] as const;

export function getPresetSpec(id: QualityPresetId): QualityPresetSpec {
  return QUALITY_PRESETS.find((p) => p.id === id) ?? QUALITY_PRESETS[0];
}

export interface PeerCapabilities {
  canShareAudio: boolean;
  canBeControlledKm: boolean;
  canBeControlledGamepad: boolean;
  canDecodeHevc: boolean;
  appVersion: string;
}

export interface PeerSummary {
  peerId: PeerId;
  avatarSlot: number;
  nickname: string;
  platform: Platform;
  capabilities: PeerCapabilities;
  voiceMuted: boolean;
  joinedAtMs: number;
}

export type ShareSourceKind = "display" | "window";

export interface PendingSwapState {
  swapId: string;
  requesterPeerId: PeerId;
  expiresAtMs: number;
  approved: boolean;
}

export interface ShareCoordState {
  status: "idle" | "active";
  shareEpoch: number;
  sharerPeerId: PeerId | null;
  presetId: QualityPresetId;
  sourceKind: ShareSourceKind | null;
  sourceDisplayId: string | null;
  displayWidth: number;
  displayHeight: number;
  hasAudio: boolean;
  pendingSwap: PendingSwapState | null;
}

export interface PendingControlRequest {
  requestId: string;
  requesterPeerId: PeerId;
  targetPeerId: PeerId;
  requestedScope: number;
  expiresAtMs: number;
}

export interface GamepadSlotAssignment {
  slot: number;
  peerId: PeerId;
}

export interface ControlCoordState {
  status: "none" | "pending" | "active" | "paused";
  controlEpoch: number;
  hostPeerId: PeerId | null;
  controllerPeerId: PeerId | null;
  grantedScope: number;
  gamepadSlots: GamepadSlotAssignment[];
  pendingRequest: PendingControlRequest | null;
}

export interface RoomCoordSnapshot {
  protoVersion: number;
  stateEpoch: number;
  coordinatorPeerId: PeerId;
  peers: PeerSummary[];
  share: ShareCoordState;
  control: ControlCoordState;
}

export type RoomPhase = "lobby" | "connecting" | "active" | "reconnecting";
export type MicPermState = "unknown" | "granted" | "denied" | "permanently_denied";

export type ControlViewMode =
  | "none"
  | "requesting"
  | "incoming_approval"
  | "l3a_standby"
  | "l3b_active"
  | "host_active"
  | "host_paused";

export const CONTROL_SCOPE_NONE = 0;
export const CONTROL_SCOPE_KM = 1;
export const CONTROL_SCOPE_GAMEPAD = 2;

export type ControlDecision = "approve" | "downgrade_share_only" | "reject";

export type RemoteMouseButton = "left" | "right" | "middle" | "x1" | "x2";

export type CtrlInputEvent =
  | {
      kind: "absMove";
      controlEpoch: number;
      seq: number;
      xNorm: number;
      yNorm: number;
    }
  | {
      kind: "relDelta";
      controlEpoch: number;
      seq: number;
      dx: number;
      dy: number;
    }
  | {
      kind: "mouseBtn";
      controlEpoch: number;
      seq: number;
      down: boolean;
      button: RemoteMouseButton;
      xNorm: number;
      yNorm: number;
    }
  | {
      kind: "wheel";
      controlEpoch: number;
      seq: number;
      dx: number;
      dy: number;
      xNorm: number;
      yNorm: number;
    }
  | {
      kind: "key";
      controlEpoch: number;
      seq: number;
      down: boolean;
      code: string;
      repeat: boolean;
      smartCrossOsMap: boolean;
    }
  | {
      kind: "imeCommit";
      controlEpoch: number;
      seq: number;
      text: string;
    };

export interface ChatImageMeta {
  width: number;
  height: number;
  fullAvailable: boolean;
}

export interface ChatMsgMeta {
  msgId: string;
  senderPeerId: PeerId;
  sentAtMs: number;
  kind: "text" | "image";
  text?: string;
  image?: ChatImageMeta;
  status: "sending" | "sent" | "failed";
}

export interface LocalVoiceUi {
  muted: boolean;
  micPerm: MicPermState;
  processingDegraded: string[];
  peerVolumes: Record<string, number>;
  peerMuted: Record<string, boolean>;
  sendShareGain: number;
  recvShareGain: number;
}

export interface LocalShareUi {
  hideLocalMirror: boolean;
  viewerMaxPreset: QualityPresetId | null;
  coordAnomaly: boolean;
}

export interface LocalControlUi {
  viewMode: ControlViewMode;
  focusGeneration?: number;
  relativeMouseLocked: boolean;
  smartCrossOsMap: boolean;
  emergencyStillSharingBanner: boolean;
  miniPillVisible: boolean;
}

export interface ChatUiState {
  canSend: boolean;
  messages: ChatMsgMeta[];
}

export type UpdaterStatusKind =
  | "idle"
  | "unconfigured"
  | "checking"
  | "available"
  | "downloading"
  | "ready"
  | "error";

export interface UpdaterUiState {
  status: UpdaterStatusKind;
  latestVersion?: string;
  downloadPct?: number;
  errorCode?: string;
  notesMd?: string;
  sizeBytes?: number;
}

export interface AppUiSnapshot {
  phase: RoomPhase;
  selfPeerId: PeerId | null;
  roomKeyMasked: string | null;
  canRevealKey: boolean;
  imgBaseUrl: string | null;
  coord: RoomCoordSnapshot | null;
  localVoice: LocalVoiceUi;
  localShare: LocalShareUi;
  localControl: LocalControlUi;
  chat: ChatUiState;
  updater: UpdaterUiState;
}

/** Optional telemetry: a preference is not evidence that a processing stage ran. */
export interface VoiceProcessingDiagnostics {
  aecActive?: boolean;
  nsActive?: boolean;
  agcActive?: boolean;
  rawRms?: number;
  processedRms?: number;
  processingMs?: number;
  clippedSamples?: number;
  renderReference?: boolean;
  delayKnown?: boolean;
  captureDropped?: number;
  captureQueueFull?: number;
  captureStale?: number;
  captureInvalidPcm?: number;
  captureNativeSendFailed?: number;
  referenceDropped?: number;
  referenceGapMs?: number | null;
  processorResets?: number;
  estimatedErleDb?: number;
  estimatedEchoDelayMs?: number;
  estimatedErlDb?: number;
  captureFrameAgeMs?: number;
  nativeCapture?: {
    callbackCount: number;
    inputSampleFrames: number;
    droppedSampleFrames: number;
    maxCallbackSampleFrames: number;
    sampleRate: number;
  };
  playout?: {
    mixerUnderrunEvents: number;
    mixerOverflowSamples: number;
    mixerClockDiscardedSamples: number;
    skippedClockTicks: number;
    deviceUnderrunSamples: number;
    deviceOverflowSamples: number;
    nativeReferenceDrops: number;
  };
  degraded?: boolean;
}

export interface MicTestStatus {
  running: boolean;
  rms: number;
  peak: number;
  samples: number;
}

export interface AudioLevelsPayload {
  roomSessionId?: string | null;
  selfRms: number;
  selfSpeaking: boolean;
  peerSpeaking: Record<string, boolean>;
  voiceProcessing?: VoiceProcessingDiagnostics;
}

export interface MediaIceRouteDetails {
  protocol: "udp" | "tcp" | "tls" | "unknown";
  localCandidateType: "host" | "srflx" | "prflx" | "relay" | "unknown";
  remoteCandidateType: "host" | "srflx" | "prflx" | "relay" | "unknown";
  relayProtocol: "udp" | "tcp" | "tls" | "unknown";
  txKbps?: number | null;
  rxKbps?: number | null;
  availableOutgoingKbps?: number | null;
}

export interface MediaEncoderDetails {
  encoderImplementation?: "video_toolbox" | "media_foundation" | "open_h264" | "other" | "unknown";
  powerEfficientEncoder?: boolean;
  qualityLimitationReason: "none" | "cpu" | "bandwidth" | "other";
  sourceWidth?: number | null;
  sourceHeight?: number | null;
  sourceFps?: number | null;
  encodedFps?: number | null;
  meanEncodeMs?: number | null;
  senderTargetFps?: number | null;
  senderAllocationKbps?: number | null;
  encoderTargetKbps?: number | null;
  senderScaleDown?: number | null;
  fpsBelowTarget?: boolean;
  inputPath?: "d3d11_nv12" | "cpu_i420" | "unknown" | string | null;
  fallbackActive?: boolean | null;
  fallbackReason?: string | null;
}

/** Metrics for one selected peer's microphone voice track, never a screen-audio total. */
export interface VoiceTransportDetails {
  txKbps?: number | null;
  rxKbps?: number | null;
  txLossPct?: number | null;
  rxLossPct?: number | null;
  rxJitterMs?: number | null;
  rxJitterBufferMs?: number | null;
  rxConcealedSamples?: number | null;
  txCodec?: "opus" | "other" | null;
  rxCodec?: "opus" | "other" | null;
  txRttMs?: number | null;
  txOpusFecSignaled?: boolean | null;
  rxOpusFecSignaled?: boolean | null;
  txOpusDtxSignaled?: boolean | null;
  rxOpusDtxSignaled?: boolean | null;
}

export interface MediaStatsPayload {
  roomSessionId?: string | null;
  shareEpoch?: number;
  connectionType: "direct" | "relay" | "unknown";
  rttMs: number;
  lossPct: number;
  width: number;
  height: number;
  fps: number;
  bitrateKbps: number;
  qualityState: "stable" | "degraded" | "recovered";
  iceRouteDetails?: MediaIceRouteDetails | null;
  encoderDetails?: MediaEncoderDetails | null;
  voiceTransport?: VoiceTransportDetails | null;
}

export type UpdateChannel = "stable" | "beta";

export interface WindowBoundsSetting {
  x: number;
  y: number;
  width: number;
  height: number;
  monitorName: string;
}

export interface VoiceProcessingSettings {
  echoCancellation: boolean;
  noiseSuppression: boolean;
  automaticGain: boolean;
  inputGainPercent: number;
}

export interface LocalSettings {
  schemaVersion: number;
  theme: ThemeMode;
  selfNickname: string;
  windowBounds: WindowBoundsSetting | null;
  audio: {
    preferredInputId: string | null;
    preferredOutputId: string | null;
    defaultSharePreset: QualityPresetId;
    voiceProcessing: VoiceProcessingSettings;
  };
  advanced: {
    customSignalingUrl: string | null;
    customTurnUrls: string[];
    videoEncoder: "hardware" | "software";
  };
  updater: {
    channel: UpdateChannel;
    skippedVersion: string | null;
    snoozeUntilMs: number;
  };
}

/** Update only the intended nested fields; unrelated device/share settings must not be overwritten. */
export type LocalSettingsPatch = Omit<Partial<LocalSettings>, "audio" | "advanced" | "updater"> & {
  audio?: Partial<LocalSettings["audio"]>;
  advanced?: Partial<LocalSettings["advanced"]>;
  updater?: Partial<LocalSettings["updater"]>;
};

export interface PermissionsState {
  mic: MicPermState;
  screen: "unknown" | "granted" | "denied";
  accessibility: "unknown" | "granted" | "denied";
  /** Independent, non-prompting macOS checks from the currently running app. */
  macControlPermissions?: { axTrusted: boolean; postEventAllowed: boolean };
  /** A fresh native readiness check; absence is never authorization. */
  remoteControlReady?: boolean;
  remoteControlBlocker?: ErrorCode | null;
}

export interface BootstrapPayload {
  version: string;
  platform: Platform;
  osVersion: string;
  settings: LocalSettings;
  permissions: PermissionsState;
  uiSnapshot: AppUiSnapshot;
}

export interface AudioDeviceInfo {
  id: string;
  name: string;
  isDefault: boolean;
}

export interface MacAppAudioSource {
  pid: number;
  name: string;
}

export interface AudioDeviceList {
  inputs: AudioDeviceInfo[];
  outputs: AudioDeviceInfo[];
  macApps: MacAppAudioSource[];
  permState: MicPermState;
}

export interface DisplayBounds {
  x: number;
  y: number;
  width: number;
  height: number;
  coordSpace: "win_virtual_px" | "mac_global_pt";
}

export interface CaptureSourceInfo {
  id: string;
  name: string;
  kind: ShareSourceKind;
  isPrimary: boolean;
  bounds: DisplayBounds;
  scaleFactorPct: number;
  thumbDataUrl: string | null;
}

export type ErrorCode =
  | "LL_E_KEY_TOO_SHORT"
  | "LL_E_KEY_HIDDEN_IN_SHARE"
  | "LL_E_ROOM_FULL"
  | "LL_E_SIGNALING_TIMEOUT"
  | "LL_E_MIC_PERM_DENIED"
  | "LL_E_AUDIO_OUT_SWITCH_FAIL"
  | "LL_E_AUDIO_MAC_VER_LIMIT"
  | "LL_E_AUDIO_SHARE_SOURCE_LOST"
  | "LL_E_SCREEN_PERM_DENIED"
  | "LL_E_SHARE_COORD_LOCKED"
  | "LL_E_SHARE_START_TIMEOUT"
  | "LL_E_ENCODER_UNAVAILABLE"
  | "LL_E_PEER_DTLS_AUTH_FAIL"
  | "LL_E_CTRL_CONFLICT_SHARER"
  | "LL_E_CTRL_COOLDOWN"
  | "LL_E_CTRL_BLOCKED_BY_HOST"
  | "LL_E_CTRL_REQUEST_TIMEOUT"
  | "LL_E_CTRL_WINDOW_ONLY_DENY"
  | "LL_E_CTRL_HOTKEY_CONFLICT"
  | "LL_E_CTRL_ACCESSIBILITY_DENIED"
  | "LL_E_CTRL_ELEVATED_WINDOW"
  | "LL_E_CTRL_HOST_ONLY"
  | "LL_E_CTRL_PRIVILEGE_ESCALATION"
  | "LL_E_CHAT_TEXT_TOO_LONG"
  | "LL_E_CHAT_IMAGE_TOO_LARGE"
  | "LL_E_CHAT_UNSUPPORTED_TYPE"
  | "LL_E_UPDATE_UNCONFIGURED"
  | "LL_E_UPDATE_VERIFY_FAIL"
  | "LL_E_INVALID_STATE"
  | "LL_E_INTERNAL";

export interface LlError {
  code: ErrorCode;
  severity: "info" | "warn" | "error";
  message: string;
  detail?: string;
}

export const ERROR_MESSAGES_ZH: Record<ErrorCode, string> = {
  LL_E_KEY_TOO_SHORT: "房间密钥至少需要 6 位字符",
  LL_E_KEY_HIDDEN_IN_SHARE: "正在共享屏幕，为防止泄露已隐藏房间密钥",
  LL_E_ROOM_FULL: "该房间已满（最多支持 3 人同时在线）",
  LL_E_SIGNALING_TIMEOUT: "连接房间超时，请检查网络后重试",
  LL_E_MIC_PERM_DENIED: "未获得麦克风权限，你仍可正常收听与看画面",
  LL_E_AUDIO_OUT_SWITCH_FAIL: "切换播放设备失败，已保留原播放设备",
  LL_E_AUDIO_MAC_VER_LIMIT: "当前 macOS 低于 15.2，暂仅支持共享画面（不含共享声音）",
  LL_E_AUDIO_SHARE_SOURCE_LOST: "所选应用已关闭，已暂停共享该应用声音（画面保持共享）",
  LL_E_SCREEN_PERM_DENIED: "需要开启系统「屏幕录制」权限才能共享画面",
  LL_E_SHARE_COORD_LOCKED: "上一路共享状态未确认结束，为避免画面冲突暂不可直接开启",
  LL_E_SHARE_START_TIMEOUT: "启动屏幕共享超时，已回到语音状态",
  LL_E_ENCODER_UNAVAILABLE: "Windows hardware encoder unavailable; switch to software encoding",
  LL_E_PEER_DTLS_AUTH_FAIL: "对端房间密钥校验未通过，已拒绝建立媒体连接",
  LL_E_CTRL_CONFLICT_SHARER: "当前已有其他成员正在共享屏幕，请先停止或换你共享后再发起控制",
  LL_E_CTRL_COOLDOWN: "对方刚刚拒绝了控制请求，请 60 秒后再试",
  LL_E_CTRL_BLOCKED_BY_HOST: "对方已设置本次房间不再接收远程控制申请",
  LL_E_CTRL_REQUEST_TIMEOUT: "远程控制申请已超时未回应",
  LL_E_CTRL_WINDOW_ONLY_DENY: "仅共享单个窗口时不支持键鼠控制，请改为共享完整显示器",
  LL_E_CTRL_HOTKEY_CONFLICT:
    "全局急停热键被其他软件占用，为保障安全已拒绝开启远程控制（仍可继续观看画面）",
  LL_E_CTRL_ACCESSIBILITY_DENIED: "需要开启系统「辅助功能」权限才可允许他人远程操作键鼠",
  LL_E_CTRL_ELEVATED_WINDOW: "当前窗口需要管理员权限，远程暂无法操作，请由机主本机处理",
  LL_E_CTRL_HOST_ONLY: "远程操作已暂停，仅被控方本机可恢复",
  LL_E_CTRL_PRIVILEGE_ESCALATION: "授权权限超出申请范围，已拒绝开启远程控制",
  LL_E_CHAT_TEXT_TOO_LONG: "单条消息最多 2000 字",
  LL_E_CHAT_IMAGE_TOO_LARGE: "单张图片不能超过 10 MB",
  LL_E_CHAT_UNSUPPORTED_TYPE: "房内聊天仅支持发送纯文本与常见图片",
  LL_E_UPDATE_UNCONFIGURED: "当前安装包未配置更新服务地址，请手动获取新版本",
  LL_E_UPDATE_VERIFY_FAIL: "更新包安全校验未通过，已取消安装以保护当前版本",
  LL_E_INVALID_STATE: "当前状态不支持该操作，请稍后重试",
  LL_E_INTERNAL: "发生内部异常，可导出脱敏诊断报告排查",
};

export const DEFAULT_LOCAL_SETTINGS: LocalSettings = {
  schemaVersion: 1,
  theme: "system",
  selfNickname: "",
  windowBounds: null,
  audio: {
    preferredInputId: null,
    preferredOutputId: null,
    defaultSharePreset: "office_1080p30",
    voiceProcessing: {
      echoCancellation: true,
      noiseSuppression: true,
      automaticGain: true,
      inputGainPercent: 100,
    },
  },
  advanced: {
    customSignalingUrl: null,
    customTurnUrls: [],
    videoEncoder: "hardware",
  },
  updater: {
    channel: "stable",
    skippedVersion: null,
    snoozeUntilMs: 0,
  },
};

export const INITIAL_UI_SNAPSHOT: AppUiSnapshot = {
  phase: "lobby",
  selfPeerId: null,
  roomKeyMasked: null,
  canRevealKey: false,
  imgBaseUrl: null,
  coord: null,
  localVoice: {
    muted: true,
    micPerm: "unknown",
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
    focusGeneration: 0,
    relativeMouseLocked: false,
    smartCrossOsMap: true,
    emergencyStillSharingBanner: false,
    miniPillVisible: false,
  },
  chat: {
    canSend: false,
    messages: [],
  },
  updater: {
    status: "idle",
  },
};

export function extractErrorMessage(err: unknown): string {
  if (typeof err === "object" && err !== null) {
    const maybe = err as Partial<LlError> & { message?: string };
    if (maybe.code && maybe.code in ERROR_MESSAGES_ZH) {
      return ERROR_MESSAGES_ZH[maybe.code];
    }
    if (typeof maybe.message === "string" && maybe.message.length > 0) {
      return maybe.message;
    }
  }
  if (typeof err === "string" && err.length > 0) {
    if (err in ERROR_MESSAGES_ZH) {
      return ERROR_MESSAGES_ZH[err as ErrorCode];
    }
    return err;
  }
  return ERROR_MESSAGES_ZH.LL_E_INTERNAL;
}

export interface EntryWaitingPayload { requestId: string; expiresAtMs: number }
export interface EntryRequestPayload extends EntryWaitingPayload { nickname: string; platform: Platform }
export interface EntryRejectedPayload { requestId: string; reason: string }
export interface EntryResolvedPayload { requestId: string; decision: "approved" | "denied" | "expired" | "cancelled" }

export interface NativeV3Status {
  lastError?: string | null;
  peers: Record<string, { localEnabled: boolean; remoteEnabled: boolean }>;
  inbound: Array<{ transferId: string; peerId: string; fileName: string; byteLen: number; receivedBytes: number; state: "offered" | "receiving" | "manualSaveRequired"; requiresManualWarning: boolean }>;
  outbound: Array<{ transferId: string; peerId: string; fileName: string; byteLen: number; sentBytes: number; state: "offered" | "sending" | "awaitingReceipt" | "complete" | "rejected" | "failed" }>;
  ping: {
    state: { state: "idle" } | { state: "requested"; targetPeerId: string; requestedAtMs: number } | { state: "active"; peerId: string; sessionId: number; startedAtMs: number };
    incoming: { fromPeerId: string; requestedAtMs: number } | null;
    stats: { sampleCount: number; currentRttMs: number; minRttMs: number; avgRttMs: number; p95RttMs: number; jitterMs: number; lossPct: number };
  };
}
