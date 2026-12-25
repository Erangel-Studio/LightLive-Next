import * as Dialog from "@radix-ui/react-dialog";
import { LogOut, X } from "lucide-react";
import { useEffect, useState } from "react";
import { ipcClient } from "../../ipc/client";
import { extractErrorMessage } from "../../ipc/types";
import { useAppStore } from "../../store/useAppStore";

export function ExitRoomModal() {
  const open = useAppStore((s) => s.activeModal === "exit");
  const closeModal = useAppStore((s) => s.closeModal);
  const setLobbyDraftKey = useAppStore((s) => s.setLobbyDraftKey);
  const clearRevealedKey = useAppStore((s) => s.clearRevealedKey);
  const showToast = useAppStore((s) => s.showToast);

  // Unchecked by default per PRD/Prototype spec
  const [keepKey, setKeepKey] = useState(false);
  const [leaving, setLeaving] = useState(false);

  useEffect(() => {
    if (open) {
      setKeepKey(false);
      setLeaving(false);
    }
  }, [open]);

  const handleConfirmExit = async () => {
    setLeaving(true);
    try {
      clearRevealedKey();
      const returnedKey = await ipcClient.roomLeave(keepKey);
      setLobbyDraftKey(keepKey && returnedKey ? returnedKey : "");
      closeModal();
    } catch (err) {
      showToast(extractErrorMessage(err), "error");
    } finally {
      setLeaving(false);
    }
  };

  return (
    <Dialog.Root open={open} onOpenChange={(v) => (!v ? closeModal() : undefined)}>
      <Dialog.Portal>
        <Dialog.Overlay className="ll-modal-overlay" />
        <Dialog.Content
          className="ll-modal-content"
          onEscapeKeyDown={(e) => {
            e.preventDefault();
            useAppStore.getState().handleEscapeKey();
          }}
        >
          <div className="ll-modal-header">
            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              <LogOut size={16} strokeWidth={1.75} aria-hidden="true" />
              <Dialog.Title className="ll-modal-title">确认退出房间</Dialog.Title>
            </div>
            <Dialog.Close asChild>
              <button
                type="button"
                className="ll-btn sm icon-only ghost"
                aria-label="关闭弹窗"
                title="关闭"
              >
                <X size={16} strokeWidth={1.75} aria-hidden="true" />
              </button>
            </Dialog.Close>
          </div>

          <div className="ll-modal-body">
            <p style={{ margin: 0, color: "var(--ll-ink)" }}>
              退出房间后将立即断开语音与屏幕共享，并<strong>彻底清空本次临时聊天记录</strong>（包含已发送和接收的图片）。
            </p>

            <label style={{ display: "inline-flex", alignItems: "center", gap: "8px", cursor: "pointer", fontSize: "var(--ll-text-base)" }}>
              <input
                type="checkbox"
                checked={keepKey}
                onChange={(e) => setKeepKey(e.target.checked)}
              />
              <span>保留房间密钥（仅保留在当前大厅输入框，不写入本地磁盘）</span>
            </label>
          </div>

          <div className="ll-modal-footer">
            <Dialog.Close asChild>
              <button type="button" className="ll-btn">
                留在房间
              </button>
            </Dialog.Close>
            <button
              type="button"
              className="ll-btn danger"
              disabled={leaving}
              onClick={() => void handleConfirmExit()}
            >
              确认退出
            </button>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
