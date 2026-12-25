import {
  AlertTriangle,
  Download,
  HardDrive,
  RefreshCw,
  RotateCcw,
  ShieldCheck,
  X,
} from "lucide-react";
import type { UpdateChannel, UpdaterStatusKind } from "../../ipc/types";

export interface DiskSpaceWarning {
  availableBytes: number;
  requiredBytes: number;
  message?: string;
}

export interface UpdateChannelCardProps {
  currentVersion: string;
  channel: UpdateChannel;
  status: UpdaterStatusKind | "paused";
  latestVersion?: string;
  notesMd?: string;
  downloadedBytes?: number;
  totalBytes?: number;
  /** Non-zero when the current or pending download resumed from an existing `.part` file. */
  resumedFromBytes?: number;
  downloadPct?: number;
  diskSpaceWarning?: DiskSpaceWarning | null;
  errorMessage?: string | null;
  onChannelChange: (channel: UpdateChannel) => void;
  onCheckUpdate: (channel: UpdateChannel) => void;
  onStartOrResumeDownload: () => void;
  onCancelDownload: () => void;
  onInstallAndRestart?: () => void;
}

const BYTES_PER_MB = 1024 * 1024;

export function formatMegabytes(bytes: number): string {
  const safe = Math.max(0, bytes);
  const mb = safe / BYTES_PER_MB;
  if (mb >= 100) return mb.toFixed(0);
  if (mb >= 10) return mb.toFixed(1);
  return mb.toFixed(2).replace(/\.?0+$/, "") || "0";
}

const CHANNEL_OPTIONS: ReadonlyArray<{
  value: UpdateChannel;
  label: string;
  desc: string;
}> = [
  {
    value: "stable",
    label: "稳定版（stable）",
    desc: "经过完整验收的正式发布通道，推荐日常使用",
  },
  {
    value: "beta",
    label: "尝鲜版（beta）",
    desc: "提前体验新特性，与稳定版独立校验与隔离存储",
  },
];

