import {
  ArrowDown,
  Image as ImageIcon,
  RotateCw,
  Send,
  Trash2,
} from "lucide-react";
import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ClipboardEvent,
  type DragEvent,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { ipcClient } from "../ipc/client";
import {
  ERROR_MESSAGES_ZH,
  extractErrorMessage,
  type ChatMsgMeta,
} from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

const MAX_TEXT_CHARS = 2000;
const MAX_IMAGE_BYTES = 10 * 1024 * 1024;
const ALLOWED_IMAGE_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
  "image/gif",
]);

const URL_REGEX = /(https?:\/\/[^\s<>"']+)/g;

function formatTime(ms: number): string {
  const date = new Date(ms);
  const hh = String(date.getHours()).padStart(2, "0");
  const mm = String(date.getMinutes()).padStart(2, "0");
  return `${hh}:${mm}`;
}

function renderTextWithSafeLinks(text: string): ReactNode[] {
  const parts = text.split(URL_REGEX);
  return parts.map((part, idx) => {
    if (part.startsWith("http://") || part.startsWith("https://")) {
      let host = part;
      try {
        host = new URL(part).hostname;
      } catch {
        return <span key={idx}>{part}</span>;
      }
      return (
        <a
          key={idx}
          href={part}
          target="_blank"
          rel="noopener noreferrer"
          className="ll-chat-link"
          title={`使用系统浏览器打开：${host}`}
        >
          {part}
        </a>
      );
    }
    return <span key={idx}>{part}</span>;
  });
}

function ChatImageThumbnail({
  src, width, height, sender, time, onOpen,
}: {
  src: string; width: number; height: number; sender: string; time: string; onOpen: () => void;
}) {
  const [status, setStatus] = useState<"loading" | "ready" | "failed">(src ? "loading" : "failed");
  const sourceWidth = Number.isFinite(width) && width > 0 ? width : 160;
  const sourceHeight = Number.isFinite(height) && height > 0 ? height : 90;
  const scale = Math.min(1, 280 / sourceWidth, 180 / sourceHeight);
  // Reserve the bounded aspect ratio before lazy loading; keep tiny images tappable.
  const boxWidth = Math.max(28, Math.round(sourceWidth * scale));
  const boxHeight = Math.max(28, Math.round(sourceHeight * scale));
  return (
    <div>
      <button type="button" className="ll-chat-img-btn"
        style={{ width: boxWidth, height: boxHeight }}
        onClick={onOpen} aria-label={`查看大图：${sender} 于 ${time} 发送的图片`} title="查看原图">
        {status !== "ready" && <span className="ll-chat-img-placeholder" aria-hidden="true"><ImageIcon size={20} strokeWidth={1.75} /></span>}
        {src && status !== "failed" && (
          <img src={src} alt="聊天图片缩略图" className={`ll-chat-img-thumb${status === "loading" ? " is-loading" : ""}`}
            loading="lazy" onLoad={() => setStatus("ready")} onError={() => setStatus("failed")} />
        )}
      </button>
      {status === "failed" && <span className="ll-chat-img-error">缩略图暂不可用，点击查看原图</span>}
    </div>
  );
}

export interface ChatPanelProps {
  headerRight?: ReactNode;
}

export function ChatPanel({ headerRight }: ChatPanelProps) {
  const snapshot = useAppStore((s) => s.snapshot);
  const senderLabels = useAppStore((s) => s.chatSenderLabels);
  const setLightboxMsgId = useAppStore((s) => s.setLightboxMsgId);
  const showToast = useAppStore((s) => s.showToast);

  const draft = useAppStore((s) => s.chatDraft);
  const setDraft = useAppStore((s) => s.setChatDraft);
  const sending = useAppStore((s) => s.chatSending);
  const setSending = useAppStore((s) => s.setChatSending);
  const composing = useRef(false);
  const [inlineError, setInlineError] = useState<string | null>(null);
  const [isDragging, setIsDragging] = useState(false);
  const [isAtBottom, setIsAtBottom] = useState(true);
  const [scrolledUnread, setScrolledUnread] = useState(0);

  const listRef = useRef<HTMLDivElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const prevMsgCountRef = useRef(snapshot.chat.messages.length);

  const peers = snapshot.coord?.peers ?? [];
  const isSolo = peers.length < 2;
  const isReconnecting = snapshot.phase === "reconnecting";
  const canCompose = snapshot.chat.canSend && !isSolo && !isReconnecting;

  useLayoutEffect(() => {
    const el = listRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, []);

  useEffect(() => {
    const nextCount = snapshot.chat.messages.length;
    const prevCount = prevMsgCountRef.current;
    prevMsgCountRef.current = nextCount;

    if (nextCount > prevCount) {
      if (isAtBottom) {
        const el = listRef.current;
        if (el) {
          el.scrollTop = el.scrollHeight;
        }
      } else {
        setScrolledUnread((n) => n + (nextCount - prevCount));
      }
    }
  }, [snapshot.chat.messages.length, isAtBottom]);

  const handleScroll = () => {
    const el = listRef.current;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    const nearBottom = distanceFromBottom < 28;
    setIsAtBottom(nearBottom);
    if (nearBottom && scrolledUnread > 0) {
      setScrolledUnread(0);
    }
  };

  const scrollToBottom = () => {
    const el = listRef.current;
    if (el) {
      el.scrollTop = el.scrollHeight;
    }
    setIsAtBottom(true);
    setScrolledUnread(0);
  };

  const sendText = async () => {
    if (!canCompose || useAppStore.getState().chatSending) return;
    const trimmed = draft.trim();
    if (trimmed.length === 0) return;
    if (Array.from(trimmed).length > MAX_TEXT_CHARS) {
      setInlineError(ERROR_MESSAGES_ZH.LL_E_CHAT_TEXT_TOO_LONG);
      return;
    }
    setInlineError(null);
    setSending(true);
    const room = snapshot.imgBaseUrl;
    try {
      await ipcClient.chatSendText(trimmed);
      const current = useAppStore.getState();
      if (current.snapshot.imgBaseUrl === room && current.chatDraft === draft) setDraft("");
    } catch (err) {
      setInlineError(extractErrorMessage(err));
    } finally {
      if (useAppStore.getState().snapshot.imgBaseUrl === room) setSending(false);
    }
  };

  const sendImageFile = async (file: File) => {
    if (!canCompose) return;
    if (!ALLOWED_IMAGE_MIMES.has(file.type)) {
      setInlineError(ERROR_MESSAGES_ZH.LL_E_CHAT_UNSUPPORTED_TYPE);
      return;
    }
    if (file.size > MAX_IMAGE_BYTES) {
      setInlineError(ERROR_MESSAGES_ZH.LL_E_CHAT_IMAGE_TOO_LARGE);
      return;
    }
    setInlineError(null);
    try {
      const buf = await file.arrayBuffer();
      await ipcClient.chatSendImage({
        bytes: new Uint8Array(buf),
        mime: file.type,
      });
    } catch (err) {
      setInlineError(extractErrorMessage(err));
    }
  };

  const handleKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === "Enter" && !e.shiftKey && !composing.current && !e.nativeEvent.isComposing && e.keyCode !== 229) {
      e.preventDefault();
      void sendText();
    }
  };

  const handlePaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    const items = e.clipboardData?.items;
    if (!items) return;
    for (const item of Array.from(items)) {
      if (item.kind === "file") {
        const file = item.getAsFile();
        if (file) {
          e.preventDefault();
          void sendImageFile(file);
          return;
        }
      }
    }
  };

  const handleDrop = (e: DragEvent<HTMLDivElement>) => {
    e.preventDefault();
    setIsDragging(false);
    const file = e.dataTransfer?.files?.[0];
    if (file) {
      void sendImageFile(file);
    }
  };

  const handleRetryOrDelete = async (msg: ChatMsgMeta, action: "retry" | "delete") => {
    try {
      await ipcClient.chatRetryOrDelete(msg.msgId, action);
    } catch (err) {
      showToast(extractErrorMessage(err), "warn");
    }
  };

  const imgBase = snapshot.imgBaseUrl ?? "";

  return (
    <div className="ll-chat-panel">
      <div className="ll-chat-header">
        <span>临时聊天</span>
        <div style={{ display: "flex", alignItems: "center", gap: "6px" }}>
          <span style={{ fontSize: "var(--ll-text-xs)", color: "var(--ll-ink-muted)", fontWeight: "var(--ll-weight-regular)" }}>
            退房即清空
          </span>
          {headerRight}
        </div>
      </div>

      <div className="ll-chat-list-wrap">
        <div
          ref={listRef}
          className="ll-chat-list"
          onScroll={handleScroll}
          role="log"
          aria-label="临时聊天消息列表"
        >
          {snapshot.chat.messages.length === 0 ? (
            <div className="ll-chat-empty">
              暂无消息 · 仅支持文字与图片 · 退出房间即清空
            </div>
          ) : (
            snapshot.chat.messages.map((msg) => {
              const label = senderLabels.get(msg.senderPeerId);
              const isSelf = label?.isSelf ?? msg.senderPeerId === snapshot.selfPeerId;
              const senderName = label?.nickname ?? "房间成员";
              const thumbSrc = imgBase ? `${imgBase}/${msg.msgId}/thumb` : "";

              return (
                <div
                  key={msg.msgId}
                  className={`ll-chat-msg${isSelf ? " is-self" : ""}`}
                >
                  <div className="ll-chat-msg-meta">
                    <span className="truncate" style={{ fontWeight: "var(--ll-weight-medium)", color: "var(--ll-ink-secondary)" }} title={senderName}>
                      {senderName}
                      {isSelf ? "（我）" : ""}
                    </span>
                    <span className="tabular-nums">{formatTime(msg.sentAtMs)}</span>
                    {msg.status === "sending" && <span>发送中…</span>}
                    {msg.status === "failed" && (
                      <span style={{ color: "var(--ll-danger-ink)", fontWeight: "var(--ll-weight-semibold)" }}>
                        发送失败
                      </span>
                    )}
                  </div>

                  {msg.kind === "text" && (
                    <div className="ll-chat-bubble">
                      {renderTextWithSafeLinks(msg.text ?? "")}
                    </div>
                  )}

                  {msg.kind === "image" && msg.image && (
                    <ChatImageThumbnail
                      key={thumbSrc}
                      src={thumbSrc}
                      width={msg.image.width}
                      height={msg.image.height}
                      sender={senderName}
                      time={formatTime(msg.sentAtMs)}
                      onOpen={() => setLightboxMsgId(msg.msgId)}
                    />
                  )}

                  {msg.status === "failed" && isSelf && (
                    <div style={{ display: "flex", alignItems: "center", gap: "6px" }}>
                      <button
                        type="button"
                        className="ll-btn sm"
                        onClick={() => void handleRetryOrDelete(msg, "retry")}
                      >
                        <RotateCw size={13} strokeWidth={1.75} aria-hidden="true" />
                        <span>重试</span>
                      </button>
                      <button
                        type="button"
                        className="ll-btn sm ghost"
                        onClick={() => void handleRetryOrDelete(msg, "delete")}
                      >
                        <Trash2 size={13} strokeWidth={1.75} aria-hidden="true" />
                        <span>删除</span>
                      </button>
                    </div>
                  )}
                </div>
              );
            })
          )}
        </div>

        {scrolledUnread > 0 && (
          <button
            type="button"
            className="ll-btn sm primary ll-chat-unread-pill"
            onClick={scrollToBottom}
          >
            <ArrowDown size={13} strokeWidth={1.75} aria-hidden="true" />
            <span className="tabular-nums">有 {scrolledUnread} 条新消息</span>
          </button>
        )}
      </div>

      <div
        className={`ll-chat-composer${isDragging ? " is-dragging" : ""}`}
        onDragOver={(e) => {
          e.preventDefault();
          if (canCompose) setIsDragging(true);
        }}
        onDragLeave={() => setIsDragging(false)}
        onDrop={handleDrop}
      >
        {inlineError && (
          <div className="ll-field-error" role="alert">
            {inlineError}
          </div>
        )}

        <textarea
          className="ll-textarea"
          rows={2}
          disabled={!canCompose}
          value={draft}
          onChange={(e) => {
            setDraft(e.target.value);
            if (inlineError) setInlineError(null);
          }}
          onCompositionStart={() => { composing.current = true; }}
          onCompositionEnd={() => { composing.current = false; }}
          onKeyDown={handleKeyDown}
          onPaste={handlePaste}
          placeholder={
            isReconnecting
              ? "网络重连中，暂不可发送消息"
              : isSolo
                ? "等待好友加入后即可发消息"
                : "输入消息（Enter 发送，Shift+Enter 换行，支持粘贴/拖拽图片）"
          }
          aria-label="聊天消息输入框"
        />

        <div className="ll-chat-actions">
          <div style={{ display: "flex", alignItems: "center", gap: "6px" }}>
            <input
              ref={fileInputRef}
              type="file"
              accept="image/png,image/jpeg,image/webp,image/gif"
              style={{ display: "none" }}
              onChange={(e) => {
                const file = e.target.files?.[0];
                if (file) void sendImageFile(file);
                e.target.value = "";
              }}
            />
            <button
              type="button"
              className="ll-btn sm ghost"
              disabled={!canCompose}
              onClick={() => fileInputRef.current?.click()}
              aria-label="发送图片"
              title="发送图片（最大 10 MB）"
            >
              <ImageIcon size={15} strokeWidth={1.75} aria-hidden="true" />
              <span>发图片</span>
            </button>
          </div>

          <button
            type="button"
            className="ll-btn sm primary"
            disabled={!canCompose || sending || draft.trim().length === 0}
            onClick={() => void sendText()}
          >
            <Send size={13} strokeWidth={1.75} aria-hidden="true" />
            <span>发送</span>
          </button>
        </div>
      </div>
    </div>
  );
}
