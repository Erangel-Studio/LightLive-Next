import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SourcePickerModal } from "../components/modals/SourcePickerModal";
import { SettingsHelpModal } from "../components/modals/SettingsHelpModal";
import { ipcClient } from "../ipc/client";
import { type CaptureSourceInfo, type PermissionsState } from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

const permissions = (value: PermissionsState["screen"]): PermissionsState => ({
  mic: "granted", accessibility: "unknown", screen: value,
});
const source: CaptureSourceInfo = {
  id: "fixture-window", name: "测试画面", kind: "window", isPrimary: false,
  bounds: { x: 0, y: 0, width: 800, height: 600, coordSpace: "mac_global_pt" },
  scaleFactorPct: 100, thumbDataUrl: null,
};
const startButton = () => screen.getByRole("button", { name: "开始共享" });
const requestButton = () => screen.getByRole("button", { name: "申请屏幕录制权限" });
const refreshButton = () => screen.getByRole("button", { name: "重新检测权限" });

describe("explicit macOS screen recording permission flow", () => {
  beforeEach(() => {
    useAppStore.getState().resetForTests();
    useAppStore.setState(({ snapshot }) => ({ platform: "macos", snapshot: { ...snapshot, phase: "active" } }));
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it("denies source enumeration and sharing until a fresh preflight grants access; never auto shares", async () => {
    const check = vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue(permissions("denied"));
    const request = vi.spyOn(ipcClient, "permRequestScreen").mockResolvedValue("granted");
    const list = vi.spyOn(ipcClient, "shareListSources").mockResolvedValue([source]);
    const start = vi.spyOn(ipcClient, "shareStart").mockResolvedValue(undefined);
    const settings = vi.spyOn(ipcClient, "permOpenSettings").mockResolvedValue(undefined);
    useAppStore.getState().openModal("source_picker");
    render(<SourcePickerModal />);
    await screen.findByText("当前运行的 LightLive 未获得屏幕录制权限");
    expect(startButton()).toBeDisabled();
    expect(screen.queryByRole("radio")).not.toBeInTheDocument();
    expect(request).not.toHaveBeenCalled();
    expect(list).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "前往系统设置" }));
    expect(settings).toHaveBeenCalledWith("screen");

    fireEvent.click(requestButton());
    await waitFor(() => expect(check).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(requestButton()).toBeEnabled());
    expect(request).toHaveBeenCalledTimes(1);
    expect(list).not.toHaveBeenCalled();
    expect(startButton()).toBeDisabled();
    expect(screen.getByText(/完全退出应用后重新打开/)).toBeInTheDocument();

    check.mockResolvedValue(permissions("granted"));
    fireEvent.click(refreshButton());
    await screen.findByRole("radio", { name: /测试画面/ });
    expect(startButton()).toBeEnabled();
    expect(start).not.toHaveBeenCalled();
    fireEvent.click(startButton());
    await waitFor(() => expect(start).toHaveBeenCalledWith(expect.objectContaining({ sourceId: source.id })));
  });

  it("ignores a stale permission result after returning from Settings", async () => {
    let finish!: (value: PermissionsState) => void;
    const check = vi.spyOn(ipcClient, "permCheckAll")
      .mockImplementationOnce(() => new Promise<PermissionsState>((resolve) => { finish = resolve; }))
      .mockResolvedValue(permissions("denied"));
    const list = vi.spyOn(ipcClient, "shareListSources").mockResolvedValue([source]);
    useAppStore.getState().openModal("source_picker");
    render(<SourcePickerModal />);
    expect(startButton()).toBeDisabled();
    act(() => window.dispatchEvent(new Event("focus")));
    await screen.findByText("当前运行的 LightLive 未获得屏幕录制权限");
    await act(async () => finish(permissions("granted")));
    expect(check).toHaveBeenCalledTimes(2);
    expect(list).not.toHaveBeenCalled();
    expect(useAppStore.getState().permissions.screen).toBe("denied");
    expect(startButton()).toBeDisabled();
  });

  it("drops a stale source list when a later preflight denies permission", async () => {
    const check = vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue(permissions("granted"));
    let finish!: (value: CaptureSourceInfo[]) => void;
    const list = vi.spyOn(ipcClient, "shareListSources")
      .mockImplementation(() => new Promise<CaptureSourceInfo[]>((resolve) => { finish = resolve; }));
    useAppStore.getState().openModal("source_picker");
    render(<SourcePickerModal />);
    await waitFor(() => expect(list).toHaveBeenCalledTimes(1));
    check.mockResolvedValue(permissions("denied"));
    act(() => window.dispatchEvent(new Event("focus")));
    await screen.findByText("当前运行的 LightLive 未获得屏幕录制权限");
    await act(async () => finish([source]));
    expect(screen.queryByRole("radio")).not.toBeInTheDocument();
    expect(startButton()).toBeDisabled();
  });

  it("hides stale sources and offers recovery if permission is revoked during share startup", async () => {
    vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue(permissions("granted"));
    vi.spyOn(ipcClient, "shareListSources").mockResolvedValue([source]);
    const start = vi.spyOn(ipcClient, "shareStart").mockRejectedValue({ code: "LL_E_SCREEN_PERM_DENIED" });
    useAppStore.getState().openModal("source_picker");
    render(<SourcePickerModal />);
    await screen.findByRole("radio", { name: /测试画面/ });
    fireEvent.click(startButton());
    await screen.findByText("当前运行的 LightLive 未获得屏幕录制权限");
    expect(start).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("radio")).not.toBeInTheDocument();
    expect(startButton()).toBeDisabled();
    expect(useAppStore.getState().permissions.screen).toBe("denied");
  });

  it("retains the exact previously selected window after focus refresh and reordered results", async () => {
    const display: CaptureSourceInfo = { ...source, name: "完整显示器", kind: "display" };
    vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue(permissions("granted"));
    const list = vi.spyOn(ipcClient, "shareListSources")
      .mockResolvedValueOnce([source, display])
      .mockResolvedValueOnce([display, source]);
    const start = vi.spyOn(ipcClient, "shareStart").mockResolvedValue(undefined);
    useAppStore.getState().openModal("source_picker");
    render(<SourcePickerModal />);
    fireEvent.click(await screen.findByRole("radio", { name: /测试画面/ }));
    expect(screen.getByRole("radio", { name: /测试画面/ })).toHaveAttribute("aria-checked", "true");
    act(() => window.dispatchEvent(new Event("focus")));
    await waitFor(() => expect(list).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.getByRole("radio", { name: /测试画面/ })).toHaveAttribute("aria-checked", "true"));
    expect(screen.getByRole("radio", { name: /完整显示器/ })).toHaveAttribute("aria-checked", "false");
    fireEvent.click(startButton());
    await waitFor(() => expect(start).toHaveBeenCalledWith(expect.objectContaining({ sourceId: source.id, sourceKind: "window" })));
  });

  it("requires explicit reselection if a selected window disappears even when a display has the same id", async () => {
    const display: CaptureSourceInfo = { ...source, name: "完整显示器", kind: "display" };
    vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue(permissions("granted"));
    const list = vi.spyOn(ipcClient, "shareListSources")
      .mockResolvedValueOnce([display, source])
      .mockResolvedValueOnce([display]);
    const start = vi.spyOn(ipcClient, "shareStart").mockResolvedValue(undefined);
    useAppStore.getState().openModal("source_picker");
    render(<SourcePickerModal />);
    fireEvent.click(await screen.findByRole("radio", { name: /测试画面/ }));
    act(() => window.dispatchEvent(new Event("focus")));
    await screen.findByText(/原选画面不可用/);
    expect(list).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("radio", { name: /完整显示器/ })).toHaveAttribute("aria-checked", "false");
    expect(startButton()).toBeDisabled();
    fireEvent.click(startButton());
    expect(start).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("radio", { name: /完整显示器/ }));
    fireEvent.click(startButton());
    await waitFor(() => expect(start).toHaveBeenCalledWith(expect.objectContaining({ sourceKind: "display" })));
  });

  it("requires explicit reselection after previously selected window loses and regains recording permission", async () => {
    const display: CaptureSourceInfo = { ...source, name: "完整显示器", kind: "display" };
    const check = vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue(permissions("granted"));
    vi.spyOn(ipcClient, "shareListSources").mockResolvedValue([display, source]);
    const start = vi.spyOn(ipcClient, "shareStart").mockResolvedValue(undefined);
    useAppStore.getState().openModal("source_picker");
    render(<SourcePickerModal />);
    fireEvent.click(await screen.findByRole("radio", { name: /测试画面/ }));
    check.mockResolvedValue(permissions("denied"));
    act(() => window.dispatchEvent(new Event("focus")));
    await screen.findByText("当前运行的 LightLive 未获得屏幕录制权限");
    check.mockResolvedValue(permissions("granted"));
    fireEvent.click(refreshButton());
    await screen.findByText(/原选画面不可用/);
    expect(screen.queryByRole("radio", { checked: true })).not.toBeInTheDocument();
    expect(startButton()).toBeDisabled();
    fireEvent.click(startButton());
    expect(start).not.toHaveBeenCalled();
  });

  it("rechecks Settings permission after explicit request and ignores a stale in-flight result", async () => {
    let finish!: (value: PermissionsState) => void;
    const check = vi.spyOn(ipcClient, "permCheckAll")
      .mockImplementationOnce(() => new Promise<PermissionsState>((resolve) => { finish = resolve; }))
      .mockResolvedValue(permissions("granted"));
    const request = vi.spyOn(ipcClient, "permRequestScreen").mockResolvedValue("granted");
    useAppStore.getState().openModal("settings");
    useAppStore.getState().setSettingsTab("permissions");
    render(<SettingsHelpModal />);
    expect(request).not.toHaveBeenCalled();
    fireEvent.click(requestButton());
    await waitFor(() => expect(check).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(useAppStore.getState().permissions.screen).toBe("granted"));
    await act(async () => finish(permissions("denied")));
    expect(useAppStore.getState().permissions.screen).toBe("granted");
    expect(request).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("button", { name: "申请屏幕录制权限" })).not.toBeInTheDocument();
  });
});
