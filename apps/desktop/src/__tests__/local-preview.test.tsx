import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { LocalPreviewCanvas, parseLocalPreview } from "../renderer/LocalPreviewCanvas";
import { useAppStore } from "../store/useAppStore";
import { ipcClient } from "../ipc/client";
import { INITIAL_UI_SNAPSHOT, type AppUiSnapshot } from "../ipc/types";

describe("local preview raw packet safety", () => {
  it("validates the dimensions, epoch, and exact RGBA byte count", () => {
    const packet = Uint8Array.from([3,0,0,0,2,0,0,0,1,0,0,0,255,1,2,255,8,9,10,255]);
    expect(parseLocalPreview(packet, 3)).toEqual({ width: 2, height: 1, rgba: new Uint8ClampedArray(packet.slice(12)) });
    expect(parseLocalPreview(packet, 4)).toBeNull();
    expect(parseLocalPreview(packet.slice(0, -1), 3)).toBeNull();
    packet[4] = 0;
    expect(parseLocalPreview(packet, 3)).toBeNull();
    packet[4] = 255;
    packet[5] = 255;
    expect(parseLocalPreview(packet, 3)).toBeNull();
  });
});

function sharingSnapshot(owner = "self", epoch = 3, stateEpoch = 5): AppUiSnapshot {
  return {
    ...structuredClone(INITIAL_UI_SNAPSHOT),
    phase: "active",
    selfPeerId: "self",
    imgBaseUrl: "ll-img://localhost/preview-fixture",
    coord: {
      protoVersion: 1, stateEpoch, coordinatorPeerId: "self", peers: [],
      share: {
        status: "active", shareEpoch: epoch, sharerPeerId: owner,
        presetId: "office_1080p30", sourceKind: "window", sourceDisplayId: null,
        displayWidth: 400, displayHeight: 200, hasAudio: false, pendingSwap: null,
      },
      control: {
        status: "none", controlEpoch: 0, hostPeerId: null, controllerPeerId: null,
        grantedScope: 0, gamepadSlots: [], pendingRequest: null,
      },
    },
  };
}

describe("local preview raw IPC renderer", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    useAppStore.getState().resetForTests();
  });

  function setup() {
    useAppStore.getState().resetForTests();
    useAppStore.getState().setSnapshot(sharingSnapshot());
    const putImageData = vi.fn();
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(
      { putImageData } as unknown as CanvasRenderingContext2D,
    );
    vi.stubGlobal("ImageData", class {
      constructor(public data: Uint8ClampedArray, public width: number, public height: number) {}
    });
    const pixels = Uint8Array.from([3,0,0,0,2,0,0,0,1,0,0,0,255,1,2,255,8,9,10,255]);
    return { putImageData, pixels };
  }

  it("draws a verified local frame from raw IPC into the visible Canvas, even without viewers", async () => {
    const { putImageData, pixels } = setup();
    const pull = vi.spyOn(ipcClient, "localPreview").mockResolvedValue(pixels);
    render(<LocalPreviewCanvas shareEpoch={3} />);
    await waitFor(() => expect(putImageData).toHaveBeenCalledTimes(1));
    expect(pull).toHaveBeenCalledWith(3);
    const image = putImageData.mock.calls[0][0];
    expect(image.width).toBe(2);
    expect(image.height).toBe(1);
    expect(image.data).toEqual(new Uint8ClampedArray(pixels.slice(12)));
    expect(screen.getByLabelText("本机共享画面预览")).toHaveStyle({ visibility: "visible" });
  });

  it("discards a delayed IPC response after a different owner takes the share epoch", async () => {
    const { putImageData, pixels } = setup();
    let finish!: (value: Uint8Array) => void;
    const pull = vi.spyOn(ipcClient, "localPreview").mockReturnValue(new Promise((resolve) => { finish = resolve; }));
    render(<LocalPreviewCanvas shareEpoch={3} />);
    expect(pull).toHaveBeenCalledTimes(1);
    act(() => useAppStore.getState().setSnapshot(sharingSnapshot("remote", 4, 6)));
    await act(async () => finish(pixels));
    expect(putImageData).not.toHaveBeenCalled();
    expect(pull).toHaveBeenCalledTimes(1);
    expect(screen.getByLabelText("本机共享画面预览")).toHaveStyle({ visibility: "hidden" });
  });
});
