import { AlertTriangle, Gamepad2, Info, ShieldCheck, Unplug } from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import {
  GamepadSlotBadge,
  type GamepadSlotIndex,
} from "./GamepadSlotBadge";

export type GamepadDriverStatus =
  | { kind: "ready" }
  | { kind: "vigem_missing"; hint?: string }
  | { kind: "unsupported_host_os"; hostOs?: string; hint?: string };

export interface GamepadSlotInfo {
  slot: GamepadSlotIndex;
  peerId: string | null;
  nickname: string | null;
  active?: boolean;
}

export interface LocalGamepadPreview {
  index: number;
  id: string;
  lx: number;
  ly: number;
  rx: number;
  ry: number;
  lt: number;
  rt: number;
  pressedButtons: number;
}

export interface GamepadPanelProps {
  slots?: ReadonlyArray<GamepadSlotInfo>;
  isHost?: boolean;
  driverStatus?: GamepadDriverStatus;
  deadzone?: number;
  disabled?: boolean;
  pollIntervalMs?: number;
  onRevokeSlot?: (slot: GamepadSlotIndex) => void;
  onRevokeAll?: () => void;
}

export const DEFAULT_GAMEPAD_DEADZONE = 0.08;

const ALL_SLOTS: readonly GamepadSlotIndex[] = [0, 1, 2, 3];

const DEFAULT_VIGEM_MISSING_HINT =
  "未检测到 ViGEmBus 虚拟手柄驱动，请先安装 ViGEmBus 驱动后再作为 Windows 主机接收虚拟手柄输入。";

const DEFAULT_UNSUPPORTED_HOST_HINT =
  "当前系统暂不支持作为虚拟手柄主机（需 Windows + ViGEmBus），但你仍可连接本机手柄协助控制 Windows 主机。";

/**
 * Applies a scaled inner radial deadzone matching Rust `ll-input::gamepad::apply_deadzone`.
 */
export function applyRadialDeadzone(
  x: number,
  y: number,
  deadzone = DEFAULT_GAMEPAD_DEADZONE,
): { x: number; y: number } {
  const dz = Number.isNaN(deadzone)
    ? DEFAULT_GAMEPAD_DEADZONE
    : Math.min(0.99, Math.max(0, deadzone));
  const clampedX = Math.max(-1, Math.min(1, x));
  const clampedY = Math.max(-1, Math.min(1, y));

  if (dz <= 0) {
    return { x: clampedX, y: clampedY };
  }

  const mag = Math.hypot(clampedX, clampedY);
  if (mag <= dz || mag === 0) {
    return { x: 0, y: 0 };
  }

  const clampedMag = Math.min(1, mag);
  const rescaled = Math.max(0, Math.min(1, (clampedMag - dz) / (1 - dz)));
  const scale = rescaled / mag;
  return {
    x: Number((clampedX * scale).toFixed(2)),
    y: Number((clampedY * scale).toFixed(2)),
  };
}

/**
 * Safely reads connected local gamepads via `navigator.getGamepads?.()` with radial deadzone filtering.
 */
export function readLocalGamepads(
  deadzone = DEFAULT_GAMEPAD_DEADZONE,
): LocalGamepadPreview[] {
  if (
    typeof navigator === "undefined" ||
    typeof navigator.getGamepads !== "function"
  ) {
    return [];
  }

  try {
    const rawList = navigator.getGamepads();
    if (!rawList) return [];
    const previews: LocalGamepadPreview[] = [];

    for (let i = 0; i < rawList.length; i += 1) {
      const gp = rawList[i];
      if (!gp || !gp.connected) continue;

      const left = applyRadialDeadzone(gp.axes[0] ?? 0, gp.axes[1] ?? 0, deadzone);
      const right = applyRadialDeadzone(gp.axes[2] ?? 0, gp.axes[3] ?? 0, deadzone);
      const lt = Number((gp.buttons[6]?.value ?? 0).toFixed(2));
      const rt = Number((gp.buttons[7]?.value ?? 0).toFixed(2));
      const pressedButtons = gp.buttons.filter((b) => b.pressed).length;

      previews.push({
        index: gp.index,
        id: gp.id || `控制器 ${gp.index + 1}`,
        lx: left.x,
        ly: left.y,
        rx: right.x,
        ry: right.y,
        lt,
        rt,
        pressedButtons,
      });
    }

    return previews;
  } catch {
    return [];
  }
}

