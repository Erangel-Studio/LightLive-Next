import {
  AlertTriangle,
  Gamepad2,
  Keyboard,
  MousePointer2,
  Pause,
  X,
} from "lucide-react";
import {
  useCallback,
  useEffect,
  useMemo,
  useLayoutEffect,
  useRef,
  type CompositionEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type WheelEvent as ReactWheelEvent,
} from "react";
import { controllerFocusStamp, sameControllerGrant, ipcClient, isTauriRuntime } from "../../ipc/client";
import { CONTROL_SCOPE_KM, extractErrorMessage, type CtrlInputEvent } from "../../ipc/types";
import { LocalPreviewCanvas } from "../../renderer/LocalPreviewCanvas";
import { WebCodecsCanvas } from "../../renderer/WebCodecsCanvas";
import { registerControllerFocusRelease, useAppStore } from "../../store/useAppStore";
import { beginControllerInputDiagnostics } from "./controllerInputDiagnostics";
import {
  clampUtf8Bytes,
  computeNormalizedCoords,
  mapDomMouseButton,
} from "./utils";

type StampedInput = CtrlInputEvent & { shareEpoch: number; roomSessionId: string | null; focusGeneration: number };
type QueuedInput = { event: StampedInput; enqueuedAtMs: number };
const MAX_INPUT_QUEUE = 128;
// Match the native ingress freshness budget for disposable absolute positions.
const MAX_MOTION_QUEUE_AGE_MS = 100;
// Never deliver an arbitrarily delayed key/button/wheel edge. Fail closed
// rather than silently dropping a release and leaving remote state pressed.
const MAX_RELIABLE_QUEUE_AGE_MS = 500;
function isRemoteChrome(target: EventTarget | null) {
  return target instanceof Element && Boolean(target.closest("[data-remote-chrome='true']"));
}

export interface ControllerFocusOverlayProps {
  shareEpoch: number;
  inFullscreen?: boolean;
}

