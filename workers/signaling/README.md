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
