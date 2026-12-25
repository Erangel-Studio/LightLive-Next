import {
  PROTO_VERSION,
  TURN_TTL_SECONDS,
  isValidRoomId,
} from "./protocol";
import { RoomCoordinatorDO } from "./room-do";

import { TurnRateLimiterDO } from "./turn-rate";

export { RoomCoordinatorDO, TurnRateLimiterDO };

export interface Env {
  ROOM_DO: DurableObjectNamespace<RoomCoordinatorDO>;
  TURN_LIMIT_DO: DurableObjectNamespace<TurnRateLimiterDO>;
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
  return out;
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

  const expiresAtMs = Date.now() + TURN_TTL_SECONDS * 1000;
  const peerId = (body as Record<string, unknown>).peerId;
  const authorization = request.headers.get("Authorization");
  if (peerId === undefined && authorization === null) {
    // Older clients fetch before hello. Public STUN preserves direct connectivity;
    // never call the TURN provider or issue relay credentials to these clients.
    return jsonResponse({ iceServers: STUN_FALLBACK_SERVERS, expiresAtMs, relayAvailable: false,
      reason: "UPGRADE_FOR_AUTHENTICATED_TURN" });
  }
  const bearer = /^Bearer ([0-9a-f]{32})$/i.exec(authorization ?? "")?.[1];
  if (!bearer || typeof peerId !== "string" || !/^[A-Za-z0-9_-]{12,16}$/.test(peerId)) {
    return jsonResponse({ error: "ROOM_MEMBERSHIP_REQUIRED" }, 401);
  }
  const room = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
  if (!(await room.isActiveMember(peerId, bearer))) {
    return jsonResponse({ error: "ROOM_MEMBERSHIP_REQUIRED" }, 403);
  }

  // Cloudflare sets this header at ingress; ignore user-supplied forwarding headers.
  const ip = request.headers.get("CF-Connecting-IP") || "local";
  const limiter = env.TURN_LIMIT_DO.get(env.TURN_LIMIT_DO.idFromName(ip));
  const retryAfterSec = await limiter.consume();
  if (retryAfterSec > 0) {
    return jsonResponse({ error: "RATE_LIMITED", retryAfterSec }, 429, { "Retry-After": String(retryAfterSec) });
  }

  const tokenId = env.CF_TURN_TOKEN_ID?.trim();
  const apiToken = env.CF_TURN_API_TOKEN?.trim();

  if (!tokenId || !apiToken) {
    const response: TurnCredentialsResponse = {
      iceServers: STUN_FALLBACK_SERVERS,
      expiresAtMs,
    };
    return jsonResponse(response, 200);
  }

  return issueTurnCredentials(tokenId, apiToken, expiresAtMs);
}

/** Upstream boundary: bound connection AND body reads; never expose tokens or upstream bodies. */
export async function issueTurnCredentials(
  tokenId: string, apiToken: string, expiresAtMs: number,
  fetchUpstream: typeof fetch = fetch, timeoutMs = 5_000,
): Promise<Response> {
  const endpoint = `https://rtc.live.cloudflare.com/v1/turn/keys/${encodeURIComponent(tokenId)}/credentials/generate-ice-servers`;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const upstream = await fetchUpstream(endpoint, {
      method: "POST",
      headers: { Authorization: `Bearer ${apiToken}`, "Content-Type": "application/json" },
      body: JSON.stringify({ ttl: TURN_TTL_SECONDS }),
      signal: controller.signal,
    });
    if (!upstream.ok) return jsonResponse({ error: "TURN_UPSTREAM_ERROR" }, 502);
    const raw: unknown = await upstream.json();
    const iceServers = normalizeIceServers(
      raw && typeof raw === "object" && "iceServers" in raw ? raw.iceServers : undefined,
    );
    if (!iceServers.some(s => s.username && s.credential && s.urls.some(u => /^turns?:/i.test(u)))) {
      return jsonResponse({ error: "TURN_UPSTREAM_ERROR" }, 502);
    }
    return jsonResponse({ iceServers, expiresAtMs } satisfies TurnCredentialsResponse);
  } catch {
    return controller.signal.aborted
      ? jsonResponse({ error: "TURN_UPSTREAM_TIMEOUT" }, 504)
      : jsonResponse({ error: "TURN_UPSTREAM_ERROR" }, 502);
  } finally {
    clearTimeout(timer);
  }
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
