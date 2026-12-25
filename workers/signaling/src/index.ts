import {
  PROTO_VERSION,
  TURN_RATE_LIMIT_MAX,
  TURN_RATE_LIMIT_WINDOW_MS,
  TURN_TTL_SECONDS,
  isValidRoomId,
} from "./protocol";
import { RoomCoordinatorDO } from "./room-do";

export { RoomCoordinatorDO };

export interface Env {
  ROOM_DO: DurableObjectNamespace<RoomCoordinatorDO>;
  CF_TURN_TOKEN_ID?: string;
  CF_TURN_API_TOKEN?: string;
}

export interface IceServerEntry {
  urls: string[];
  username?: string;
  credential?: string;
}

export interface TurnCredentialsResponse {
  iceServers: IceServerEntry[];
  expiresAtMs: number;
}

const ROOM_WS_PATH_REGEX = /^\/v1\/rooms\/([^/]+)\/ws$/;
const STUN_FALLBACK_SERVERS: IceServerEntry[] = [{ urls: ["stun:stun.cloudflare.com:3478"] }];

/** Per-isolate sliding-window rate limiter for `/v1/turn-credentials` (10 req / 60s / IP). */
const turnRateWindows = new Map<string, number[]>();

export function resetTurnRateLimiter(): void {
  turnRateWindows.clear();
}

function checkTurnRateLimit(ip: string, nowMs: number): { allowed: boolean; retryAfterSec: number } {
  const cutoff = nowMs - TURN_RATE_LIMIT_WINDOW_MS;
  const existing = turnRateWindows.get(ip) ?? [];
  const active = existing.filter((ts) => ts > cutoff);

  if (active.length >= TURN_RATE_LIMIT_MAX) {
    turnRateWindows.set(ip, active);
    const oldest = active[0] ?? nowMs;
    const retryAfterSec = Math.max(1, Math.ceil((oldest + TURN_RATE_LIMIT_WINDOW_MS - nowMs) / 1000));
    return { allowed: false, retryAfterSec };
  }

  active.push(nowMs);
  turnRateWindows.set(ip, active);

  // Opportunistic bound to keep isolate memory O(active IPs).
  if (turnRateWindows.size > 10_000) {
    for (const [key, timestamps] of turnRateWindows.entries()) {
      const fresh = timestamps.filter((ts) => ts > cutoff);
      if (fresh.length === 0) {
        turnRateWindows.delete(key);
      } else {
        turnRateWindows.set(key, fresh);
      }
    }
  }

  return { allowed: true, retryAfterSec: 0 };
}

function getClientIp(request: Request): string {
  const cfIp = request.headers.get("CF-Connecting-IP")?.trim();
  if (cfIp) return cfIp;
  const xff = request.headers.get("X-Forwarded-For");
  if (xff) {
    const first = xff.split(",")[0]?.trim();
    if (first) return first;
  }
  return "local";
}

function jsonResponse(body: unknown, status = 200, extraHeaders?: Record<string, string>): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": "no-store",
      ...extraHeaders,
    },
  });
}

function normalizeIceServers(raw: unknown): IceServerEntry[] {
  const list = Array.isArray(raw) ? raw : raw && typeof raw === "object" ? [raw] : [];
  const out: IceServerEntry[] = [];
  for (const item of list) {
    if (!item || typeof item !== "object") continue;
    const rec = item as Record<string, unknown>;
    const urls =
      typeof rec.urls === "string"
        ? [rec.urls]
        : Array.isArray(rec.urls)
          ? rec.urls.filter((u): u is string => typeof u === "string")
          : [];
    if (urls.length === 0) continue;
    const entry: IceServerEntry = { urls };
    if (typeof rec.username === "string") entry.username = rec.username;
    if (typeof rec.credential === "string") entry.credential = rec.credential;
    out.push(entry);
  }
  return out.length > 0 ? out : STUN_FALLBACK_SERVERS;
}

async function handleTurnCredentials(request: Request, env: Env): Promise<Response> {
  if (request.method !== "POST") {
    return jsonResponse({ error: "METHOD_NOT_ALLOWED" }, 405, { Allow: "POST" });
  }

  let body: unknown;
  try {
    body = await request.json();
  } catch {
    return jsonResponse({ error: "INVALID_JSON" }, 400);
  }

  const roomId =
    body && typeof body === "object" && !Array.isArray(body)
      ? (body as Record<string, unknown>).roomId
      : undefined;

  if (!isValidRoomId(roomId)) {
    return jsonResponse({ error: "INVALID_ROOM_ID" }, 400);
  }

  const nowMs = Date.now();
  const ip = getClientIp(request);
  const rate = checkTurnRateLimit(ip, nowMs);
  if (!rate.allowed) {
    return jsonResponse(
      { error: "RATE_LIMITED", retryAfterSec: rate.retryAfterSec },
      429,
      { "Retry-After": String(rate.retryAfterSec) },
    );
  }

  const expiresAtMs = nowMs + TURN_TTL_SECONDS * 1000;
  const tokenId = env.CF_TURN_TOKEN_ID?.trim();
  const apiToken = env.CF_TURN_API_TOKEN?.trim();

  if (!tokenId || !apiToken) {
    const response: TurnCredentialsResponse = {
      iceServers: STUN_FALLBACK_SERVERS,
      expiresAtMs,
    };
    return jsonResponse(response, 200);
  }

  const endpoint = `https://rtc.live.cloudflare.com/v1/turn/keys/${encodeURIComponent(tokenId)}/credentials/generate-ice-servers`;
  const upstream = await fetch(endpoint, {
    method: "POST",
    headers: {
      Authorization: `Bearer ${apiToken}`,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ ttl: TURN_TTL_SECONDS }),
  });

  if (!upstream.ok) {
    return jsonResponse({ error: "TURN_UPSTREAM_ERROR", status: upstream.status }, 502);
  }

  const upstreamJson = (await upstream.json()) as { iceServers?: unknown };
  const response: TurnCredentialsResponse = {
    iceServers: normalizeIceServers(upstreamJson.iceServers),
    expiresAtMs,
  };
  return jsonResponse(response, 200);
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const { pathname } = url;

    if (pathname === "/v1/health") {
      if (request.method !== "GET") {
        return jsonResponse({ error: "METHOD_NOT_ALLOWED" }, 405, { Allow: "GET" });
      }
      return jsonResponse({ ok: true, protoVersion: PROTO_VERSION }, 200);
    }

    if (pathname === "/v1/turn-credentials") {
      return handleTurnCredentials(request, env);
    }

    const wsMatch = ROOM_WS_PATH_REGEX.exec(pathname);
    if (wsMatch) {
      if (request.method !== "GET") {
        return jsonResponse({ error: "METHOD_NOT_ALLOWED" }, 405, { Allow: "GET" });
      }
      const roomId = wsMatch[1];
      if (!isValidRoomId(roomId)) {
        return jsonResponse({ error: "INVALID_ROOM_ID" }, 400);
      }
      if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
        return jsonResponse({ error: "UPGRADE_REQUIRED" }, 426);
      }
      const doId = env.ROOM_DO.idFromName(roomId);
      const stub = env.ROOM_DO.get(doId);
      return stub.fetch(request);
    }

    return jsonResponse({ error: "NOT_FOUND" }, 404);
  },
} satisfies ExportedHandler<Env>;