export function ControllerFocusOverlay({
  shareEpoch,
  inFullscreen = false,
}: ControllerFocusOverlayProps) {
  const snapshot = useAppStore((s) => s.snapshot);
  const nativeRestricted = isTauriRuntime();
  const videoFrameAvailable = useAppStore((s) => s.videoFrameAvailable);
  const selfPlatform = useAppStore((s) => s.platform);
  const decoderStallNotice = useAppStore((s) => s.decoderStallNotice);
  const setDecoderStallNotice = useAppStore((s) => s.setDecoderStallNotice);
  const showToast = useAppStore((s) => s.showToast);

  const stageRef = useRef<HTMLDivElement | null>(null);
  const imeInputRef = useRef<HTMLInputElement | null>(null);
  const seqRef = useRef(0);
  const inputBlocked = useRef(true);
  const inputQueue = useRef<QueuedInput[]>([]);
  const diagnostics = useRef<ReturnType<typeof beginControllerInputDiagnostics> | null>(null);
  const drainInputRef = useRef<() => void>(() => {});
  const sending = useRef(false);
  const releaseGeneration = useRef(0);
  const focusPending = useRef(false);
  const explicitlyReleased = useRef(false);
  const lockRequested = useRef(false);
  const heldPointers = useRef(new Map<number, Map<number, { xNorm: number; yNorm: number }>>());
  const composingIme = useRef(false);

  const coord = snapshot.coord;
  const control = coord?.control;
  const share = coord?.share;
  const selfPeerId = snapshot.selfPeerId;

  const isController = Boolean(
    snapshot.phase === "active" && selfPeerId &&
      control && (control.grantedScope & CONTROL_SCOPE_KM) !== 0 && share?.shareEpoch === shareEpoch &&
      control.controllerPeerId === selfPeerId &&
      (control.status === "active" || control.status === "paused"),
  );
  const isPausedByHost = isController && control?.status === "paused";
  const isStandby =
    isController &&
    !isPausedByHost &&
    snapshot.localControl.viewMode === "l3a_standby";
  const isFocused =
    isController &&
    !isPausedByHost &&
    snapshot.localControl.viewMode === "l3b_active";

  const relativeMouseLocked = snapshot.localControl.relativeMouseLocked && Boolean(stageRef.current && document.pointerLockElement === stageRef.current);
  const smartCrossOsMap = snapshot.localControl.smartCrossOsMap;
  const controlEpoch = control?.controlEpoch ?? 0;
  const focusBinding = useMemo(() => controllerFocusStamp(snapshot), [
    snapshot.imgBaseUrl, share?.shareEpoch, controlEpoch, snapshot.localControl.focusGeneration,
  ]);

  const hostPeer = useMemo(() => {
    const id = control?.hostPeerId ?? share?.sharerPeerId;
    if (!id || !coord) return null;
    return coord.peers.find((p) => p.peerId === id) ?? null;
  }, [control?.hostPeerId, share?.sharerPeerId, coord]);

  const hostName = hostPeer?.nickname ?? "对方";
  const isCrossOs = Boolean(hostPeer && hostPeer.platform !== selfPlatform);

  const nextSeq = () => {
    seqRef.current += 1;
    return seqRef.current;
  };

  const exitPointerLockSafely = useCallback(() => {
    if (
      typeof document !== "undefined" &&
      document.pointerLockElement &&
      typeof document.exitPointerLock === "function"
    ) {
      try {
        document.exitPointerLock();
      } catch {
        // ignore pointer lock release errors
      }
    }
  }, []);

  const blockInput = useCallback(() => {
    inputBlocked.current = true;
    if (diagnostics.current) {
      diagnostics.current.active = false;
      diagnostics.current.cancelledQueued += inputQueue.current.length;
      diagnostics.current.setDepth(0);
    }
    inputQueue.current = [];
    ++releaseGeneration.current;
    lockRequested.current = false;
    const pointers = Array.from(heldPointers.current.keys());
    heldPointers.current.clear();
    for (const id of pointers) {
      try { if (stageRef.current?.hasPointerCapture?.(id)) stageRef.current.releasePointerCapture(id); } catch { /* OS/backend focus release is authoritative */ }
    }
    exitPointerLockSafely();
  }, [exitPointerLockSafely]);

  const releaseFocus = useCallback(async () => {
    explicitlyReleased.current = true;
    blockInput();
    try {
      await ipcClient.ctrlSetFocus({
        focused: false,
        relativeMouse: false,
        binding: focusBinding,
      });
    } catch (err) {
      // If the host confirmed the pending focus before this blur arrived,
      // release its newly observed token, but never a replacement grant.
      const current = useAppStore.getState().snapshot;
      const next = controllerFocusStamp(current);
      if (explicitlyReleased.current && current.localControl.viewMode === "l3b_active"
          && sameControllerGrant(next, focusBinding) && next?.focusGeneration !== focusBinding?.focusGeneration) {
        try {
          await ipcClient.ctrlSetFocus({ focused: false, relativeMouse: false, binding: next });
          return;
        } catch { /* the backend lease watchdog remains authoritative */ }
      }
      showToast(extractErrorMessage(err), "warn");
    }
  }, [blockInput, focusBinding, showToast]);

  useLayoutEffect(() => registerControllerFocusRelease(() => {
    if (!isFocused && !focusPending.current) return false;
    void releaseFocus();
    return true;
  }), [isFocused, releaseFocus]);

  const enterFocus = useCallback(async () => {
    if (!isController || isPausedByHost || focusPending.current) return;
    if (nativeRestricted && !videoFrameAvailable) { showToast("等待有效共享画面，暂不能聚焦控制", "warn"); return; }
    focusPending.current = true;
    explicitlyReleased.current = false;
    const generation = releaseGeneration.current;
    setDecoderStallNotice(false);
    try {
      const confirmed = await ipcClient.ctrlSetFocus({
        focused: true,
        relativeMouse: false,
        smartCrossOsMap: isCrossOs && smartCrossOsMap,
        binding: focusBinding,
      });
      if (generation === releaseGeneration.current) stageRef.current?.focus();
      else if (explicitlyReleased.current && confirmed?.localControl.viewMode === "l3b_active") {
        const accepted = controllerFocusStamp(confirmed);
        const current = controllerFocusStamp(useAppStore.getState().snapshot);
        if (sameControllerGrant(accepted, focusBinding) && sameControllerGrant(current, accepted)) {
          await ipcClient.ctrlSetFocus({ focused: false, relativeMouse: false, binding: accepted });
        }
      }
    } catch (err) {
      blockInput();
      showToast(extractErrorMessage(err), "warn");
    } finally { focusPending.current = false; }
  }, [
    blockInput,
    focusBinding,
    isCrossOs,
    isController,
    isPausedByHost,
    nativeRestricted,
    videoFrameAvailable,
    setDecoderStallNotice,
    smartCrossOsMap,
    showToast,
  ]);

  const handleToggleRelativeMouse = async () => {
    if (!isFocused || inputBlocked.current || nativeRestricted) return;
    if (relativeMouseLocked || lockRequested.current) {
      await releaseFocus();
      return;
    }
    const stage = stageRef.current;
    if (!stage?.requestPointerLock) {
      showToast("当前窗口不支持相对鼠标锁定", "warn");
      await releaseFocus();
      return;
    }
    lockRequested.current = true;
    try {
      await stage.requestPointerLock();
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
      await releaseFocus();
    }
  };

  useEffect(() => {
    if (!isFocused) { lockRequested.current = false; exitPointerLockSafely(); return; }
    const onLockChange = () => {
      if (document.pointerLockElement === stageRef.current && lockRequested.current) {
        lockRequested.current = false;
        void ipcClient.ctrlSetFocus({ focused: true, relativeMouse: true, smartCrossOsMap: false, binding: focusBinding })
          .catch(() => { void releaseFocus(); });
      } else if (document.pointerLockElement !== stageRef.current && (lockRequested.current || snapshot.localControl.relativeMouseLocked)) {
        void releaseFocus();
      }
    };
    const onLockError = () => {
      if (!lockRequested.current) return;
      showToast("相对鼠标锁定失败，已释放控制聚焦", "warn");
      void releaseFocus();
    };
    document.addEventListener("pointerlockchange", onLockChange);
    document.addEventListener("pointerlockerror", onLockError);
    return () => {
      document.removeEventListener("pointerlockchange", onLockChange);
      document.removeEventListener("pointerlockerror", onLockError);
    };
  }, [isFocused, snapshot.localControl.relativeMouseLocked, releaseFocus, exitPointerLockSafely, showToast, focusBinding]);

  const drainInput = () => {
    if (sending.current || inputBlocked.current) return;
    const stats = diagnostics.current;
    let next: QueuedInput | undefined;
    // Skip only disposable expired absolute snapshots, preserving all other
    // input ordering and the existing per-focus generation validation.
    while ((next = inputQueue.current.shift())) {
      stats?.setDepth(inputQueue.current.length);
      const event = next.event;
      const current = useAppStore.getState().snapshot;
      if (current.phase !== "active" || current.coord?.control.controlEpoch !== event.controlEpoch ||
          current.coord?.share.shareEpoch !== event.shareEpoch || current.imgBaseUrl !== event.roomSessionId ||
          (current.localControl.focusGeneration ?? 0) !== event.focusGeneration ||
          current.localControl.viewMode !== "l3b_active") {
        if (stats) stats.cancelledQueued += 1 + inputQueue.current.length;
        inputQueue.current = [];
        stats?.setDepth(0);
        return;
      }
      const age = Math.max(0, performance.now() - next.enqueuedAtMs);
      stats?.queueAge.record(age);
      if (next.event.kind === "absMove" && age > MAX_MOTION_QUEUE_AGE_MS) {
        if (stats) stats.staleMotionDropped += 1;
        continue;
      }
      if (age > MAX_RELIABLE_QUEUE_AGE_MS) {
        if (stats) stats.staleReliableAborts += 1;
        showToast("远程输入延迟过高，已释放控制聚焦", "warn");
        void releaseFocus();
        return;
      }
      break;
    }
    if (!next) return;
    const event = next.event;
    const generation = releaseGeneration.current;
    sending.current = true;
    const startedAtMs = performance.now();
    void ipcClient.ctrlSendInput(event).then(() => {
      if (stats) stats.ipcCompleted += 1;
    }).catch((err) => {
      if (stats) stats.ipcFailed += 1;
      if (inputBlocked.current || generation !== releaseGeneration.current) return;
      showToast(extractErrorMessage(err), "warn");
      void releaseFocus();
    }).finally(() => {
      stats?.ipcRoundtrip.record(performance.now() - startedAtMs);
      sending.current = false;
      // An in-flight IPC from an earlier focus must not drain a new grant
      // through an old releaseFocus closure after the component re-renders.
      drainInputRef.current();
    });
  };
  useLayoutEffect(() => { drainInputRef.current = drainInput; });

  const sendInput = (event: CtrlInputEvent) => {
    if (inputBlocked.current || !isFocused) return;
    const stamped: StampedInput = { ...event, shareEpoch, roomSessionId: snapshot.imgBaseUrl,
      focusGeneration: snapshot.localControl.focusGeneration ?? 0 };
    const queued: QueuedInput = { event: stamped, enqueuedAtMs: performance.now() };
    const queue = inputQueue.current;
    const stats = diagnostics.current;
    // Coalesce only adjacent absolute motion; do not reorder reliable transitions.
    if (stats) stats.enqueued += 1;
    if (event.kind === "absMove" && queue.at(-1)?.event.kind === "absMove") {
      queue[queue.length - 1] = queued;
      if (stats) stats.coalescedMotion += 1;
    } else if (queue.length >= MAX_INPUT_QUEUE) {
      // Never silently drop a key/button transition.
      if (stats) stats.queueOverflowAborts += 1;
      showToast("远程输入拥塞，已释放控制聚焦", "warn");
      void releaseFocus();
      return;
    } else queue.push(queued);
    stats?.setDepth(queue.length);
    drainInput();
  };

  const handleToggleCrossOsMap = async () => {
    if (relativeMouseLocked) return;
    try {
      await ipcClient.ctrlSetFocus({
        focused: true,
        relativeMouse: false,
        smartCrossOsMap: !smartCrossOsMap,
        binding: focusBinding,
      });
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleRevokeControl = async () => {
    explicitlyReleased.current = true;
    blockInput();
    setDecoderStallNotice(false);
    try {
      await ipcClient.ctrlRevokeOnly();
      showToast("已请求退出远程控制权，等待状态同步", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  // Auto-release focus on window blur so remote keys never get stuck
  useEffect(() => {
    if (!isController) return;
    const onBlur = () => {
      if (isFocused || focusPending.current) void releaseFocus();
    };
    window.addEventListener("blur", onBlur);
    return () => window.removeEventListener("blur", onBlur);
  }, [isController, isFocused, releaseFocus]);

  // Keep DOM focus on active overlay so keyboard events flow immediately
  useLayoutEffect(() => {
    if (isFocused && !explicitlyReleased.current) {
      const roomSessionId = snapshot.imgBaseUrl;
      const focusGeneration = snapshot.localControl.focusGeneration ?? 0;
      const controllerId = snapshot.selfPeerId;
      const hostId = snapshot.coord?.control.hostPeerId;
      const isCurrentGrant = () => {
        const current = useAppStore.getState().snapshot;
        const coord = current.coord;
        return Boolean(current.phase === "active" && current.imgBaseUrl === roomSessionId &&
          controllerId && hostId && current.selfPeerId === controllerId &&
          coord?.share.status === "active" && coord.share.shareEpoch === shareEpoch &&
          coord.share.sharerPeerId === hostId && coord.control.hostPeerId === hostId &&
          coord.control.controllerPeerId === controllerId && coord.control.controlEpoch === controlEpoch &&
          (coord.control.status === "active" || coord.control.status === "paused") &&
          (coord.control.grantedScope & CONTROL_SCOPE_KM) !== 0);
      };
      diagnostics.current = beginControllerInputDiagnostics(isCurrentGrant, () => {
        const current = useAppStore.getState().snapshot;
        return (current.localControl.focusGeneration ?? 0) === focusGeneration &&
          current.localControl.viewMode === "l3b_active" && current.coord?.control.status === "active";
      });
      inputBlocked.current = false;
      stageRef.current?.focus();
    } else {
      blockInput();
    }
    return () => blockInput();
  }, [isFocused, controlEpoch, shareEpoch, snapshot.imgBaseUrl, snapshot.localControl.focusGeneration, blockInput]);

  const getVideoRectCoords = (clientX: number, clientY: number) => {
    const el = stageRef.current;
    if (!el) return null;
    const rect = el.getBoundingClientRect();
    return computeNormalizedCoords(
      clientX,
      clientY,
      rect,
      share?.displayWidth ?? 0,
      share?.displayHeight ?? 0,
    );
  };

  const handlePointerMove = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (isRemoteChrome(e.target) || !isFocused || (nativeRestricted && heldPointers.current.size > 0)) return;
    if (relativeMouseLocked) {
      if (e.movementX !== 0 || e.movementY !== 0) {
        sendInput({
          kind: "relDelta",
          controlEpoch,
          seq: nextSeq(),
          dx: e.movementX,
          dy: e.movementY,
        });
      }
      return;
    }

    const pt = getVideoRectCoords(e.clientX, e.clientY);
    if (!pt) return;
    sendInput({
      kind: "absMove",
      controlEpoch,
      seq: nextSeq(),
      xNorm: pt.xNorm,
      yNorm: pt.yNorm,
    });
  };

  const handlePointerDown = (e: ReactPointerEvent<HTMLDivElement>) => {
    // Ignore clicks on overlay toolbar controls
    if (
      isRemoteChrome(e.target)
    ) {
      return;
    }

    if (isStandby) {
      void enterFocus();
      return;
    }
    if (!isFocused || inputBlocked.current) return;

    const pt = getVideoRectCoords(e.clientX, e.clientY);
    if (!pt || !Number.isInteger(e.button) || e.button < 0 || e.button > 4) return;
    const held = heldPointers.current.get(e.pointerId) ?? new Map();
    if (held.has(e.button)) return;
    held.set(e.button, pt);
    heldPointers.current.set(e.pointerId, held);
    try {
      if (!e.currentTarget.setPointerCapture) throw new Error("此窗口无法捕获鼠标拖动");
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch { void releaseFocus(); return; }
    sendInput({
      kind: "mouseBtn",
      controlEpoch,
      seq: nextSeq(),
      down: true,
      button: mapDomMouseButton(e.button),
      xNorm: pt.xNorm,
      yNorm: pt.yNorm,
    });
  };

  const handlePointerUp = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (!isFocused) return;
    const held = heldPointers.current.get(e.pointerId);
    const previous = held?.get(e.button);
    if (!previous || !held) return;
    held.delete(e.button);
    if (held.size === 0) heldPointers.current.delete(e.pointerId);
    const pt = nativeRestricted ? previous : getVideoRectCoords(e.clientX, e.clientY) ?? previous;
    sendInput({
      kind: "mouseBtn", controlEpoch, seq: nextSeq(), down: false,
      button: mapDomMouseButton(e.button), xNorm: pt.xNorm, yNorm: pt.yNorm,
    });
    try {
      if (!held.size && e.currentTarget.hasPointerCapture?.(e.pointerId)) e.currentTarget.releasePointerCapture(e.pointerId);
    } catch { void releaseFocus(); }
  };

  const handlePointerCancel = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (heldPointers.current.has(e.pointerId)) void releaseFocus();
  };

  const handleWheel = (e: ReactWheelEvent<HTMLDivElement>) => {
    if (!isFocused) return;
    if (
      isRemoteChrome(e.target)
    ) {
      return;
    }
    const pt = getVideoRectCoords(e.clientX, e.clientY);
    if (!pt) return;
    e.preventDefault();
    sendInput({
      kind: "wheel",
      controlEpoch,
      seq: nextSeq(),
      dx: e.deltaX * (e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? (stageRef.current?.clientWidth || 1) : 1),
      dy: e.deltaY * (e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? (stageRef.current?.clientHeight || 1) : 1),
      xNorm: pt.xNorm,
      yNorm: pt.yNorm,
    });
  };

  const handleKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (!isFocused || inputBlocked.current || isRemoteChrome(e.target)) return;
    // Escape is handled by the global 4-level Escape stack (releases focus, stays in fullscreen)
    if (e.key === "Escape") return;
    if (e.target === imeInputRef.current) {
      e.stopPropagation();
      if (e.key === "Enter" && !composingIme.current && !e.nativeEvent.isComposing && e.keyCode !== 229) {
        e.preventDefault();
        const text = clampUtf8Bytes(imeInputRef.current.value, 512);
        if (text) sendInput({ kind: "imeCommit", controlEpoch, seq: nextSeq(), text });
        imeInputRef.current.value = "";
      }
      return;
    }

    // Shield local M/F shortcuts and forward key to remote host
    e.preventDefault();
    e.stopPropagation();

    sendInput({
      kind: "key",
      controlEpoch,
      seq: nextSeq(),
      down: true,
      code: e.code || e.key,
      repeat: e.repeat,
      smartCrossOsMap: !relativeMouseLocked && isCrossOs && smartCrossOsMap,
    });
  };

  const handleKeyUp = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (!isFocused || inputBlocked.current || e.key === "Escape" || isRemoteChrome(e.target)) return;
    if (e.target === imeInputRef.current) { e.stopPropagation(); return; }
    e.preventDefault();
    e.stopPropagation();
    sendInput({
      kind: "key",
      controlEpoch,
      seq: nextSeq(),
      down: false,
      code: e.code || e.key,
      repeat: false,
      smartCrossOsMap: !relativeMouseLocked && isCrossOs && smartCrossOsMap,
    });
  };

  const handleCompositionEnd = (e: CompositionEvent<HTMLInputElement>) => {
    composingIme.current = false;
    if (!isFocused) return;
    const committed = clampUtf8Bytes(e.data ?? "", 512);
    if (imeInputRef.current) {
      imeInputRef.current.value = "";
    }
    if (!committed) return;
    sendInput({
      kind: "imeCommit",
      controlEpoch,
      seq: nextSeq(),
      text: committed,
    });
  };

  return (
    <div
      ref={stageRef}
      tabIndex={isController ? 0 : -1}
      className={`ll-remote-overlay${isFocused ? " is-focused" : ""}${isStandby ? " is-standby" : ""}`}
      data-testid="controller-focus-overlay"
      data-control-focused={isFocused ? "true" : "false"}
      onPointerMove={handlePointerMove}
      onPointerDown={handlePointerDown}
      onPointerUp={handlePointerUp}
      onPointerCancel={handlePointerCancel}
      onLostPointerCapture={handlePointerCancel}
      onBlur={(e) => {
        if ((isFocused || focusPending.current) && (!(e.relatedTarget instanceof Node) || !e.currentTarget.contains(e.relatedTarget))) void releaseFocus();
      }}
      onWheel={handleWheel}
      onKeyDown={handleKeyDown}
      onKeyUp={handleKeyUp}
      onContextMenu={(e) => {
        if (isFocused && !isRemoteChrome(e.target)) e.preventDefault();
      }}
    >
      {selfPeerId && share?.sharerPeerId === selfPeerId ? (
        <LocalPreviewCanvas shareEpoch={shareEpoch} />
      ) : <WebCodecsCanvas
        shareEpoch={shareEpoch}
        isControlFocused={isFocused}
        onDecoderStall={() => {
          void releaseFocus();
          setDecoderStallNotice(true);
        }}
      />}

      {/* Visually-hidden IME capture sink when actively controlling */}
      {isFocused && (
        <input
          ref={imeInputRef}
          type="text"
          aria-label="远程输入法提交桥接"
          className="ll-sr-only"
          tabIndex={-1}
          onCompositionStart={() => { composingIme.current = true; }}
          onCompositionEnd={handleCompositionEnd}
        />
      )}

      {/* 2s decoder stall notice (never auto-recaptures focus) */}
      {decoderStallNotice && (
        <div
          className="ll-remote-stall-banner"
          role="status"
          data-remote-chrome="true"
          data-testid="decoder-stall-notice"
        >
          <AlertTriangle size={15} strokeWidth={1.75} aria-hidden="true" />
          <span>画面暂停刷新，已自动释放操作聚焦，画面恢复后请重新点击画面继续</span>
          <button
            type="button"
            className="ll-btn sm icon-only ghost"
            aria-label="关闭停滞提示"
            title="关闭提示"
            onClick={() => setDecoderStallNotice(false)}
          >
            <X size={14} strokeWidth={1.75} aria-hidden="true" />
          </button>
        </div>
      )}

      {/* Paused by host */}
      {isPausedByHost && (
        <div
          className="ll-remote-status-bar is-paused"
          data-remote-chrome="true"
          data-testid="controller-paused-bar"
        >
          <div style={{ display: "inline-flex", alignItems: "center", gap: "6px" }}>
            <Pause size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>对方已暂停远程操作，请等待机主本机恢复</span>
          </div>
          <button
            type="button"
            className="ll-btn sm"
            onClick={() => void handleRevokeControl()}
          >
            退出控制权
          </button>
        </div>
      )}

      {/* Standby state: click video to start controlling */}
      {isStandby && (
        <div
          className="ll-remote-status-bar is-standby"
          data-remote-chrome="true"
          data-testid="controller-standby-bar"
        >
          <div style={{ display: "inline-flex", alignItems: "center", gap: "6px" }}>
            <MousePointer2
              size={14}
              strokeWidth={1.75}
              style={{ color: "var(--ll-control-accent)" }}
              aria-hidden="true"
            />
            <span>已获控制权 · 点击画面开始操作</span>
          </div>
          <button
            type="button"
            className="ll-btn sm"
            onClick={() => void handleRevokeControl()}
          >
            退出控制权
          </button>
        </div>
      )}

      {/* Active focus state */}
      {isFocused && (
        <div
          className={`ll-remote-status-bar is-active${inFullscreen ? " is-fullscreen-compact" : ""}`}
          data-remote-chrome="true"
          data-testid="controller-active-bar"
        >
          <div style={{ display: "inline-flex", alignItems: "center", gap: "6px" }}>
            <MousePointer2
              size={14}
              strokeWidth={1.75}
              style={{ color: "var(--ll-control-accent)" }}
              aria-hidden="true"
            />
            <span>正在控制 {hostName} · 按 Esc 释放聚焦{nativeRestricted ? " · 支持点按，拖动未开放" : ""}</span>
          </div>

          <div style={{ display: "inline-flex", alignItems: "center", gap: "6px" }}>
            <button
              type="button"
              className={`ll-btn sm${relativeMouseLocked ? " control" : ""}`}
              aria-pressed={relativeMouseLocked}
              disabled={nativeRestricted}
              onClick={() => void handleToggleRelativeMouse()}
              title={nativeRestricted ? "相对鼠标锁定尚未通过平台验收" : "游戏第一人称视角相对鼠标锁定"}
            >
              <Gamepad2 size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>游戏视角锁鼠标</span>
            </button>

            <button type="button" className="ll-btn sm" disabled={relativeMouseLocked}
              onClick={() => imeInputRef.current?.focus()} title="输入法文字提交，按回车提交普通文字">输入文字</button>
            {isCrossOs && (
              <button
                type="button"
                className={`ll-btn sm${!relativeMouseLocked && smartCrossOsMap ? " control-soft" : ""}`}
                disabled={relativeMouseLocked}
                aria-pressed={!relativeMouseLocked && smartCrossOsMap}
                onClick={() => void handleToggleCrossOsMap()}
                title={
                  relativeMouseLocked
                    ? "游戏锁鼠标模式下直通原始按键"
                    : "跨系统智能映射 Cmd 与 Ctrl 快捷键"
                }
              >
                <Keyboard size={14} strokeWidth={1.75} aria-hidden="true" />
                <span>Cmd↔Ctrl</span>
              </button>
            )}

            <button
              type="button"
              className="ll-btn sm"
              onClick={() => void releaseFocus()}
            >
              释放聚焦
            </button>

            <button
              type="button"
              className="ll-btn sm"
              onClick={() => void handleRevokeControl()}
            >
              退出控制权
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
