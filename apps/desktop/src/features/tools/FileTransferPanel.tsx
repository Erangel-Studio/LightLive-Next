import {
  AlertTriangle,
  Check,
  Download,
  FileText,
  Lock,
  ShieldCheck,
  Upload,
  X,
} from "lucide-react";
import { type DragEvent, useMemo, useRef, useState } from "react";

export const MAX_FILE_TRANSFER_BYTES = 10 * 1024 * 1024;
export const MAX_SANITIZED_FILENAME_CHARS = 120;

const DANGEROUS_EXTENSIONS = new Set([
  "exe",
  "bat",
  "cmd",
  "ps1",
  "sh",
  "app",
  "dmg",
  "pkg",
  "msi",
  "scr",
  "vbs",
]);

export interface FileTransferMember {
  peerId: string;
  nickname: string;
  remoteOptIn: boolean;
}

export type InboundFileStatus =
  | "offered"
  | "receiving"
  | "manual_save_required"
  | "saved"
  | "rejected";

export interface InboundFileItem {
  transferId: string;
  fromPeerId: string;
  fromNickname: string;
  fileName: string;
  byteLen: number;
  receivedBytes: number;
  status: InboundFileStatus;
  requiresManualWarning: boolean;
}

export interface FileTransferPanelProps {
  members: FileTransferMember[];
  localOptInByPeer?: Record<string, boolean>;
  onToggleLocalOptIn?: (peerId: string, enabled: boolean) => void;
  inboundFiles: InboundFileItem[];
  onSendFile?: (
    peerId: string,
    file: File,
    sanitizedName: string,
  ) => void | Promise<void>;
  onChooseFile?: (peerId: string, anonymize: boolean) => Promise<void> | void;
  onAcceptOffer?: (transferId: string) => void | Promise<void>;
  onSaveFile?: (transferId: string) => void | Promise<void>;
  onRejectOrCancel?: (transferId: string) => void | Promise<void>;
  disabled?: boolean;
}

