import { DurableObject } from "cloudflare:workers";
import type { Env } from "./index";
import {
  ENTRY_APPROVAL_TTL_MS,
  type InviteRecord,
  MAX_ACTIVE_INVITES_PER_ROOM,
  MAX_WAITING_GUESTS_PER_ROOM,
  type WaitingGuestAttachment,
  type WaitingGuestRecord,
  consumeInviteUse,
  createInviteRecord,
  listActiveInvites,
  pruneInactiveInvites,
  revokeInviteCode,
  validateInviteCode,
} from "./invite";
import {
  type AvatarSlot,
  CTRL_COOLDOWN_MS,
  type ControlCoordState,
  type EntryRejectReason,
  type EntryRejectedPayload,
  type EntryRequestPayload,
  type EntryResolvedPayload,
  type EntryWaitingPayload,
  type ErrorCode,
  type InviteStatePayload,
  MAX_NICKNAME_CHARS,
  MAX_ROOM_PEERS,
  PROTO_VERSION,
  type PeerAttachment,
  REQUEST_TTL_MS,
  type RoomCoordSnapshot,
  SCOPE_GAMEPAD,
  SCOPE_KM,
  SCOPE_NONE,
  type ShareCoordState,
  type ShareStartPayload,
  type StateSyncPayload,
  type WelcomePayload,
  type WsEnvelope,
  createErrorPayload,
  createIdleShareState,
  createNoneControlState,
  isValidScopeMask,
  normalizeNickname,
  parseWsEnvelope,
  toPeerSummary,
  validateCtrlCancelPayload,
  validateCtrlDecidePayload,
  validateCtrlEpochPayload,
  validateCtrlGrantDirectPayload,
  validateCtrlReqPayload,
  validateCtrlRevokePayload,
  validateEntryDecidePayload,
  validateHelloPayload,
  validateInviteCreatePayload,
  validateInviteListPayload,
  validateInviteRevokePayload,
  validateRoomApprovalConfigPayload,
  validateRtcSignalPayload,
  validateShareSourceChangePayload,
  validateShareStartPayload,
  validateShareStopPayload,
  validateShareSwapCancelPayload,
  validateShareSwapCommitPayload,
  validateShareSwapDecidePayload,
  validateShareSwapReqPayload,
  validateShareTakeoverCoordPayload,
  validateVoiceStatePayload,
} from "./protocol";

const ROOM_STATE_KEY = "room_state";
const BASE64URL_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

interface StoredRoomState {
  stateEpoch: number;
  coordinatorPeerId: string;
  share: ShareCoordState;
  control: ControlCoordState;
  hostBlockedRequesters: Record<string, string[]>;
  ctrlCooldowns: Record<string, Record<string, number>>;
  entryApprovalEnabled: boolean;
  invites: Record<string, InviteRecord>;
  waitingGuests: Record<string, WaitingGuestRecord>;
}

function createInitialRoomState(): StoredRoomState {
  return {
    stateEpoch: 0,
    coordinatorPeerId: "",
    share: createIdleShareState(0),
    control: createNoneControlState(0),
    hostBlockedRequesters: {},
    ctrlCooldowns: {},
    entryApprovalEnabled: false,
    invites: {},
    waitingGuests: {},
  };
}

function randomBase64Url(length: number): string {
  const bytes = new Uint8Array(length);
  crypto.getRandomValues(bytes);
  let out = "";
  for (let i = 0; i < length; i++) {
    out += BASE64URL_ALPHABET[bytes[i]! & 63];
  }
  return out;
}

/** Generates a 128-bit (16-byte) cryptographically random hex resume token. */
function generateResumeToken(): string {
  const bytes = new Uint8Array(16);
  crypto.getRandomValues(bytes);
  let out = "";
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i]!.toString(16).padStart(2, "0");
  }
  return out;
}

/** Constant-time string comparison for resumeToken verification. */
function constantTimeEqual(a: string, b: string): boolean {
  if (a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) {
    diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  }
  return diff === 0;
}

export class RoomCoordinatorDO extends DurableObject<Env> {
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // Edge-level ping/pong auto-response keeps DO hibernated during idle voice calls ($0 cost).
    this.ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  // DO RPC is reachable only from its Worker binding, never from a public HTTP route.
  async isActiveMember(peerId: string, token: string): Promise<boolean> {
    const member = this.findPeerById(peerId);
    return member !== null && member.ws.readyState === WebSocket.OPEN &&
      constantTimeEqual(member.att.resumeToken, token);
  }

