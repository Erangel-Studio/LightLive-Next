import * as Dialog from "@radix-ui/react-dialog";
import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { ipcClient, isTauriRuntime } from "../../ipc/client";
import { extractErrorMessage, type NativeV3Status } from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";
import { FileTransferPanel, formatFileBytes, isDangerousFileName, sanitizeClientFileName } from "./FileTransferPanel";
import { PingProbeOverlay, type PingProbePhase } from "./PingProbeOverlay";

const OUTBOUND_LABEL = { offered: "等待对方确认", sending: "发送中", awaitingReceipt: "等待接收校验", complete: "已送达（等待对方手动保存）", rejected: "对方拒绝", failed: "传输失败" } as const;

export function NativeRoomTools() {
  const snapshot = useAppStore((s) => s.snapshot);
  const modal = useAppStore((s) => s.activeModal);
  const closeModal = useAppStore((s) => s.closeModal);
  const openModal = useAppStore((s) => s.openModal);
  const showToast = useAppStore((s) => s.showToast);
  const [status, setStatus] = useState<NativeV3Status | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const [target, setTarget] = useState("");
  const refreshRef = useRef<() => void>(() => {});
  const inRoom = snapshot.phase === "active" && isTauriRuntime();
  const roomSession = snapshot.imgBaseUrl;

  useLayoutEffect(() => {
    setStatus(null); setError(null);
    if (!inRoom) return;
    let active = true;
    let pending = false;
    let rerun = false;
    let unlisten: (() => void) | undefined;
    const refresh = async () => {
      if (!active) return;
      if (pending) { rerun = true; return; }
      pending = true;
      try {
        const next = await ipcClient.toolsV3Status();
        if (active) { setStatus(next); setError(next ? null : "当前环境不支持房间工具"); }
      } catch (err) {
        if (active) { setStatus(null); setError(extractErrorMessage(err)); }
      } finally {
        pending = false;
        if (active && rerun) { rerun = false; void refresh(); }
      }
    };
    refreshRef.current = () => { void refresh(); };
    void ipcClient.onV3Changed(refreshRef.current).then((fn) => {
      if (!active) { fn(); return; }
      unlisten = fn;
      void refresh();
    }).catch((err) => { if (active) setError(extractErrorMessage(err)); });
    return () => { active = false; unlisten?.(); refreshRef.current = () => {}; };
  }, [inRoom, roomSession]);

  const run = useCallback(async (action: () => Promise<unknown>) => {
    if (busyRef.current || !inRoom) return;
    busyRef.current = true; setBusy(true);
    try { await action(); }
    catch (err) { showToast(extractErrorMessage(err), "warn"); }
    finally { busyRef.current = false; setBusy(false); refreshRef.current(); }
  }, [inRoom, showToast]);

  const peers = (snapshot.coord?.peers ?? []).filter((p) => p.peerId !== snapshot.selfPeerId);
  const name = (id: string) => peers.find((p) => p.peerId === id)?.nickname ?? "房间成员";
  const chosen = peers.some((p) => p.peerId === target) ? target : peers[0]?.peerId ?? "";
  const ping = status?.ping;
  const pingPhase: PingProbePhase = ping?.incoming ? "incoming_request" : ping?.state.state ?? "idle";
  const pingPeer = ping?.incoming?.fromPeerId ?? (ping?.state.state === "active" ? ping.state.peerId : ping?.state.state === "requested" ? ping.state.targetPeerId : "");
  const disconnect = useCallback(() => {
    if (!inRoom) return;
    void ipcClient.toolsPingDisconnect().catch((err) => showToast(extractErrorMessage(err), "warn"))
      .finally(() => refreshRef.current());
  }, [inRoom, showToast]);

  if (!inRoom) return null;
  const isFileModal = modal === "file_transfer";
  const isPingModal = modal === "ping_probe";
  const inbound = status?.inbound ?? [];
  const inboundMapped = inbound.map((item) => ({
    ...item, fromPeerId: item.peerId, fromNickname: name(item.peerId),
    status: item.state === "manualSaveRequired" ? "manual_save_required" as const : item.state,
  }));
  function decideFile(id: string, accept: boolean) {
    const item = inbound.find((x) => x.transferId === id);
    if (!item) return;
    return run(() => ipcClient.toolsFileDecide(item.peerId, id, accept));
  }
  function saveFile(id: string) {
    const item = inbound.find((x) => x.transferId === id);
    if (!item) return;
    return run(async () => {
      // The explicit save button warns about executable files before calling the native dialog.
      const saved = await ipcClient.toolsFileSave(item.peerId, id, item.requiresManualWarning || isDangerousFileName(item.fileName));
      if (saved) showToast("文件已保存到你选择的位置", "success");
    });
  }

  return <>
    <Dialog.Root open={isFileModal || isPingModal} onOpenChange={(open) => { if (!open) closeModal(); }}>
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content className="ll-modal-content wide">
          <div className="ll-modal-header">
            <Dialog.Title className="ll-modal-title">{isFileModal ? "小文件互传" : "点对点延迟探测"}</Dialog.Title>
            <Dialog.Close asChild><button type="button" className="ll-btn sm" aria-label="关闭房间工具">关闭</button></Dialog.Close>
          </div>
          <div className="ll-modal-body">
            {status?.lastError && <div role="alert" className="ll-field-error">{status.lastError}</div>}
            {error && <div role="alert" className="ll-field-error">房间工具暂不可用：{error}</div>}
            {!status && !error && <div role="status">正在获取房间工具状态…</div>}
            {status && isFileModal && <>
              <FileTransferPanel
                members={peers.map((p) => ({ peerId: p.peerId, nickname: p.nickname, remoteOptIn: status.peers[p.peerId]?.remoteEnabled === true }))}
                localOptInByPeer={Object.fromEntries(peers.map((p) => [p.peerId, status.peers[p.peerId]?.localEnabled === true]))}
                onToggleLocalOptIn={(id, enabled) => { void run(() => ipcClient.toolsSetFileTransferEnabled(id, enabled)); }}
                inboundFiles={inboundMapped}
                disabled={busy}
                onChooseFile={(id, anonymize) => run(() => ipcClient.toolsFileOffer(id, anonymize))}
                onAcceptOffer={(id) => decideFile(id, true)}
                onRejectOrCancel={(id) => decideFile(id, false)}
                onSaveFile={saveFile}
              />
              <section aria-label="发送队列">
                <p>发送队列（{status.outbound.length}）</p>
                {status.outbound.map((x) => <div key={x.transferId}>
                  {sanitizeClientFileName(x.fileName)} · 发给 {name(x.peerId)} · {OUTBOUND_LABEL[x.state]} · {formatFileBytes(x.sentBytes)} / {formatFileBytes(x.byteLen)}
                </div>)}
              </section>
            </>}
            {status && isPingModal && <div className="ll-field">
              {pingPhase === "idle" ? <>
                <label htmlFor="ping-target">选择探测对象（对方同意后才开始）</label>
                <select id="ping-target" className="ll-select" disabled={busy || !peers.length} value={chosen} onChange={(e) => setTarget(e.target.value)}>
                  {peers.map((p) => <option key={p.peerId} value={p.peerId}>{p.nickname}</option>)}
                </select>
                <button type="button" className="ll-btn primary" disabled={!chosen || busy}
                  onClick={() => void run(async () => { await ipcClient.toolsPingRequest(chosen); closeModal(); })}>发起延迟探测</button>
              </> : <p>当前已有探测会话，请通过探测浮层操作。</p>}
            </div>}
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
    {status && !isFileModal && inbound.length > 0 && <div className="ll-banner warn" style={{position:"fixed",right:20,top:60,zIndex:50}}>
      <span>{inbound.length} 个待处理文件</span>
      <button className="ll-btn sm" type="button" onClick={() => openModal("file_transfer")}>查看文件</button>
    </div>}
    {pingPhase !== "idle" && <div style={{position:"fixed",right:20,bottom:76,zIndex:50,maxWidth:460}}>
      <PingProbeOverlay phase={pingPhase} peerNickname={name(pingPeer)} stats={ping?.stats}
        onAcceptProbe={() => { if (ping?.incoming) void run(() => ipcClient.toolsPingDecide(ping.incoming!.fromPeerId, true)); }}
        onRejectProbe={() => { if (ping?.incoming) void run(() => ipcClient.toolsPingDecide(ping.incoming!.fromPeerId, false)); }}
        onDisconnect={disconnect} />
    </div>}
  </>;
}