/** Strips Windows/UNC/POSIX paths, control/BiDi chars, traversal segments, and truncates safely. */
export function sanitizeClientFileName(rawPathOrName: string): string {
  const withoutControls = Array.from(rawPathOrName)
    .filter((ch) => {
      const code = ch.charCodeAt(0);
      if (code <= 0x1f || code === 0x7f) return false;
      if (
        (code >= 0x202a && code <= 0x202e) ||
        (code >= 0x2066 && code <= 0x2069) ||
        code === 0x200e ||
        code === 0x200f ||
        code === 0x061c
      ) {
        return false;
      }
      return true;
    })
    .join("");

  const trimmedSep = withoutControls.trim().replace(/[/\\]+$/, "");
  const segments = trimmedSep.split(/[/\\]/);
  let base = segments[segments.length - 1] ?? "";

  if (/^[A-Za-z]:/.test(base)) {
    base = base.slice(2);
  }
  while (base.includes("..")) {
    base = base.replace(/\.\./g, ".");
  }
  base = base
    .replace(/[/:*?"<>|\\]/g, "_")
    .trim()
    .replace(/^\.+|\.+$/g, "")
    .trim();

  if (!base) return "file";

  const lastDot = base.lastIndexOf(".");
  if (lastDot > 0 && lastDot < base.length - 1) {
    const stem = base.slice(0, lastDot).trim();
    const ext = base.slice(lastDot + 1).trim();
    if (stem && ext.length <= 16 && /^[A-Za-z0-9_+-]+$/.test(ext)) {
      const dotExt = `.${ext}`;
      const maxStem = Math.max(1, MAX_SANITIZED_FILENAME_CHARS - dotExt.length);
      const clippedStem = Array.from(stem).slice(0, maxStem).join("").replace(/[. ]+$/, "");
      return `${clippedStem || "file"}${dotExt}`;
    }
  }

  return Array.from(base).slice(0, MAX_SANITIZED_FILENAME_CHARS).join("") || "file";
}

export function isDangerousFileName(fileName: string): boolean {
  const safe = sanitizeClientFileName(fileName);
  const idx = safe.lastIndexOf(".");
  if (idx <= 0 || idx >= safe.length - 1) return false;
  return DANGEROUS_EXTENSIONS.has(safe.slice(idx + 1).toLowerCase());
}

export function formatFileBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

export function FileTransferPanel({
  members,
  localOptInByPeer,
  onToggleLocalOptIn,
  inboundFiles,
  onSendFile,
  onChooseFile,
  onAcceptOffer,
  onSaveFile,
  onRejectOrCancel,
  disabled = false,
}: FileTransferPanelProps) {
  const [selectedPeerId, setSelectedPeerId] = useState<string>(
    () => members[0]?.peerId ?? "",
  );
  const [internalOptIn, setInternalOptIn] = useState<Record<string, boolean>>({});
  const [dragOver, setDragOver] = useState(false);
  const [anonymize, setAnonymize] = useState(false);
  const [picking, setPicking] = useState(false);
  const [errorNotice, setErrorNotice] = useState<string | null>(null);
  const [busyTransferId, setBusyTransferId] = useState<string | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  const effectivePeerId = useMemo(() => {
    if (members.some((m) => m.peerId === selectedPeerId)) {
      return selectedPeerId;
    }
    return members[0]?.peerId ?? "";
  }, [members, selectedPeerId]);

  const selectedMember = useMemo(
    () => members.find((m) => m.peerId === effectivePeerId) ?? null,
    [members, effectivePeerId],
  );

  const localEnabled = effectivePeerId
    ? Boolean(
        localOptInByPeer !== undefined
          ? localOptInByPeer[effectivePeerId]
          : internalOptIn[effectivePeerId],
      )
    : false;
  const remoteEnabled = Boolean(selectedMember?.remoteOptIn);
  const mutuallyEnabled = Boolean(
    selectedMember && localEnabled && remoteEnabled && !disabled,
  );

  const handleToggleOptIn = () => {
    if (!effectivePeerId || disabled) return;
    const next = !localEnabled;
    if (localOptInByPeer === undefined) {
      setInternalOptIn((prev) => ({ ...prev, [effectivePeerId]: next }));
    }
    setErrorNotice(null);
    onToggleLocalOptIn?.(effectivePeerId, next);
  };

  const handleSelectedFile = async (file: File | null | undefined) => {
    if (!file || !selectedMember) return;
    setErrorNotice(null);

    if (!mutuallyEnabled) {
      setErrorNotice("需本机与对方同时开启小文件互传后才可发送");
      return;
    }
    if (file.size <= 0) {
      setErrorNotice("不能发送空文件");
      return;
    }
    if (file.size > MAX_FILE_TRANSFER_BYTES) {
      setErrorNotice("单个文件不能超过 10 MB");
      return;
    }

    const sanitizedName = sanitizeClientFileName(file.name);
    try {
      await onSendFile?.(selectedMember.peerId, file, sanitizedName);
    } catch {
      setErrorNotice("发送文件失败，请稍后重试");
    }
  };

  const handleDrop = (e: DragEvent<HTMLDivElement>) => {
    e.preventDefault();
    setDragOver(false);
    if (!mutuallyEnabled) {
      setErrorNotice("需本机与对方同时开启小文件互传后才可发送");
      return;
    }
    if (onChooseFile) { setErrorNotice("请使用选择文件按钮打开系统文件选择器"); return; }
    const dropped = e.dataTransfer?.files?.[0];
    void handleSelectedFile(dropped);
  };

  const runTransferAction = async (
    transferId: string,
    fn?: (id: string) => void | Promise<void>,
  ) => {
    if (!fn) return;
    setBusyTransferId(transferId);
    try {
      await fn(transferId);
    } catch {
      setErrorNotice("文件操作失败，请检查连接是否仍然有效");
    } finally {
      setBusyTransferId(null);
    }
  };

  return (
    <section
      aria-label="成员小文件互传"
      data-testid="file-transfer-panel"
      style={{
        display: "flex",
        flexDirection: "column",
        gap: "var(--ll-space-3)",
        padding: "var(--ll-space-4)",
        borderRadius: "var(--ll-radius-md)",
        border: "1px solid var(--ll-border)",
        background: "var(--ll-bg-surface)",
        color: "var(--ll-ink)",
      }}
    >
      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          gap: "var(--ll-space-2)",
          flexWrap: "wrap",
        }}
      >
        <div style={{ display: "flex", alignItems: "center", gap: "var(--ll-space-2)" }}>
          <FileText size={16} strokeWidth={1.75} aria-hidden="true" />
          <span
            style={{
              fontSize: "var(--ll-text-md)",
              fontWeight: "var(--ll-weight-semibold)",
            }}
          >
            小文件互传
          </span>
        </div>

        <span className={`ll-pill ${mutuallyEnabled ? "accent" : ""}`}>
          {mutuallyEnabled ? (
            <>
              <ShieldCheck size={13} strokeWidth={1.75} aria-hidden="true" />
              <span>双方已开启互传</span>
            </>
          ) : (
            <>
              <Lock size={13} strokeWidth={1.75} aria-hidden="true" />
              <span>默认关闭 · 需双方开启</span>
            </>
          )}
        </span>
      </div>

      {/* Target member selector */}
      <div
        style={{
          display: "flex",
          alignItems: "center",
          gap: "var(--ll-space-2)",
          flexWrap: "wrap",
        }}
      >
        <label
          htmlFor="ll-file-target-peer"
          style={{
            fontSize: "var(--ll-text-sm)",
            color: "var(--ll-ink-secondary)",
            fontWeight: "var(--ll-weight-medium)",
          }}
        >
          指定成员
        </label>
        <select
          id="ll-file-target-peer"
          value={effectivePeerId}
          disabled={disabled || members.length === 0}
          onChange={(e) => {
            setSelectedPeerId(e.target.value);
            setErrorNotice(null);
          }}
          style={{
            flex: "1 1 160px",
            height: "32px",
            padding: "0 var(--ll-space-2)",
            borderRadius: "var(--ll-radius-xs)",
            border: "1px solid var(--ll-border)",
            background: "var(--ll-bg-subtle)",
            color: "var(--ll-ink)",
            fontSize: "var(--ll-text-sm)",
          }}
        >
          {members.length === 0 ? (
            <option value="">暂无其他在线成员</option>
          ) : (
            members.map((m) => (
              <option key={m.peerId} value={m.peerId}>
                {m.nickname}（{m.remoteOptIn ? "对方已开启" : "对方未开启"}）
              </option>
            ))
          )}
        </select>
      </div>

      {/* Explicit mutual opt-in switch */}
      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          gap: "var(--ll-space-3)",
          padding: "var(--ll-space-2) var(--ll-space-3)",
          borderRadius: "var(--ll-radius-sm)",
          border: "1px solid var(--ll-border-subtle)",
          background: "var(--ll-bg-subtle)",
        }}
      >
        <span
          style={{
            fontSize: "var(--ll-text-sm)",
            fontWeight: "var(--ll-weight-medium)",
            color: "var(--ll-ink)",
          }}
        >
          允许与指定成员互传小文件（≤10 MB）
        </span>

        <button
          type="button"
          role="switch"
          aria-checked={localEnabled}
          aria-label="允许与指定成员互传小文件（≤10 MB）"
          disabled={disabled || !selectedMember}
          className={`ll-btn sm ${localEnabled ? "primary" : ""}`}
          onClick={handleToggleOptIn}
          data-testid="file-optin-toggle"
        >
          {localEnabled ? "已开启" : "已关闭"}
        </button>
      </div>

      {/* Drag & pick outbound trigger */}
      <div
        onDragOver={(e) => {
          e.preventDefault();
          if (mutuallyEnabled && !onChooseFile) setDragOver(true);
        }}
        onDragLeave={() => setDragOver(false)}
        onDrop={handleDrop}
        data-testid="file-drop-zone"
        style={{
          display: "flex",
          flexDirection: "column",
          alignItems: "center",
          justifyContent: "center",
          gap: "var(--ll-space-2)",
          padding: "var(--ll-space-4)",
          borderRadius: "var(--ll-radius-sm)",
          border: `1px dashed ${
            dragOver ? "var(--ll-accent)" : "var(--ll-border-strong)"
          }`,
          background: dragOver ? "var(--ll-accent-soft)" : "var(--ll-bg-canvas)",
          opacity: mutuallyEnabled ? 1 : 0.72,
          transition: "border-color var(--ll-dur-fast) var(--ll-ease-out)",
        }}
      >
        <input
          ref={fileInputRef}
          type="file"
          data-testid="file-picker-input"
          disabled={!mutuallyEnabled || Boolean(onChooseFile)}
          style={{ display: "none" }}
          onChange={(e) => {
            const picked = e.target.files?.[0];
            void handleSelectedFile(picked);
            e.target.value = "";
          }}
        />
        <button
          type="button"
          className="ll-btn sm accent-soft"
          disabled={!mutuallyEnabled || picking}
          onClick={() => {
            if (!onChooseFile) { fileInputRef.current?.click(); return; }
            if (!effectivePeerId || picking) return;
            setPicking(true);
            void Promise.resolve(onChooseFile(effectivePeerId, anonymize)).catch(() => setErrorNotice("无法发起文件传输")).finally(() => setPicking(false));
          }}
          data-testid="file-pick-button"
        >
          <Upload size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>选择文件发送</span>
        </button>
        {onChooseFile && <label><input type="checkbox" checked={anonymize} disabled={picking} onChange={(e) => setAnonymize(e.target.checked)} /> 隐去原始文件名</label>}
        <span
          style={{
            fontSize: "var(--ll-text-xs)",
            color: "var(--ll-ink-muted)",
            textAlign: "center",
          }}
        >
          {mutuallyEnabled
            ? onChooseFile ? "通过系统文件选择器选择 ≤10 MB 文件；发送时隐藏本机目录路径" : "拖拽或选择 ≤10 MB 文件；发送时自动隐藏本机目录路径"
            : selectedMember
              ? localEnabled && !remoteEnabled
                ? `等待 ${selectedMember.nickname} 开启互传开关后方可发送`
                : "需本机与对方同时开启开关后才可互传"
              : "等待其他成员加入房间"}
        </span>
      </div>

      {errorNotice && (
        <div
          role="alert"
          style={{
            display: "flex",
            alignItems: "center",
            gap: "var(--ll-space-2)",
            padding: "var(--ll-space-2) var(--ll-space-3)",
            borderRadius: "var(--ll-radius-xs)",
            border: "1px solid var(--ll-warn-border)",
            background: "var(--ll-warn-soft)",
            color: "var(--ll-warn-ink)",
            fontSize: "var(--ll-text-sm)",
          }}
        >
          <AlertTriangle size={14} strokeWidth={1.75} aria-hidden="true" />
          <span>{errorNotice}</span>
        </div>
      )}

      {/* Inbound transfer queue */}
      <div style={{ display: "flex", flexDirection: "column", gap: "var(--ll-space-2)" }}>
        <div
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            fontSize: "var(--ll-text-sm)",
            fontWeight: "var(--ll-weight-medium)",
            color: "var(--ll-ink-secondary)",
          }}
        >
          <span>接收队列（{inboundFiles.length}）</span>
          <span style={{ fontSize: "var(--ll-text-xs)", color: "var(--ll-ink-muted)" }}>
            已隐藏发件人本机路径
          </span>
        </div>

        {inboundFiles.length === 0 ? (
          <div
            style={{
              padding: "var(--ll-space-3)",
              borderRadius: "var(--ll-radius-sm)",
              border: "1px solid var(--ll-border-subtle)",
              background: "var(--ll-bg-subtle)",
              color: "var(--ll-ink-muted)",
              fontSize: "var(--ll-text-sm)",
              textAlign: "center",
            }}
          >
            暂无待接收或待保存的文件
          </div>
        ) : (
          inboundFiles.map((item) => {
            const safeName = sanitizeClientFileName(item.fileName);
            const showExecWarn =
              item.requiresManualWarning || isDangerousFileName(safeName);
            const pct =
              item.byteLen > 0
                ? Math.min(100, Math.round((item.receivedBytes / item.byteLen) * 100))
                : 0;
            const isBusy = busyTransferId === item.transferId;
            const peerConsent =
              members.find((m) => m.peerId === item.fromPeerId)?.remoteOptIn ?? false;
            const localForSender = Boolean(
              localOptInByPeer !== undefined
                ? localOptInByPeer[item.fromPeerId]
                : internalOptIn[item.fromPeerId],
            );
            const canAccept = peerConsent && localForSender && !disabled;

            return (
              <div
                key={item.transferId}
                data-testid={`inbound-file-${item.transferId}`}
                style={{
                  display: "flex",
                  flexDirection: "column",
                  gap: "var(--ll-space-2)",
                  padding: "var(--ll-space-3)",
                  borderRadius: "var(--ll-radius-sm)",
                  border: "1px solid var(--ll-border)",
                  background: "var(--ll-bg-canvas)",
                }}
              >
                <div
                  style={{
                    display: "flex",
                    alignItems: "center",
                    justifyContent: "space-between",
                    gap: "var(--ll-space-2)",
                  }}
                >
                  <div style={{ minWidth: 0, flex: 1 }}>
                    <div
                      className="truncate"
                      style={{
                        fontWeight: "var(--ll-weight-semibold)",
                        fontSize: "var(--ll-text-base)",
                      }}
                      title={safeName}
                    >
                      {safeName}
                    </div>
                    <div
                      className="tabular-nums"
                      style={{
                        fontSize: "var(--ll-text-xs)",
                        color: "var(--ll-ink-muted)",
                      }}
                    >
                      来自 {item.fromNickname} · {formatFileBytes(item.byteLen)} · 已隐藏发件人本机路径
                    </div>
                  </div>
                </div>

                {showExecWarn && (
                  <div
                    data-testid={`exec-warning-${item.transferId}`}
                    style={{
                      display: "inline-flex",
                      alignItems: "center",
                      gap: "var(--ll-space-1)",
                      padding: "var(--ll-space-1) var(--ll-space-2)",
                      borderRadius: "var(--ll-radius-xs)",
                      border: "1px solid var(--ll-warn-border)",
                      background: "var(--ll-warn-soft)",
                      color: "var(--ll-warn-ink)",
                      fontSize: "var(--ll-text-xs)",
                      fontWeight: "var(--ll-weight-medium)",
                    }}
                  >
                    <AlertTriangle size={13} strokeWidth={1.75} aria-hidden="true" />
                    <span>可执行文件 · 不会自动运行，请确认安全后再手动保存</span>
                  </div>
                )}

                {/* Progress bar */}
                <div
                  role="progressbar"
                  aria-label={`${safeName} 传输进度`}
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-valuenow={pct}
                  style={{
                    width: "100%",
                    height: "6px",
                    borderRadius: "var(--ll-radius-pill)",
                    background: "var(--ll-bg-subtle)",
                    overflow: "hidden",
                  }}
                >
                  <div
                    style={{
                      width: `${pct}%`,
                      height: "100%",
                      borderRadius: "var(--ll-radius-pill)",
                      background: "var(--ll-accent)",
                      transition: "width var(--ll-dur-fast) var(--ll-ease-out)",
                    }}
                  />
                </div>

                {/* Actions */}
                <div
                  style={{
                    display: "flex",
                    alignItems: "center",
                    justifyContent: "space-between",
                    gap: "var(--ll-space-2)",
                  }}
                >
                  <span
                    className="tabular-nums"
                    style={{
                      fontSize: "var(--ll-text-xs)",
                      color: "var(--ll-ink-secondary)",
                    }}
                  >
                    {item.status === "offered" && "等待确认接收"}
                    {item.status === "receiving" && `接收中 ${pct}%`}
                    {item.status === "manual_save_required" && "校验通过 · 请手动保存"}
                    {item.status === "saved" && "已手动保存"}
                    {item.status === "rejected" && "已取消"}
                  </span>

                  <div style={{ display: "flex", alignItems: "center", gap: "var(--ll-space-2)" }}>
                    {item.status === "offered" && (
                      <button
                        type="button"
                        className="ll-btn sm primary"
                        disabled={!canAccept || isBusy}
                        onClick={() => void runTransferAction(item.transferId, onAcceptOffer)}
                      >
                        <Check size={14} strokeWidth={1.75} aria-hidden="true" />
                        <span>接收</span>
                      </button>
                    )}

                    {item.status === "manual_save_required" && (
                      <button
                        type="button"
                        className="ll-btn sm primary"
                        disabled={isBusy || disabled}
                        onClick={() => void runTransferAction(item.transferId, onSaveFile)}
                        data-testid={`save-file-${item.transferId}`}
                      >
                        <Download size={14} strokeWidth={1.75} aria-hidden="true" />
                        <span>{showExecWarn ? "确认风险并保存" : "保存文件"}</span>
                      </button>
                    )}

                    {(item.status === "offered" ||
                      item.status === "receiving" ||
                      item.status === "manual_save_required") && (
                      <button
                        type="button"
                        className="ll-btn sm"
                        disabled={isBusy || disabled}
                        onClick={() =>
                          void runTransferAction(item.transferId, onRejectOrCancel)
                        }
                        data-testid={`cancel-file-${item.transferId}`}
                      >
                        <X size={14} strokeWidth={1.75} aria-hidden="true" />
                        <span>{item.status === "offered" ? "拒绝" : "取消"}</span>
                      </button>
                    )}
                  </div>
                </div>
              </div>
            );
          })
        )}
      </div>
    </section>
  );
}
