import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SettingsHelpModal } from "../components/modals/SettingsHelpModal";
import { HostGrantModal } from "../features/remote/HostGrantModal";
import { NativeControlReadinessNotice, useNativeControlReadiness } from "../features/remote/NativeControlReadiness";
import { ipcClient } from "../ipc/client";
import {
  CONTROL_SCOPE_KM, INITIAL_UI_SNAPSHOT, type PermissionsState, type PeerSummary,
} from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

function permissions(ready = false): PermissionsState {
  return {
    mic: "granted",
    screen: "granted",
    accessibility: ready ? "granted" : "denied",
    remoteControlReady: ready,
    remoteControlBlocker: ready ? null : "LL_E_CTRL_ACCESSIBILITY_DENIED",
  };
}

function openPermissionSettings(platform: "macos" | "windows" = "macos") {
  useAppStore.setState({ platform });
  useAppStore.getState().openModal("settings");
  useAppStore.getState().setSettingsTab("permissions");
  render(<SettingsHelpModal />);
}

describe("explicit native control permissions", () => {
  beforeEach(() => {
    useAppStore.getState().resetForTests();
    useAppStore.setState({ platform: "macos" });
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it("only requests macOS control access from the explicit button, and trusts a new preflight rather than the prompt result", async () => {
    const check = vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue(permissions());
    const request = vi.spyOn(ipcClient, "permRequestAccessibility").mockResolvedValue("granted");
    const grant = vi.spyOn(ipcClient, "ctrlGrantDirect").mockResolvedValue(undefined);
    openPermissionSettings();
    await screen.findByText("权限检测完成");
    expect(request).not.toHaveBeenCalled();
    const button = screen.getByRole("button", { name: "申请辅助功能权限" });
    fireEvent.click(button);
    await waitFor(() => expect(check).toHaveBeenCalledTimes(2));
    expect(request).toHaveBeenCalledTimes(1);
    expect(await screen.findByRole("button", { name: "申请辅助功能权限" })).toBeEnabled();
    expect(useAppStore.getState().permissions.accessibility).toBe("denied");
    check.mockResolvedValue(permissions(true));
    act(() => window.dispatchEvent(new Event("focus")));
    await waitFor(() => expect(useAppStore.getState().permissions.accessibility).toBe("granted"));
    expect(screen.queryByRole("button", { name: "申请辅助功能权限" })).not.toBeInTheDocument();
    expect(grant).not.toHaveBeenCalled();
  });

  it("shows a real recheck in progress, then completion, without applying a stale older result", async () => {
    let finish!: (value: PermissionsState) => void;
    const check = vi.spyOn(ipcClient, "permCheckAll")
      .mockImplementationOnce(() => new Promise<PermissionsState>((resolve) => { finish = resolve; }))
      .mockResolvedValue(permissions());
    openPermissionSettings();
    expect(screen.getByText("正在检测当前应用的实际权限…")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "重新检测权限" }));
    await screen.findByText("权限检测完成");
    expect(check).toHaveBeenCalledTimes(2);
    await act(async () => finish(permissions(true)));
    expect(useAppStore.getState().permissions.accessibility).toBe("denied");
  });

  it("distinguishes an AX-approved app from missing event-posting access and requests only via the explicit button", async () => {
    const splitDenied: PermissionsState = {
      ...permissions(), macControlPermissions: { axTrusted: true, postEventAllowed: false },
    };
    vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue(splitDenied);
    const request = vi.spyOn(ipcClient, "permRequestAccessibility").mockResolvedValue("granted");
    openPermissionSettings();
    await screen.findByText("权限检测完成");
    const details = screen.getByLabelText("macOS 当前进程键鼠权限检测");
    expect(details).toHaveTextContent("辅助功能进程信任（AX）：通过");
    expect(details).toHaveTextContent("键鼠事件发送权限（CG）：未通过");
    expect(request).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "申请键鼠事件发送权限" }));
    await waitFor(() => expect(request).toHaveBeenCalledTimes(1));
    expect(await screen.findByRole("button", { name: "申请键鼠事件发送权限" })).toBeEnabled();
  });

  it("polls a visible missing native permission without overlapping checks, prompting, or continuing after close", async () => {
    vi.useFakeTimers();
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    let finish!: (value: PermissionsState) => void;
    const check = vi.spyOn(ipcClient, "permCheckAll")
      .mockResolvedValueOnce({
        ...permissions(), macControlPermissions: { axTrusted: true, postEventAllowed: false },
      })
      .mockImplementationOnce(() => new Promise<PermissionsState>((resolve) => { finish = resolve; }));
    const request = vi.spyOn(ipcClient, "permRequestAccessibility");
    function ReadinessHarness({ open }: { open: boolean }) {
      const readiness = useNativeControlReadiness(open);
      return <><span data-testid="ready">{String(readiness.ready)}</span>
        {open && <NativeControlReadinessNotice platform="macos" readiness={readiness} onError={() => {}} />}
      </>;
    }
    const { rerender } = render(<ReadinessHarness open />);
    await act(async () => {});
    expect(check).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("ready")).toHaveTextContent("false");
    // The Settings change happens outside this app, with no focus event.
    await act(async () => vi.advanceTimersByTimeAsync(1500));
    expect(check).toHaveBeenCalledTimes(2);
    await act(async () => vi.advanceTimersByTimeAsync(5000));
    expect(check).toHaveBeenCalledTimes(2);
    await act(async () => finish({
      ...permissions(true), macControlPermissions: { axTrusted: true, postEventAllowed: true },
    }));
    expect(screen.getByTestId("ready")).toHaveTextContent("true");
    expect(request).not.toHaveBeenCalled();
    rerender(<ReadinessHarness open={false} />);
    await act(async () => vi.advanceTimersByTimeAsync(5000));
    expect(check).toHaveBeenCalledTimes(2);
  });

  it("does not present a fictitious macOS accessibility grant on Windows", async () => {
    const check = vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue({
      mic: "granted", screen: "granted", accessibility: "unknown", remoteControlReady: true,
    });
    const request = vi.spyOn(ipcClient, "permRequestAccessibility").mockResolvedValue("unknown");
    openPermissionSettings("windows");
    await screen.findByText("权限检测完成");
    expect(screen.getAllByText("无需单独授权")).toHaveLength(2);
    expect(screen.queryByRole("button", { name: "申请辅助功能权限" })).not.toBeInTheDocument();
    expect(check).toHaveBeenCalledTimes(1);
    expect(request).not.toHaveBeenCalled();
  });

  it("keeps a native host grant fail-closed until fresh readiness succeeds and then requires explicit confirmation", async () => {
    vi.stubGlobal("__TAURI_INTERNALS__", {});
    const check = vi.spyOn(ipcClient, "permCheckAll").mockResolvedValue(permissions());
    const grant = vi.spyOn(ipcClient, "ctrlGrantDirect").mockResolvedValue(undefined);
    const peers: PeerSummary[] = ["host", "guest"].map((id, idx) => ({
      peerId: id, avatarSlot: idx, nickname: id, platform: "macos",
      capabilities: {
        // Simulate a host that joined before the OS permission was granted.
        canShareAudio: true, canBeControlledKm: id !== "host", canBeControlledGamepad: false,
        canDecodeHevc: true, appVersion: "0.1.11",
      },
      voiceMuted: true, joinedAtMs: 1,
    }));
    useAppStore.getState().setSnapshot({
      ...structuredClone(INITIAL_UI_SNAPSHOT),
      selfPeerId: "host", phase: "active",
      coord: {
        protoVersion: 1, stateEpoch: 1, coordinatorPeerId: "host", peers,
        share: {
          status: "active", shareEpoch: 1, sharerPeerId: "host",
          presetId: "office_1080p30", sourceKind: "display", sourceDisplayId: "d1",
          displayWidth: 1920, displayHeight: 1080, hasAudio: false, pendingSwap: null,
        },
        control: {
          status: "none", controlEpoch: 0, hostPeerId: null, controllerPeerId: null,
          grantedScope: 0, gamepadSlots: [], pendingRequest: null,
        },
      },
    });
    useAppStore.getState().openModal("host_grant");
    render(<HostGrantModal />);
    const confirm = screen.getByRole("button", { name: "确认授权" });
    expect(confirm).toBeDisabled();
    await screen.findByRole("button", { name: "申请辅助功能权限" });
    expect(confirm).toBeDisabled();
    // Even both OS permissions alone are insufficient while a native safety
    // prerequisite remains unavailable.
    check.mockResolvedValue({
      ...permissions(true), remoteControlReady: false, remoteControlBlocker: "LL_E_CTRL_HOTKEY_CONFLICT",
    });
    fireEvent.click(screen.getByRole("button", { name: "重新检测权限" }));
    await waitFor(() => expect(check).toHaveBeenCalledTimes(2));
    expect(confirm).toBeDisabled();
    check.mockResolvedValue(permissions(true));
    fireEvent.click(screen.getByRole("button", { name: "重新检测权限" }));
    await waitFor(() => expect(confirm).toBeEnabled());
    expect(grant).not.toHaveBeenCalled();
    fireEvent.click(confirm);
    await waitFor(() => expect(grant).toHaveBeenCalledWith({
      controllerPeerId: "guest", grantedScope: CONTROL_SCOPE_KM, displayId: "d1",
    }));
  });
});
