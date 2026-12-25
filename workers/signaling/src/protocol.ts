/**
 * Signaling protocol types & runtime validators for LightLive-Next.
 * Strictly mirrors `crates/ll-proto` (`types.rs`, `errors.rs`, `wire.rs`) and
 * `docs/06-Detailed-Design.md` § 4 & § 8.2.
 */

import {
  INVITE_DEFAULT_MAX_USES,
  INVITE_DEFAULT_TTL_SEC,
  INVITE_MAX_MAX_USES,
  INVITE_MAX_TTL_SEC,
  INVITE_MIN_MAX_USES,
  INVITE_MIN_TTL_SEC,
  type InviteRecord,
} from "./invite";

export const PROTO_VERSION = 1 as const;
export const MAX_ROOM_PEERS = 3;
export const MAX_NICKNAME_CHARS = 24;
// One native SDP/ICE signaling frame is far smaller than media/chat data, which
// travels on SCTP. Bound UTF-8 bytes before parsing, including escapes/unicode.
export const MAX_SIGNALING_FRAME_BYTES = 256 * 1024;
export const MAX_HELLO_FRAME_BYTES = 4 * 1024;
export const MAX_RTC_SDP_BYTES = 64 * 1024;
export const MAX_RTC_ICE_BYTES = 8 * 1024;
export function fitsUtf8Bytes(value: string, max: number): boolean {
  // Avoid allocating an encoded copy of obviously oversized strings.
  return value.length <= max && new TextEncoder().encode(value).byteLength <= max;
}
export const REQUEST_TTL_MS = 30_000;
export const CTRL_COOLDOWN_MS = 60_000;
export const TURN_TTL_SECONDS = 3600;
export const TURN_RATE_LIMIT_MAX = 10;
export const TURN_RATE_LIMIT_WINDOW_MS = 60_000;

/** Control permission bitmask: bit0 = Keyboard+Mouse, bit1 = Gamepad (V3). */
export type ControlScopeMask = number;
export const SCOPE_NONE: ControlScopeMask = 0;
export const SCOPE_KM: ControlScopeMask = 1 << 0;
export const SCOPE_GAMEPAD: ControlScopeMask = 1 << 1;
export const SCOPE_VALID_MASK: ControlScopeMask = SCOPE_KM | SCOPE_GAMEPAD;

/** Exact 43-character unpadded base64url string (32-byte HKDF output). */
export const ROOM_ID_REGEX = /^[A-Za-z0-9_-]{43}$/;

export function isValidRoomId(value: unknown): value is string {
  return typeof value === "string" && ROOM_ID_REGEX.test(value);
}

export type ErrorSeverity = "info" | "warn" | "error";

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

export const ERROR_SEVERITY: Record<ErrorCode, ErrorSeverity> = {
  LL_E_KEY_TOO_SHORT: "warn",
  LL_E_KEY_HIDDEN_IN_SHARE: "info",
  LL_E_ROOM_FULL: "error",
  LL_E_SIGNALING_TIMEOUT: "error",
  LL_E_MIC_PERM_DENIED: "warn",
  LL_E_AUDIO_OUT_SWITCH_FAIL: "warn",
  LL_E_AUDIO_MAC_VER_LIMIT: "info",
  LL_E_AUDIO_SHARE_SOURCE_LOST: "info",
  LL_E_SCREEN_PERM_DENIED: "warn",
  LL_E_SHARE_COORD_LOCKED: "error",
  LL_E_SHARE_START_TIMEOUT: "error",
  LL_E_PEER_DTLS_AUTH_FAIL: "error",
  LL_E_CTRL_CONFLICT_SHARER: "warn",
  LL_E_CTRL_COOLDOWN: "info",
  LL_E_CTRL_BLOCKED_BY_HOST: "info",
  LL_E_CTRL_REQUEST_TIMEOUT: "info",
  LL_E_CTRL_WINDOW_ONLY_DENY: "warn",
  LL_E_CTRL_HOTKEY_CONFLICT: "error",
  LL_E_CTRL_ACCESSIBILITY_DENIED: "warn",
  LL_E_CTRL_ELEVATED_WINDOW: "info",
  LL_E_CTRL_HOST_ONLY: "warn",
  LL_E_CTRL_PRIVILEGE_ESCALATION: "error",
  LL_E_CHAT_TEXT_TOO_LONG: "warn",
  LL_E_CHAT_IMAGE_TOO_LARGE: "warn",
  LL_E_CHAT_UNSUPPORTED_TYPE: "warn",
  LL_E_UPDATE_UNCONFIGURED: "info",
  LL_E_UPDATE_VERIFY_FAIL: "error",
  LL_E_INVALID_STATE: "error",
  LL_E_INTERNAL: "error",
};

