import fs from "node:fs";
import path from "node:path";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  FileTransferPanel,
  MAX_FILE_TRANSFER_BYTES,
  PingProbeOverlay,
  sanitizeClientFileName,
  type FileTransferMember,
  type InboundFileItem,
  type PingStats,
} from "./index";

const MEMBERS_REMOTE_OFF: FileTransferMember[] = [
  { peerId: "peer-b", nickname: "好友阿明", remoteOptIn: false },
];

const MEMBERS_REMOTE_ON: FileTransferMember[] = [
  { peerId: "peer-b", nickname: "好友阿明", remoteOptIn: true },
];

const SAMPLE_STATS: PingStats = {
  currentRttMs: 14.2,
  minRttMs: 11.0,
  avgRttMs: 15.6,
  p95RttMs: 22.4,
  jitterMs: 1.8,
  lossPct: 0.0,
  sampleCount: 30,
};

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("Wave 3 Room Tools: FileTransferPanel & PingProbeOverlay", () => {
  it("enforces mutual opt-in gate by default and blocks send until BOTH peers opt in", () => {
    const onSendFile = vi.fn();
    const onToggle = vi.fn();

    const { rerender } = render(
      <FileTransferPanel
        members={MEMBERS_REMOTE_OFF}
        inboundFiles={[]}
        onToggleLocalOptIn={onToggle}
        onSendFile={onSendFile}
      />,
    );

    const optInSwitch = screen.getByTestId("file-optin-toggle");
    const pickButton = screen.getByTestId("file-pick-button");
    const fileInput = screen.getByTestId("file-picker-input") as HTMLInputElement;

    // Default state: disabled
    expect(optInSwitch).toHaveAttribute("aria-checked", "false");
    expect(pickButton).toBeDisabled();
    expect(fileInput).toBeDisabled();

    // Enable local opt-in while remote is still false -> STILL disabled
    fireEvent.click(optInSwitch);
    expect(onToggle).toHaveBeenCalledWith("peer-b", true);
    expect(optInSwitch).toHaveAttribute("aria-checked", "true");
    expect(pickButton).toBeDisabled();

    // Remote opts in too -> now mutually enabled
    rerender(
      <FileTransferPanel
        members={MEMBERS_REMOTE_ON}
        localOptInByPeer={{ "peer-b": true }}
        inboundFiles={[]}
        onToggleLocalOptIn={onToggle}
        onSendFile={onSendFile}
      />,
    );

    expect(screen.getByTestId("file-pick-button")).not.toBeDisabled();
    expect(screen.getByText("双方已开启互传")).toBeInTheDocument();

    // Selecting a valid file strips local path and invokes onSendFile
    const file = new File(["save-data"], "C:\\Users\\alice\\Desktop\\slot1.sav", {
      type: "application/octet-stream",
    });
    fireEvent.change(screen.getByTestId("file-picker-input"), {
      target: { files: [file] },
    });
    expect(onSendFile).toHaveBeenCalledTimes(1);
    expect(onSendFile).toHaveBeenCalledWith("peer-b", file, "slot1.sav");
  });

  it("rejects files larger than 10 MB cleanly without invoking onSendFile", () => {
    const onSendFile = vi.fn();
    render(
      <FileTransferPanel
        members={MEMBERS_REMOTE_ON}
        localOptInByPeer={{ "peer-b": true }}
        inboundFiles={[]}
        onSendFile={onSendFile}
      />,
    );

    const bigFile = new File(["x"], "huge.zip", { type: "application/zip" });
    Object.defineProperty(bigFile, "size", {
      value: MAX_FILE_TRANSFER_BYTES + 1,
    });

    fireEvent.change(screen.getByTestId("file-picker-input"), {
      target: { files: [bigFile] },
    });

    expect(onSendFile).not.toHaveBeenCalled();
    expect(screen.getByRole("alert")).toHaveTextContent("10 MB");
  });

  it("hides sender paths, flags executables, and requires explicit click on 保存文件", async () => {
    const onSaveFile = vi.fn();
    const onRejectOrCancel = vi.fn();

    const inbound: InboundFileItem[] = [
      {
        transferId: "tx-exec-1",
        fromPeerId: "peer-b",
        fromNickname: "好友阿明",
        fileName: "C:\\Users\\alice\\Downloads\\patch_installer.exe",
        byteLen: 4096,
        receivedBytes: 4096,
        status: "manual_save_required",
        requiresManualWarning: true,
      },
    ];

    render(
      <FileTransferPanel
        members={MEMBERS_REMOTE_ON}
        localOptInByPeer={{ "peer-b": true }}
        inboundFiles={inbound}
        onSaveFile={onSaveFile}
        onRejectOrCancel={onRejectOrCancel}
      />,
    );

    // Must never auto-save or leak sender local path
    expect(onSaveFile).not.toHaveBeenCalled();
    expect(screen.queryByText(/C:\\Users\\alice/)).not.toBeInTheDocument();
    expect(screen.getByText("patch_installer.exe")).toBeInTheDocument();
    expect(screen.getByTestId("exec-warning-tx-exec-1")).toHaveTextContent(
      "不会自动运行",
    );

    // Explicit manual save action
    await act(async () => {
      fireEvent.click(screen.getByTestId("save-file-tx-exec-1"));
    });
    expect(onSaveFile).toHaveBeenCalledTimes(1);
    expect(onSaveFile).toHaveBeenCalledWith("tx-exec-1");

    // Cancel action works too
    await act(async () => {
      fireEvent.click(screen.getByTestId("cancel-file-tx-exec-1"));
    });
    expect(onRejectOrCancel).toHaveBeenCalledWith("tx-exec-1");

    // Utility path sanitizer verification
    expect(sanitizeClientFileName("/Users/alice/secret/notes.txt")).toBe("notes.txt");
    expect(sanitizeClientFileName("\\\\host\\share\\dir\\report.pdf")).toBe("report.pdf");
  });

  it("renders mutual-consent banner and disconnects immediately on F8 key or button click", () => {
    const onAccept = vi.fn();
    const onReject = vi.fn();
    const onDisconnect = vi.fn();

    const { rerender } = render(
      <PingProbeOverlay
        phase="incoming_request"
        peerNickname="好友阿明"
        onAcceptProbe={onAccept}
        onRejectProbe={onReject}
        onDisconnect={onDisconnect}
      />,
    );

    expect(screen.getByTestId("ping-probe-incoming-banner")).toHaveTextContent(
      "好友阿明 请求进行点对点延迟探测",
    );
    fireEvent.click(screen.getByTestId("ping-accept-button"));
    expect(onAccept).toHaveBeenCalledTimes(1);

    // While idle, F8 must NOT fire onDisconnect
    rerender(
      <PingProbeOverlay
        phase="idle"
        peerNickname="好友阿明"
        onDisconnect={onDisconnect}
      />,
    );
    fireEvent.keyDown(window, { key: "F8" });
    expect(onDisconnect).not.toHaveBeenCalled();

    // Active phase: shows RTT readout and disconnects immediately on F8
    rerender(
      <PingProbeOverlay
        phase="active"
        peerNickname="好友阿明"
        stats={SAMPLE_STATS}
        onDisconnect={onDisconnect}
      />,
    );

    const overlay = screen.getByTestId("ping-probe-overlay");
    expect(overlay).toHaveTextContent("当前");
    expect(overlay).toHaveTextContent("14.2 ms");
    expect(overlay).toHaveTextContent("平均");
    expect(overlay).toHaveTextContent("15.6 ms");
    expect(overlay).toHaveTextContent("P95");
    expect(overlay).toHaveTextContent("22.4 ms");
    expect(overlay).toHaveTextContent("抖动");
    expect(overlay).toHaveTextContent("1.8 ms");
    expect(overlay).toHaveTextContent("丢包");
    expect(overlay).toHaveTextContent("0.0%");

    fireEvent.keyDown(window, { key: "F8" });
    expect(onDisconnect).toHaveBeenCalledTimes(1);

    // Button click also triggers instant disconnect
    fireEvent.click(screen.getByTestId("ping-disconnect-button"));
    expect(onDisconnect).toHaveBeenCalledTimes(2);
  });

  it("contains ZERO hardcoded hex color values in features/tools", () => {
    const toolsDir = __dirname;
    const files = fs
      .readdirSync(toolsDir)
      .filter((name) => /\.(ts|tsx|css)$/.test(name));
    const hexRegex = /#[0-9a-fA-F]{3,8}\b/g;
    const violations: string[] = [];

    for (const file of files) {
      const content = fs.readFileSync(path.join(toolsDir, file), "utf8");
      const matches = content.match(hexRegex);
      if (matches && matches.length > 0) {
        violations.push(`${file}: ${matches.join(", ")}`);
      }
    }

    expect(violations).toEqual([]);
  });
});
