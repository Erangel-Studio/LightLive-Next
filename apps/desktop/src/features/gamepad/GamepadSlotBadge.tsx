import { Gamepad2, Unplug } from "lucide-react";
import type { CSSProperties } from "react";

export type GamepadSlotIndex = 0 | 1 | 2 | 3;

export interface GamepadSlotBadgeProps {
  /** Zero-based virtual gamepad slot index (0..3), displayed as #1-#4. */
  slot: GamepadSlotIndex;
  ownerNickname?: string | null;
  ownerPeerId?: string | null;
  active?: boolean;
  isHost?: boolean;
  disabled?: boolean;
  onRevokeSlot?: (slot: GamepadSlotIndex) => void;
}

export function GamepadSlotBadge({
  slot,
  ownerNickname,
  ownerPeerId,
  active = false,
  isHost = false,
  disabled = false,
  onRevokeSlot,
}: GamepadSlotBadgeProps) {
  const slotLabel = `#${slot + 1}`;
  const isOccupied = Boolean(ownerPeerId || ownerNickname);
  const displayName = isOccupied ? ownerNickname || "协助成员" : "空闲槽位";
  const statusText = !isOccupied ? "空闲" : active ? "活跃" : "待机";

  const containerStyle: CSSProperties = {
    display: "inline-flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "var(--ll-space-2)",
    padding: "6px 10px",
    borderRadius: "var(--ll-radius-pill)",
    border: `1px solid ${
      !isOccupied
        ? "var(--ll-border)"
        : active
          ? "var(--ll-accent-soft-border)"
          : "var(--ll-control-border)"
    }`,
    backgroundColor: !isOccupied
      ? "var(--ll-bg-subtle)"
      : active
        ? "var(--ll-accent-soft)"
        : "var(--ll-control-soft)",
    color: !isOccupied
      ? "var(--ll-ink-muted)"
      : active
        ? "var(--ll-accent-ink)"
        : "var(--ll-control-ink)",
    fontSize: "var(--ll-text-sm)",
    lineHeight: 1.25,
    minHeight: "var(--ll-hit-min)",
    boxSizing: "border-box",
    width: "100%",
  };

  const dotStyle: CSSProperties = {
    width: "8px",
    height: "8px",
    borderRadius: "var(--ll-radius-pill)",
    flexShrink: 0,
    backgroundColor: !isOccupied
      ? "var(--ll-ink-muted)"
      : active
        ? "var(--ll-accent)"
        : "var(--ll-control)",
  };

  return (
    <div
      style={containerStyle}
      data-testid={`gamepad-slot-badge-${slot + 1}`}
      data-slot={slot}
      data-occupied={isOccupied ? "true" : "false"}
      data-active={active ? "true" : "false"}
      role="group"
      aria-label={`手柄槽位 ${slotLabel}：${displayName}（${statusText}）`}
    >
      <div
        style={{
          display: "inline-flex",
          alignItems: "center",
          gap: "var(--ll-space-2)",
          minWidth: 0,
          flex: 1,
        }}
      >
        <span
          style={{
            display: "inline-flex",
            alignItems: "center",
            gap: "4px",
            fontFamily: "var(--ll-font-mono)",
            fontVariantNumeric: "tabular-nums",
            fontWeight: "var(--ll-weight-semibold)",
            flexShrink: 0,
          }}
        >
          <Gamepad2 size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>{slotLabel}</span>
        </span>

        <span style={dotStyle} aria-hidden="true" />

        <span
          style={{
            fontWeight: isOccupied
              ? "var(--ll-weight-medium)"
              : "var(--ll-weight-regular)",
            overflow: "hidden",
            textOverflow: "ellipsis",
            whiteSpace: "nowrap",
          }}
          title={displayName}
        >
          {displayName}
        </span>

        <span
          style={{
            fontSize: "var(--ll-text-xs)",
            fontWeight: "var(--ll-weight-medium)",
            padding: "1px 6px",
            borderRadius: "var(--ll-radius-pill)",
            backgroundColor: "var(--ll-bg-surface)",
            color: !isOccupied
              ? "var(--ll-ink-muted)"
              : active
                ? "var(--ll-accent-ink)"
                : "var(--ll-control-ink)",
            border: "1px solid var(--ll-border-subtle)",
            flexShrink: 0,
          }}
          data-testid={`gamepad-slot-status-${slot + 1}`}
        >
          {statusText}
        </span>
      </div>

      {isHost && isOccupied && onRevokeSlot ? (
        <button
          type="button"
          className="ll-btn sm ghost"
          disabled={disabled}
          onClick={() => onRevokeSlot(slot)}
          aria-label={`断开槽位 ${slotLabel}`}
          data-testid={`gamepad-revoke-slot-${slot + 1}`}
          style={{
            padding: "2px 8px",
            minHeight: "24px",
            fontSize: "var(--ll-text-xs)",
            fontWeight: "var(--ll-weight-medium)",
            color: "var(--ll-danger-ink)",
            backgroundColor: "var(--ll-danger-soft)",
            border: "1px solid var(--ll-danger-border)",
            borderRadius: "var(--ll-radius-pill)",
            flexShrink: 0,
          }}
        >
          <Unplug size={12} strokeWidth={1.75} aria-hidden="true" />
          <span>断开槽位</span>
        </button>
      ) : null}
    </div>
  );
}