export const ERROR_MESSAGE_ZH: Record<ErrorCode, string> = {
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

export interface ErrorPayload {
  code: ErrorCode;
  severity: ErrorSeverity;
  message: string;
  detail?: string;
}

export function createErrorPayload(code: ErrorCode, detail?: string): ErrorPayload {
  const payload: ErrorPayload = {
    code,
    severity: ERROR_SEVERITY[code],
    message: ERROR_MESSAGE_ZH[code],
  };
  if (detail !== undefined) {
    payload.detail = detail;
  }
  return payload;
}

export type Platform = "windows" | "macos";
export type AvatarSlot = 0 | 1 | 2;

export const QUALITY_PRESET_IDS = [
  "office_1080p30",
  "game_720p60",
  "game_1080p60",
  "high_1440p60",
  "ultra_4k60",
  "saver_720p30",
] as const;

export type QualityPresetId = (typeof QUALITY_PRESET_IDS)[number];

export type ShareSourceKind = "display" | "window";

export interface PeerCapabilities {
  canShareAudio: boolean;
  canBeControlledKm: boolean;
  canBeControlledGamepad: boolean;
  canDecodeHevc: boolean;
  appVersion: string;
}

/**
 * Stored per WebSocket via `ws.serializeAttachment`.
 * `resumeToken` MUST NEVER be broadcast to other peers.
 */
export interface PeerAttachment {
  peerId: string;
  resumeToken: string;
  avatarSlot: AvatarSlot;
  nickname: string;
  platform: Platform;
  capabilities: PeerCapabilities;
  voiceMuted: boolean;
  joinedAtMs: number;
}

/** Public peer metadata broadcast inside `RoomCoordSnapshot`. */
export interface PeerSummary {
  peerId: string;
  avatarSlot: AvatarSlot;
  nickname: string;
  platform: Platform;
  capabilities: PeerCapabilities;
  voiceMuted: boolean;
  joinedAtMs: number;
}

export function toPeerSummary(att: PeerAttachment): PeerSummary {
  return {
    peerId: att.peerId,
    avatarSlot: att.avatarSlot,
    nickname: att.nickname,
    platform: att.platform,
    capabilities: { ...att.capabilities },
    voiceMuted: att.voiceMuted,
    joinedAtMs: att.joinedAtMs,
  };
}

export interface PendingSwapState {
  swapId: string;
  requesterPeerId: string;
  expiresAtMs: number;
  approved: boolean;
}

export interface ShareCoordState {
  status: "idle" | "active";
  shareEpoch: number;
  sharerPeerId: string | null;
  presetId: QualityPresetId;
  sourceKind: ShareSourceKind | null;
  sourceDisplayId: string | null;
  displayWidth: number;
  displayHeight: number;
  hasAudio: boolean;
  pendingSwap: PendingSwapState | null;
}

export function createIdleShareState(shareEpoch = 0): ShareCoordState {
  return {
    status: "idle",
    shareEpoch,
    sharerPeerId: null,
    presetId: "office_1080p30",
    sourceKind: null,
    sourceDisplayId: null,
    displayWidth: 0,
    displayHeight: 0,
    hasAudio: false,
    pendingSwap: null,
  };
}

export interface GamepadSlotAssignment {
  slot: 1 | 2 | 3 | 4;
  peerId: string;
}

export interface PendingControlRequest {
  requestId: string;
  requesterPeerId: string;
  targetPeerId: string;
  requestedScope: ControlScopeMask;
  expiresAtMs: number;
}

export interface ControlCoordState {
  status: "none" | "pending" | "active" | "paused";
  controlEpoch: number;
  hostPeerId: string | null;
  controllerPeerId: string | null;
  grantedScope: ControlScopeMask;
  gamepadSlots: GamepadSlotAssignment[];
  pendingRequest: PendingControlRequest | null;
}

export function createNoneControlState(controlEpoch = 0): ControlCoordState {
  return {
    status: "none",
    controlEpoch,
    hostPeerId: null,
    controllerPeerId: null,
    grantedScope: SCOPE_NONE,
    gamepadSlots: [],
    pendingRequest: null,
  };
}

export interface RoomCoordSnapshot {
  protoVersion: 1;
  stateEpoch: number;
  coordinatorPeerId: string;
  peers: PeerSummary[];
  share: ShareCoordState;
  control: ControlCoordState;
}

export type ClientMessageType =
  | "hello"
  | "room_leave"
  | "rtc_signal"
  | "voice_state"
  | "share_start"
  | "share_source_change"
  | "share_stop"
  | "share_swap_req"
  | "share_swap_decide"
  | "share_swap_commit"
  | "share_swap_cancel"
  | "share_takeover_coord"
  | "ctrl_req"
  | "ctrl_cancel"
  | "ctrl_decide"
  | "ctrl_grant_direct"
  | "ctrl_pause"
  | "ctrl_resume"
  | "ctrl_revoke"
  | "invite_create"
  | "invite_revoke"
  | "invite_list"
  | "room_approval_config"
  | "entry_decide";

export type ServerMessageType =
  | "welcome"
  | "state_sync"
  | "rtc_signal"
  | "error"
  | "invite_state"
  | "entry_waiting"
  | "entry_request"
  | "entry_rejected"
  | "entry_resolved";

export type SignalingMessageType = ClientMessageType | ServerMessageType;

export interface WsEnvelope<T = unknown> {
  v: 1;
  type: SignalingMessageType;
  reqId?: string;
  stateEpoch?: number;
  payload: T;
}

// ---------- Signaling Command Payloads ----------

export interface HelloPayload {
  nickname?: string;
  platform: Platform;
  capabilities: PeerCapabilities;
  resumePeerId?: string;
  resumeToken?: string;
  inviteCode?: string;
}

export interface WelcomePayload {
  selfPeerId: string;
  resumeToken: string;
  snapshot: RoomCoordSnapshot;
}

export interface StateSyncPayload {
  snapshot: RoomCoordSnapshot;
  reason: string;
}

export interface RtcSignalPayload {
  toPeerId: string;
  fromPeerId?: string;
  mediaEpoch: number;
  kind: "offer" | "answer" | "ice";
  data: unknown;
  dtlsProof?: string;
}

export interface VoiceStatePayload {
  muted: boolean;
  processingDegraded?: string[];
}

export interface ShareStartPayload {
  presetId: QualityPresetId;
  sourceKind: ShareSourceKind;
  sourceDisplayId?: string | null;
  displayWidth: number;
  displayHeight: number;
  hasAudio: boolean;
}

export interface ShareSourceChangePayload {
  sourceKind: ShareSourceKind;
  sourceDisplayId?: string | null;
  displayWidth: number;
  displayHeight: number;
  hasAudio: boolean;
}

export type ShareStopReason = "user" | "source_closed" | "host_lock_sleep";

export interface ShareStopPayload {
  shareEpoch: number;
  reason: ShareStopReason;
}

export interface ShareSwapReqPayload {
  targetShareEpoch: number;
}

export interface ShareSwapDecidePayload {
  swapId: string;
  decision: "approve" | "reject";
}

export interface ShareSwapCommitPayload {
  swapId: string;
  presetId: QualityPresetId;
  sourceKind: ShareSourceKind;
  sourceDisplayId?: string | null;
  displayWidth: number;
  displayHeight: number;
  hasAudio: boolean;
}

export interface ShareSwapCancelPayload {
  swapId: string;
}

export interface ShareTakeoverCoordPayload {
  reason: "orphan_recovery";
}

export interface CtrlReqPayload {
  targetPeerId: string;
  requestedScope: ControlScopeMask;
}

export interface CtrlCancelPayload {
  requestId: string;
}

export type CtrlDecideDecision = "approve" | "downgrade_share_only" | "reject";

export interface CtrlDecidePayload {
  requestId: string;
  decision: CtrlDecideDecision;
  grantedScope: ControlScopeMask;
  sharePayload?: ShareStartPayload;
  blockFuture?: boolean;
}

export interface CtrlGrantDirectPayload {
  controllerPeerId: string;
  grantedScope: ControlScopeMask;
}

export interface CtrlPausePayload {
  controlEpoch: number;
}

export interface CtrlResumePayload {
  controlEpoch: number;
}

export interface CtrlRevokePayload {
  controlEpoch: number;
  reason: string;
  nextLevel: "L2" | "L1";
}

// ---------- V3 Invite & Entry Approval Payloads ----------

export interface InviteCreatePayload {
  ttlSec: number;
  maxUses: number;
  requireApproval: boolean;
}

export interface InviteRevokePayload {
  code: string;
}

export type InviteListPayload = Record<string, never>;

export interface RoomApprovalConfigPayload {
  enabled: boolean;
}

export interface EntryDecidePayload {
  requestId: string;
  decision: "approve" | "deny";
}

export interface InviteStatePayload {
  entryApprovalEnabled: boolean;
  invites: InviteRecord[];
  createdInvite?: InviteRecord;
}

export interface EntryWaitingPayload {
  requestId: string;
  expiresAtMs: number;
}

export interface EntryRequestPayload {
  requestId: string;
  nickname: string;
  platform: Platform;
  expiresAtMs: number;
}

export type EntryRejectReason =
  | "denied"
  | "timeout"
  | "room_full"
  | "invite_invalid"
  | "room_closed";

export interface EntryRejectedPayload {
  requestId: string;
  reason: EntryRejectReason;
}

export interface EntryResolvedPayload {
  requestId: string;
  decision: "approved" | "denied" | "expired" | "cancelled";
  decidedByPeerId?: string;
}

// ---------- Runtime Validators ----------

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.length > 0;
}

