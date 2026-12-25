import { Mic, MicOff, MousePointer2, X } from "lucide-react";
import { useEffect, useState } from "react";
import { ipcClient, isTauriRuntime } from "../ipc/client";
import {
  CONTROL_SCOPE_KM,
  extractErrorMessage,
  type PeerSummary,
} from "../ipc/types";
import { useAppStore } from "../store/useAppStore";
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
  const snapshot = useAppStore((s) => s.snapshot);
  const showToast = useAppStore((s) => s.showToast);

  const [busy, setBusy] = useState(false);
  const [nowMs, setNowMs] = useState(() => Date.now());

  const coord = snapshot.coord;
  const share = coord?.share;
  const control = coord?.control;
  const selfPeerId = snapshot.selfPeerId;

  const isShareActive = share?.status === "active";
  const isTargetSharer = isShareActive && share?.sharerPeerId === peer.peerId;
  const isSelfSharer = isShareActive && share?.sharerPeerId === selfPeerId;
  const isSelfControllingPeer =
    (control?.status === "active" || control?.status === "paused") &&
    control.controllerPeerId === selfPeerId &&
    control.hostPeerId === peer.peerId;
  const isPeerControlling =
    (control?.status === "active" || control?.status === "paused") &&
    control.controllerPeerId === peer.peerId;

  const pendingReq = control?.pendingRequest ?? null;
  const isRequestingThisPeer = Boolean(
    pendingReq &&
      selfPeerId &&
      pendingReq.requesterPeerId === selfPeerId &&
      pendingReq.targetPeerId === peer.peerId,
  );
  const hasOtherPendingReq = Boolean(pendingReq && !isRequestingThisPeer);

  useEffect(() => {
    if (!isRequestingThisPeer) return;
    setNowMs(Date.now());
    const t = setInterval(() => setNowMs(Date.now()), 250);
    return () => clearInterval(t);
  }, [isRequestingThisPeer, pendingReq?.requestId]);

  const remainingSec =
    isRequestingThisPeer && pendingReq
      ? Math.max(0, Math.ceil((pendingReq.expiresAtMs - nowMs) / 1000))
      : 0;

  // Show remote-control action in voice mode (any remote peer) or share mode (only on sharer)
  const canShowControlAction =
    !isSelf &&
    !isSelfSharer &&
    !isSelfControllingPeer &&
    (!isShareActive || isTargetSharer);

  const canRequestNow =
    (!isTauriRuntime() || (snapshot.phase === "active" && isTargetSharer && share?.sourceKind === "display" && Boolean(share.sourceDisplayId))) && peer.capabilities.canBeControlledKm && !hasOtherPendingReq && !busy;

  const handleRequestControl = async () => {
    if (!canRequestNow) return;
    setBusy(true);
    try {
      await ipcClient.ctrlRequest({
        targetPeerId: peer.peerId,
        requestedScope: CONTROL_SCOPE_KM,
      });
      showToast(`已向 ${peer.nickname} 发送远程控制申请，等待对方确认`, "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      setBusy(false);
    }
  };

  const handleCancelRequest = async () => {
    if (!pendingReq) return;
    setBusy(true);
    try {
      await ipcClient.ctrlCancel(pendingReq.requestId);
      showToast("已取消远程控制申请", "info");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    } finally {
      setBusy(false);
    }
  };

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
          <div style={{ minWidth: 0, display: "flex", alignItems: "center", gap: "6px" }}>
            <div
              className="truncate"
              style={{ fontSize: "var(--ll-text-sm)", fontWeight: "var(--ll-weight-semibold)" }}
              title={peer.nickname}
            >
              {peer.nickname}
              {isSelf ? "（我）" : ""}
            </div>
            {isPeerControlling && (
              <span className="ll-pill control" style={{ height: "20px", padding: "0 6px", fontSize: "var(--ll-text-xs)" }}>
                控制中
              </span>
            )}
          </div>
        </div>
        <div style={{ display: "flex", alignItems: "center", gap: "4px", flex: "none" }}>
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
          {canShowControlAction &&
            (isRequestingThisPeer ? (
              <button
                type="button"
                className="ll-btn sm warn-soft"
                disabled={busy}
                onClick={() => void handleCancelRequest()}
                title="取消远程控制申请"
              >
                <X size={13} strokeWidth={1.75} aria-hidden="true" />
                <span className="tabular-nums">取消 ({remainingSec}s)</span>
              </button>
            ) : (
              <button
                type="button"
                className="ll-btn sm icon-only ghost"
                disabled={!canRequestNow}
                onClick={() => void handleRequestControl()}
                aria-label={`请求远程控制 ${peer.nickname}`}
                title={
                  canRequestNow
                    ? "请求远程控制"
                    : "对方暂未就绪远程控制权限"
                }
              >
                <MousePointer2 size={14} strokeWidth={1.75} aria-hidden="true" />
              </button>
            ))}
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

      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "center",
          flexWrap: "wrap",
          gap: "8px",
        }}
      >
        <span className={`ll-pill${peer.voiceMuted ? "" : " accent"}`}>
          {peer.voiceMuted ? (
            <MicOff size={13} strokeWidth={1.75} aria-hidden="true" />
          ) : (
            <Mic size={13} strokeWidth={1.75} aria-hidden="true" />
          )}
          <span>{peer.voiceMuted ? "闭麦" : "开麦"}</span>
        </span>
        {!isSelf && <VolumePopover peerId={peer.peerId} nickname={peer.nickname} />}
        {canShowControlAction &&
          (isRequestingThisPeer ? (
            <button
              type="button"
              className="ll-btn sm warn-soft"
              disabled={busy}
              onClick={() => void handleCancelRequest()}
            >
              <X size={13} strokeWidth={1.75} aria-hidden="true" />
              <span className="tabular-nums">取消请求 ({remainingSec}s)</span>
            </button>
          ) : (
            <button
              type="button"
              className="ll-btn sm control-soft"
              disabled={!canRequestNow}
              onClick={() => void handleRequestControl()}
              title={
                canRequestNow
                  ? "向对方发起远程控制申请"
                  : "对方暂未开启远程控制权限"
              }
            >
              <MousePointer2 size={13} strokeWidth={1.75} aria-hidden="true" />
              <span>请求远程控制</span>
            </button>
          ))}
      </div>
    </div>
  );
}
