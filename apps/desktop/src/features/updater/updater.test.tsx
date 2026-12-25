import fs from "node:fs";
import path from "node:path";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  CrashConsentModal,
  UpdateChannelCard,
  type CrashSummaryPreview,
} from "./index";

afterEach(() => {
  cleanup();
});

const SAMPLE_CRASH: CrashSummaryPreview = {
  id: "crash-1700000000000-1",
  createdAtMs: 1700000000000,
  appVersion: "3.0.0",
  platform: "macos",
  panicLocation: "crates/ll-updater/src/resume.rs:142",
  sanitizedMessage:
    "download resume check failed at /Users/[REDACTED]/Library/Caches/LightLive",
  backtraceFrames: [
    "0: ll_updater::resume::download_resumable",
    "1: ll_updater::R2Updater::download",
  ],
};

describe("UpdateChannelCard", () => {
  it("switches between stable and beta channels and displays isolation note", () => {
    const onChannelChange = vi.fn();
    const onCheckUpdate = vi.fn();

    render(
      <UpdateChannelCard
        currentVersion="3.0.0"
        channel="stable"
        status="idle"
        onChannelChange={onChannelChange}
        onCheckUpdate={onCheckUpdate}
        onStartOrResumeDownload={vi.fn()}
        onCancelDownload={vi.fn()}
      />,
    );

    expect(screen.getByText(/v3\.0\.0/)).toBeInTheDocument();
    expect(screen.getByTestId("channel-isolation-note")).toHaveTextContent(
      /完全隔离，不会串包/,
    );

    const stableRadio = screen.getByRole("radio", { name: /稳定版（stable）/ });
    const betaRadio = screen.getByRole("radio", { name: /尝鲜版（beta）/ });
    expect(stableRadio).toHaveAttribute("aria-checked", "true");
    expect(betaRadio).toHaveAttribute("aria-checked", "false");

    fireEvent.click(betaRadio);
    expect(onChannelChange).toHaveBeenCalledWith("beta");

    fireEvent.click(screen.getByRole("button", { name: "检查更新" }));
    expect(onCheckUpdate).toHaveBeenCalledWith("stable");
  });

  it("displays resumed download progress badge and resume/cancel controls", () => {
    const onResume = vi.fn();
    const onCancel = vi.fn();
    const mb = 1024 * 1024;

    const { rerender } = render(
      <UpdateChannelCard
        currentVersion="3.0.0"
        channel="stable"
        status="downloading"
        latestVersion="3.1.0"
        downloadedBytes={24 * mb}
        totalBytes={40 * mb}
        resumedFromBytes={12.5 * mb}
        onChannelChange={vi.fn()}
        onCheckUpdate={vi.fn()}
        onStartOrResumeDownload={onResume}
        onCancelDownload={onCancel}
      />,
    );

    expect(screen.getByTestId("resumed-badge")).toHaveTextContent(
      "断点续传中 · 已恢复 12.5 MB",
    );
    const bar = screen.getByRole("progressbar", { name: "更新包下载进度" });
    expect(bar).toHaveAttribute("aria-valuenow", "60");

    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    expect(onCancel).toHaveBeenCalledTimes(1);

    // When interrupted/paused, shows「断点继续下载」action
    rerender(
      <UpdateChannelCard
        currentVersion="3.0.0"
        channel="stable"
        status="paused"
        latestVersion="3.1.0"
        downloadedBytes={12.5 * mb}
        totalBytes={40 * mb}
        resumedFromBytes={12.5 * mb}
        onChannelChange={vi.fn()}
        onCheckUpdate={vi.fn()}
        onStartOrResumeDownload={onResume}
        onCancelDownload={onCancel}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "断点继续下载" }));
    expect(onResume).toHaveBeenCalledTimes(1);
  });

  it("shows disk space warning banner when preflight fails", () => {
    const mb = 1024 * 1024;
    render(
      <UpdateChannelCard
        currentVersion="3.0.0"
        channel="beta"
        status="error"
        diskSpaceWarning={{
          availableBytes: 20 * mb,
          requiredBytes: 116 * mb,
        }}
        onChannelChange={vi.fn()}
        onCheckUpdate={vi.fn()}
        onStartOrResumeDownload={vi.fn()}
        onCancelDownload={vi.fn()}
      />,
    );

    const warning = screen.getByTestId("disk-space-warning");
    expect(warning).toHaveAttribute("role", "alert");
    expect(warning).toHaveTextContent("磁盘可用空间不足");
    expect(warning).toHaveTextContent("20.0 MB");
    expect(warning).toHaveTextContent("116 MB");
  });
});

describe("CrashConsentModal", () => {
  it("focuses「不上传」by default and handles all 3 opt-in choices plus local logs", () => {
    const onDecision = vi.fn();
    const onViewLocalLogs = vi.fn();
    const onClearLocalLogs = vi.fn();

    render(
      <CrashConsentModal
        open={true}
        summary={SAMPLE_CRASH}
        localReports={[SAMPLE_CRASH]}
        localReportCount={3}
        onDecision={onDecision}
        onViewLocalLogs={onViewLocalLogs}
        onClearLocalLogs={onClearLocalLogs}
      />,
    );

    expect(screen.getByTestId("crash-sanitized-notice")).toHaveTextContent(
      "已脱敏，不含房间密钥、昵称、聊天内容与本机路径",
    );
    expect(screen.getByTestId("local-crash-count")).toHaveTextContent(
      "本地已保存 3 条脱敏崩溃摘要",
    );
    expect(screen.getByTestId("crash-summary-preview")).toHaveTextContent(
      "crates/ll-updater/src/resume.rs:142",
    );

    const denyBtn = screen.getByRole("button", { name: "不上传" });
    const allowOnceBtn = screen.getByRole("button", { name: "仅本次上传" });
    const alwaysAllowBtn = screen.getByRole("button", {
      name: "始终允许自动上传",
    });

    // Safe privacy default: focus MUST land on「不上传」
    expect(denyBtn).toHaveFocus();

    fireEvent.click(screen.getByRole("button", { name: "查看本地日志" }));
    expect(onViewLocalLogs).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("local-crash-log-list")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "清空本地日志" }));
    expect(onClearLocalLogs).toHaveBeenCalledTimes(1);

    fireEvent.click(denyBtn);
    expect(onDecision).toHaveBeenLastCalledWith("deny");

    fireEvent.click(allowOnceBtn);
    expect(onDecision).toHaveBeenLastCalledWith("allow_once");

    fireEvent.click(alwaysAllowBtn);
    expect(onDecision).toHaveBeenLastCalledWith("always_allow");
  });
});

describe("Updater UI static design token & copy compliance", () => {
  it("uses zero hardcoded hex colors and only safe font weights in features/updater", () => {
    const dir = __dirname;
    const files = fs
      .readdirSync(dir)
      .filter((name) => name.endsWith(".ts") || name.endsWith(".tsx"));
    const hexRegex = /#[0-9a-fA-F]{3,8}\b/g;
    const badWeightRegex = /font-weight\s*:\s*(550|650|700|800|900)\b/;

    const hexViolations: string[] = [];
    const weightViolations: string[] = [];

    for (const file of files) {
      const content = fs.readFileSync(path.join(dir, file), "utf8");
      const matches = content.match(hexRegex);
      if (matches && matches.length > 0) {
        hexViolations.push(`${file}: ${matches.join(", ")}`);
      }
      if (badWeightRegex.test(content)) {
        weightViolations.push(file);
      }
    }

    expect(hexViolations).toEqual([]);
    expect(weightViolations).toEqual([]);
  });
});
