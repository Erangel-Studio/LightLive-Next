import * as Dialog from "@radix-ui/react-dialog";
import { Monitor, X } from "lucide-react";
import { useLayoutEffect, useRef, useState } from "react";
import { ipcClient, isTauriRuntime } from "../../ipc/client";
import {
  extractErrorMessage,
  getPresetSpec,
  type CaptureSourceInfo,
} from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";

export function SourcePickerModal() {
  const open = useAppStore((s) => s.activeModal === "source_picker");
  const mode = useAppStore((s) => s.sourcePickerMode);
  const swapId = useAppStore((s) => s.sourcePickerSwapId);
  const selectedPreset = useAppStore((s) => s.selectedPreset);
  const canShareAudio = useAppStore((s) => s.snapshot.coord?.peers.find((p) => p.peerId === s.snapshot.selfPeerId)?.capabilities.canShareAudio === true);
  const closeModal = useAppStore((s) => s.closeModal);
  const showToast = useAppStore((s) => s.showToast);

  const [sources, setSources] = useState<CaptureSourceInfo[]>([]);
  const [selectedId, setSelectedId] = useState<string>("");
  const [withAudio, setWithAudio] = useState<boolean>(false);
  const [submitting, setSubmitting] = useState(false);
  const submitLock = useRef(false);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [refresh, setRefresh] = useState(0);

  useLayoutEffect(() => {
    if (!open) return;
    let active = true;
    setSources([]);
    setSelectedId("");
    setLoading(true);
    setWithAudio(false);
    setLoadError(null);
    void ipcClient.shareListSources().then((list) => {
      if (!active) return;
      setSources(list);
      setSelectedId(list[0]?.id ?? "");
    }).catch((err) => {
      if (active) setLoadError(extractErrorMessage(err));
    }).finally(() => {
      if (active) setLoading(false);
    });
    return () => {
      active = false;
      setSources([]);
      setSelectedId("");
      setLoading(true);
    };
  }, [open, refresh, mode, swapId]);

  const selectedSource = loading || loadError ? null : sources.find((s) => s.id === selectedId) ?? null;
  const presetSpec = getPresetSpec(selectedPreset);

  const handleConfirm = async () => {
    if (!selectedSource || submitLock.current || (mode === "swap_commit" && isTauriRuntime())) return;
    submitLock.current = true;
    setSubmitting(true);
    try {
      if (mode === "switch") {
        await ipcClient.shareSwitchSource({
          sourceKind: selectedSource.kind,
          sourceId: selectedSource.id,
          withAudio: withAudio && canShareAudio,
        });
        showToast("已切换共享画面", "success");
      } else if (mode === "swap_commit" && swapId) {
        await ipcClient.shareSwapCommit({
          swapId,
          presetId: selectedPreset,
          sourceKind: selectedSource.kind,
          sourceId: selectedSource.id,
          withAudio: withAudio && canShareAudio,
        });
        showToast("已开始共享你的画面", "success");
      } else {
        await ipcClient.shareStart({
          presetId: selectedPreset,
          sourceKind: selectedSource.kind,
          sourceId: selectedSource.id,
          withAudio: withAudio && canShareAudio,
        });
        showToast("屏幕共享已开启", "success");
      }
      closeModal();
    } catch (err) {
      showToast(extractErrorMessage(err), "error");
    } finally {
      submitLock.current = false;
      setSubmitting(false);
    }
  };

  const handleCancel = async () => {
    if (submitLock.current) return;
    if (mode === "swap_commit" && swapId) {
      await ipcClient.shareSwapCancel(swapId).catch(() => {});
    }
    closeModal();
  };

  const title =
    mode === "switch"
      ? "切换共享画面"
      : mode === "swap_commit"
        ? "选择画面以接替共享"
        : "选择要共享的屏幕或窗口";

  return (
    <Dialog.Root
      open={open}
      onOpenChange={(v) => (!v ? void handleCancel() : undefined)}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content
          className="ll-modal-content wide"
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            void handleCancel();
          }}
        >
          <div className="ll-modal-header">
            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              <Monitor size={16} strokeWidth={1.75} aria-hidden="true" />
              <Dialog.Title className="ll-modal-title">{title}</Dialog.Title>
            </div>
            <button
              type="button"
              className="ll-btn sm icon-only ghost"
              onClick={() => void handleCancel()}
              disabled={submitting}
              aria-label="关闭选屏窗口"
              title="关闭"
            >
              <X size={16} strokeWidth={1.75} aria-hidden="true" />
            </button>
          </div>

          <div className="ll-modal-body">
            <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-secondary)" }}>
              <span>发送画质预设：{presetSpec.labelZh}</span>
              <span>共享完整显示器时将自动隐藏本机镜像回显</span>
            </div>

            {mode === "swap_commit" && isTauriRuntime() && <div role="alert">安全切换尚未通过验收，请先停止再重新开启共享。</div>}
            {loading && <div role="status">正在获取可共享画面…</div>}
            {loadError && <div role="alert" className="ll-field-error">无法获取共享画面：{loadError}</div>}
            {!loading && !loadError && sources.length === 0 && <div role="status">暂无可共享画面，请检查录屏权限。</div>}
            {!loading && <button className="ll-btn sm" type="button" disabled={submitting} onClick={() => setRefresh((n) => n + 1)}>重新获取画面列表</button>}
            <div className="ll-source-grid" role="radiogroup" aria-label="可共享的画面列表">
              {sources.map((src) => {
                const selected = src.id === selectedSource?.id;
                return (
                  <button
                    key={src.id}
                    type="button"
                    role="radio"
                    aria-checked={selected}
                    className={`ll-source-item${selected ? " is-selected" : ""}`}
                    onClick={() => setSelectedId(src.id)}
                  >
                    <div className="ll-source-thumb">
                      {src.thumbDataUrl ? (
                        <img
                          src={src.thumbDataUrl}
                          alt={src.name}
                          style={{ width: "100%", height: "100%", objectFit: "cover" }}
                        />
                      ) : (
                        <Monitor size={28} strokeWidth={1.75} aria-hidden="true" />
                      )}
                    </div>
                    <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: "6px" }}>
                      <span className="truncate" style={{ fontWeight: "var(--ll-weight-semibold)", fontSize: "var(--ll-text-sm)" }} title={src.name}>
                        {src.name}
                      </span>
                      <span className="ll-pill">
                        {src.kind === "display" ? "整屏" : "窗口"}
                      </span>
                    </div>
                  </button>
                );
              })}
            </div>

            <label style={{ display: "inline-flex", alignItems: "center", gap: "8px", fontSize: "var(--ll-text-base)", cursor: "pointer" }}>
              <input
                type="checkbox"
                checked={withAudio && canShareAudio}
                disabled={!canShareAudio || submitting}
                onChange={(e) => setWithAudio(e.target.checked)}
              />
              <span>{canShareAudio ? "同时共享画面声音" : "本机共享画面声音暂不可用"}</span>
            </label>
          </div>

          <div className="ll-modal-footer">
            <button
              type="button"
              className="ll-btn"
              disabled={submitting}
              onClick={() => void handleCancel()}
            >
              取消
            </button>
            <button
              type="button"
              className="ll-btn primary"
              disabled={!selectedSource || submitting || loading || (mode === "swap_commit" && isTauriRuntime())}
              onClick={() => void handleConfirm()}
            >
              {mode === "switch" ? "确认切换" : "开始共享"}
            </button>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
