import {
  ClipboardPaste,
  Dices,
  Eye,
  EyeOff,
  HelpCircle,
  KeyRound,
  RefreshCw,
  SlidersHorizontal,
} from "lucide-react";
import { useEffect, useRef, useState, type FormEvent } from "react";
import { WaitingLobbyView } from "../features/invites/WaitingLobbyView";
import { ThemeSwitcher } from "../components/ThemeSwitcher";
import { ipcClient } from "../ipc/client";
import { ERROR_MESSAGES_ZH, extractErrorMessage } from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

export function LobbyView() {
  const snapshot = useAppStore((s) => s.snapshot);
  const appVersion = useAppStore((s) => s.appVersion);
  const settings = useAppStore((s) => s.settings);
  const setSettings = useAppStore((s) => s.setSettings);
  const lobbyDraftKey = useAppStore((s) => s.lobbyDraftKey);
  const setLobbyDraftKey = useAppStore((s) => s.setLobbyDraftKey);
  const lobbyError = useAppStore((s) => s.lobbyError);
  const waitingEntry = useAppStore((s) => s.waitingEntry);
  const setLobbyError = useAppStore((s) => s.setLobbyError);
  const openModal = useAppStore((s) => s.openModal);
  const showToast = useAppStore((s) => s.showToast);

  const [nickname, setNickname] = useState(settings.selfNickname);
  const [inviteCode, setInviteCode] = useState("");
  const [showKey, setShowKey] = useState(false);
  const [keyValidationError, setKeyValidationError] = useState<string | null>(null);

  useEffect(() => {
    setNickname(settings.selfNickname);
  }, [settings.selfNickname]);

  const joinGeneration = useRef(0);
  const joinPending = useRef(false);
  const [submitting, setSubmitting] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const isConnecting = snapshot.phase === "connecting" || submitting;
  useEffect(() => () => { joinGeneration.current += 1; }, []);
  const hasUpdate = snapshot.updater.status === "available";

  const handleGenerateKey = async () => {
    try {
      const generated = await ipcClient.roomGenerateKey();
      setLobbyDraftKey(generated);
      setShowKey(true);
      setKeyValidationError(null);
      setLobbyError(null);
      showToast("已生成 16 位随机房间密钥", "success");
    } catch (err) {
      showToast(extractErrorMessage(err), "error");
    }
  };

  const handlePasteKey = async () => {
    try {
      if (typeof navigator !== "undefined" && navigator.clipboard?.readText) {
        const text = (await navigator.clipboard.readText()).trim();
        if (text) {
          setLobbyDraftKey(text);
          setKeyValidationError(null);
          setLobbyError(null);
        }
      }
    } catch {
      showToast("无法读取剪贴板，请直接粘贴", "warn");
    }
  };

  const handleJoin = async (e?: FormEvent) => {
    if (e) e.preventDefault();
    if (joinPending.current || useAppStore.getState().snapshot.phase !== "lobby") return;
    const trimmedKey = lobbyDraftKey.trim();
    if (inviteCode.trim() && !trimmedKey) {
      setKeyValidationError("使用邀请码时，还需要原房间密钥");
      return;
    }
    if (trimmedKey.length > 0 && Array.from(trimmedKey).length < 6) {
      setKeyValidationError(ERROR_MESSAGES_ZH.LL_E_KEY_TOO_SHORT);
      return;
    }
    setKeyValidationError(null);
    setLobbyError(null);

    joinPending.current = true;
    setSubmitting(true);
    const generation = ++joinGeneration.current;
    const trimmedNick = nickname.trim();
    if (trimmedNick !== settings.selfNickname) {
      void ipcClient
        .settingsUpdate({ selfNickname: trimmedNick })
        .then(setSettings)
        .catch(() => {});
    }

    try {
      await ipcClient.roomJoin({
        rawKey: trimmedKey,
        nickname: trimmedNick || undefined,
        inviteCode: inviteCode.trim() || undefined,
      });
    } catch (err) {
      if (generation === joinGeneration.current && !useAppStore.getState().lobbyError) setLobbyError(extractErrorMessage(err));
    } finally {
      if (generation === joinGeneration.current) {
        joinPending.current = false;
        setSubmitting(false);
      }
    }
  };

  const handleCancelJoin = async () => {
    if (cancelling) return;
    const generation = ++joinGeneration.current;
    setCancelling(true);
    try {
      await ipcClient.roomCancelJoin();
      setLobbyError(null);
      useAppStore.getState().setWaitingEntry(null);
    } catch (err) {
      setLobbyError(extractErrorMessage(err));
    } finally {
      if (generation === joinGeneration.current) {
        joinPending.current = false;
        setSubmitting(false);
        setCancelling(false);
      }
    }
  };

  if (waitingEntry) return <WaitingLobbyView expiresAtMs={waitingEntry.expiresAtMs} onCancel={() => void handleCancelJoin()} />;

  return (
    <div className="ll-shell">
      <header className="ll-topbar">
        <div className="ll-topbar-group">
          <KeyRound size={18} strokeWidth={1.75} style={{ color: "var(--ll-accent)" }} aria-hidden="true" />
          <span style={{ fontSize: "var(--ll-text-lg)", fontWeight: "var(--ll-weight-semibold)" }}>
            轻播
          </span>
          <span className="ll-pill mono">v{appVersion}</span>
        </div>

        <div className="ll-topbar-group">
          <ThemeSwitcher />
          <button type="button" className="ll-btn sm ghost" disabled={isConnecting}
            onClick={() => openModal("audio")} aria-label="音频设备与麦克风自测">
            <SlidersHorizontal size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>音频</span>
          </button>
          <button
            type="button"
            className="ll-btn sm ghost"
            onClick={() => openModal("settings", { settingsTab: "update" })}
            aria-label="检查更新"
          >
            <RefreshCw size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>检查更新</span>
            {hasUpdate && <span className="ll-dot danger" aria-label="有新版本" />}
          </button>
          <button
            type="button"
            className="ll-btn sm ghost"
            onClick={() => openModal("settings", { settingsTab: "help" })}
            aria-label="帮助与设置"
          >
            <HelpCircle size={15} strokeWidth={1.75} aria-hidden="true" />
            <span>帮助</span>
          </button>
        </div>
      </header>

      <main className="ll-lobby-main">
        <form className="ll-lobby-card" onSubmit={(e) => void handleJoin(e)} noValidate>
          <div>
            <h1 className="ll-lobby-title">输入相同密钥，即刻开始 2–3 人低延迟协作</h1>
            <p className="ll-lobby-sub">
              密钥留空将自动创建新房间；原始密钥仅保留在本机内存，绝不上传云端。
            </p>
          </div>

          <div className="ll-lobby-grid">
            <div className="ll-field">
              <label className="ll-field-label" htmlFor="ll-room-key-input">
                房间密钥（至少 6 位，区分大小写）
              </label>
              <div className="ll-input-row">
                <input
                  id="ll-room-key-input"
                  type={showKey ? "text" : "password"}
                  className={`ll-input mono${keyValidationError ? " has-error" : ""}`}
                  placeholder="留空自动生成随机密钥"
                  autoComplete="off"
                  spellCheck={false}
                  disabled={isConnecting}
                  value={lobbyDraftKey}
                  onChange={(e) => {
                    setLobbyDraftKey(e.target.value);
                    if (keyValidationError) setKeyValidationError(null);
                    if (lobbyError) setLobbyError(null);
                  }}
                />
                <button
                  type="button"
                  className="ll-btn icon-only"
                  disabled={isConnecting}
                  onClick={() => setShowKey((v) => !v)}
                  aria-label={showKey ? "隐藏房间密钥" : "显示房间密钥"}
                  title={showKey ? "隐藏房间密钥" : "显示房间密钥"}
                >
                  {showKey ? (
                    <EyeOff size={16} strokeWidth={1.75} aria-hidden="true" />
                  ) : (
                    <Eye size={16} strokeWidth={1.75} aria-hidden="true" />
                  )}
                </button>
                <button
                  type="button"
                  className="ll-btn icon-only"
                  disabled={isConnecting}
                  onClick={() => void handlePasteKey()}
                  aria-label="粘贴房间密钥"
                  title="粘贴房间密钥"
                >
                  <ClipboardPaste size={16} strokeWidth={1.75} aria-hidden="true" />
                </button>
                <button
                  type="button"
                  className="ll-btn icon-only"
                  disabled={isConnecting}
                  onClick={() => void handleGenerateKey()}
                  aria-label="随机生成房间密钥"
                  title="随机生成 16 位密钥"
                >
                  <Dices size={16} strokeWidth={1.75} aria-hidden="true" />
                </button>
              </div>

              {keyValidationError && (
                <div className="ll-field-error" role="alert">
                  {keyValidationError}
                </div>
              )}
            </div>

            <div className="ll-field">
              <label className="ll-field-label" htmlFor="ll-nickname-input">
                你的昵称（选填）
              </label>
              <input
                id="ll-nickname-input"
                type="text"
                className="ll-input"
                maxLength={24}
                placeholder="选填，默认自动分配成员名"
                disabled={isConnecting}
                value={nickname}
                onChange={(e) => setNickname(e.target.value)}
              />
            </div>
          </div>

          <div className="ll-field">
            <label className="ll-field-label" htmlFor="ll-invite-code-input">临时邀请码（选填，仍需房间密钥）</label>
            <input id="ll-invite-code-input" type="text" className="ll-input mono" autoComplete="off"
              spellCheck={false} disabled={isConnecting} value={inviteCode}
              onChange={(e) => setInviteCode(e.target.value)} />
          </div>

          {lobbyError && (
            <div
              className="ll-field-error"
              role="alert"
              style={{
                display: "flex",
                alignItems: "center",
                justifyContent: "space-between",
                gap: "12px",
                padding: "10px 12px",
              }}
            >
              <span>{lobbyError}</span>
              <div style={{ display: "flex", alignItems: "center", gap: "8px", flex: "none" }}>
                <button
                  type="button"
                  className="ll-btn sm primary"
                  onClick={() => void handleJoin()}
                >
                  重试进入房间
                </button>
                <button
                  type="button"
                  className="ll-btn sm"
                  onClick={() => openModal("details")}
                >
                  排障与诊断
                </button>
              </div>
            </div>
          )}

          <div
            style={{
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              gap: "12px",
            }}
          >
            {isConnecting ? (
              <div style={{ display: "flex", alignItems: "center", gap: "8px", color: "var(--ll-ink-secondary)" }}>
                <span className="ll-dot ll-pulse-dot" />
                <span>正在连接房间，请稍候…</span>
              </div>
            ) : (
              <span style={{ fontSize: "var(--ll-text-sm)", color: "var(--ll-ink-muted)" }}>
                按回车即可直接进入
              </span>
            )}

            <div style={{ display: "flex", alignItems: "center", gap: "8px" }}>
              {isConnecting && (
                <button
                  type="button"
                  className="ll-btn"
                  disabled={cancelling}
                  onClick={() => void handleCancelJoin()}
                >
                  取消连接
                </button>
              )}
              <button
                type="submit"
                className="ll-btn primary"
                disabled={isConnecting}
                style={{ minWidth: "128px" }}
              >
                {isConnecting ? "连接中…" : "进入房间"}
              </button>
            </div>
          </div>
        </form>

        <p className="ll-lobby-footer">
          进房默认闭麦，不会预先申请麦克风权限 · 关闭窗口即彻底退出，无后台常驻
        </p>
      </main>
    </div>
  );
}
