import * as Popover from "@radix-ui/react-popover";
import { Volume2, VolumeX } from "lucide-react";
import { ipcClient } from "../ipc/client";
import { extractErrorMessage } from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

export interface VolumePopoverProps {
  peerId: string;
  nickname: string;
  compact?: boolean;
}

export function VolumePopover({ peerId, nickname, compact = false }: VolumePopoverProps) {
  const openPeerId = useAppStore((s) => s.openVolumePopoverPeerId);
  const setOpenPeerId = useAppStore((s) => s.setOpenVolumePopoverPeerId);
  const volume = useAppStore((s) => s.snapshot.localVoice.peerVolumes[peerId] ?? 1.0);
  const muted = useAppStore((s) => s.snapshot.localVoice.peerMuted[peerId] ?? false);
  const showToast = useAppStore((s) => s.showToast);

  const isOpen = openPeerId === peerId;
  const pct = Math.round(volume * 100);

  const handleVolumeChange = async (nextPct: number) => {
    const gain = Math.max(0, Math.min(2, nextPct / 100));
    try {
      await ipcClient.audioSetGains({
        peerVolumes: { [peerId]: gain },
        ...(muted && gain > 0 ? { peerMuted: { [peerId]: false } } : {}),
      });
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const handleToggleLocalMute = async () => {
    try {
      await ipcClient.audioSetGains({
        peerMuted: { [peerId]: !muted },
      });
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  return (
    <Popover.Root
      open={isOpen}
      onOpenChange={(open) => setOpenPeerId(open ? peerId : null)}
    >
      <Popover.Trigger asChild>
        <button
          type="button"
          className={`ll-btn sm${muted ? " warn-soft" : ""}`}
          aria-label={`调节 ${nickname} 的音量`}
          title={`调节 ${nickname} 的音量`}
        >
          {muted ? (
            <VolumeX size={14} strokeWidth={1.75} aria-hidden="true" />
          ) : (
            <Volume2 size={14} strokeWidth={1.75} aria-hidden="true" />
          )}
          {!compact && <span>{muted ? "已本地静音" : "调音"}</span>}
        </button>
      </Popover.Trigger>
      <Popover.Portal>
        <Popover.Content
          className="ll-popover-content"
          sideOffset={6}
          align="end"
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            setOpenPeerId(null);
          }}
        >
          <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: "8px" }}>
            <span className="truncate" style={{ fontSize: "var(--ll-text-sm)", fontWeight: "var(--ll-weight-semibold)" }} title={nickname}>
              {nickname}
            </span>
            <span className="tabular-nums" style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-secondary)" }}>
              {muted ? "0%" : `${pct}%`}
            </span>
          </div>

          <input
            type="range"
            className="ll-range"
            min={0}
            max={200}
            step={5}
            value={muted ? 0 : pct}
            aria-label={`${nickname} 音量百分比`}
            onChange={(e) => void handleVolumeChange(Number(e.target.value))}
          />

          <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", fontSize: "var(--ll-text-xs)", color: "var(--ll-ink-muted)" }}>
            <span>0%</span>
            <span>100%</span>
            <span>200%</span>
          </div>

          <button
            type="button"
            className={`ll-btn sm${muted ? " warn-soft" : ""}`}
            style={{ width: "100%" }}
            onClick={() => void handleToggleLocalMute()}
          >
            {muted ? (
              <>
                <Volume2 size={14} strokeWidth={1.75} aria-hidden="true" />
                <span>取消本地静音</span>
              </>
            ) : (
              <>
                <VolumeX size={14} strokeWidth={1.75} aria-hidden="true" />
                <span>本地静音（仅影响自己）</span>
              </>
            )}
          </button>
        </Popover.Content>
      </Popover.Portal>
    </Popover.Root>
  );
}