function isNonNegativeInt(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= 0xffffffff;
}

function isPositiveInt(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value) && value > 0 && value <= 0xffffffff;
}

function isPlatform(value: unknown): value is Platform {
  return value === "windows" || value === "macos";
}

function isQualityPresetId(value: unknown): value is QualityPresetId {
  return typeof value === "string" && (QUALITY_PRESET_IDS as readonly string[]).includes(value);
}

function isShareSourceKind(value: unknown): value is ShareSourceKind {
  return value === "display" || value === "window";
}

export function isValidScopeMask(value: unknown): value is ControlScopeMask {
  return (
    typeof value === "number" &&
    Number.isSafeInteger(value) &&
    value >= 0 &&
    value <= SCOPE_VALID_MASK &&
    (value & ~SCOPE_VALID_MASK) === 0
  );
}

const VALID_CLIENT_TYPES: ReadonlySet<string> = new Set<ClientMessageType>([
  "hello",
  "room_leave",
  "rtc_signal",
  "voice_state",
  "share_start",
  "share_source_change",
  "share_stop",
  "share_swap_req",
  "share_swap_decide",
  "share_swap_commit",
  "share_swap_cancel",
  "share_takeover_coord",
  "ctrl_req",
  "ctrl_cancel",
  "ctrl_decide",
  "ctrl_grant_direct",
  "ctrl_pause",
  "ctrl_resume",
  "ctrl_revoke",
  "invite_create",
  "invite_revoke",
  "invite_list",
  "room_approval_config",
  "entry_decide",
]);

