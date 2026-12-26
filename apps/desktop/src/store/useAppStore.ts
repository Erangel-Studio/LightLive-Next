import { create } from "zustand";
import { ipcClient, isTauriRuntime } from "../ipc/client";
import {
  DEFAULT_LOCAL_SETTINGS,
  INITIAL_UI_SNAPSHOT,
  type AppUiSnapshot,
  type AudioLevelsPayload,
  type EntryRequestPayload,
  type EntryWaitingPayload,
  type LocalSettings,
  type MediaStatsPayload,
  type PermissionsState,
  type Platform,
  type QualityPresetId,
  type ThemeMode,
} from "../ipc/types";

export type ActiveModalKind =
  | null
  | "audio"
  | "details"
  | "settings"
  | "exit"
  | "source_picker"
  | "host_grant"
  | "file_transfer"
  | "ping_probe"
  | "invite"
  | "crash";

export type SettingsTabKind = "appearance" | "help" | "permissions" | "update";
export type SourcePickerMode = "start" | "switch" | "swap_commit";
export type ToastTone = "info" | "warn" | "error" | "success";

export interface ToastItem {
  id: number;
  message: string;
  tone: ToastTone;
}

export interface EscapeResult {
  handled: boolean;
  level?: 1 | 2 | 3 | 4;
  action?: string;
}

let toastTimer: ReturnType<typeof setTimeout> | null = null;
let toastSeq = 0;
let fullscreenGeneration = 0;
let revealKeyTimer: ReturnType<typeof setTimeout> | null = null;

function clearRevealTimer() {
  if (revealKeyTimer !== null) {
    clearTimeout(revealKeyTimer);
    revealKeyTimer = null;
  }
}

function clearToastTimer() {
  if (toastTimer !== null) {
    clearTimeout(toastTimer);
    toastTimer = null;
  }
}

export interface ChatSenderLabel { nickname: string; isSelf: boolean }

export interface AppStoreState {
  // Authoritative read-only projections from Rust core
  snapshot: AppUiSnapshot;
  audioLevels: AudioLevelsPayload;
  audioLevelsReceivedAt: number | null;
  mediaStats: MediaStatsPayload | null;

  // App metadata & settings
  appVersion: string;
  platform: Platform;
  osVersion: string;
  settings: LocalSettings;
  permissions: PermissionsState;

  // Transient UI state
  sidebarOpen: boolean;
  isFullscreen: boolean;
  fullscreenChatOpen: boolean;
  fullscreenStatsOpen: boolean;
  lightboxMsgId: string | null;
  activeModal: ActiveModalKind;
  settingsTab: SettingsTabKind;
  sourcePickerMode: SourcePickerMode;
  sourcePickerSwapId: string | null;
  openVolumePopoverPeerId: string | null;
  sharePresetMenuOpen: boolean;
  selectedPreset: QualityPresetId;
  unreadChatCount: number;
  chatDraft: string;
  chatSenderLabels: ReadonlyMap<string, ChatSenderLabel>;
  chatSending: boolean;
  localPreviewExpanded: boolean;
  decoderStallNotice: boolean;
  videoFrameAvailable: boolean;

  // Lobby memory-only draft & error
  lobbyDraftKey: string;
  lobbyError: string | null;
  waitingEntry: EntryWaitingPayload | null;
  entryRequests: EntryRequestPayload[];

  // 10s revealed room key (auto-clears immediately when snapshot.canRevealKey turns false)
  revealedKey: string | null;
  revealedKeyExpiresAtMs: number | null;

  // Single non-stacking 3s Toast
  toast: ToastItem | null;

  // Actions
  applyBootstrap: (payload: {
    version: string;
    platform: Platform;
    osVersion: string;
    settings: LocalSettings;
    permissions: PermissionsState;
    uiSnapshot: AppUiSnapshot;
  }) => void;
  setSnapshot: (next: AppUiSnapshot) => void;
  setAudioLevels: (levels: AudioLevelsPayload) => void;
  setMediaStats: (stats: MediaStatsPayload | null) => void;
  setSettings: (settings: LocalSettings) => void;
  setPermissions: (permissions: PermissionsState) => void;
  setTheme: (theme: ThemeMode) => Promise<void>;

