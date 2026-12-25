import * as Dialog from "@radix-ui/react-dialog";
import { Download, Image as ImageIcon, X } from "lucide-react";
import { useEffect, useState } from "react";
import { ipcClient } from "../../ipc/client";
import { extractErrorMessage } from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";

export function ImageLightboxModal() {
  const lightboxMsgId = useAppStore((s) => s.lightboxMsgId);
  const setLightboxMsgId = useAppStore((s) => s.setLightboxMsgId);
  const imgBaseUrl = useAppStore((s) => s.snapshot.imgBaseUrl);
  const message = useAppStore((s) =>
    s.snapshot.chat.messages.find((m) => m.msgId === s.lightboxMsgId),
  );
  const showToast = useAppStore((s) => s.showToast);
  const isFullscreen = useAppStore((s) => s.isFullscreen);

  const [fallbackToThumb, setFallbackToThumb] = useState(false);
  const [previewFailed, setPreviewFailed] = useState(false);

  useEffect(() => {
    setFallbackToThumb(false);
    setPreviewFailed(false);
  }, [lightboxMsgId]);

  const open = lightboxMsgId !== null && message?.kind === "image" && Boolean(message.image);
  const isEvicted = message?.image ? !message.image.fullAvailable : false;
  const usingThumb = isEvicted || fallbackToThumb;
  const src =
    open && imgBaseUrl && lightboxMsgId
      ? `${imgBaseUrl}/${lightboxMsgId}/${usingThumb ? "thumb" : "full"}`
      : "";

  const handleSave = async () => {
    if (!lightboxMsgId) return;
    try {
      const savedPath = await ipcClient.chatSaveImage(lightboxMsgId);
      if (savedPath) showToast(`图片已保存至 ${savedPath}`, "success");
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  return (
    <Dialog.Root
      open={open}
      onOpenChange={(v) => (!v ? setLightboxMsgId(null) : undefined)}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" data-theme={isFullscreen ? "dark" : undefined} />
        <Dialog.Content
          className="ll-modal-content lightbox"
          data-theme={isFullscreen ? "dark" : undefined}
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            useAppStore.getState().handleEscapeKey();
          }}
        >
          <div className="ll-modal-header">
            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              <ImageIcon size={16} strokeWidth={1.75} aria-hidden="true" />
              <Dialog.Title className="ll-modal-title">图片预览</Dialog.Title>
              {message?.image && (
                <span className="ll-pill tabular-nums mono">
                  {message.image.width}×{message.image.height}
                </span>
              )}
            </div>
            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              <button
                type="button"
                className="ll-btn sm"
                onClick={() => void handleSave()}
              >
                <Download size={14} strokeWidth={1.75} aria-hidden="true" />
                <span>保存到本机</span>
              </button>
              <Dialog.Close asChild>
                <button
                  type="button"
                  className="ll-btn sm icon-only ghost"
                  aria-label="关闭大图预览"
                  title="关闭 (Esc)"
                >
                  <X size={16} strokeWidth={1.75} aria-hidden="true" />
                </button>
              </Dialog.Close>
            </div>
          </div>

          <div className="ll-modal-body" style={{ alignItems: "center", background: "var(--ll-bg-stage)" }}>
            {usingThumb && !previewFailed && (
              <div className="ll-pill warn" role="status">
                {isEvicted ? "原图已为节省内存自动释放，当前展示缩略图" : "原图暂不可用，正在尝试展示缩略图"}
              </div>
            )}
            {previewFailed || !src ? (
              <div className="ll-mirror-guard" role="status">
                <ImageIcon size={28} strokeWidth={1.75} aria-hidden="true" />
                <span>暂时无法加载图片预览</span>
                <p>可返回聊天，或尝试保存图片到本机。</p>
              </div>
            ) : (
              <img
                key={src}
                src={src}
                alt="高清图片预览"
                style={{
                  maxWidth: "100%",
                  maxHeight: "68vh",
                  objectFit: "contain",
                  borderRadius: "var(--ll-radius-xs)",
                }}
                onError={() => {
                  if (!usingThumb) {
                    setFallbackToThumb(true);
                  } else {
                    setPreviewFailed(true);
                  }
                }}
              />
            )}
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
