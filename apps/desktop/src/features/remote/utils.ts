import {
  CONTROL_SCOPE_GAMEPAD,
  CONTROL_SCOPE_KM,
  type Platform,
  type RemoteMouseButton,
} from "../../ipc/types";

export function getEmergencyHotkeyLabel(platform: Platform): string {
  return platform === "macos" ? "Ctrl+Opt+Shift+F10" : "Ctrl+Alt+Shift+F10";
}

export function formatScopeLabel(scope: number): string {
  const hasKm = (scope & CONTROL_SCOPE_KM) !== 0;
  const hasGamepad = (scope & CONTROL_SCOPE_GAMEPAD) !== 0;
  if (hasKm && hasGamepad) return "键鼠与手柄";
  if (hasKm) return "键鼠";
  if (hasGamepad) return "手柄";
  return "仅观看";
}

export function mapDomMouseButton(button: number): RemoteMouseButton {
  switch (button) {
    case 0:
      return "left";
    case 1:
      return "middle";
    case 2:
      return "right";
    case 3:
      return "x1";
    case 4:
      return "x2";
    default:
      return "left";
  }
}

export interface NormalizedPoint {
  xNorm: number;
  yNorm: number;
}

/**
 * Computes normalized [0, 1] coordinates inside an object-fit: contain video surface,
 * returning null if the cursor lies inside black letterbox/pillarbox margins.
 */
export function computeNormalizedCoords(
  clientX: number,
  clientY: number,
  rect: Pick<DOMRect, "left" | "top" | "width" | "height">,
  videoWidth: number,
  videoHeight: number,
): NormalizedPoint | null {
  if (rect.width <= 0 || rect.height <= 0) return null;

  let contentLeft = rect.left;
  let contentTop = rect.top;
  let contentWidth = rect.width;
  let contentHeight = rect.height;

  if (videoWidth > 0 && videoHeight > 0) {
    const videoAspect = videoWidth / videoHeight;
    const boxAspect = rect.width / rect.height;
    if (boxAspect > videoAspect) {
      contentWidth = rect.height * videoAspect;
      contentLeft = rect.left + (rect.width - contentWidth) / 2;
    } else if (boxAspect < videoAspect) {
      contentHeight = rect.width / videoAspect;
      contentTop = rect.top + (rect.height - contentHeight) / 2;
    }
  }

  const rx = (clientX - contentLeft) / contentWidth;
  const ry = (clientY - contentTop) / contentHeight;

  if (rx < 0 || rx > 1 || ry < 0 || ry > 1) {
    return null;
  }

  return {
    xNorm: Math.min(1, Math.max(0, rx)),
    yNorm: Math.min(1, Math.max(0, ry)),
  };
}

/**
 * Truncates a UTF-8 string to fit within maxBytes (512 bytes for IME commit contract).
 */
export function clampUtf8Bytes(input: string, maxBytes = 512): string {
  const encoder = new TextEncoder();
  if (encoder.encode(input).byteLength <= maxBytes) {
    return input;
  }
  let out = "";
  let used = 0;
  for (const ch of input) {
    const size = encoder.encode(ch).byteLength;
    if (used + size > maxBytes) break;
    out += ch;
    used += size;
  }
  return out;
}