  setSidebarOpen: (open: boolean) => void;
  toggleSidebar: () => void;
  setFullscreen: (enabled: boolean) => void;
  syncFullscreen: (actual: boolean) => void;
  setFullscreenChatOpen: (open: boolean) => void;
  setFullscreenStatsOpen: (open: boolean) => void;
  setLightboxMsgId: (msgId: string | null) => void;
  openModal: (modal: ActiveModalKind, opts?: { settingsTab?: SettingsTabKind; sourcePickerMode?: SourcePickerMode; swapId?: string | null }) => void;
  closeModal: () => void;
  setSettingsTab: (tab: SettingsTabKind) => void;
  setOpenVolumePopoverPeerId: (peerId: string | null) => void;
  setSharePresetMenuOpen: (open: boolean) => void;
  setSelectedPreset: (preset: QualityPresetId) => void;
  setLocalPreviewExpanded: (expanded: boolean) => void;
  setDecoderStallNotice: (visible: boolean) => void;
  setVideoFrameAvailable: (shareEpoch: number, available: boolean) => void;
  clearUnreadChat: () => void;
  setChatDraft: (draft: string) => void;
  setChatSending: (sending: boolean) => void;

  setLobbyDraftKey: (key: string) => void;
  setLobbyError: (err: string | null) => void;
  setWaitingEntry: (entry: EntryWaitingPayload | null) => void;
  addEntryRequest: (entry: EntryRequestPayload) => void;
  removeEntryRequest: (requestId: string) => void;

  setRevealedKey: (plainKey: string, durationMs?: number) => void;
  clearRevealedKey: () => void;

  showToast: (message: string, tone?: ToastTone, durationMs?: number) => void;
  dismissToast: () => void;

  handleEscapeKey: () => EscapeResult;
  resetForTests: () => void;
}

const DEFAULT_AUDIO_LEVELS: AudioLevelsPayload = {
  selfRms: 0,
  selfSpeaking: false,
  peerSpeaking: {},
};

const DEFAULT_PERMISSIONS: PermissionsState = {
  mic: "unknown",
  screen: "unknown",
  accessibility: "unknown",
};

