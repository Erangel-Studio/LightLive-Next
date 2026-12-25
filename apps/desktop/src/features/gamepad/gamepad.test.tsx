import fs from "node:fs";
import path from "node:path";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  GamepadPanel,
  applyRadialDeadzone,
  type GamepadSlotInfo,
} from "./index";

describe("V3 Gamepad 4-Slot UI", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("renders all 4 slots (#1-#4) and gamepad-only window sharing notice", () => {
    const slots: GamepadSlotInfo[] = [
      { slot: 0, peerId: "peer-a", nickname: "阿明", active: true },
      { slot: 2, peerId: "peer-c", nickname: "小雪", active: false },
    ];

    render(<GamepadPanel slots={slots} isHost={false} pollIntervalMs={0} />);

    expect(screen.getByTestId("gamepad-scope-notice")).toHaveTextContent(
      "仅手柄协助（不抢机主键鼠、支持单窗口共享）",
    );
    expect(screen.getByTestId("gamepad-occupied-count")).toHaveTextContent(
      "已占用 2 / 4",
    );

    for (const idx of [1, 2, 3, 4]) {
      expect(screen.getByTestId(`gamepad-slot-badge-${idx}`)).toBeInTheDocument();
    }

    expect(screen.getByTestId("gamepad-slot-badge-1")).toHaveTextContent("#1");
    expect(screen.getByTestId("gamepad-slot-badge-1")).toHaveTextContent("阿明");
    expect(screen.getByTestId("gamepad-slot-status-1")).toHaveTextContent("活跃");

    expect(screen.getByTestId("gamepad-slot-badge-2")).toHaveTextContent("#2");
    expect(screen.getByTestId("gamepad-slot-status-2")).toHaveTextContent("空闲");

    expect(screen.getByTestId("gamepad-slot-badge-3")).toHaveTextContent("小雪");
    expect(screen.getByTestId("gamepad-slot-status-3")).toHaveTextContent("待机");

    // Non-host should not see host revoke buttons.
    expect(screen.queryByTestId("gamepad-revoke-slot-1")).toBeNull();
  });

  it("invokes host revoke callbacks for individual slots and all slots", () => {
    const onRevokeSlot = vi.fn();
    const onRevokeAll = vi.fn();
    const slots: GamepadSlotInfo[] = [
      { slot: 0, peerId: "peer-a", nickname: "阿明", active: true },
      { slot: 3, peerId: "peer-d", nickname: "老王", active: true },
    ];

    render(
      <GamepadPanel
        slots={slots}
        isHost
        pollIntervalMs={0}
        onRevokeSlot={onRevokeSlot}
        onRevokeAll={onRevokeAll}
      />,
    );

    fireEvent.click(screen.getByTestId("gamepad-revoke-slot-1"));
    expect(onRevokeSlot).toHaveBeenCalledWith(0);

    fireEvent.click(screen.getByTestId("gamepad-revoke-slot-4"));
    expect(onRevokeSlot).toHaveBeenCalledWith(3);

    fireEvent.click(screen.getByTestId("gamepad-revoke-all"));
    expect(onRevokeAll).toHaveBeenCalledTimes(1);
  });

  it("displays ViGEmBus driver missing hint banner and unsupported host OS guidance", () => {
    const { rerender } = render(
      <GamepadPanel
        isHost
        pollIntervalMs={0}
        driverStatus={{ kind: "vigem_missing" }}
      />,
    );

    const banner = screen.getByTestId("gamepad-vigem-banner");
    expect(banner).toHaveTextContent("ViGEmBus");
    expect(banner).toHaveTextContent("安装 ViGEmBus 驱动");

    rerender(
      <GamepadPanel
        isHost
        pollIntervalMs={0}
        driverStatus={{ kind: "unsupported_host_os", hostOs: "macos" }}
      />,
    );
    expect(
      screen.getByTestId("gamepad-unsupported-host-banner"),
    ).toHaveTextContent("Windows");
  });

  it("safely previews local controller from navigator.getGamepads with 8% radial deadzone", () => {
    // Micro-drift inside 8% radial threshold is cleanly zeroed.
    expect(applyRadialDeadzone(0.05, -0.04, 0.08)).toEqual({ x: 0, y: 0 });
    expect(applyRadialDeadzone(1, 0, 0.08)).toEqual({ x: 1, y: 0 });

    const mockPad = {
      id: "Xbox Wireless Controller",
      index: 0,
      connected: true,
      axes: [0.04, -0.03, 0.75, -0.5],
      buttons: Array.from({ length: 16 }, (_, idx) => ({
        pressed: idx === 0 || idx === 7,
        touched: idx === 0 || idx === 7,
        value: idx === 7 ? 0.85 : idx === 0 ? 1 : 0,
      })),
    } as unknown as Gamepad;

    Object.defineProperty(navigator, "getGamepads", {
      configurable: true,
      value: vi.fn(() => [mockPad, null, null, null]),
    });

    render(<GamepadPanel pollIntervalMs={0} />);

    const item = screen.getByTestId("gamepad-local-item-0");
    expect(item).toHaveTextContent("Xbox Wireless Controller");
    expect(item).toHaveTextContent("LS (0.00, 0.00)");
    expect(item).toHaveTextContent("RT 0.85");
    expect(item).toHaveTextContent("按键 2");
  });

  it("contains ZERO hardcoded hex color values in all gamepad feature files", () => {
    const featureDir = __dirname;
    const files = fs
      .readdirSync(featureDir)
      .filter((name) => /\.(ts|tsx|css)$/.test(name));
    const hexRegex = /#[0-9a-fA-F]{3,8}\b/g;
    const violations: string[] = [];

    for (const file of files) {
      const content = fs.readFileSync(path.join(featureDir, file), "utf8");
      const matches = content.match(hexRegex);
      if (matches && matches.length > 0) {
        violations.push(`${file}: ${matches.join(", ")}`);
      }
    }

    expect(violations).toEqual([]);
  });
});