export function parseWsEnvelope(raw: string): WsEnvelope | null {
  if (!fitsUtf8Bytes(raw, MAX_SIGNALING_FRAME_BYTES)) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!isRecord(parsed)) return null;
  if (parsed.v !== PROTO_VERSION) return null;
  if (typeof parsed.type !== "string" || !VALID_CLIENT_TYPES.has(parsed.type)) return null;
  if (parsed.reqId !== undefined && (typeof parsed.reqId !== "string" || !fitsUtf8Bytes(parsed.reqId, 128))) return null;
  if (parsed.stateEpoch !== undefined && !isNonNegativeInt(parsed.stateEpoch)) return null;
  if (!("payload" in parsed)) return null;

  return {
    v: PROTO_VERSION,
    type: parsed.type as ClientMessageType,
    reqId: parsed.reqId,
    stateEpoch: parsed.stateEpoch,
    payload: parsed.payload,
  };
}

export function validatePeerCapabilities(value: unknown): PeerCapabilities | null {
  if (!isRecord(value)) return null;
  if (
    typeof value.canShareAudio !== "boolean" ||
    typeof value.canBeControlledKm !== "boolean" ||
    typeof value.canBeControlledGamepad !== "boolean" ||
    typeof value.canDecodeHevc !== "boolean" ||
    typeof value.appVersion !== "string" ||
    value.appVersion.length > 64
  ) {
    return null;
  }
  return {
    canShareAudio: value.canShareAudio,
    canBeControlledKm: value.canBeControlledKm,
    canBeControlledGamepad: value.canBeControlledGamepad,
    canDecodeHevc: value.canDecodeHevc,
    appVersion: value.appVersion,
  };
}

