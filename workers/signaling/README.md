# Signaling Worker

## TURN client contract

1. Connect the room WebSocket and finish admission. A waiting guest is not a member.
2. On `welcome`, keep `selfPeerId` and `resumeToken` in memory. Do not log either the authorization header or temporary relay passwords.
3. POST `/v1/turn-credentials` with `Authorization: Bearer <resumeToken>` and JSON `{"roomId":"…","peerId":"<selfPeerId>"}`. Use the same contract for refresh while the WebSocket is active.
4. Only a live member of that room is eligible. A malformed credential yields 401; inactive or unmatched membership yields 403. No anonymous request results in provider credentials.
5. The public legacy request with only `roomId` returns STUN only and the reason `UPGRADE_FOR_AUTHENTICATED_TURN`. Direct connections can still work; users behind relay-only NATs require the updated client. A failed authenticated request must not be silently retried as anonymous.
6. Requests that pass membership validation share the edge IP's durable ten-per-minute sliding window across rooms. Honor 429 and `Retry-After`. The open room creation model is not a paying-user identity check: set provider spending alerts/limits separately.

The Worker calls the configured provider only for authenticated members and returns 502 for unusable provider responses and 504 on timeout. Without TURN secrets it serves public STUN. Tests run only in local Miniflare with synthetic credentials; they do not prove Internet TURN reachability.

## Deployment ordering

Ship client support for authenticated, post-welcome requests before promoting this Worker. Add the `TURN_LIMIT_DO` binding and keep the append-only `v2-turn-rate` SQLite DO migration when deploying. Existing rooms use the original `ROOM_DO`; the new class stores only a bounded window of request timestamps. Do not release this change as a Worker-only upgrade if old relay-dependent clients must continue operating.


## Connection loss and explicit leave

- Native clients send WebSocket close code **4006** for transient reconnects and **4000** for deliberate room leave. A legacy normal close (1000) or authenticated `room_leave` message also leaves immediately. An abnormal network close/error reserves the authenticated ID/avatar slot for 45 seconds. The reservation contains only minimal display metadata and a SHA-256 token fingerprint, never the bearer credential.
- Active peers plus unexpired reservations never exceed the three-peer limit (including approval-based admission). Offline peers are not in snapshots, cannot relay signals/TURN requests, and lose share/control grants and pending consent. Coordinator departure immediately elects an online successor, revokes outstanding invite/entry grants, and preserves approval policy. Resume cannot regain previous coordinator authority while a successor is online.
- An empty room with reservations accepts only validated members returning during the grace period. A valid resume consumes its reservation and retains the ID. An absent, incorrect or expired credential never restores a prior ID; a fresh admission is subject to capacity, invite, and approval rules. Empty-room data is removed when the last reservation expires (or the final member explicitly leaves without any reservations).


## Local test runtime (including Windows)

Use Node.js 22.19+ on the 22 LTS line, or Node 24 LTS. The locked Vitest 4.1.12 excludes Node 23 from its supported engines; the locked Wrangler/Miniflare require Node >=22.19.0. Install the exact lockfile with `pnpm install --frozen-lockfile`, then run `pnpm --filter signaling typecheck` and `pnpm --filter signaling test`. To reproduce the Windows-specific report (#13), also run `pnpm --filter signaling exec vitest run --configLoader runner` and capture the runtime versions and `pnpm --filter signaling why workerd`.

The lockfile contains native Windows x64 workerd packages (a separate older workerd used by the Vitest pool, and the one used by Wrangler). A failing `SELF.fetch` WebSocket handshake on a supported Node version must be investigated, not skipped or counted as passing. If native Windows workerd cannot run the test harness, use a **separate checkout inside WSL2 Linux** with the same supported Node version and lockfile, not shared Windows `node_modules`. Run the full suite there as an explicit Linux fallback; this does not certify native Windows. Do not deploy or use live TURN credentials for these tests.

## Signaling admission bounds

The three-peer room and ten approval-waiting guests have separate quotas from the eight pre-hello WebSockets. A pending socket must send a valid hello within ten seconds regardless of ping traffic; an overflow upgrade returns HTTP 429. Durable alarms preserve pending deadlines across hibernation. Pre-hello frames are limited to 4 KiB, authenticated signaling frames to 256 KiB UTF-8 bytes, serialized SDP payloads to 64 KiB, and ICE payloads to 8 KiB. Media and chat remain on WebRTC rather than this signaling path. Oversized frames are closed with code 1009; oversized relay payloads are rejected without forwarding them. These per-room limits bound idle upgrades and individual message amplification, not all forms of distributed request flooding; provider-level quotas/monitoring remain separate.