  override async fetch(request: Request): Promise<Response> {
    if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
      return new Response(JSON.stringify({ error: "UPGRADE_REQUIRED" }), {
        status: 426,
        headers: { "Content-Type": "application/json" },
      });
    }

    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server);
    server.serializeAttachment(null);

    return new Response(null, {
      status: 101,
      webSocket: client,
    });
  }

  override async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    if (typeof message !== "string") {
      this.sendError(ws, "LL_E_INVALID_STATE", undefined, "Expected JSON text frame");
      return;
    }

    const envelope = parseWsEnvelope(message);
    if (!envelope) {
      this.sendError(ws, "LL_E_INVALID_STATE", undefined, "Malformed signaling envelope");
      return;
    }

    if (envelope.type === "hello") {
      await this.handleHello(ws, envelope);
      return;
    }

    const sender = this.getAttachment(ws);
    if (!sender) {
      if (this.getWaitingAttachment(ws) !== null) {
        this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "WAITING_APPROVAL");
        return;
      }
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Client must send hello first");
      return;
    }

    const state = await this.loadState();

    // Optimistic locking check when client explicitly specifies expected stateEpoch.
    if (envelope.stateEpoch !== undefined && envelope.stateEpoch !== state.stateEpoch) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Stale stateEpoch");
      return;
    }

    const now = Date.now();
    const expiredReasons = this.pruneExpiredPending(state, now);
    const expiredWaiting = this.pruneExpiredWaitingGuests(state, now);
    if (expiredReasons.length > 0) {
      state.stateEpoch += 1;
      await this.saveState(state);
      await this.syncAlarm(state);
      this.broadcastStateSync(state, expiredReasons.join(","));
    } else if (expiredWaiting.length > 0) {
      await this.saveState(state);
      await this.syncAlarm(state);
    }

    if (["invite_create", "invite_revoke", "room_approval_config", "entry_decide", "share_takeover_coord"].includes(envelope.type)
      && sender.peerId !== state.coordinatorPeerId) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Only the room coordinator may perform this operation");
      return;
    }
    switch (envelope.type) {
      case "rtc_signal":
        this.handleRtcSignal(ws, sender, envelope);
        break;
      case "voice_state":
        await this.handleVoiceState(ws, sender, state, envelope);
        break;
      case "share_start":
        await this.handleShareStart(ws, sender, state, envelope);
        break;
      case "share_source_change":
        await this.handleShareSourceChange(ws, sender, state, envelope);
        break;
      case "share_stop":
        await this.handleShareStop(ws, sender, state, envelope);
        break;
      case "share_swap_req":
        await this.handleShareSwapReq(ws, sender, state, envelope, now);
        break;
      case "share_swap_decide":
        await this.handleShareSwapDecide(ws, sender, state, envelope, now);
        break;
      case "share_swap_commit":
        await this.handleShareSwapCommit(ws, sender, state, envelope);
        break;
      case "share_swap_cancel":
        await this.handleShareSwapCancel(ws, sender, state, envelope);
        break;
      case "share_takeover_coord":
        await this.handleShareTakeoverCoord(ws, state, envelope);
        break;
      case "ctrl_req":
        await this.handleCtrlReq(ws, sender, state, envelope, now);
        break;
      case "ctrl_cancel":
        await this.handleCtrlCancel(ws, sender, state, envelope);
        break;
      case "ctrl_decide":
        await this.handleCtrlDecide(ws, sender, state, envelope, now);
        break;
      case "ctrl_grant_direct":
        await this.handleCtrlGrantDirect(ws, sender, state, envelope);
        break;
      case "ctrl_pause":
        await this.handleCtrlPause(ws, sender, state, envelope);
        break;
      case "ctrl_resume":
        await this.handleCtrlResume(ws, sender, state, envelope);
        break;
      case "ctrl_revoke":
        await this.handleCtrlRevoke(ws, sender, state, envelope);
        break;
      case "invite_create":
        await this.handleInviteCreate(ws, sender, state, envelope, now);
        break;
      case "invite_revoke":
        await this.handleInviteRevoke(ws, state, envelope, now);
        break;
      case "invite_list":
        this.handleInviteList(ws, state, envelope, now);
        break;
      case "room_approval_config":
        await this.handleRoomApprovalConfig(ws, state, envelope, now);
        break;
      case "entry_decide":
        await this.handleEntryDecide(ws, sender, state, envelope, now);
        break;
      default:
        this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Unsupported message type");
        break;
    }
  }

  override async webSocketClose(
    ws: WebSocket,
    _code: number,
    _reason: string,
    _wasClean: boolean,
  ): Promise<void> {
    await this.handleSocketGone(ws);
  }

  override async webSocketError(ws: WebSocket, _error: unknown): Promise<void> {
    await this.handleSocketGone(ws);
  }

  override async alarm(): Promise<void> {
    const activePeers = this.getActivePeerEntries();
    if (activePeers.length === 0) {
      this.rejectAllWaitingSockets("room_closed", 4004);
      if (this.ctx.getWebSockets().length === 0 || this.getWaitingGuestEntries().length === 0) {
        await this.ctx.storage.deleteAll();
      }
      return;
    }

    const stored = await this.loadState();
    const earliest = this.getEarliestPendingExpiry(stored);
    if (earliest === null) return;

    // A rescheduled deadline can race an earlier alarm delivery. Never advance
    // the production clock: keep future requests alive and rearm their deadline.
    const now = Date.now();
    if (earliest > now) {
      await this.syncAlarm(stored);
      return;
    }
    const expiredReasons = this.pruneExpiredPending(stored, now);
    const expiredWaiting = this.pruneExpiredWaitingGuests(stored, now);
    if (expiredReasons.length === 0 && expiredWaiting.length === 0) return;

    if (expiredReasons.length > 0) {
      stored.stateEpoch += 1;
    }
    await this.saveState(stored);
    await this.syncAlarm(stored);
    if (expiredReasons.length > 0) {
      this.broadcastStateSync(stored, expiredReasons.join(","));
    }
  }

  // ---------- Peer Join / Resume / Leave ----------

  private async handleHello(ws: WebSocket, envelope: WsEnvelope): Promise<void> {
    if (this.getAttachment(ws) !== null || this.getWaitingAttachment(ws) !== null) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Already authenticated");
      return;
    }

    const payload = validateHelloPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid hello payload");
      return;
    }

    const state = await this.loadState();
    const now = Date.now();
    const expiredReasons = this.pruneExpiredPending(state, now);
    const expiredWaiting = this.pruneExpiredWaitingGuests(state, now);
    if (expiredReasons.length || expiredWaiting.length) {
      if (expiredReasons.length) state.stateEpoch++;
      await this.saveState(state);
      await this.syncAlarm(state);
      if (expiredReasons.length) this.broadcastStateSync(state, expiredReasons.join(","));
    }

    const activeEntries = this.getActivePeerEntries();

    // Check valid resumeToken takeover against an existing live peer slot.
    let resumedEntry: { ws: WebSocket; att: PeerAttachment } | null = null;
    if (payload.resumePeerId && payload.resumeToken) {
      for (const entry of activeEntries) {
        if (
          entry.att.peerId === payload.resumePeerId &&
          constantTimeEqual(entry.att.resumeToken, payload.resumeToken)
        ) {
          resumedEntry = entry;
          break;
        }
      }
    }

    let attachment: PeerAttachment;
    let syncReason: string;
    let usedInviteCode: string | null = null;

    if (resumedEntry) {
      const oldWs = resumedEntry.ws;
      const oldAtt = resumedEntry.att;

      // Clear old attachment BEFORE closing so oldWs's webSocketClose handler ignores it.
      oldWs.serializeAttachment(null);
      try {
        oldWs.close(4001, "Resumed by new connection");
      } catch {
        // Ignore if old socket already dead.
      }

      attachment = {
        peerId: oldAtt.peerId,
        resumeToken: oldAtt.resumeToken,
        avatarSlot: oldAtt.avatarSlot,
        nickname:
          payload.nickname !== undefined
            ? normalizeNickname(payload.nickname, oldAtt.avatarSlot)
            : oldAtt.nickname,
        platform: payload.platform,
        capabilities: payload.capabilities,
        voiceMuted: true,
        joinedAtMs: oldAtt.joinedAtMs,
      };
      ws.serializeAttachment(attachment);

      // Consent and local capture do not survive a connection replacement.
      this.detachSessionRights(state, attachment.peerId);
      await this.syncAlarm(state);
      syncReason = "peer_resumed";
    } else {
      let validatedInvite: InviteRecord | null = null;
      if (payload.inviteCode !== undefined) {
        const validation = validateInviteCode(state.invites, payload.inviteCode, now);
        if (!validation.ok) {
          this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "INVITE_INVALID_OR_EXPIRED");
          try {
            ws.close(4003, "INVITE_INVALID_OR_EXPIRED");
          } catch {
            // Ignore close failure.
          }
          return;
        }
        validatedInvite = validation.invite;
      }

      const requiresApproval =
        activeEntries.length > 0 &&
        (state.entryApprovalEnabled || Boolean(validatedInvite?.requireApproval));

      if (requiresApproval) {
        if (Object.keys(state.waitingGuests).length >= MAX_WAITING_GUESTS_PER_ROOM) {
          this.sendError(ws, "LL_E_ROOM_FULL", envelope.reqId);
          try {
            ws.close(4000, "LL_E_ROOM_FULL");
          } catch {
            // Ignore close failure.
          }
          return;
        }

        const requestId = randomBase64Url(16);
        const expiresAtMs = now + ENTRY_APPROVAL_TTL_MS;
        const trimmed = (payload.nickname ?? "").trim();
        const waitingNickname =
          trimmed.length > 0 ? Array.from(trimmed).slice(0, MAX_NICKNAME_CHARS).join("") : "访客";

        const waitingRecord: WaitingGuestRecord = {
          requestId,
          nickname: waitingNickname,
          ...(payload.nickname !== undefined ? { rawNickname: payload.nickname } : {}),
          platform: payload.platform,
          capabilities: payload.capabilities,
          ...(validatedInvite ? { inviteCode: validatedInvite.code } : {}),
          requestedAtMs: now,
          expiresAtMs,
        };
        const waitingAttachment: WaitingGuestAttachment = {
          kind: "waiting_guest",
          ...waitingRecord,
        };

        ws.serializeAttachment(waitingAttachment);
        state.waitingGuests[requestId] = waitingRecord;
        await this.saveState(state);
        await this.syncAlarm(state);

        // ZERO LEAKAGE: waiting guest receives ONLY entry_waiting (no welcome, state_sync, peers, or rtc_signal).
        this.sendEnvelope(ws, {
          v: PROTO_VERSION,
          type: "entry_waiting",
          ...(envelope.reqId !== undefined ? { reqId: envelope.reqId } : {}),
          payload: {
            requestId,
            expiresAtMs,
          } satisfies EntryWaitingPayload,
        });

        // Notify authenticated room members ONLY.
        this.broadcastEntryRequest(waitingRecord);
        return;
      }

      if (activeEntries.length >= MAX_ROOM_PEERS) {
        this.sendError(ws, "LL_E_ROOM_FULL", envelope.reqId);
        try {
          ws.close(4000, "LL_E_ROOM_FULL");
        } catch {
          // Ignore close failure.
        }
        return;
      }

      if (validatedInvite) {
        const consumed = consumeInviteUse(state.invites, validatedInvite.code, now);
        if (!consumed) {
          this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "INVITE_INVALID_OR_EXPIRED");
          try {
            ws.close(4003, "INVITE_INVALID_OR_EXPIRED");
          } catch {
            // Ignore close failure.
          }
          return;
        }
        usedInviteCode = validatedInvite.code;
      }

      const usedSlots = new Set<AvatarSlot>(activeEntries.map((e) => e.att.avatarSlot));
      const freeSlot: AvatarSlot = !usedSlots.has(0) ? 0 : !usedSlots.has(1) ? 1 : 2;
      const peerId = this.generateUniquePeerId(activeEntries.map((e) => e.att.peerId));
      const resumeToken = generateResumeToken();

      attachment = {
        peerId,
        resumeToken,
        avatarSlot: freeSlot,
        nickname: normalizeNickname(payload.nickname, freeSlot),
        platform: payload.platform,
        capabilities: payload.capabilities,
        voiceMuted: true,
        joinedAtMs: now,
      };
      ws.serializeAttachment(attachment);
      syncReason = "peer_joined";
    }

    this.ensureCoordinator(state);
    state.stateEpoch += 1;
    await this.saveState(state);

    const snapshot = this.buildSnapshot(state);
    const welcomePayload: WelcomePayload = {
      selfPeerId: attachment.peerId,
      resumeToken: attachment.resumeToken,
      snapshot,
    };
    this.sendEnvelope(ws, {
      v: PROTO_VERSION,
      type: "welcome",
      reqId: envelope.reqId,
      payload: welcomePayload,
    });

    // Notify all other authenticated peers with state_sync (keeping new peer IN the snapshot!).
    this.broadcastStateSync(state, syncReason, { excludeRecipient: ws });

    // If an invite was consumed, sync updated active invite list to existing authenticated members.
    if (usedInviteCode !== null) {
      this.broadcastInviteState(state, now, { excludeRecipient: ws });
    }
  }

  private async handleSocketGone(ws: WebSocket): Promise<void> {
    const leaving = this.getAttachment(ws);
    const leavingWaiting = this.getWaitingAttachment(ws);
    // Clear attachment immediately so this socket is excluded even if still in ctx.getWebSockets().
    try {
      ws.serializeAttachment(null);
    } catch {
      // Socket may already be closed.
    }

    if (leavingWaiting) {
      const state = await this.loadState();
      if (state.waitingGuests[leavingWaiting.requestId]) {
        delete state.waitingGuests[leavingWaiting.requestId];
        await this.saveState(state);
        await this.syncAlarm(state);
        this.broadcastEntryResolved({
          requestId: leavingWaiting.requestId,
          decision: "cancelled",
        });
      }
      const remainingSocketsAfterWaiter = this.ctx.getWebSockets().filter((s) => s !== ws);
      if (remainingSocketsAfterWaiter.length === 0) {
        await this.ctx.storage.deleteAll();
      }
      return;
    }

    const remainingSockets = this.ctx.getWebSockets().filter((s) => s !== ws);
    if (remainingSockets.length === 0) {
      await this.ctx.storage.deleteAll();
      return;
    }

    if (!leaving) {
      // Unauthenticated or already-superseded socket.
      return;
    }

    const remainingPeers = this.getActivePeerEntries(ws);
    if (remainingPeers.length === 0) {
      this.rejectAllWaitingSockets("room_closed", 4004, ws);
      await this.ctx.storage.deleteAll();
      return;
    }

    const state = await this.loadState();
    const leavingId = leaving.peerId;

    // Destroy per-session blocks and cooldowns associated with the leaving peer.
    delete state.hostBlockedRequesters[leavingId];
    for (const [hostId, blocked] of Object.entries(state.hostBlockedRequesters)) {
      const filtered = blocked.filter((id) => id !== leavingId);
      if (filtered.length === 0) {
        delete state.hostBlockedRequesters[hostId];
      } else {
        state.hostBlockedRequesters[hostId] = filtered;
      }
    }

    delete state.ctrlCooldowns[leavingId];
    for (const [hostId, map] of Object.entries(state.ctrlCooldowns)) {
      delete map[leavingId];
      if (Object.keys(map).length === 0) {
        delete state.ctrlCooldowns[hostId];
      }
    }

    this.detachSessionRights(state, leavingId);

    // Coordinator auto-failover to earliest remaining peer.
    this.ensureCoordinator(state, ws);
    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "peer_left", {
      excludeRecipient: ws,
      excludeFromSnapshot: ws,
    });
  }

  // ---------- Signaling Command Handlers ----------

  private handleRtcSignal(ws: WebSocket, sender: PeerAttachment, envelope: WsEnvelope): void {
    const payload = validateRtcSignalPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid rtc_signal payload");
      return;
    }
    if (payload.toPeerId === sender.peerId) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Cannot signal self");
      return;
    }

    const target = this.findPeerById(payload.toPeerId);
    if (!target) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Target peer not found");
      return;
    }

    this.sendEnvelope(target.ws, {
      v: PROTO_VERSION,
      type: "rtc_signal",
      payload: {
        toPeerId: payload.toPeerId,
        fromPeerId: sender.peerId,
        mediaEpoch: payload.mediaEpoch,
        kind: payload.kind,
        data: payload.data,
        ...(payload.dtlsProof !== undefined ? { dtlsProof: payload.dtlsProof } : {}),
      },
    });
  }

  private async handleVoiceState(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateVoiceStatePayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid voice_state payload");
      return;
    }

    const updated: PeerAttachment = {
      ...sender,
      voiceMuted: payload.muted,
    };
    ws.serializeAttachment(updated);

    state.stateEpoch += 1;
    await this.saveState(state);
    this.broadcastStateSync(state, "voice_state");
  }

  private async handleShareStart(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateShareStartPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid share_start payload");
      return;
    }
    if (state.share.status !== "idle") {
      this.sendError(ws, "LL_E_SHARE_COORD_LOCKED", envelope.reqId);
      return;
    }

    this.activateShareInPlace(state, sender.peerId, payload);
    state.stateEpoch += 1;
    await this.saveState(state);
    this.broadcastStateSync(state, "share_start");
  }

  private async handleShareSourceChange(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateShareSourceChangePayload(envelope.payload);
    if (!payload) {
      this.sendError(
        ws,
        "LL_E_INVALID_STATE",
        envelope.reqId,
        "Invalid share_source_change payload",
      );
      return;
    }
    if (state.share.status !== "active" || state.share.sharerPeerId !== sender.peerId) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Only active sharer can change source");
      return;
    }

    // Consent and pending requests belonged to the previous capture source.
    this.clearShareControl(state);
    state.share.pendingSwap = null;
    state.share.shareEpoch++;
    state.share.sourceKind = payload.sourceKind;
    state.share.sourceDisplayId = payload.sourceDisplayId ?? null;
    state.share.displayWidth = payload.displayWidth;
    state.share.displayHeight = payload.displayHeight;
    state.share.hasAudio = payload.hasAudio;

    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "share_source_change");
  }

  private async handleShareStop(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateShareStopPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid share_stop payload");
      return;
    }
    if (
      state.share.status !== "active" ||
      state.share.sharerPeerId !== sender.peerId ||
      payload.shareEpoch !== state.share.shareEpoch
    ) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid share_stop target or epoch");
      return;
    }

    if (state.control.status === "active" || state.control.status === "paused") {
      this.revokeControlInPlace(state);
    }
    if (state.control.pendingRequest?.targetPeerId === sender.peerId) {
      state.control.pendingRequest = null;
      if (state.control.status === "pending") {
        state.control.status = "none";
      }
    }

    state.share = createIdleShareState(state.share.shareEpoch);
    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "share_stop");
  }

  private async handleShareSwapReq(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
    now: number,
  ): Promise<void> {
    const payload = validateShareSwapReqPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid share_swap_req payload");
      return;
    }
    if (
      state.share.status !== "active" ||
      state.share.sharerPeerId === sender.peerId ||
      payload.targetShareEpoch !== state.share.shareEpoch ||
      state.share.pendingSwap !== null
    ) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Cannot start share swap in current state");
      return;
    }

    state.share.pendingSwap = {
      swapId: randomBase64Url(16),
      requesterPeerId: sender.peerId,
      expiresAtMs: now + REQUEST_TTL_MS,
      approved: false,
    };

    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "share_swap_req");
  }

  private async handleShareSwapDecide(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
    now: number,
  ): Promise<void> {
    const payload = validateShareSwapDecidePayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid share_swap_decide payload");
      return;
    }
    const pending = state.share.pendingSwap;
    if (
      state.share.status !== "active" ||
      state.share.sharerPeerId !== sender.peerId ||
      !pending ||
      pending.swapId !== payload.swapId ||
      pending.approved
    ) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "No matching pending swap");
      return;
    }

    let reason: string;
    if (payload.decision === "approve") {
      // Keep original share completely intact while requester selects a source.
      pending.approved = true;
      pending.expiresAtMs = now + REQUEST_TTL_MS;
      reason = "share_swap_approved";
    } else {
      state.share.pendingSwap = null;
      reason = "share_swap_rejected";
    }

    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, reason);
  }

  private async handleShareSwapCommit(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateShareSwapCommitPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid share_swap_commit payload");
      return;
    }
    const pending = state.share.pendingSwap;
    if (
      state.share.status !== "active" ||
      !pending ||
      pending.swapId !== payload.swapId ||
      pending.requesterPeerId !== sender.peerId ||
      !pending.approved
    ) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Swap not approved for commit");
      return;
    }

    this.clearShareControl(state);
    this.activateShareInPlace(state, sender.peerId, payload);
    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "share_swap_commit");
  }

  private async handleShareSwapCancel(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateShareSwapCancelPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid share_swap_cancel payload");
      return;
    }
    const pending = state.share.pendingSwap;
    if (!pending || pending.swapId !== payload.swapId || pending.requesterPeerId !== sender.peerId) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "No matching pending swap to cancel");
      return;
    }

    // Zero interruption to original sharer & active stream.
    state.share.pendingSwap = null;
    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "share_swap_cancel");
  }

  private async handleShareTakeoverCoord(
    ws: WebSocket,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateShareTakeoverCoordPayload(envelope.payload);
    if (!payload) {
      this.sendError(
        ws,
        "LL_E_INVALID_STATE",
        envelope.reqId,
        "Invalid share_takeover_coord payload",
      );
      return;
    }
    if (state.share.status !== "active") {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Share is already idle");
      return;
    }

    if (state.share.sharerPeerId && this.findPeerById(state.share.sharerPeerId)?.ws.readyState === WebSocket.OPEN) {
      this.sendError(ws, "LL_E_SHARE_COORD_LOCKED", envelope.reqId, "Active sharer is still connected");
      return;
    }
    this.clearShareControl(state);
    state.share = createIdleShareState(state.share.shareEpoch);
    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "share_takeover_coord");
  }

  private async handleCtrlReq(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
    now: number,
  ): Promise<void> {
    const payload = validateCtrlReqPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid ctrl_req payload");
      return;
    }

    if (payload.targetPeerId === sender.peerId) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Cannot request control of self");
      return;
    }

    const target = this.findPeerById(payload.targetPeerId);
    if (!target) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Target peer not in room");
      return;
    }

    // 3-person conflict check: while someone is sharing, control requests may only target the sharer.
    if (state.share.status === "active" && state.share.sharerPeerId !== payload.targetPeerId) {
      this.sendError(ws, "LL_E_CTRL_CONFLICT_SHARER", envelope.reqId);
      return;
    }

    // Host per-session block check.
    const blocked = state.hostBlockedRequesters[payload.targetPeerId];
    if (blocked && blocked.includes(sender.peerId)) {
      this.sendError(ws, "LL_E_CTRL_BLOCKED_BY_HOST", envelope.reqId);
      return;
    }

    // 60s rejection cooldown check.
    const cooldownUntil = state.ctrlCooldowns[payload.targetPeerId]?.[sender.peerId] ?? 0;
    if (cooldownUntil > now) {
      this.sendError(ws, "LL_E_CTRL_COOLDOWN", envelope.reqId);
      return;
    }

    if (state.control.pendingRequest !== null) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Another control request is pending");
      return;
    }

    state.control.pendingRequest = {
      requestId: randomBase64Url(16),
      requesterPeerId: sender.peerId,
      targetPeerId: payload.targetPeerId,
      requestedScope: payload.requestedScope,
      expiresAtMs: now + REQUEST_TTL_MS,
    };
    if (state.control.status === "none") {
      state.control.status = "pending";
    }

    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "ctrl_req");
  }

  private async handleCtrlCancel(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateCtrlCancelPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid ctrl_cancel payload");
      return;
    }
    const pending = state.control.pendingRequest;
    if (
      !pending ||
      pending.requestId !== payload.requestId ||
      pending.requesterPeerId !== sender.peerId
    ) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "No matching pending control request");
      return;
    }

    state.control.pendingRequest = null;
    if (state.control.status === "pending") {
      state.control.status = "none";
    }

    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "ctrl_cancel");
  }

  private async handleCtrlDecide(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
    now: number,
  ): Promise<void> {
    const payload = validateCtrlDecidePayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid ctrl_decide payload");
      return;
    }

    const pending = state.control.pendingRequest;
    if (
      !pending ||
      pending.requestId !== payload.requestId ||
      pending.targetPeerId !== sender.peerId
    ) {
      this.sendError(ws, "LL_E_CTRL_REQUEST_TIMEOUT", envelope.reqId, "No matching pending request");
      return;
    }

    // Hard server-side invariant: NEVER allow privilege escalation beyond requestedScope.
    if (!isValidScopeMask(payload.grantedScope) || (payload.grantedScope & ~pending.requestedScope) !== 0) {
      this.sendError(ws, "LL_E_CTRL_PRIVILEGE_ESCALATION", envelope.reqId);
      return;
    }

    if (payload.decision === "reject") {
      if (payload.blockFuture) {
        this.addBlockedRequester(state, sender.peerId, pending.requesterPeerId);
      }
      if (!state.ctrlCooldowns[sender.peerId]) {
        state.ctrlCooldowns[sender.peerId] = {};
      }
      state.ctrlCooldowns[sender.peerId]![pending.requesterPeerId] = now + CTRL_COOLDOWN_MS;

      state.control.pendingRequest = null;
      if (state.control.status === "pending") {
        state.control.status = "none";
      }

      state.stateEpoch += 1;
      await this.saveState(state);
      await this.syncAlarm(state);
      this.broadcastStateSync(state, "ctrl_rejected");
      return;
    }

    if (payload.decision === "downgrade_share_only") {
      if (state.share.status === "idle") {
        if (!payload.sharePayload) {
          this.sendError(
            ws,
            "LL_E_INVALID_STATE",
            envelope.reqId,
            "L1->L2 downgrade requires sharePayload",
          );
          return;
        }
        this.activateShareInPlace(state, sender.peerId, payload.sharePayload);
      } else if (state.share.sharerPeerId !== sender.peerId) {
        this.sendError(ws, "LL_E_CTRL_CONFLICT_SHARER", envelope.reqId);
        return;
      }

      if (payload.blockFuture) {
        this.addBlockedRequester(state, sender.peerId, pending.requesterPeerId);
      }

      state.control.pendingRequest = null;
      if (state.control.status === "pending") {
        state.control.status = "none";
      }

      state.stateEpoch += 1;
      await this.saveState(state);
      await this.syncAlarm(state);
      this.broadcastStateSync(state, "ctrl_downgraded_share_only");
      return;
    }

    // decision === "approve"
    if (payload.grantedScope === SCOPE_NONE) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Approve requires non-zero scope");
      return;
    }

    if (state.share.status === "idle") {
      // L1 -> L3 direct atomic share activation + control grant.
      if (!payload.sharePayload) {
        this.sendError(
          ws,
          "LL_E_INVALID_STATE",
          envelope.reqId,
          "L1->L3 approve requires sharePayload",
        );
        return;
      }
      if ((payload.grantedScope & SCOPE_KM) !== 0 && payload.sharePayload.sourceKind !== "display") {
        this.sendError(ws, "LL_E_CTRL_WINDOW_ONLY_DENY", envelope.reqId);
        return;
      }
      this.activateShareInPlace(state, sender.peerId, payload.sharePayload);
    } else {
      if (state.share.sharerPeerId !== sender.peerId) {
        this.sendError(ws, "LL_E_CTRL_CONFLICT_SHARER", envelope.reqId);
        return;
      }
      if ((payload.grantedScope & SCOPE_KM) !== 0 && state.share.sourceKind !== "display") {
        this.sendError(ws, "LL_E_CTRL_WINDOW_ONLY_DENY", envelope.reqId);
        return;
      }
    }

    if (payload.blockFuture) {
      this.addBlockedRequester(state, sender.peerId, pending.requesterPeerId);
    }

    this.grantControlInPlace(state, sender.peerId, pending.requesterPeerId, payload.grantedScope);
    state.control.pendingRequest = null;

    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "ctrl_approved");
  }

  private async handleCtrlGrantDirect(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateCtrlGrantDirectPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid ctrl_grant_direct payload");
      return;
    }
    if (state.share.status !== "active" || state.share.sharerPeerId !== sender.peerId) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Only active sharer can direct-grant");
      return;
    }
    if (payload.controllerPeerId === sender.peerId || !this.findPeerById(payload.controllerPeerId)) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid controllerPeerId");
      return;
    }
    if ((payload.grantedScope & SCOPE_KM) !== 0 && state.share.sourceKind !== "display") {
      this.sendError(ws, "LL_E_CTRL_WINDOW_ONLY_DENY", envelope.reqId);
      return;
    }

    if (state.control.pendingRequest?.requesterPeerId === payload.controllerPeerId) {
      state.control.pendingRequest = null;
    }

    this.grantControlInPlace(state, sender.peerId, payload.controllerPeerId, payload.grantedScope);
    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "ctrl_grant_direct");
  }

  private async handleCtrlPause(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateCtrlEpochPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid ctrl_pause payload");
      return;
    }
    if (state.control.status !== "active") {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Control is not active");
      return;
    }
    if (state.control.hostPeerId !== sender.peerId) {
      this.sendError(ws, "LL_E_CTRL_HOST_ONLY", envelope.reqId);
      return;
    }
    if (payload.controlEpoch !== state.control.controlEpoch) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Stale controlEpoch");
      return;
    }

    state.control.status = "paused";
    state.control.controlEpoch += 1;
    state.stateEpoch += 1;
    await this.saveState(state);
    this.broadcastStateSync(state, "ctrl_pause");
  }

  private async handleCtrlResume(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateCtrlEpochPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid ctrl_resume payload");
      return;
    }
    if (state.control.status !== "paused") {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Control is not paused");
      return;
    }
    if (state.control.hostPeerId !== sender.peerId) {
      this.sendError(ws, "LL_E_CTRL_HOST_ONLY", envelope.reqId);
      return;
    }
    if (payload.controlEpoch !== state.control.controlEpoch) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Stale controlEpoch");
      return;
    }

    state.control.status = "active";
    state.control.controlEpoch += 1;
    state.stateEpoch += 1;
    await this.saveState(state);
    this.broadcastStateSync(state, "ctrl_resume");
  }

  private async handleCtrlRevoke(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
  ): Promise<void> {
    const payload = validateCtrlRevokePayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid ctrl_revoke payload");
      return;
    }
    if (state.control.status !== "active" && state.control.status !== "paused") {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "No active control to revoke");
      return;
    }
    const isHost = state.control.hostPeerId === sender.peerId;
    const isController =
      state.control.controllerPeerId === sender.peerId ||
      state.control.gamepadSlots.some((s) => s.peerId === sender.peerId);
    if (!isHost && !isController) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Not a participant in control session");
      return;
    }
    if (payload.controlEpoch !== state.control.controlEpoch) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Stale controlEpoch");
      return;
    }
    if (payload.nextLevel === "L1" && !isHost) {
      this.sendError(ws, "LL_E_CTRL_HOST_ONLY", envelope.reqId);
      return;
    }

    if (payload.nextLevel === "L1") {
      this.clearShareControl(state);
      state.share = createIdleShareState(state.share.shareEpoch);
    } else {
      this.revokeControlInPlace(state);
    }

    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);
    this.broadcastStateSync(state, "ctrl_revoke");
  }

  // ---------- V3 Invite & Entry Approval Handlers ----------

  private async handleInviteCreate(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
    now: number,
  ): Promise<void> {
    const payload = validateInviteCreatePayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid invite_create payload");
      return;
    }

    pruneInactiveInvites(state.invites, now);
    const active = listActiveInvites(state.invites, now);
    if (active.length >= MAX_ACTIVE_INVITES_PER_ROOM) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "INVITE_LIMIT_REACHED");
      return;
    }

    const existingCodes = new Set(Object.keys(state.invites));
    const created = createInviteRecord({
      createdByPeerId: sender.peerId,
      nowMs: now,
      ttlSec: payload.ttlSec,
      maxUses: payload.maxUses,
      requireApproval: payload.requireApproval,
      existingCodes,
    });
    state.invites[created.code] = created;
    await this.saveState(state);

    const activeAfter = listActiveInvites(state.invites, now);
    this.sendEnvelope(ws, {
      v: PROTO_VERSION,
      type: "invite_state",
      ...(envelope.reqId !== undefined ? { reqId: envelope.reqId } : {}),
      payload: {
        entryApprovalEnabled: state.entryApprovalEnabled,
        invites: activeAfter,
        createdInvite: created,
      } satisfies InviteStatePayload,
    });
    this.broadcastInviteState(state, now, { excludeRecipient: ws });
  }

  private async handleInviteRevoke(
    ws: WebSocket,
    state: StoredRoomState,
    envelope: WsEnvelope,
    now: number,
  ): Promise<void> {
    const payload = validateInviteRevokePayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid invite_revoke payload");
      return;
    }

    const revoked = revokeInviteCode(state.invites, payload.code);
    if (!revoked) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "INVITE_NOT_FOUND");
      return;
    }

    await this.saveState(state);
    this.sendEnvelope(ws, {
      v: PROTO_VERSION,
      type: "invite_state",
      ...(envelope.reqId !== undefined ? { reqId: envelope.reqId } : {}),
      payload: {
        entryApprovalEnabled: state.entryApprovalEnabled,
        invites: listActiveInvites(state.invites, now),
      } satisfies InviteStatePayload,
    });
    this.broadcastInviteState(state, now, { excludeRecipient: ws });
  }

  private handleInviteList(
    ws: WebSocket,
    state: StoredRoomState,
    envelope: WsEnvelope,
    now: number,
  ): void {
    const payload = validateInviteListPayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid invite_list payload");
      return;
    }

    this.sendEnvelope(ws, {
      v: PROTO_VERSION,
      type: "invite_state",
      ...(envelope.reqId !== undefined ? { reqId: envelope.reqId } : {}),
      payload: {
        entryApprovalEnabled: state.entryApprovalEnabled,
        invites: listActiveInvites(state.invites, now),
      } satisfies InviteStatePayload,
    });
  }

  private async handleRoomApprovalConfig(
    ws: WebSocket,
    state: StoredRoomState,
    envelope: WsEnvelope,
    now: number,
  ): Promise<void> {
    const payload = validateRoomApprovalConfigPayload(envelope.payload);
    if (!payload) {
      this.sendError(
        ws,
        "LL_E_INVALID_STATE",
        envelope.reqId,
        "Invalid room_approval_config payload",
      );
      return;
    }

    state.entryApprovalEnabled = payload.enabled;
    await this.saveState(state);

    this.sendEnvelope(ws, {
      v: PROTO_VERSION,
      type: "invite_state",
      ...(envelope.reqId !== undefined ? { reqId: envelope.reqId } : {}),
      payload: {
        entryApprovalEnabled: state.entryApprovalEnabled,
        invites: listActiveInvites(state.invites, now),
      } satisfies InviteStatePayload,
    });
    this.broadcastInviteState(state, now, { excludeRecipient: ws });
  }

  private async handleEntryDecide(
    ws: WebSocket,
    sender: PeerAttachment,
    state: StoredRoomState,
    envelope: WsEnvelope,
    now: number,
  ): Promise<void> {
    const payload = validateEntryDecidePayload(envelope.payload);
    if (!payload) {
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "Invalid entry_decide payload");
      return;
    }

    const waitingRecord = state.waitingGuests[payload.requestId];
    const waitingEntry = this.findWaitingGuestByRequestId(payload.requestId);
    if (!waitingRecord || !waitingEntry) {
      if (waitingRecord) {
        delete state.waitingGuests[payload.requestId];
        await this.saveState(state);
        await this.syncAlarm(state);
      }
      this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "ENTRY_REQUEST_NOT_FOUND");
      return;
    }

    const guestWs = waitingEntry.ws;

    if (payload.decision === "deny") {
      delete state.waitingGuests[payload.requestId];
      this.rejectWaitingSocket(guestWs, payload.requestId, "denied", 4004);
      await this.saveState(state);
      await this.syncAlarm(state);
      this.broadcastEntryResolved({
        requestId: payload.requestId,
        decision: "denied",
        decidedByPeerId: sender.peerId,
      });
      return;
    }

    // decision === "approve"
    const activeEntries = this.getActivePeerEntries();
    if (activeEntries.length >= MAX_ROOM_PEERS) {
      delete state.waitingGuests[payload.requestId];
      this.rejectWaitingSocket(guestWs, payload.requestId, "room_full", 4000);
      await this.saveState(state);
      await this.syncAlarm(state);
      this.sendError(ws, "LL_E_ROOM_FULL", envelope.reqId);
      this.broadcastEntryResolved({
        requestId: payload.requestId,
        decision: "denied",
        decidedByPeerId: sender.peerId,
      });
      return;
    }

    let consumedInvite = false;
    if (waitingRecord.inviteCode) {
      const ok = consumeInviteUse(state.invites, waitingRecord.inviteCode, now);
      if (!ok) {
        delete state.waitingGuests[payload.requestId];
        this.sendError(guestWs, "LL_E_INVALID_STATE", undefined, "INVITE_INVALID_OR_EXPIRED");
        this.rejectWaitingSocket(guestWs, payload.requestId, "invite_invalid", 4003);
        await this.saveState(state);
        await this.syncAlarm(state);
        this.sendError(ws, "LL_E_INVALID_STATE", envelope.reqId, "INVITE_INVALID_OR_EXPIRED");
        this.broadcastEntryResolved({
          requestId: payload.requestId,
          decision: "denied",
          decidedByPeerId: sender.peerId,
        });
        return;
      }
      consumedInvite = true;
    }

    const usedSlots = new Set<AvatarSlot>(activeEntries.map((e) => e.att.avatarSlot));
    const freeSlot: AvatarSlot = !usedSlots.has(0) ? 0 : !usedSlots.has(1) ? 1 : 2;
    const peerId = this.generateUniquePeerId(activeEntries.map((e) => e.att.peerId));
    const resumeToken = generateResumeToken();

    const attachment: PeerAttachment = {
      peerId,
      resumeToken,
      avatarSlot: freeSlot,
      nickname: normalizeNickname(waitingRecord.rawNickname ?? waitingRecord.nickname, freeSlot),
      platform: waitingRecord.platform,
      capabilities: waitingRecord.capabilities,
      voiceMuted: true,
      joinedAtMs: now,
    };

    delete state.waitingGuests[payload.requestId];
    guestWs.serializeAttachment(attachment);

    this.ensureCoordinator(state);
    state.stateEpoch += 1;
    await this.saveState(state);
    await this.syncAlarm(state);

    const snapshot = this.buildSnapshot(state);
    this.sendEnvelope(guestWs, {
      v: PROTO_VERSION,
      type: "welcome",
      payload: {
        selfPeerId: attachment.peerId,
        resumeToken: attachment.resumeToken,
        snapshot,
      } satisfies WelcomePayload,
    });

    this.broadcastStateSync(state, "peer_joined", { excludeRecipient: guestWs });
    this.broadcastEntryResolved(
      {
        requestId: payload.requestId,
        decision: "approved",
        decidedByPeerId: sender.peerId,
      },
      { excludeRecipient: guestWs },
    );
    if (consumedInvite) {
      this.broadcastInviteState(state, now, { excludeRecipient: guestWs });
    }
  }

  // ---------- State Mutation Helpers ----------

  private detachSessionRights(state: StoredRoomState, peerId: string): void {
    // Clear pending swap if requested by leaving peer.
    if (state.share.pendingSwap?.requesterPeerId === peerId) {
      state.share.pendingSwap = null;
    }

    // If leaving peer was sharing, revoke any control first and reset share to idle.
    if (state.share.status === "active" && state.share.sharerPeerId === peerId) {
      if (state.control.status === "active" || state.control.status === "paused") {
        this.revokeControlInPlace(state);
      }
      state.share = createIdleShareState(state.share.shareEpoch);
    }

    // Clear pending control request involving the leaving peer.
    if (
      state.control.pendingRequest &&
      (state.control.pendingRequest.requesterPeerId === peerId ||
        state.control.pendingRequest.targetPeerId === peerId)
    ) {
      state.control.pendingRequest = null;
      if (state.control.status === "pending") {
        state.control.status = "none";
      }
    }

    // Clean up active/paused control involving the leaving peer.
    if (state.control.status === "active" || state.control.status === "paused") {
      if (state.control.hostPeerId === peerId) {
        this.revokeControlInPlace(state);
      } else {
        let changed = false;
        if (state.control.controllerPeerId === peerId) {
          state.control.controllerPeerId = null;
          state.control.grantedScope &= ~SCOPE_KM;
          changed = true;
        }
        const beforeSlots = state.control.gamepadSlots.length;
        state.control.gamepadSlots = state.control.gamepadSlots.filter(
          (s) => s.peerId !== peerId,
        );
        if (state.control.gamepadSlots.length !== beforeSlots) {
          if (state.control.gamepadSlots.length === 0) {
            state.control.grantedScope &= ~SCOPE_GAMEPAD;
          }
          changed = true;
        }
        if (changed) {
          if (
            state.control.controllerPeerId === null &&
            state.control.gamepadSlots.length === 0
          ) {
            this.revokeControlInPlace(state);
          } else {
            state.control.controlEpoch += 1;
          }
        }
      }
    }
  }

  private activateShareInPlace(
    state: StoredRoomState,
    sharerPeerId: string,
    payload: ShareStartPayload,
  ): void {
    state.share = {
      status: "active",
      shareEpoch: state.share.shareEpoch + 1,
      sharerPeerId,
      presetId: payload.presetId,
      sourceKind: payload.sourceKind,
      sourceDisplayId: payload.sourceDisplayId ?? null,
      displayWidth: payload.displayWidth,
      displayHeight: payload.displayHeight,
      hasAudio: payload.hasAudio,
      pendingSwap: null,
    };
  }

  private grantControlInPlace(
    state: StoredRoomState,
    hostPeerId: string,
    controllerPeerId: string,
    grantedScope: number,
  ): void {
    const prevHost = state.control.hostPeerId;
    if (prevHost && prevHost !== hostPeerId) {
      state.control.gamepadSlots = [];
      state.control.controllerPeerId = null;
      state.control.grantedScope = SCOPE_NONE;
    }

    state.control.status = "active";
    state.control.controlEpoch += 1;
    state.control.hostPeerId = hostPeerId;

    if ((grantedScope & SCOPE_KM) !== 0) {
      // Exclusive KM preemption of any previous controller.
      state.control.controllerPeerId = controllerPeerId;
    }
    if ((grantedScope & SCOPE_GAMEPAD) !== 0) {
      const alreadyAssigned = state.control.gamepadSlots.some(
        (s) => s.peerId === controllerPeerId,
      );
      if (!alreadyAssigned) {
        const used = new Set(state.control.gamepadSlots.map((s) => s.slot));
        const freeSlot = ([1, 2, 3, 4] as const).find((slot) => !used.has(slot));
        if (freeSlot !== undefined) {
          state.control.gamepadSlots.push({ slot: freeSlot, peerId: controllerPeerId });
        }
      }
    }

    let combinedScope = SCOPE_NONE;
    if (state.control.controllerPeerId !== null) combinedScope |= SCOPE_KM;
    if (state.control.gamepadSlots.length > 0) combinedScope |= SCOPE_GAMEPAD;
    state.control.grantedScope = combinedScope;
  }

  private clearShareControl(state: StoredRoomState): void {
    if (state.control.status !== "none" || state.control.pendingRequest !== null) {
      state.control = createNoneControlState(state.control.controlEpoch + 1);
    }
  }

  private revokeControlInPlace(state: StoredRoomState): void {
    const nextEpoch = state.control.controlEpoch + 1;
    const pending = state.control.pendingRequest;
    state.control = {
      status: pending ? "pending" : "none",
      controlEpoch: nextEpoch,
      hostPeerId: null,
      controllerPeerId: null,
      grantedScope: SCOPE_NONE,
      gamepadSlots: [],
      pendingRequest: pending,
    };
  }

  private addBlockedRequester(
    state: StoredRoomState,
    hostPeerId: string,
    requesterPeerId: string,
  ): void {
    const list = state.hostBlockedRequesters[hostPeerId] ?? [];
    if (!list.includes(requesterPeerId)) {
      list.push(requesterPeerId);
      state.hostBlockedRequesters[hostPeerId] = list;
    }
  }

  private pruneExpiredPending(state: StoredRoomState, now: number): string[] {
    const reasons: string[] = [];
    if (state.share.pendingSwap && state.share.pendingSwap.expiresAtMs <= now) {
      state.share.pendingSwap = null;
      reasons.push("swap_expired");
    }
    if (state.control.pendingRequest && state.control.pendingRequest.expiresAtMs <= now) {
      state.control.pendingRequest = null;
      if (state.control.status === "pending") {
        state.control.status = "none";
      }
      reasons.push("ctrl_req_expired");
    }
    return reasons;
  }

  private pruneExpiredWaitingGuests(state: StoredRoomState, now: number): string[] {
    const expiredIds: string[] = [];
    for (const [requestId, guest] of Object.entries(state.waitingGuests)) {
      if (guest.expiresAtMs <= now) {
        delete state.waitingGuests[requestId];
        expiredIds.push(requestId);
        const entry = this.findWaitingGuestByRequestId(requestId);
        if (entry) {
          this.rejectWaitingSocket(entry.ws, requestId, "timeout", 4004);
        }
        this.broadcastEntryResolved({
          requestId,
          decision: "expired",
        });
      }
    }
    return expiredIds;
  }

  private getEarliestPendingExpiry(state: StoredRoomState): number | null {
    let earliest: number | null = null;
    const consider = (ts: number | undefined | null) => {
      if (typeof ts !== "number") return;
      if (earliest === null || ts < earliest) earliest = ts;
    };
    consider(state.share.pendingSwap?.expiresAtMs);
    consider(state.control.pendingRequest?.expiresAtMs);
    for (const guest of Object.values(state.waitingGuests)) {
      consider(guest.expiresAtMs);
    }
    return earliest;
  }

  private async syncAlarm(state: StoredRoomState): Promise<void> {
    const earliest = this.getEarliestPendingExpiry(state);
    if (earliest !== null) {
      await this.ctx.storage.setAlarm(earliest);
    } else {
      await this.ctx.storage.deleteAlarm();
    }
  }

  // ---------- Storage & Socket Helpers ----------

  private async loadState(): Promise<StoredRoomState> {
    const stored = await this.ctx.storage.get<StoredRoomState>(ROOM_STATE_KEY);
    if (stored) {
      if (stored.entryApprovalEnabled === undefined) stored.entryApprovalEnabled = false;
      if (!stored.invites) stored.invites = {};
      if (!stored.waitingGuests) stored.waitingGuests = {};
      return stored;
    }
    return createInitialRoomState();
  }

  private async saveState(state: StoredRoomState): Promise<void> {
    await this.ctx.storage.put(ROOM_STATE_KEY, state);
  }

  private getAttachment(ws: WebSocket): PeerAttachment | null {
    const raw = ws.deserializeAttachment() as (PeerAttachment & { kind?: unknown }) | null | undefined;
    if (!raw || typeof raw !== "object" || raw.kind === "waiting_guest" || typeof raw.peerId !== "string") {
      return null;
    }
    return raw;
  }

  private getWaitingAttachment(ws: WebSocket): WaitingGuestAttachment | null {
    const raw = ws.deserializeAttachment() as WaitingGuestAttachment | null | undefined;
    if (!raw || typeof raw !== "object" || raw.kind !== "waiting_guest" || typeof raw.requestId !== "string") {
      return null;
    }
    return raw;
  }

  private getWaitingGuestEntries(
    excludeWs?: WebSocket,
  ): Array<{ ws: WebSocket; att: WaitingGuestAttachment }> {
    const entries: Array<{ ws: WebSocket; att: WaitingGuestAttachment }> = [];
    for (const socket of this.ctx.getWebSockets()) {
      if (excludeWs && socket === excludeWs) continue;
      const att = this.getWaitingAttachment(socket);
      if (att) {
        entries.push({ ws: socket, att });
      }
    }
    return entries;
  }

  private findWaitingGuestByRequestId(
    requestId: string,
  ): { ws: WebSocket; att: WaitingGuestAttachment } | null {
    for (const entry of this.getWaitingGuestEntries()) {
      if (entry.att.requestId === requestId) return entry;
    }
    return null;
  }

  private rejectWaitingSocket(
    ws: WebSocket,
    requestId: string,
    reason: EntryRejectReason,
    closeCode: number,
  ): void {
    try {
      ws.serializeAttachment(null);
    } catch {
      // Ignore closed socket.
    }
    this.sendEnvelope(ws, {
      v: PROTO_VERSION,
      type: "entry_rejected",
      payload: { requestId, reason } satisfies EntryRejectedPayload,
    });
    try {
      ws.close(closeCode, reason);
    } catch {
      // Ignore already closed socket.
    }
  }

  private rejectAllWaitingSockets(
    reason: EntryRejectReason,
    closeCode: number,
    excludeWs?: WebSocket,
  ): void {
    for (const entry of this.getWaitingGuestEntries(excludeWs)) {
      this.rejectWaitingSocket(entry.ws, entry.att.requestId, reason, closeCode);
    }
  }

  private broadcastInviteState(
    state: StoredRoomState,
    now: number,
    opts?: { excludeRecipient?: WebSocket },
  ): void {
    const payload: InviteStatePayload = {
      entryApprovalEnabled: state.entryApprovalEnabled,
      invites: listActiveInvites(state.invites, now),
    };
    const serialized = JSON.stringify({
      v: PROTO_VERSION,
      type: "invite_state",
      payload,
    } satisfies WsEnvelope<InviteStatePayload>);

    // ONLY authenticated peers receive invite_state (NEVER waiting guests).
    for (const entry of this.getActivePeerEntries()) {
      if (opts?.excludeRecipient && entry.ws === opts.excludeRecipient) continue;
      try {
        entry.ws.send(serialized);
      } catch {
        // Ignore broken sockets.
      }
    }
  }

  private broadcastEntryRequest(guest: WaitingGuestRecord): void {
    const payload: EntryRequestPayload = {
      requestId: guest.requestId,
      nickname: guest.nickname,
      platform: guest.platform,
      expiresAtMs: guest.expiresAtMs,
    };
    const serialized = JSON.stringify({
      v: PROTO_VERSION,
      type: "entry_request",
      payload,
    } satisfies WsEnvelope<EntryRequestPayload>);

    // ONLY authenticated peers receive entry_request (NEVER waiting guests).
    for (const entry of this.getActivePeerEntries()) {
      try {
        entry.ws.send(serialized);
      } catch {
        // Ignore broken sockets.
      }
    }
  }

  private broadcastEntryResolved(
    payload: EntryResolvedPayload,
    opts?: { excludeRecipient?: WebSocket },
  ): void {
    const serialized = JSON.stringify({
      v: PROTO_VERSION,
      type: "entry_resolved",
      payload,
    } satisfies WsEnvelope<EntryResolvedPayload>);

    for (const entry of this.getActivePeerEntries()) {
      if (opts?.excludeRecipient && entry.ws === opts.excludeRecipient) continue;
      try {
        entry.ws.send(serialized);
      } catch {
        // Ignore broken sockets.
      }
    }
  }

  private getActivePeerEntries(excludeWs?: WebSocket): Array<{ ws: WebSocket; att: PeerAttachment }> {
    const entries: Array<{ ws: WebSocket; att: PeerAttachment }> = [];
    for (const socket of this.ctx.getWebSockets()) {
      if (excludeWs && socket === excludeWs) continue;
      const att = this.getAttachment(socket);
      if (att) {
        entries.push({ ws: socket, att });
      }
    }
    entries.sort((a, b) => {
      if (a.att.joinedAtMs !== b.att.joinedAtMs) {
        return a.att.joinedAtMs - b.att.joinedAtMs;
      }
      return a.att.peerId.localeCompare(b.att.peerId);
    });
    return entries;
  }

  private findPeerById(peerId: string): { ws: WebSocket; att: PeerAttachment } | null {
    for (const entry of this.getActivePeerEntries()) {
      if (entry.att.peerId === peerId) return entry;
    }
    return null;
  }

  private generateUniquePeerId(existingIds: string[]): string {
    const existing = new Set(existingIds);
    for (let i = 0; i < 16; i++) {
      const candidate = randomBase64Url(12);
      if (!existing.has(candidate)) return candidate;
    }
    return randomBase64Url(16);
  }

  private ensureCoordinator(state: StoredRoomState, excludeWs?: WebSocket): void {
    const entries = this.getActivePeerEntries(excludeWs);
    if (entries.length === 0) {
      state.coordinatorPeerId = "";
      return;
    }
    const stillPresent = entries.some((e) => e.att.peerId === state.coordinatorPeerId);
    if (!stillPresent) {
      state.coordinatorPeerId = entries[0]!.att.peerId;
    }
  }

  private buildSnapshot(state: StoredRoomState, excludeWs?: WebSocket): RoomCoordSnapshot {
    const entries = this.getActivePeerEntries(excludeWs);
    return {
      protoVersion: PROTO_VERSION,
      stateEpoch: state.stateEpoch,
      coordinatorPeerId: state.coordinatorPeerId,
      peers: entries.map((e) => toPeerSummary(e.att)),
      share: state.share,
      control: state.control,
    };
  }

  private broadcastStateSync(
    state: StoredRoomState,
    reason: string,
    opts?: { excludeRecipient?: WebSocket; excludeFromSnapshot?: WebSocket },
  ): void {
    const snapshot = this.buildSnapshot(state, opts?.excludeFromSnapshot);
    const payload: StateSyncPayload = { snapshot, reason };
    const serialized = JSON.stringify({
      v: PROTO_VERSION,
      type: "state_sync",
      payload,
    } satisfies WsEnvelope<StateSyncPayload>);

    for (const entry of this.getActivePeerEntries(opts?.excludeFromSnapshot)) {
      if (opts?.excludeRecipient && entry.ws === opts.excludeRecipient) continue;
      try {
        entry.ws.send(serialized);
      } catch {
        // Ignore broken sockets; webSocketClose/Error will clean them up.
      }
    }
  }

  private sendEnvelope(ws: WebSocket, envelope: WsEnvelope): void {
    try {
      ws.send(JSON.stringify(envelope));
    } catch {
      // Ignore send on closed socket.
    }
  }

  private sendError(ws: WebSocket, code: ErrorCode, reqId?: string, detail?: string): void {
    const envelope: WsEnvelope = {
      v: PROTO_VERSION,
      type: "error",
      ...(reqId !== undefined ? { reqId } : {}),
      payload: createErrorPayload(code, detail),
    };
    this.sendEnvelope(ws, envelope);
  }
}
