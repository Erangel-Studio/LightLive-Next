import { create } from "zustand";
import { ipcClient } from "../ipc/client";
import {
  DEFAULT_LOCAL_SETTINGS,
  INITIAL_UI_SNAPSHOT,
  type AppUiSnapshot,
  type AudioLevelsPayload,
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
  | "host_grant";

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

export interface AppStoreState {
  // Authoritative read-only projections from Rust core
  snapshot: AppUiSnapshot;
  audioLevels: AudioLevelsPayload;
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
  chatSending: boolean;
  localPreviewExpanded: boolean;
  decoderStallNotice: boolean;

  // Lobby memory-only draft & error
  lobbyDraftKey: string;
  lobbyError: string | null;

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
  clearUnreadChat: () => void;
  setChatDraft: (draft: string) => void;
  setChatSending: (sending: boolean) => void;

  setLobbyDraftKey: (key: string) => void;
  setLobbyError: (err: string | null) => void;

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
  chatSending: false,
  localPreviewExpanded: false,
  decoderStallNotice: false,

  lobbyDraftKey: "",
  lobbyError: null,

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
      void ipcClient.windowSetFullscreen(false);
    }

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
      revealedKey: shouldClearKey ? null : prev.revealedKey,
      revealedKeyExpiresAtMs: shouldClearKey ? null : prev.revealedKeyExpiresAtMs,
      isFullscreen: nextFullscreen,
      fullscreenChatOpen: nextFullscreenChat,
      fullscreenStatsOpen: nextFullscreenStats,
      localPreviewExpanded: shareEnded ? false : prev.localPreviewExpanded,
      decoderStallNotice:
        controlEnded || enteredFocus || next.phase === "lobby"
          ? false
          : prev.decoderStallNotice,
      unreadChatCount: nextUnread,
      chatDraft: next.phase === "lobby" ? "" : prev.chatDraft,
      chatSending: next.phase === "lobby" ? false : prev.chatSending,
    });
  },

  setAudioLevels: (levels) => set({ audioLevels: levels }),
  setMediaStats: (stats) => set({ mediaStats: stats }),
  setSettings: (settings) =>
    set({
      settings,
      selectedPreset: settings.audio.defaultSharePreset,
    }),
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
    set({
      isFullscreen: enabled,
      fullscreenChatOpen: enabled ? false : false,
      fullscreenStatsOpen: false,
    });
    void ipcClient.windowSetFullscreen(enabled);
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
  clearUnreadChat: () => set({ unreadChatCount: 0 }),
  setChatDraft: (draft) => set({ chatDraft: draft }),
  setChatSending: (sending) => set({ chatSending: sending }),

  setLobbyDraftKey: (key) => set({ lobbyDraftKey: key }),
  setLobbyError: (err) => set({ lobbyError: err }),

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
      void ipcClient.ctrlSetFocus({ focused: false, relativeMouse: false });
      return { handled: true, level: 2, action: "release_control_focus" };
    }

    // Level 3: Exit immersive fullscreen
    if (state.isFullscreen) {
      set({
        isFullscreen: false,
        fullscreenChatOpen: false,
        fullscreenStatsOpen: false,
      });
      void ipcClient.windowSetFullscreen(false);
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
    clearRevealTimer();
    clearToastTimer();
    set({
      snapshot: structuredClone(INITIAL_UI_SNAPSHOT),
      audioLevels: { selfRms: 0, selfSpeaking: false, peerSpeaking: {} },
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
  chatSending: false,
      localPreviewExpanded: false,
      decoderStallNotice: false,
      lobbyDraftKey: "",
      lobbyError: null,
      revealedKey: null,
      revealedKeyExpiresAtMs: null,
      toast: null,
    });
  },
}));