export function validateHelloPayload(value: unknown): HelloPayload | null {
  if (!isRecord(value)) return null;
  if (!isPlatform(value.platform)) return null;
  const capabilities = validatePeerCapabilities(value.capabilities);
  if (!capabilities) return null;
  if (value.nickname !== undefined && (typeof value.nickname !== "string" || !fitsUtf8Bytes(value.nickname, 1024))) return null;
  if ((value.resumePeerId === undefined) !== (value.resumeToken === undefined)) return null;
  if (value.resumePeerId !== undefined && (typeof value.resumePeerId !== "string" || !/^[A-Za-z0-9_-]{12,16}$/.test(value.resumePeerId))) return null;
  if (value.resumeToken !== undefined && (typeof value.resumeToken !== "string" || !/^[0-9a-f]{32}$/.test(value.resumeToken))) return null;
  if (
    value.inviteCode !== undefined &&
    (typeof value.inviteCode !== "string" || value.inviteCode.length > 64)
  ) {
    return null;
  }
  return {
    nickname: value.nickname,
    platform: value.platform,
    capabilities,
    resumePeerId: value.resumePeerId,
    resumeToken: value.resumeToken,
    inviteCode: value.inviteCode,
  };
}

export function validateRtcSignalPayload(value: unknown): RtcSignalPayload | null {
  if (!isRecord(value)) return null;
  if (!isNonEmptyString(value.toPeerId) || !fitsUtf8Bytes(value.toPeerId, 64)) return null;
  if (!isNonNegativeInt(value.mediaEpoch)) return null;
  if (value.kind !== "offer" && value.kind !== "answer" && value.kind !== "ice") return null;
  if (!("data" in value)) return null;
  // Keep the existing opaque SDP/ICE payload contract, but reject oversized or
  // excessively nested data before relaying/serializing it to another peer.
  try {
    const serialized = JSON.stringify(value.data);
    if (typeof serialized !== "string" || !fitsUtf8Bytes(serialized, value.kind === "ice" ? MAX_RTC_ICE_BYTES : MAX_RTC_SDP_BYTES)) return null;
  } catch {
    return null;
  }
  // ICE carries no SDP fingerprint, and Rust Option can serialize absence as null.
  // Never turn a missing SDP proof into an authenticated offer or answer.
  const proof = value.dtlsProof ?? undefined;
  if (proof !== undefined && (typeof proof !== "string" || proof.trim().length === 0 || !fitsUtf8Bytes(proof, 256))) return null;
  if (value.kind !== "ice" && proof === undefined) return null;
  return {
    toPeerId: value.toPeerId,
    fromPeerId: typeof value.fromPeerId === "string" ? value.fromPeerId : undefined,
    mediaEpoch: value.mediaEpoch,
    kind: value.kind,
    data: value.data,
    dtlsProof: proof,
  };
}

export function validateVoiceStatePayload(value: unknown): VoiceStatePayload | null {
  if (!isRecord(value)) return null;
  if (typeof value.muted !== "boolean") return null;
  if (value.processingDegraded !== undefined) {
    if (
      !Array.isArray(value.processingDegraded) ||
      !value.processingDegraded.every((item) => typeof item === "string")
    ) {
      return null;
    }
  }
  return {
    muted: value.muted,
    processingDegraded: value.processingDegraded as string[] | undefined,
  };
}

export function validateShareStartPayload(value: unknown): ShareStartPayload | null {
  if (!isRecord(value)) return null;
  if (!isQualityPresetId(value.presetId)) return null;
  if (!isShareSourceKind(value.sourceKind)) return null;
  if (
    value.sourceDisplayId !== undefined &&
    value.sourceDisplayId !== null &&
    typeof value.sourceDisplayId !== "string"
  ) {
    return null;
  }
  if (!isPositiveInt(value.displayWidth) || !isPositiveInt(value.displayHeight)) return null;
  if (typeof value.hasAudio !== "boolean") return null;
  if (value.sourceKind === "display" && !isNonEmptyString(value.sourceDisplayId)) {
    return null;
  }
  return {
    presetId: value.presetId,
    sourceKind: value.sourceKind,
    sourceDisplayId: value.sourceDisplayId ?? null,
    displayWidth: value.displayWidth,
    displayHeight: value.displayHeight,
    hasAudio: value.hasAudio,
  };
}