export const useAppStore = create<AppStoreState>((set, get) => ({
  snapshot: structuredClone(INITIAL_UI_SNAPSHOT),
  audioLevels: { ...DEFAULT_AUDIO_LEVELS, peerSpeaking: {} },
  audioLevelsReceivedAt: null,
  mediaStats: null,

  appVersion: "1.0.0",
  platform: "macos",
  osVersion: "15.2",
  settings: structuredClone(DEFAULT_LOCAL_SETTINGS),
  permissions: { ...DEFAULT_PERMISSIONS },

  sidebarOpen: true,
  isFullscreen: false,
  fullscreenChatOpen: false,
  fullscreenStatsOpen: false,
  lightboxMsgId: null,
  activeModal: null,
  settingsTab: "appearance",
  sourcePickerMode: "start",
  sourcePickerSwapId: null,
  openVolumePopoverPeerId: null,
  sharePresetMenuOpen: false,
  selectedPreset: "office_1080p30",
  unreadChatCount: 0,
  chatDraft: "",
  chatSenderLabels: new Map(),
  chatSending: false,
  localPreviewExpanded: false,
  decoderStallNotice: false,
  videoFrameAvailable: false,

  lobbyDraftKey: "",
  lobbyError: null,
  waitingEntry: null,
  entryRequests: [],

  revealedKey: null,
  revealedKeyExpiresAtMs: null,

  toast: null,

  applyBootstrap: (payload) => {
    set({
      appVersion: payload.version,
      platform: payload.platform,
      osVersion: payload.osVersion,
      settings: payload.settings,
      permissions: payload.permissions,
      selectedPreset: payload.settings.audio.defaultSharePreset,
    });
    get().setSnapshot(payload.uiSnapshot);
  },

  setSnapshot: (next) => {
    const prev = get();
    const shouldClearKey = !next.canRevealKey && prev.revealedKey !== null;
    if (shouldClearKey) {
      clearRevealTimer();
    }

    const shareEnded = next.coord?.share.status !== "active";
    const swappedToSharer =
      next.coord?.share.status === "active" &&
      next.coord.share.pendingSwap !== null &&
      next.coord.share.sharerPeerId === next.selfPeerId &&
      !next.coord.share.pendingSwap.approved;

    const incomingControlApproval =
      next.localControl.viewMode === "incoming_approval" ||
      (next.coord?.control.pendingRequest !== null &&
        next.coord?.control.pendingRequest !== undefined &&
        next.coord.control.pendingRequest.targetPeerId === next.selfPeerId);

    // Exit fullscreen automatically if share ends, swap approval arrives, or remote approval arrives
    let nextFullscreen = prev.isFullscreen;
    let nextFullscreenChat = prev.fullscreenChatOpen;
    let nextFullscreenStats = prev.fullscreenStatsOpen;
    if (prev.isFullscreen && (shareEnded || swappedToSharer || incomingControlApproval)) {
      nextFullscreen = false;
      nextFullscreenChat = false;
      nextFullscreenStats = false;
      fullscreenGeneration += 1;
      void ipcClient.windowSetFullscreen(false).catch((err) => get().showToast(String(err), "warn"));
    }

    // A signaling peer ID can legitimately change after a disconnect. The image
    // nonce is the room-session boundary, and must never carry labels to another room.
    const roomSessionChanged = next.phase === "lobby" || prev.snapshot.imgBaseUrl !== next.imgBaseUrl;
    const peerIdentityChanged = prev.snapshot.selfPeerId !== next.selfPeerId;
    const roomChanged = roomSessionChanged || peerIdentityChanged;
    const labels = new Map<string, ChatSenderLabel>();
    if (next.phase !== "lobby") {
      const currentPeers = next.coord?.peers ?? [];
      if (!roomSessionChanged && next.imgBaseUrl !== null) {
        for (const msg of next.chat.messages) {
          const label = prev.chatSenderLabels.get(msg.senderPeerId);
          if (label) labels.set(msg.senderPeerId, label);
        }
      }
      for (const peer of currentPeers) {
        labels.set(peer.peerId, { nickname: peer.nickname, isSelf: peer.peerId === next.selfPeerId });
      }
    }
    const phaseChanged = prev.snapshot.phase !== next.phase;
    const previousShare = prev.snapshot.coord?.share;
    const nextShare = next.coord?.share;
    const shareChanged = previousShare?.shareEpoch !== nextShare?.shareEpoch;
    // Expanding the mirror guard is consent for exactly this local source.
    // In particular, switching from a window to a display must not carry it over.
    const resetLocalPreview = shareEnded || roomChanged || phaseChanged || shareChanged
      || next.phase !== "active"
      || previousShare?.sharerPeerId !== nextShare?.sharerPeerId
      || previousShare?.sourceKind !== nextShare?.sourceKind
      || previousShare?.sourceDisplayId !== nextShare?.sourceDisplayId
      || (!prev.snapshot.localShare.hideLocalMirror && next.localShare.hideLocalMirror);
    const clearStats = roomChanged || phaseChanged || shareChanged || next.phase !== "active";
    const micChanged = prev.snapshot.localVoice.muted !== next.localVoice.muted;
    const controlEnded =
      next.coord?.control.status !== "active" && next.coord?.control.status !== "paused";
    const enteredFocus = next.localControl.viewMode === "l3b_active";

    // Track unread chat messages when chat is hidden
    const prevCount = prev.snapshot.chat.messages.length;
    const nextCount = next.chat.messages.length;
    const chatVisible = nextFullscreen ? nextFullscreenChat : prev.sidebarOpen;
    let nextUnread = prev.unreadChatCount;
    if (next.phase === "lobby") {
      nextUnread = 0;
    } else if (nextCount > prevCount && !chatVisible) {
      nextUnread += nextCount - prevCount;
    }

    set({
      snapshot: next,
      waitingEntry: next.phase === "connecting" ? prev.waitingEntry : null,
      entryRequests: next.phase === "active" && !roomChanged ? prev.entryRequests : [],
      audioLevels: clearStats ? { ...DEFAULT_AUDIO_LEVELS, peerSpeaking: {} }
        : micChanged ? { ...DEFAULT_AUDIO_LEVELS, peerSpeaking: prev.audioLevels.peerSpeaking }
        : prev.audioLevels,
      audioLevelsReceivedAt: clearStats || micChanged ? null : prev.audioLevelsReceivedAt,
      mediaStats: clearStats ? null : prev.mediaStats,
      videoFrameAvailable: clearStats ? false : prev.videoFrameAvailable,
      revealedKey: shouldClearKey ? null : prev.revealedKey,
      revealedKeyExpiresAtMs: shouldClearKey ? null : prev.revealedKeyExpiresAtMs,
      isFullscreen: nextFullscreen,
      fullscreenChatOpen: nextFullscreenChat,
      fullscreenStatsOpen: nextFullscreenStats,
      localPreviewExpanded: resetLocalPreview ? false : prev.localPreviewExpanded,
      decoderStallNotice:
        controlEnded || enteredFocus || next.phase === "lobby"
          ? false
          : prev.decoderStallNotice,
      unreadChatCount: nextUnread,
      chatDraft: roomSessionChanged ? "" : prev.chatDraft,
      chatSenderLabels: labels,
      chatSending: next.phase === "lobby" || roomChanged ? false : prev.chatSending,
    });
  },

  setAudioLevels: (levels) => {
    const snap = get().snapshot;
    if (snap.phase !== "active") return;
    if ((isTauriRuntime() || levels.roomSessionId !== undefined) && levels.roomSessionId !== snap.imgBaseUrl) return;
    set({ audioLevels: levels, audioLevelsReceivedAt: Date.now() });
  },
  setMediaStats: (stats) => {
    if (stats === null) { set({ mediaStats: null }); return; }
    const snap = get().snapshot;
    if (snap.phase !== "active") return;
    if ((isTauriRuntime() || stats.roomSessionId !== undefined) && stats.roomSessionId !== snap.imgBaseUrl) return;
    if (stats.shareEpoch !== undefined && stats.shareEpoch !== snap.coord?.share.shareEpoch) return;
    set({ mediaStats: stats });
  },
  setSettings: (settings) =>
    set((state) => ({
      settings,
      selectedPreset: state.settings.audio.defaultSharePreset === settings.audio.defaultSharePreset
        ? state.selectedPreset
        : settings.audio.defaultSharePreset,
    })),
  setPermissions: (permissions) => set({ permissions }),

  setTheme: async (theme) => {
    const prev = get().settings;
    const optimistic: LocalSettings = { ...prev, theme };
    set({ settings: optimistic });
    if (typeof document !== "undefined") {
      document.documentElement.setAttribute("data-theme", theme);
    }
    try {
      const updated = await ipcClient.settingsUpdate({ theme });
      set({ settings: updated });
    } catch {
      // Keep local choice in fallback mode
    }
  },

  setSidebarOpen: (open) =>
    set((s) => ({
      sidebarOpen: open,
      unreadChatCount: open ? 0 : s.unreadChatCount,
    })),

  toggleSidebar: () => {
    const next = !get().sidebarOpen;
    get().setSidebarOpen(next);
  },

  setFullscreen: (enabled) => {
    const generation = ++fullscreenGeneration;
    if (!isTauriRuntime()) { get().syncFullscreen(enabled); return; }
    void ipcClient.windowSetFullscreen(enabled).then((actual) => {
      if (generation !== fullscreenGeneration) return;
      get().syncFullscreen(actual);
      if (actual !== enabled) get().showToast("窗口未能切换全屏状态", "warn");
    }).catch((err) => {
      if (generation === fullscreenGeneration) get().showToast(String(err), "warn");
    });
  },
  syncFullscreen: (actual) => {
    if (actual && get().snapshot.coord?.share.status !== "active") {
      if (isTauriRuntime()) void ipcClient.windowSetFullscreen(false).catch((err) => get().showToast(String(err), "warn"));
      return;
    }
    if (actual === get().isFullscreen) return;
    set({ isFullscreen: actual, fullscreenChatOpen: false, fullscreenStatsOpen: false });
  },

  setFullscreenChatOpen: (open) =>
    set((s) => ({
      fullscreenChatOpen: open,
      unreadChatCount: open ? 0 : s.unreadChatCount,
    })),

  setFullscreenStatsOpen: (open) => set({ fullscreenStatsOpen: open }),
  setLightboxMsgId: (msgId) => set({ lightboxMsgId: msgId }),

  openModal: (modal, opts) =>
    set((s) => ({
      activeModal: modal,
      settingsTab: opts?.settingsTab ?? s.settingsTab,
      sourcePickerMode: opts?.sourcePickerMode ?? s.sourcePickerMode,
      sourcePickerSwapId: opts?.swapId !== undefined ? opts.swapId : s.sourcePickerSwapId,
      openVolumePopoverPeerId: null,
      sharePresetMenuOpen: false,
    })),

  closeModal: () => set({ activeModal: null }),
  setSettingsTab: (tab) => set({ settingsTab: tab }),
  setOpenVolumePopoverPeerId: (peerId) => set({ openVolumePopoverPeerId: peerId }),
  setSharePresetMenuOpen: (open) => set({ sharePresetMenuOpen: open }),
  setSelectedPreset: (preset) => set({ selectedPreset: preset }),
  setLocalPreviewExpanded: (expanded) => set({ localPreviewExpanded: expanded }),
  setDecoderStallNotice: (visible) => set({ decoderStallNotice: visible }),
  setVideoFrameAvailable: (epoch, available) => {
    const state = get();
    if (state.snapshot.coord?.share.shareEpoch !== epoch || state.videoFrameAvailable === available) return;
    set({ videoFrameAvailable: available });
  },
  clearUnreadChat: () => set({ unreadChatCount: 0 }),
  setChatDraft: (draft) => set({ chatDraft: draft }),
  setChatSending: (sending) => set({ chatSending: sending }),

  setLobbyDraftKey: (key) => set({ lobbyDraftKey: key }),
  setLobbyError: (err) => set({ lobbyError: err }),
  setWaitingEntry: (entry) => set({ waitingEntry: entry }),
  addEntryRequest: (entry) => {
    if (get().snapshot.phase !== "active") return;
    set((s) => ({ entryRequests: [...s.entryRequests.filter((e) => e.requestId !== entry.requestId), entry] }));
    if (get().isFullscreen) get().setFullscreen(false);
  },
  removeEntryRequest: (requestId) => set((s) => ({ entryRequests: s.entryRequests.filter((e) => e.requestId !== requestId) })),

  setRevealedKey: (plainKey, durationMs = 10_000) => {
    if (!get().snapshot.canRevealKey) {
      clearRevealTimer();
      set({ revealedKey: null, revealedKeyExpiresAtMs: null });
      return;
    }
    clearRevealTimer();
    const expiresAt = Date.now() + durationMs;
    set({ revealedKey: plainKey, revealedKeyExpiresAtMs: expiresAt });
    revealKeyTimer = setTimeout(() => {
      revealKeyTimer = null;
      set({ revealedKey: null, revealedKeyExpiresAtMs: null });
    }, durationMs);
  },

  clearRevealedKey: () => {
    clearRevealTimer();
    set({ revealedKey: null, revealedKeyExpiresAtMs: null });
  },

  showToast: (message, tone = "info", durationMs = 3_000) => {
    clearToastTimer();
    toastSeq += 1;
    const id = toastSeq;
    // Single non-stacking toast: replaces previous toast immediately
    set({ toast: { id, message, tone } });
    toastTimer = setTimeout(() => {
      toastTimer = null;
      set((s) => (s.toast?.id === id ? { toast: null } : s));
    }, durationMs);
  },

  dismissToast: () => {
    clearToastTimer();
    set({ toast: null });
  },

  // Strict 4-level Escape priority stack (§ 7.3)
  handleEscapeKey: () => {
    const state = get();

    // Level 1: Topmost modal / overlay
    if (state.lightboxMsgId !== null) {
      set({ lightboxMsgId: null });
      return { handled: true, level: 1, action: "close_lightbox" };
    }
    if (state.activeModal !== null) {
      set({ activeModal: null });
      return { handled: true, level: 1, action: "close_modal" };
    }
    if (state.isFullscreen && state.fullscreenChatOpen) {
      set({ fullscreenChatOpen: false });
      return { handled: true, level: 1, action: "close_fullscreen_chat" };
    }
    if (state.isFullscreen && state.fullscreenStatsOpen) {
      set({ fullscreenStatsOpen: false });
      return { handled: true, level: 1, action: "close_fullscreen_stats" };
    }

    // Level 2: Active control focus escape (stays in fullscreen!)
    if (state.snapshot.localControl.viewMode === "l3b_active") {
      if (typeof document !== "undefined" && document.pointerLockElement && document.exitPointerLock) {
        try {
          document.exitPointerLock();
        } catch {
          // ignore
        }
      }
      void ipcClient.ctrlSetFocus({ focused: false, relativeMouse: false }).catch((err) => get().showToast(String(err), "warn"));
      return { handled: true, level: 2, action: "release_control_focus" };
    }

    // Level 3: Exit immersive fullscreen
    if (state.isFullscreen) {
      get().setFullscreen(false);
      return { handled: true, level: 3, action: "exit_fullscreen" };
    }

    // Level 4: Lightweight popovers
    if (state.openVolumePopoverPeerId !== null) {
      set({ openVolumePopoverPeerId: null });
      return { handled: true, level: 4, action: "close_volume_popover" };
    }
    if (state.sharePresetMenuOpen) {
      set({ sharePresetMenuOpen: false });
      return { handled: true, level: 4, action: "close_preset_menu" };
    }

    return { handled: false };
  },

  resetForTests: () => {
    fullscreenGeneration += 1;
    clearRevealTimer();
    clearToastTimer();
    set({
      snapshot: structuredClone(INITIAL_UI_SNAPSHOT),
      audioLevels: { selfRms: 0, selfSpeaking: false, peerSpeaking: {} },
      audioLevelsReceivedAt: null,
      mediaStats: null,
      appVersion: "1.0.0",
      platform: "macos",
      osVersion: "15.2",
      settings: structuredClone(DEFAULT_LOCAL_SETTINGS),
      permissions: { ...DEFAULT_PERMISSIONS },
      sidebarOpen: true,
      isFullscreen: false,
      fullscreenChatOpen: false,
      fullscreenStatsOpen: false,
      lightboxMsgId: null,
      activeModal: null,
      settingsTab: "appearance",
      sourcePickerMode: "start",
      sourcePickerSwapId: null,
      openVolumePopoverPeerId: null,
      sharePresetMenuOpen: false,
      selectedPreset: "office_1080p30",
      unreadChatCount: 0,
      chatDraft: "",
  chatSenderLabels: new Map(),
      chatSending: false,
      localPreviewExpanded: false,
      decoderStallNotice: false,
      videoFrameAvailable: false,
      lobbyDraftKey: "",
      lobbyError: null,
      waitingEntry: null,
      entryRequests: [],
      revealedKey: null,
      revealedKeyExpiresAtMs: null,
      toast: null,
    });
  },
}));
