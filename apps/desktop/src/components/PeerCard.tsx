import { Mic, MicOff } from "lucide-react";
import type { PeerSummary } from "../ipc/types";
import { VolumePopover } from "./VolumePopover";

export interface PeerCardProps {
  peer: PeerSummary;
  isSelf: boolean;
  isSpeaking: boolean;
  selfPickupActive?: boolean;
  compact?: boolean;
}

function getInitial(name: string): string {
  const trimmed = name.trim();
  return trimmed.length > 0 ? Array.from(trimmed)[0] : "友";
}

export function PeerCard({
  peer,
  isSelf,
  isSpeaking,
  selfPickupActive = false,
  compact = false,
}: PeerCardProps) {
  const slotIndex = isSelf ? 0 : Math.min(2, Math.max(1, peer.avatarSlot % 3));
  const platformLabel = peer.platform === "macos" ? "macOS" : "Windows";

  if (compact) {
    return (
      <div className={`ll-compact-peer-row${isSpeaking ? " is-speaking" : ""}`}>
        <div style={{ display: "flex", alignItems: "center", gap: "8px", minWidth: 0 }}>
          <span
            className={`ll-avatar sm slot-${slotIndex}${isSelf && selfPickupActive ? " ll-pickup-ring" : ""}`}
            aria-hidden="true"
          >
            {getInitial(peer.nickname)}
          </span>
          <div style={{ minWidth: 0 }}>
            <div className="truncate" style={{ fontSize: "var(--ll-text-sm)", fontWeight: "var(--ll-weight-semibold)" }} title={peer.nickname}>
              {peer.nickname}
              {isSelf ? "（我）" : ""}
            </div>
          </div>
        </div>
        <div style={{ display: "flex", alignItems: "center", gap: "6px", flex: "none" }}>
          <span
            title={peer.voiceMuted ? "已闭麦" : "已开麦"}
            style={{
              display: "inline-flex",
              alignItems: "center",
              color: peer.voiceMuted ? "var(--ll-ink-muted)" : "var(--ll-accent)",
            }}
          >
            {peer.voiceMuted ? (
              <MicOff size={14} strokeWidth={1.75} aria-label="已闭麦" />
            ) : (
              <Mic size={14} strokeWidth={1.75} aria-label="已开麦" />
            )}
          </span>
          {!isSelf && (
            <VolumePopover peerId={peer.peerId} nickname={peer.nickname} compact />
          )}
        </div>
      </div>
    );
  }

  return (
    <div className={`ll-peer-card${isSpeaking ? " is-speaking" : ""}`}>
      <div
        className={`ll-avatar lg slot-${slotIndex}${isSelf && selfPickupActive ? " ll-pickup-ring" : ""}`}
        aria-hidden="true"
      >
        {getInitial(peer.nickname)}
      </div>

      <div style={{ width: "100%", textAlign: "center", minWidth: 0 }}>
        <div className="ll-peer-name truncate" title={peer.nickname}>
          {peer.nickname}
          {isSelf ? "（我）" : ""}
        </div>
        <div className="ll-peer-sub">
          {platformLabel} · {peer.voiceMuted ? "已闭麦" : isSpeaking ? "正在发言" : "已开麦"}
        </div>
      </div>

      <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
        <span className={`ll-pill${peer.voiceMuted ? "" : " accent"}`}>
          {peer.voiceMuted ? (
            <MicOff size={13} strokeWidth={1.75} aria-hidden="true" />
          ) : (
            <Mic size={13} strokeWidth={1.75} aria-hidden="true" />
          )}
          <span>{peer.voiceMuted ? "闭麦" : "开麦"}</span>
        </span>
        {!isSelf && <VolumePopover peerId={peer.peerId} nickname={peer.nickname} />}
      </div>
    </div>
  );
}
