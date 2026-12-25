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
  useRef,
  type CompositionEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type WheelEvent as ReactWheelEvent,
} from "react";
import { ipcClient } from "../../ipc/client";
import { extractErrorMessage } from "../../ipc/types";
import { WebCodecsCanvas } from "../../renderer/WebCodecsCanvas";
import { useAppStore } from "../../store/useAppStore";
import {
  clampUtf8Bytes,
  computeNormalizedCoords,
  mapDomMouseButton,
} from "./utils";

export interface ControllerFocusOverlayProps {
  shareEpoch: number;
  inFullscreen?: boolean;
}

export function ControllerFocusOverlay({
  shareEpoch,
  inFullscreen = false,
}: ControllerFocusOverlayProps) {
  const snapshot = useAppStore((s) => s.snapshot);
  const selfPlatform = useAppStore((s) => s.platform);
  const decoderStallNotice = useAppStore((s) => s.decoderStallNotice);
  const setDecoderStallNotice = useAppStore((s) => s.setDecoderStallNotice);
  const showToast = useAppStore((s) => s.showToast);

  const stageRef = useRef<HTMLDivElement | null>(null);
  const imeInputRef = useRef<HTMLInputElement | null>(null);
  const seqRef = useRef(0);

  const coord = snapshot.coord;
  const control = coord?.control;
  const share = coord?.share;
  const selfPeerId = snapshot.selfPeerId;

  const isController = Boolean(
    selfPeerId &&
      control &&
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

  const relativeMouseLocked = snapshot.localControl.relativeMouseLocked;
  const smartCrossOsMap = snapshot.localControl.smartCrossOsMap;
  const controlEpoch = control?.controlEpoch ?? 0;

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

  const releaseFocus = useCallback(async () => {
    exitPointerLockSafely();
    try {
      await ipcClient.ctrlSetFocus({
        focused: false,
        relativeMouse: false,
      });
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  }, [exitPointerLockSafely, showToast]);

  const enterFocus = useCallback(async () => {
    if (!isController || isPausedByHost) return;
    setDecoderStallNotice(false);
    try {
      await ipcClient.ctrlSetFocus({
        focused: true,
        relativeMouse: false,
        smartCrossOsMap,
      });
      stageRef.current?.focus();
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  }, [
    isController,
    isPausedByHost,
    setDecoderStallNotice,
    smartCrossOsMap,
    showToast,
  ]);

  const handleToggleRelativeMouse = async () => {
    const nextRelative = !relativeMouseLocked;
    try {
      await ipcClient.ctrlSetFocus({
        focused: true,
        relativeMouse: nextRelative,
        smartCrossOsMap: nextRelative ? false : smartCrossOsMap,
      });
      if (nextRelative) {
        stageRef.current?.requestPointerLock?.();
      } else {
        exitPointerLockSafely();
      }
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleToggleCrossOsMap = async () => {
    if (relativeMouseLocked) return;
    try {
      await ipcClient.ctrlSetFocus({
        focused: true,
        relativeMouse: false,
        smartCrossOsMap: !smartCrossOsMap,
      });
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleRevokeControl = async () => {
    exitPointerLockSafely();
    setDecoderStallNotice(false);
    try {
      await ipcClient.ctrlRevokeOnly();
      showToast("已退出远程控制权，继续观看画面", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  // Auto-release focus on window blur so remote keys never get stuck
  useEffect(() => {
    if (!isFocused) return;
    const onBlur = () => {
      void releaseFocus();
    };
    window.addEventListener("blur", onBlur);
    return () => window.removeEventListener("blur", onBlur);
  }, [isFocused, releaseFocus]);

  // Keep DOM focus on active overlay so keyboard events flow immediately
  useEffect(() => {
    if (isFocused) {
      stageRef.current?.focus();
    }
  }, [isFocused]);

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
    if (!isFocused) return;
    if (relativeMouseLocked) {
      if (e.movementX !== 0 || e.movementY !== 0) {
        void ipcClient.ctrlSendInput({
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
    void ipcClient.ctrlSendInput({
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
      e.target instanceof HTMLElement &&
      e.target.closest("[data-remote-chrome='true']")
    ) {
      return;
    }

    if (isStandby) {
      void enterFocus();
      return;
    }
    if (!isFocused) return;

    const pt = getVideoRectCoords(e.clientX, e.clientY);
    if (!pt) return;
    void ipcClient.ctrlSendInput({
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
    if (
      e.target instanceof HTMLElement &&
      e.target.closest("[data-remote-chrome='true']")
    ) {
      return;
    }
    const pt = getVideoRectCoords(e.clientX, e.clientY);
    if (!pt) return;
    void ipcClient.ctrlSendInput({
      kind: "mouseBtn",
      controlEpoch,
      seq: nextSeq(),
      down: false,
      button: mapDomMouseButton(e.button),
      xNorm: pt.xNorm,
      yNorm: pt.yNorm,
    });
  };

  const handleWheel = (e: ReactWheelEvent<HTMLDivElement>) => {
    if (!isFocused) return;
    if (
      e.target instanceof HTMLElement &&
      e.target.closest("[data-remote-chrome='true']")
    ) {
      return;
    }
    const pt = getVideoRectCoords(e.clientX, e.clientY);
    if (!pt) return;
    e.preventDefault();
    void ipcClient.ctrlSendInput({
      kind: "wheel",
      controlEpoch,
      seq: nextSeq(),
      dx: e.deltaX,
      dy: e.deltaY,
      xNorm: pt.xNorm,
      yNorm: pt.yNorm,
    });
  };

  const handleKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (!isFocused) return;
    // Escape is handled by the global 4-level Escape stack (releases focus, stays in fullscreen)
    if (e.key === "Escape") return;

    // Shield local M/F shortcuts and forward key to remote host
    e.preventDefault();
    e.stopPropagation();

    void ipcClient.ctrlSendInput({
      kind: "key",
      controlEpoch,
      seq: nextSeq(),
      down: true,
      code: e.code || e.key,
      repeat: e.repeat,
      smartCrossOsMap: relativeMouseLocked ? false : smartCrossOsMap,
    });
  };

  const handleKeyUp = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (!isFocused || e.key === "Escape") return;
    e.preventDefault();
    e.stopPropagation();
    void ipcClient.ctrlSendInput({
      kind: "key",
      controlEpoch,
      seq: nextSeq(),
      down: false,
      code: e.code || e.key,
      repeat: false,
      smartCrossOsMap: relativeMouseLocked ? false : smartCrossOsMap,
    });
  };

  const handleCompositionEnd = (e: CompositionEvent<HTMLInputElement>) => {
    if (!isFocused) return;
    const committed = clampUtf8Bytes(e.data ?? "", 512);
    if (imeInputRef.current) {
      imeInputRef.current.value = "";
    }
    if (!committed) return;
    void ipcClient.ctrlSendInput({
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
      onWheel={handleWheel}
      onKeyDown={handleKeyDown}
      onKeyUp={handleKeyUp}
      onContextMenu={(e) => {
        if (isFocused) e.preventDefault();
      }}
    >
      <WebCodecsCanvas
        shareEpoch={shareEpoch}
        isControlFocused={isFocused}
        onDecoderStall={() => {
          exitPointerLockSafely();
          setDecoderStallNotice(true);
        }}
      />

      {/* Visually-hidden IME capture sink when actively controlling */}
      {isFocused && (
        <input
          ref={imeInputRef}
          type="text"
          aria-label="远程输入法提交桥接"
          className="ll-sr-only"
          tabIndex={-1}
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
            <span>正在控制 {hostName} · 按 Esc 释放聚焦</span>
          </div>

          <div style={{ display: "inline-flex", alignItems: "center", gap: "6px" }}>
            <button
              type="button"
              className={`ll-btn sm${relativeMouseLocked ? " control" : ""}`}
              aria-pressed={relativeMouseLocked}
              onClick={() => void handleToggleRelativeMouse()}
              title="游戏第一人称视角相对鼠标锁定"
            >
              <Gamepad2 size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>游戏视角锁鼠标</span>
            </button>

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