export function validateShareSourceChangePayload(value: unknown): ShareSourceChangePayload | null {
  if (!isRecord(value)) return null;
  if (!isShareSourceKind(value.sourceKind)) return null;
  if (
    value.sourceDisplayId !== undefined &&
    value.sourceDisplayId !== null &&
    typeof value.sourceDisplayId !== "string"
  ) {
    return null;
  }
  if (!isPositiveInt(value.displayWidth) || !isPositiveInt(value.displayHeight)) return null;
  if (typeof value.hasAudio !== "boolean") return null;
  if (value.sourceKind === "display" && !isNonEmptyString(value.sourceDisplayId)) {
    return null;
  }
  return {
    sourceKind: value.sourceKind,
    sourceDisplayId: value.sourceDisplayId ?? null,
    displayWidth: value.displayWidth,
    displayHeight: value.displayHeight,
    hasAudio: value.hasAudio,
  };
}

export function validateShareStopPayload(value: unknown): ShareStopPayload | null {
  if (!isRecord(value)) return null;
  if (!isNonNegativeInt(value.shareEpoch)) return null;
  if (
    value.reason !== "user" &&
    value.reason !== "source_closed" &&
    value.reason !== "host_lock_sleep"
  ) {
    return null;
  }
  return {
    shareEpoch: value.shareEpoch,
    reason: value.reason,
  };
}

export function validateShareSwapReqPayload(value: unknown): ShareSwapReqPayload | null {
  if (!isRecord(value)) return null;
  if (!isNonNegativeInt(value.targetShareEpoch)) return null;
  return { targetShareEpoch: value.targetShareEpoch };
}

export function validateShareSwapDecidePayload(value: unknown): ShareSwapDecidePayload | null {
  if (!isRecord(value)) return null;
  if (!isNonEmptyString(value.swapId)) return null;
  if (value.decision !== "approve" && value.decision !== "reject") return null;
  return { swapId: value.swapId, decision: value.decision };
}

export function validateShareSwapCommitPayload(value: unknown): ShareSwapCommitPayload | null {
  if (!isRecord(value)) return null;
  if (!isNonEmptyString(value.swapId)) return null;
  const share = validateShareStartPayload(value);
  if (!share) return null;
  return {
    swapId: value.swapId,
    ...share,
  };
}

export function validateShareSwapCancelPayload(value: unknown): ShareSwapCancelPayload | null {
  if (!isRecord(value)) return null;
  if (!isNonEmptyString(value.swapId)) return null;
  return { swapId: value.swapId };
}

export function validateShareTakeoverCoordPayload(
  value: unknown,
): ShareTakeoverCoordPayload | null {
  if (!isRecord(value)) return null;
  if (value.reason !== "orphan_recovery") return null;
  return { reason: "orphan_recovery" };
}

export function validateCtrlReqPayload(value: unknown): CtrlReqPayload | null {
  if (!isRecord(value)) return null;
  if (!isNonEmptyString(value.targetPeerId)) return null;
  if (!isValidScopeMask(value.requestedScope) || value.requestedScope === SCOPE_NONE) return null;
  return {
    targetPeerId: value.targetPeerId,
    requestedScope: value.requestedScope,
  };
}

export function validateCtrlCancelPayload(value: unknown): CtrlCancelPayload | null {
  if (!isRecord(value)) return null;
  if (!isNonEmptyString(value.requestId)) return null;
  return { requestId: value.requestId };
}

