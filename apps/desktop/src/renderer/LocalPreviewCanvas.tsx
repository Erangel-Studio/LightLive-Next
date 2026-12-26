import { useLayoutEffect, useRef, useState } from "react";
import { ipcClient } from "../ipc/client";
import { useAppStore } from "../store/useAppStore";

const POLL_INTERVAL_MS = 200;

export function parseLocalPreview(bytes: Uint8Array, epoch: number) {
  if (bytes.length < 12) return null;
  const header = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const width = header.getUint32(4, true);
  const height = header.getUint32(8, true);
  if (header.getUint32(0, true) !== epoch || epoch === 0 || !width || width > 640 ||
      !height || height > 360 || bytes.length !== 12 + width * height * 4) return null;
  return { width, height, rgba: new Uint8ClampedArray(bytes.slice(12)) };
}

export function LocalPreviewCanvas({ shareEpoch }: { shareEpoch: number }) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const room = useAppStore((s) => s.snapshot.imgBaseUrl);
  const stateEpoch = useAppStore((s) => s.snapshot.coord?.stateEpoch);
  const phase = useAppStore((s) => s.snapshot.phase);
  const [available, setAvailable] = useState(false);

  useLayoutEffect(() => {
    let disposed = false;
    let timer: ReturnType<typeof setTimeout>;
    let expiry: ReturnType<typeof setTimeout> | undefined;
    const clear = () => {
      if (expiry !== undefined) clearTimeout(expiry);
      const target = canvas.current;
      if (target) target.width = target.width;
      setAvailable(false);
    };
    clear();
    const current = () => {
      const snap = useAppStore.getState().snapshot;
      return !disposed && phase === "active" && snap.phase === phase && snap.imgBaseUrl === room &&
        snap.coord?.stateEpoch === stateEpoch && snap.coord?.share.status === "active" &&
        snap.coord?.share.shareEpoch === shareEpoch && Boolean(snap.selfPeerId) &&
        snap.coord?.share.sharerPeerId === snap.selfPeerId;
    };
    const poll = async () => {
      if (!current()) return;
      try {
        const bytes = await ipcClient.localPreview(shareEpoch);
        if (!current()) return;
        const frame = bytes && parseLocalPreview(bytes, shareEpoch);
        const target = canvas.current;
        if (frame && target) {
          if (target.width !== frame.width) target.width = frame.width;
          if (target.height !== frame.height) target.height = frame.height;
          const ctx = target.getContext("2d");
          if (ctx) {
            ctx.putImageData(new ImageData(frame.rgba, frame.width, frame.height), 0, 0);
            setAvailable(true);
            if (expiry !== undefined) clearTimeout(expiry);
            expiry = setTimeout(clear, 1800);
          }
        } else clear();
      } catch {
        if (current()) clear();
      }
      if (current()) timer = setTimeout(() => void poll(), POLL_INTERVAL_MS);
    };
    void poll();
    return () => {
      disposed = true;
      clearTimeout(timer);
      if (expiry !== undefined) clearTimeout(expiry);
      const target = canvas.current;
      if (target) target.width = target.width;
    };
  }, [shareEpoch, room, stateEpoch, phase]);

  return (
    <div data-testid="local-preview" style={{ position: "relative", width: "100%", height: "100%" }}>
      <canvas ref={canvas} className="ll-video-canvas" style={{ visibility: available ? "visible" : "hidden" }}
        aria-label="本机共享画面预览" />
      {!available && <div className="ll-mirror-guard" role="status">正在等待本机采集画面…</div>}
    </div>
  );
}