export function UpdateChannelCard({
  currentVersion,
  channel,
  status,
  latestVersion,
  notesMd,
  downloadedBytes,
  totalBytes = 0,
  resumedFromBytes = 0,
  downloadPct,
  diskSpaceWarning = null,
  errorMessage = null,
  onChannelChange,
  onCheckUpdate,
  onStartOrResumeDownload,
  onCancelDownload,
  onInstallAndRestart,
}: UpdateChannelCardProps) {
  const isChecking = status === "checking";
  const isDownloading = status === "downloading";
  const isPaused = status === "paused";
  const isReady = status === "ready";
  const hasResumedProgress = resumedFromBytes > 0;
  const canResume = isPaused || (status === "error" && hasResumedProgress);

  const computedPct =
    downloadPct !== undefined
      ? Math.max(0, Math.min(100, Math.round(downloadPct)))
      : totalBytes > 0
        ? Math.max(0, Math.min(100, Math.round(((downloadedBytes ?? 0) / totalBytes) * 100)))
        : 0;

  return (
    <section
      aria-label="应用更新与渠道设置"
      data-testid="update-channel-card"
      style={{
        display: "flex",
        flexDirection: "column",
        gap: "var(--ll-space-4)",
        padding: "var(--ll-space-4)",
        borderRadius: "var(--ll-radius-md)",
        background: "var(--ll-bg-surface)",
        border: "1px solid var(--ll-border)",
        color: "var(--ll-ink)",
      }}
    >
      {/* Header: Current Version & Check Button */}
      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          gap: "var(--ll-space-3)",
          flexWrap: "wrap",
        }}
      >
        <div style={{ display: "flex", flexDirection: "column", gap: "2px" }}>
          <div
            style={{
              display: "flex",
              alignItems: "center",
              gap: "var(--ll-space-2)",
              fontSize: "var(--ll-text-md)",
              fontWeight: "var(--ll-weight-semibold)",
            }}
          >
            <ShieldCheck
              size={16}
              strokeWidth={1.75}
              style={{ color: "var(--ll-accent)" }}
              aria-hidden="true"
            />
            <span>
              当前版本 <span className="mono">v{currentVersion}</span>
            </span>
          </div>
          <span
            style={{
              fontSize: "var(--ll-text-xs)",
              color: "var(--ll-ink-muted)",
            }}
          >
            所有更新包均经过 Ed25519 签名与 SHA-256 完整性校验，支持断点续传
          </span>
        </div>

        <button
          type="button"
          className="ll-btn sm primary"
          disabled={isChecking || isDownloading}
          onClick={() => onCheckUpdate(channel)}
        >
          <RefreshCw size={13} strokeWidth={1.75} aria-hidden="true" />
          <span>{isChecking ? "正在检查…" : "检查更新"}</span>
        </button>
      </div>

      {/* Channel Switcher: stable vs beta */}
      <div
        style={{
          display: "flex",
          flexDirection: "column",
          gap: "var(--ll-space-2)",
        }}
      >
        <span
          style={{
            fontSize: "var(--ll-text-sm)",
            fontWeight: "var(--ll-weight-medium)",
            color: "var(--ll-ink-secondary)",
          }}
        >
          更新渠道
        </span>

        <div
          role="radiogroup"
          aria-label="选择更新渠道"
          style={{
            display: "grid",
            gridTemplateColumns: "repeat(2, minmax(0, 1fr))",
            gap: "var(--ll-space-2)",
          }}
        >
          {CHANNEL_OPTIONS.map((opt) => {
            const selected = channel === opt.value;
            return (
              <button
                key={opt.value}
                type="button"
                role="radio"
                aria-checked={selected}
                disabled={isDownloading}
                onClick={() => {
                  if (!selected) onChannelChange(opt.value);
                }}
                style={{
                  display: "flex",
                  flexDirection: "column",
                  alignItems: "flex-start",
                  gap: "4px",
                  padding: "var(--ll-space-3)",
                  borderRadius: "var(--ll-radius-sm)",
                  border: selected
                    ? "1px solid var(--ll-accent)"
                    : "1px solid var(--ll-border)",
                  background: selected
                    ? "var(--ll-accent-soft)"
                    : "var(--ll-bg-subtle)",
                  color: selected ? "var(--ll-accent-ink)" : "var(--ll-ink)",
                  textAlign: "left",
                  cursor: isDownloading ? "not-allowed" : "pointer",
                  opacity: isDownloading && !selected ? 0.6 : 1,
                }}
              >
                <span
                  style={{
                    fontSize: "var(--ll-text-base)",
                    fontWeight: "var(--ll-weight-semibold)",
                  }}
                >
                  {opt.label}
                </span>
                <span
                  style={{
                    fontSize: "var(--ll-text-xs)",
                    fontWeight: "var(--ll-weight-regular)",
                    color: selected
                      ? "var(--ll-accent-ink)"
                      : "var(--ll-ink-muted)",
                  }}
                >
                  {opt.desc}
                </span>
              </button>
            );
          })}
        </div>

        <p
          data-testid="channel-isolation-note"
          style={{
            margin: 0,
            fontSize: "var(--ll-text-xs)",
            color: "var(--ll-ink-muted)",
          }}
        >
          稳定版与尝鲜版的更新清单与临时下载目录完全隔离，不会串包；切换渠道时会自动忽略旧渠道的未完成临时文件。
        </p>
      </div>

      {/* Disk Space Preflight Warning Banner */}
      {diskSpaceWarning && (
        <div
          role="alert"
          data-testid="disk-space-warning"
          style={{
            display: "flex",
            alignItems: "flex-start",
            gap: "var(--ll-space-2)",
            padding: "var(--ll-space-3)",
            borderRadius: "var(--ll-radius-sm)",
            background: "var(--ll-warn-soft)",
            border: "1px solid var(--ll-warn-border)",
            color: "var(--ll-warn-ink)",
            fontSize: "var(--ll-text-sm)",
          }}
        >
          <HardDrive
            size={16}
            strokeWidth={1.75}
            style={{ flex: "none", marginTop: "2px" }}
            aria-hidden="true"
          />
          <div style={{ display: "flex", flexDirection: "column", gap: "2px" }}>
            <span style={{ fontWeight: "var(--ll-weight-semibold)" }}>
              磁盘可用空间不足，暂无法开始下载
            </span>
            <span className="tabular-nums">
              {diskSpaceWarning.message ??
                `当前可用 ${formatMegabytes(diskSpaceWarning.availableBytes)} MB，至少需要 ${formatMegabytes(diskSpaceWarning.requiredBytes)} MB（含安装包校验与解压预留空间），请清理磁盘后重试。`}
            </span>
          </div>
        </div>
      )}

      {/* Generic Error Banner */}
      {errorMessage && !diskSpaceWarning && (
        <div
          role="alert"
          data-testid="updater-error-banner"
          style={{
            display: "flex",
            alignItems: "flex-start",
            gap: "var(--ll-space-2)",
            padding: "var(--ll-space-3)",
            borderRadius: "var(--ll-radius-sm)",
            background: "var(--ll-danger-soft)",
            border: "1px solid var(--ll-danger-border)",
            color: "var(--ll-danger-ink)",
            fontSize: "var(--ll-text-sm)",
          }}
        >
          <AlertTriangle
            size={16}
            strokeWidth={1.75}
            style={{ flex: "none", marginTop: "2px" }}
            aria-hidden="true"
          />
          <span>{errorMessage}</span>
        </div>
      )}

      {/* Available Release Notes */}
      {status === "available" && latestVersion && (
        <div
          style={{
            display: "flex",
            flexDirection: "column",
            gap: "var(--ll-space-2)",
            padding: "var(--ll-space-3)",
            borderRadius: "var(--ll-radius-sm)",
            background: "var(--ll-accent-soft)",
            border: "1px solid var(--ll-accent-soft-border)",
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
            <span
              style={{
                fontWeight: "var(--ll-weight-semibold)",
                color: "var(--ll-accent-ink)",
              }}
            >
              发现新版本 <span className="mono">v{latestVersion}</span>
              {totalBytes > 0 ? ` · ${formatMegabytes(totalBytes)} MB` : ""}
            </span>
            <span className="ll-pill accent">
              {channel === "beta" ? "尝鲜版" : "稳定版"}
            </span>
          </div>
          {notesMd && (
            <div
              style={{
                fontSize: "var(--ll-text-sm)",
                color: "var(--ll-ink)",
                whiteSpace: "pre-wrap",
              }}
            >
              {notesMd}
            </div>
          )}
          <div style={{ display: "flex", gap: "var(--ll-space-2)" }}>
            <button
              type="button"
              className="ll-btn sm primary"
              onClick={onStartOrResumeDownload}
            >
              <Download size={13} strokeWidth={1.75} aria-hidden="true" />
              <span>{hasResumedProgress ? "断点继续下载" : "立即下载"}</span>
            </button>
            {hasResumedProgress && (
              <button
                type="button"
                className="ll-btn sm"
                onClick={onCancelDownload}
              >
                <X size={13} strokeWidth={1.75} aria-hidden="true" />
                <span>取消</span>
              </button>
            )}
          </div>
        </div>
      )}

      {/* Resumable Download Progress Section */}
      {(isDownloading || canResume) && (
        <div
          data-testid="download-progress-section"
          style={{
            display: "flex",
            flexDirection: "column",
            gap: "var(--ll-space-2)",
            padding: "var(--ll-space-3)",
            borderRadius: "var(--ll-radius-sm)",
            background: "var(--ll-bg-subtle)",
            border: "1px solid var(--ll-border-subtle)",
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
            <div
              style={{
                display: "flex",
                alignItems: "center",
                gap: "var(--ll-space-2)",
                flexWrap: "wrap",
              }}
            >
              <span
                style={{
                  fontSize: "var(--ll-text-sm)",
                  fontWeight: "var(--ll-weight-medium)",
                  color: "var(--ll-ink)",
                }}
              >
                {isDownloading
                  ? `正在下载${latestVersion ? ` v${latestVersion}` : ""}`
                  : "下载已中断，已保留断点进度"}
              </span>

              {hasResumedProgress && (
                <span
                  className="ll-pill accent tabular-nums"
                  data-testid="resumed-badge"
                >
                  断点续传中 · 已恢复 {formatMegabytes(resumedFromBytes)} MB
                </span>
              )}
            </div>

            <span
              className="tabular-nums mono"
              style={{
                fontSize: "var(--ll-text-sm)",
                color: "var(--ll-ink-secondary)",
              }}
            >
              {totalBytes > 0 && downloadedBytes !== undefined
                ? `${formatMegabytes(downloadedBytes)} / ${formatMegabytes(totalBytes)} MB · ${computedPct}%`
                : `${computedPct}%`}
            </span>
          </div>

          <div
            role="progressbar"
            aria-label="更新包下载进度"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={computedPct}
            style={{
              width: "100%",
              height: "8px",
              borderRadius: "var(--ll-radius-pill)",
              background: "var(--ll-bg-active)",
              overflow: "hidden",
            }}
          >
            <div
              style={{
                width: `${computedPct}%`,
                height: "100%",
                borderRadius: "var(--ll-radius-pill)",
                background: isDownloading
                  ? "var(--ll-accent)"
                  : "var(--ll-warn)",
                transition:
                  "width var(--ll-dur-base) var(--ll-ease-out)",
              }}
            />
          </div>

          <div
            style={{
              display: "flex",
              alignItems: "center",
              justifyContent: "flex-end",
              gap: "var(--ll-space-2)",
            }}
          >
            {canResume && (
              <button
                type="button"
                className="ll-btn sm primary"
                onClick={onStartOrResumeDownload}
              >
                <RotateCcw size={13} strokeWidth={1.75} aria-hidden="true" />
                <span>断点继续下载</span>
              </button>
            )}
            <button
              type="button"
              className="ll-btn sm"
              onClick={onCancelDownload}
            >
              <X size={13} strokeWidth={1.75} aria-hidden="true" />
              <span>取消</span>
            </button>
          </div>
        </div>
      )}

      {/* Ready to Install */}
      {isReady && (
        <div
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            gap: "var(--ll-space-3)",
            padding: "var(--ll-space-3)",
            borderRadius: "var(--ll-radius-sm)",
            background: "var(--ll-accent-soft)",
            border: "1px solid var(--ll-accent-soft-border)",
          }}
        >
          <span
            style={{
              fontSize: "var(--ll-text-sm)",
              fontWeight: "var(--ll-weight-medium)",
              color: "var(--ll-accent-ink)",
            }}
          >
            更新包已完成安全校验，随时可安装并重启应用。
          </span>
          {onInstallAndRestart && (
            <button
              type="button"
              className="ll-btn sm primary"
              onClick={onInstallAndRestart}
            >
              立即安装并重启
            </button>
          )}
        </div>
      )}
    </section>
  );
}