export function validateCtrlDecidePayload(value: unknown): CtrlDecidePayload | null {
  if (!isRecord(value)) return null;
  if (!isNonEmptyString(value.requestId)) return null;
  if (
    value.decision !== "approve" &&
    value.decision !== "downgrade_share_only" &&
    value.decision !== "reject"
  ) {
    return null;
  }
  // Allow arbitrary non-negative integer here so privilege escalation check can return LL_E_CTRL_PRIVILEGE_ESCALATION
  if (typeof value.grantedScope !== "number" || !Number.isInteger(value.grantedScope) || value.grantedScope < 0) {
    return null;
  }
  if (value.blockFuture !== undefined && typeof value.blockFuture !== "boolean") return null;
  let sharePayload: ShareStartPayload | undefined;
  if (value.sharePayload !== undefined) {
    const validated = validateShareStartPayload(value.sharePayload);
    if (!validated) return null;
    sharePayload = validated;
  }
  return {
    requestId: value.requestId,
    decision: value.decision,
    grantedScope: value.grantedScope,
    sharePayload,
    blockFuture: value.blockFuture,
  };
}

export function validateCtrlGrantDirectPayload(value: unknown): CtrlGrantDirectPayload | null {
  if (!isRecord(value)) return null;
  if (!isNonEmptyString(value.controllerPeerId)) return null;
  if (!isValidScopeMask(value.grantedScope) || value.grantedScope === SCOPE_NONE) return null;
  return {
    controllerPeerId: value.controllerPeerId,
    grantedScope: value.grantedScope,
  };
}

export function validateCtrlEpochPayload(
  value: unknown,
): CtrlPausePayload | CtrlResumePayload | null {
  if (!isRecord(value)) return null;
  if (!isNonNegativeInt(value.controlEpoch)) return null;
  return { controlEpoch: value.controlEpoch };
}

export function validateCtrlRevokePayload(value: unknown): CtrlRevokePayload | null {
  if (!isRecord(value)) return null;
  if (!isNonNegativeInt(value.controlEpoch)) return null;
  if (typeof value.reason !== "string") return null;
  if (value.nextLevel !== "L2" && value.nextLevel !== "L1") return null;
  return {
    controlEpoch: value.controlEpoch,
    reason: value.reason,
    nextLevel: value.nextLevel,
  };
}

export function validateInviteCreatePayload(value: unknown): InviteCreatePayload | null {
  if (!isRecord(value)) return null;
  let ttlSec = INVITE_DEFAULT_TTL_SEC;
  if (value.ttlSec !== undefined) {
    if (
      typeof value.ttlSec !== "number" ||
      !Number.isInteger(value.ttlSec) ||
      value.ttlSec < INVITE_MIN_TTL_SEC ||
      value.ttlSec > INVITE_MAX_TTL_SEC
    ) {
      return null;
    }
    ttlSec = value.ttlSec;
  }

  let maxUses = INVITE_DEFAULT_MAX_USES;
  if (value.maxUses !== undefined) {
    if (
      typeof value.maxUses !== "number" ||
      !Number.isInteger(value.maxUses) ||
      value.maxUses < INVITE_MIN_MAX_USES ||
      value.maxUses > INVITE_MAX_MAX_USES
    ) {
      return null;
    }
    maxUses = value.maxUses;
  }

  let requireApproval = false;
  if (value.requireApproval !== undefined) {
    if (typeof value.requireApproval !== "boolean") return null;
    requireApproval = value.requireApproval;
  }

  return { ttlSec, maxUses, requireApproval };
}

export function validateInviteRevokePayload(value: unknown): InviteRevokePayload | null {
  if (!isRecord(value)) return null;
  if (!isNonEmptyString(value.code) || value.code.length > 64) return null;
  return { code: value.code };
}

export function validateInviteListPayload(value: unknown): InviteListPayload | null {
  if (!isRecord(value)) return null;
  return {};
}

export function validateRoomApprovalConfigPayload(
  value: unknown,
): RoomApprovalConfigPayload | null {
  if (!isRecord(value)) return null;
  if (typeof value.enabled !== "boolean") return null;
  return { enabled: value.enabled };
}

export function validateEntryDecidePayload(value: unknown): EntryDecidePayload | null {
  if (!isRecord(value)) return null;
  if (!isNonEmptyString(value.requestId)) return null;
  if (value.decision !== "approve" && value.decision !== "deny") return null;
  return {
    requestId: value.requestId,
    decision: value.decision,
  };
}

export function normalizeNickname(raw: string | undefined, avatarSlot: AvatarSlot): string {
  const trimmed = (raw ?? "").trim();
  if (trimmed.length === 0) {
    return avatarSlot === 0 ? "成员 A" : avatarSlot === 1 ? "成员 B" : "成员 C";
  }
  return Array.from(trimmed).slice(0, MAX_NICKNAME_CHARS).join("");
}
