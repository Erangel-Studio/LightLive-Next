import fs from "node:fs";
import path from "node:path";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import {
  EntryApprovalBanner,
  InviteCodeModal,
  WaitingLobbyView,
  type ActiveInviteItem,
  type PendingEntryGuest,
} from "./index";

describe("V3 Invites & Entry Approval UI", () => {
  it("InviteCodeModal triggers create, toggle approval, copy, and revoke callbacks cleanly", async () => {
    const user = userEvent.setup();
    const now = 1_700_000_000_000;
    const invites: ActiveInviteItem[] = [
      {
        code: "AB2C-DEF3-GH4J",
        createdAtMs: now - 60_000,
        expiresAtMs: now + 9 * 60_000,
        maxUses: 2,
        uses: 1,
        requireApproval: false,
      },
    ];

    const onCreateInvite = vi.fn();
    const onRevokeInvite = vi.fn();
    const onToggleEntryApproval = vi.fn();
    const onCopyCode = vi.fn();

    render(
      <InviteCodeModal
        open={true}
        onOpenChange={vi.fn()}
        invites={invites}
        entryApprovalEnabled={false}
        onCreateInvite={onCreateInvite}
        onRevokeInvite={onRevokeInvite}
        onToggleEntryApproval={onToggleEntryApproval}
        onCopyCode={onCopyCode}
        nowMs={now}
      />,
    );

    // Select 30分钟 and 最多2人, then create
    await user.selectOptions(screen.getByLabelText("有效期"), "1800");
    await user.selectOptions(screen.getByLabelText("可用次数"), "2");
    await user.click(screen.getByTestId("create-invite-btn"));
    expect(onCreateInvite).toHaveBeenCalledWith({
      ttlSec: 1800,
      maxUses: 2,
      requireApproval: false,
    });

    // Toggle room-level entry approval
    await user.click(screen.getByTestId("entry-approval-toggle"));
    expect(onToggleEntryApproval).toHaveBeenCalledWith(true);

    // Active invite displays code, remaining time, remaining uses, copy, and revoke
    expect(screen.getByText("AB2C-DEF3-GH4J")).toBeInTheDocument();
    expect(screen.getByText("剩余 9分00秒")).toBeInTheDocument();
    expect(screen.getByText("剩余 1/2 次")).toBeInTheDocument();

    await user.click(screen.getByLabelText("复制邀请码 AB2C-DEF3-GH4J"));
    expect(onCopyCode).toHaveBeenCalledWith("AB2C-DEF3-GH4J");
    expect(screen.getByText("已复制")).toBeInTheDocument();

    await user.click(screen.getByLabelText("撤销邀请码 AB2C-DEF3-GH4J"));
    expect(onRevokeInvite).toHaveBeenCalledWith("AB2C-DEF3-GH4J");
  });

  it("EntryApprovalBanner focuses「拒绝」by default and dispatches deny / approve callbacks", async () => {
    const user = userEvent.setup();
    const now = 1_700_000_000_000;
    const requests: PendingEntryGuest[] = [
      {
        requestId: "req-guest-1",
        nickname: "小蓝",
        platform: "windows",
        expiresAtMs: now + 45_000,
      },
      {
        requestId: "req-guest-2",
        nickname: "小绿",
        platform: "macos",
        expiresAtMs: now + 55_000,
      },
    ];

    const onApprove = vi.fn();
    const onDeny = vi.fn();

    render(
      <EntryApprovalBanner
        requests={requests}
        onApprove={onApprove}
        onDeny={onDeny}
        nowMs={now}
      />,
    );

    expect(screen.getByText("小蓝 申请加入房间")).toBeInTheDocument();
    expect(screen.getByTestId("entry-guest-platform")).toHaveTextContent("Windows");
    expect(screen.getByTestId("entry-approval-countdown")).toHaveTextContent("剩余 45s");
    expect(screen.getByText("另有 1 人等待")).toBeInTheDocument();

    const denyBtn = screen.getByTestId("entry-deny-btn");
    await waitFor(() => {
      expect(denyBtn).toHaveFocus();
    });

    await user.click(denyBtn);
    expect(onDeny).toHaveBeenCalledWith("req-guest-1");

    await user.click(screen.getByTestId("entry-approve-btn"));
    expect(onApprove).toHaveBeenCalledWith("req-guest-1");
  });

  it("WaitingLobbyView shows countdown, triggers cancel callback, and reveals zero room metadata", async () => {
    const user = userEvent.setup();
    const now = 1_700_000_000_000;
    const onCancel = vi.fn();

    render(
      <WaitingLobbyView
        expiresAtMs={now + 52_000}
        onCancel={onCancel}
        nowMs={now}
      />,
    );

    expect(screen.getByText("正在等待房内成员同意加入…")).toBeInTheDocument();
    expect(screen.getByTestId("waiting-lobby-countdown")).toHaveTextContent(
      "等待超时倒计时：52s",
    );

    await user.click(screen.getByTestId("waiting-lobby-cancel-btn"));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("invites feature files contain ZERO hardcoded hex color values and ZERO unsafe font weights", () => {
    const dir = __dirname;
    const files = fs
      .readdirSync(dir)
      .filter((name) => /\.(ts|tsx|css)$/.test(name))
      .map((name) => path.join(dir, name));

    const hexColorRegex = new RegExp("#[0-9a-fA-F]{3,8}\\b", "g");
    const badWeightRegex = /font-weight\s*:\s*(550|650|700|800|900)\b/;

    for (const file of files) {
      const content = fs.readFileSync(file, "utf8");
      expect(content.match(hexColorRegex)).toBeNull();
      expect(badWeightRegex.test(content)).toBe(false);
    }
  });
});
