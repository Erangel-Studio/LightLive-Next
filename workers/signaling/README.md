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