export function GamepadPanel({
  slots = [],
  isHost = false,
  driverStatus = { kind: "ready" },
  deadzone = DEFAULT_GAMEPAD_DEADZONE,
  disabled = false,
  pollIntervalMs = 120,
  onRevokeSlot,
  onRevokeAll,
}: GamepadPanelProps) {
  const [localGamepads, setLocalGamepads] = useState<LocalGamepadPreview[]>(() =>
    readLocalGamepads(deadzone),
  );

  useEffect(() => {
    const refresh = () => {
      setLocalGamepads(readLocalGamepads(deadzone));
    };

    refresh();
    window.addEventListener("gamepadconnected", refresh);
    window.addEventListener("gamepaddisconnected", refresh);

    const timer =
      pollIntervalMs > 0 ? window.setInterval(refresh, pollIntervalMs) : null;

    return () => {
      window.removeEventListener("gamepadconnected", refresh);
      window.removeEventListener("gamepaddisconnected", refresh);
      if (timer !== null) {
        window.clearInterval(timer);
      }
    };
  }, [deadzone, pollIntervalMs]);

  const normalizedSlots = useMemo<GamepadSlotInfo[]>(() => {
    const bySlot = new Map<GamepadSlotIndex, GamepadSlotInfo>();
    for (const entry of slots) {
      if (entry.slot >= 0 && entry.slot <= 3) {
        bySlot.set(entry.slot, entry);
      }
    }
    return ALL_SLOTS.map(
      (slot) =>
        bySlot.get(slot) ?? {
          slot,
          peerId: null,
          nickname: null,
          active: false,
        },
    );
  }, [slots]);

  const occupiedCount = normalizedSlots.filter(
    (s) => Boolean(s.peerId || s.nickname),
  ).length;
  const deadzonePct = Math.round(
    (Number.isNaN(deadzone) ? DEFAULT_GAMEPAD_DEADZONE : Math.max(0, deadzone)) *
      100,
  );

  return (
    <section
      aria-label="虚拟手柄协助面板"
      data-testid="gamepad-panel"
      style={{
        display: "flex",
        flexDirection: "column",
        gap: "var(--ll-space-3)",
        padding: "var(--ll-space-4)",
        borderRadius: "var(--ll-radius-md)",
        backgroundColor: "var(--ll-bg-surface)",
        border: "1px solid var(--ll-border)",
        color: "var(--ll-ink)",
        fontFamily: "var(--ll-font-sans)",
      }}
    >
      {/* Header */}
      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          gap: "var(--ll-space-2)",
          flexWrap: "wrap",
        }}
      >
        <div
          style={{
            display: "inline-flex",
            alignItems: "center",
            gap: "var(--ll-space-2)",
          }}
        >
          <Gamepad2
            size={18}
            strokeWidth={1.75}
            style={{ color: "var(--ll-accent)" }}
            aria-hidden="true"
          />
          <h3
            style={{
              margin: 0,
              fontSize: "var(--ll-text-md)",
              fontWeight: "var(--ll-weight-semibold)",
              color: "var(--ll-ink)",
            }}
          >
            虚拟手柄协助
          </h3>
          <span
            className="ll-pill mono tabular-nums"
            data-testid="gamepad-occupied-count"
            style={{
              fontSize: "var(--ll-text-xs)",
              fontWeight: "var(--ll-weight-medium)",
              color: "var(--ll-ink-secondary)",
              backgroundColor: "var(--ll-bg-subtle)",
              border: "1px solid var(--ll-border-subtle)",
            }}
          >
            已占用 {occupiedCount} / 4
          </span>
        </div>

        {isHost && occupiedCount > 0 && onRevokeAll ? (
          <button
            type="button"
            className="ll-btn sm ghost"
            disabled={disabled}
            onClick={onRevokeAll}
            data-testid="gamepad-revoke-all"
            style={{
              fontSize: "var(--ll-text-xs)",
              fontWeight: "var(--ll-weight-medium)",
              color: "var(--ll-danger-ink)",
              backgroundColor: "var(--ll-danger-soft)",
              border: "1px solid var(--ll-danger-border)",
            }}
          >
            <Unplug size={13} strokeWidth={1.75} aria-hidden="true" />
            <span>断开全部槽位</span>
          </button>
        ) : null}
      </div>

      {/* Scope notice: gamepad-only does not grab host KM & allows window sharing */}
      <div
        role="note"
        data-testid="gamepad-scope-notice"
        style={{
          display: "flex",
          alignItems: "center",
          gap: "var(--ll-space-2)",
          padding: "var(--ll-space-2) var(--ll-space-3)",
          borderRadius: "var(--ll-radius-sm)",
          backgroundColor: "var(--ll-accent-soft)",
          border: "1px solid var(--ll-accent-soft-border)",
          color: "var(--ll-accent-ink)",
          fontSize: "var(--ll-text-sm)",
          fontWeight: "var(--ll-weight-medium)",
        }}
      >
        <ShieldCheck size={15} strokeWidth={1.75} aria-hidden="true" />
        <span>仅手柄协助（不抢机主键鼠、支持单窗口共享）</span>
      </div>

      {/* ViGEmBus driver missing or unsupported host OS banner */}
      {driverStatus.kind === "vigem_missing" ? (
        <div
          role="alert"
          data-testid="gamepad-vigem-banner"
          style={{
            display: "flex",
            alignItems: "flex-start",
            gap: "var(--ll-space-2)",
            padding: "var(--ll-space-2) var(--ll-space-3)",
            borderRadius: "var(--ll-radius-sm)",
            backgroundColor: "var(--ll-warn-soft)",
            border: "1px solid var(--ll-warn-border)",
            color: "var(--ll-warn-ink)",
            fontSize: "var(--ll-text-sm)",
            lineHeight: 1.45,
          }}
        >
          <AlertTriangle
            size={16}
            strokeWidth={1.75}
            style={{ flexShrink: 0, marginTop: "2px" }}
            aria-hidden="true"
          />
          <div>
            <div style={{ fontWeight: "var(--ll-weight-semibold)" }}>
              缺少 ViGEmBus 虚拟手柄驱动
            </div>
            <div style={{ fontWeight: "var(--ll-weight-regular)" }}>
              {driverStatus.hint ?? DEFAULT_VIGEM_MISSING_HINT}
            </div>
          </div>
        </div>
      ) : null}

      {driverStatus.kind === "unsupported_host_os" ? (
        <div
          role="status"
          data-testid="gamepad-unsupported-host-banner"
          style={{
            display: "flex",
            alignItems: "flex-start",
            gap: "var(--ll-space-2)",
            padding: "var(--ll-space-2) var(--ll-space-3)",
            borderRadius: "var(--ll-radius-sm)",
            backgroundColor: "var(--ll-bg-subtle)",
            border: "1px solid var(--ll-border)",
            color: "var(--ll-ink-secondary)",
            fontSize: "var(--ll-text-sm)",
            lineHeight: 1.45,
          }}
        >
          <Info
            size={16}
            strokeWidth={1.75}
            style={{ flexShrink: 0, marginTop: "2px" }}
            aria-hidden="true"
          />
          <span>{driverStatus.hint ?? DEFAULT_UNSUPPORTED_HOST_HINT}</span>
        </div>
      ) : null}

      {/* 4 Virtual Slots Grid (#1-#4) */}
      <div
        data-testid="gamepad-slot-list"
        style={{
          display: "grid",
          gridTemplateColumns: "repeat(auto-fit, minmax(220px, 1fr))",
          gap: "var(--ll-space-2)",
        }}
      >
        {normalizedSlots.map((item) => (
          <GamepadSlotBadge
            key={item.slot}
            slot={item.slot}
            ownerPeerId={item.peerId}
            ownerNickname={item.nickname}
            active={Boolean(item.active)}
            isHost={isHost}
            disabled={disabled}
            onRevokeSlot={onRevokeSlot}
          />
        ))}
      </div>

      {/* Local Controller Connection & Deadzone Preview */}
      <div
        data-testid="gamepad-local-status"
        style={{
          display: "flex",
          flexDirection: "column",
          gap: "var(--ll-space-2)",
          padding: "var(--ll-space-3)",
          borderRadius: "var(--ll-radius-sm)",
          backgroundColor: "var(--ll-bg-subtle)",
          border: "1px solid var(--ll-border-subtle)",
        }}
      >
        <div
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            gap: "var(--ll-space-2)",
            fontSize: "var(--ll-text-sm)",
          }}
        >
          <span
            style={{
              fontWeight: "var(--ll-weight-semibold)",
              color: "var(--ll-ink)",
            }}
          >
            本机手柄检测
          </span>
          <span
            style={{
              fontSize: "var(--ll-text-xs)",
              fontWeight: "var(--ll-weight-medium)",
              color: "var(--ll-ink-muted)",
              fontFamily: "var(--ll-font-mono)",
              fontVariantNumeric: "tabular-nums",
            }}
          >
            摇杆死区 {deadzonePct}%
          </span>
        </div>

        {localGamepads.length === 0 ? (
          <div
            data-testid="gamepad-local-empty"
            style={{
              fontSize: "var(--ll-text-sm)",
              fontWeight: "var(--ll-weight-regular)",
              color: "var(--ll-ink-muted)",
            }}
          >
            未检测到本机手柄，插入 USB 或蓝牙手柄后按任意键即可识别
          </div>
        ) : (
          <div
            style={{
              display: "flex",
              flexDirection: "column",
              gap: "var(--ll-space-2)",
            }}
          >
            {localGamepads.map((gp) => (
              <div
                key={gp.index}
                data-testid={`gamepad-local-item-${gp.index}`}
                style={{
                  display: "flex",
                  flexDirection: "column",
                  gap: "4px",
                  padding: "var(--ll-space-2)",
                  borderRadius: "var(--ll-radius-xs)",
                  backgroundColor: "var(--ll-bg-surface)",
                  border: "1px solid var(--ll-border)",
                }}
              >
                <div
                  style={{
                    display: "flex",
                    alignItems: "center",
                    justifyContent: "space-between",
                    gap: "var(--ll-space-2)",
                    fontSize: "var(--ll-text-sm)",
                  }}
                >
                  <span
                    style={{
                      fontWeight: "var(--ll-weight-medium)",
                      color: "var(--ll-ink)",
                      overflow: "hidden",
                      textOverflow: "ellipsis",
                      whiteSpace: "nowrap",
                    }}
                    title={gp.id}
                  >
                    {gp.id}
                  </span>
                  <span
                    style={{
                      fontSize: "var(--ll-text-xs)",
                      color: "var(--ll-accent-ink)",
                      fontWeight: "var(--ll-weight-medium)",
                      flexShrink: 0,
                    }}
                  >
                    已连接 · 按键 {gp.pressedButtons}
                  </span>
                </div>

                <div
                  style={{
                    display: "flex",
                    flexWrap: "wrap",
                    gap: "var(--ll-space-3)",
                    fontSize: "var(--ll-text-xs)",
                    fontFamily: "var(--ll-font-mono)",
                    fontVariantNumeric: "tabular-nums",
                    color: "var(--ll-ink-secondary)",
                  }}
                >
                  <span>
                    LS ({gp.lx.toFixed(2)}, {gp.ly.toFixed(2)})
                  </span>
                  <span>
                    RS ({gp.rx.toFixed(2)}, {gp.ry.toFixed(2)})
                  </span>
                  <span>
                    LT {gp.lt.toFixed(2)} / RT {gp.rt.toFixed(2)}
                  </span>
                </div>
              </div>
            ))}
          </div>
        )}
      </div>
    </section>
  );
}
