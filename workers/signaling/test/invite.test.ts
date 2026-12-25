import { env, runDurableObjectAlarm, runInDurableObject, SELF } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import {
  INVITE_ALPHABET,
  type InviteRecord,
  generateInviteCode,
  normalizeInviteCode,
} from "../src/invite";
import {
  type EntryRejectedPayload,
  type EntryRequestPayload,
  type EntryResolvedPayload,
  type EntryWaitingPayload,
  type ErrorPayload,
  type InviteStatePayload,
  type PeerCapabilities,
  type RoomCoordSnapshot,
  type ShareStartPayload,
  type StateSyncPayload,
  type WelcomePayload,
  type WsEnvelope,
} from "../src/protocol";

const DEFAULT_CAPS: PeerCapabilities = {
  canShareAudio: true,
  canBeControlledKm: true,
  canBeControlledGamepad: false,
  canDecodeHevc: true,
  appVersion: "3.0.0",
};

const DISPLAY_SHARE: ShareStartPayload = {
  presetId: "office_1080p30",
  sourceKind: "display",
  sourceDisplayId: "DISPLAY-1",
  displayWidth: 1920,
  displayHeight: 1080,
  hasAudio: true,
};

let roomCounter = 0;

function makeRoomId(tag: string): string {
  roomCounter += 1;
  const raw = `inv_${tag}_${roomCounter}_${"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-"}`;
  return raw.replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 43).padEnd(43, "z");
}

class TestClient {
  readonly ws: WebSocket;
  readonly received: WsEnvelope[] = [];
  private readonly queue: string[] = [];
  private readonly waiters: Array<(msg: string) => void> = [];
  closed = false;
  closeCode: number | null = null;
  private closeResolvers: Array<(code: number) => void> = [];

  constructor(ws: WebSocket) {
    this.ws = ws;
    ws.accept();
    ws.addEventListener("message", (event) => {
      const data = typeof event.data === "string" ? event.data : "";
      try {
        this.received.push(JSON.parse(data) as WsEnvelope);
      } catch {
        // non-JSON (e.g. pong)
      }
      const waiter = this.waiters.shift();
      if (waiter) {
        waiter(data);
      } else {
        this.queue.push(data);
      }
    });
    ws.addEventListener("close", (event) => {
      this.closed = true;
      this.closeCode = event.code;
      for (const resolve of this.closeResolvers) {
        resolve(event.code);
      }
      this.closeResolvers = [];
    });
  }

  send(type: string, payload: unknown, opts?: { reqId?: string; stateEpoch?: number }): void {
    const envMsg: Record<string, unknown> = { v: 1, type, payload };
    if (opts?.reqId !== undefined) envMsg.reqId = opts.reqId;
    if (opts?.stateEpoch !== undefined) envMsg.stateEpoch = opts.stateEpoch;
    this.ws.send(JSON.stringify(envMsg));
  }

  nextRaw(timeoutMs = 3000): Promise<string> {
    const queued = this.queue.shift();
    if (queued !== undefined) return Promise.resolve(queued);
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        const idx = this.waiters.indexOf(onMsg);
        if (idx >= 0) this.waiters.splice(idx, 1);
        reject(new Error(`Timed out waiting for WS message (${timeoutMs}ms)`));
      }, timeoutMs);
      const onMsg = (msg: string) => {
        clearTimeout(timer);
        resolve(msg);
      };
      this.waiters.push(onMsg);
    });
  }

  async nextJson<T = unknown>(timeoutMs = 3000): Promise<WsEnvelope<T>> {
    const raw = await this.nextRaw(timeoutMs);
    return JSON.parse(raw) as WsEnvelope<T>;
  }

  async nextOfType<T = unknown>(expectedType: string, timeoutMs = 3000): Promise<WsEnvelope<T>> {
    const deadline = Date.now() + timeoutMs;
    while (true) {
      const remaining = Math.max(50, deadline - Date.now());
      const msg = await this.nextJson<T>(remaining);
      if (msg.type === expectedType) return msg;
    }
  }

  /** Drains any already-queued messages without waiting. */
  drainQueued(): WsEnvelope[] {
    const out: WsEnvelope[] = [];
    while (this.queue.length > 0) {
      const raw = this.queue.shift()!;
      out.push(JSON.parse(raw) as WsEnvelope);
    }
    return out;
  }

  waitForClose(timeoutMs = 3000): Promise<number> {
    if (this.closed && this.closeCode !== null) return Promise.resolve(this.closeCode);
    return new Promise((resolve, reject) => {
      const timer = setTimeout(
        () => reject(new Error(`Timed out waiting for WS close (${timeoutMs}ms)`)),
        timeoutMs,
      );
      this.closeResolvers.push((code) => {
        clearTimeout(timer);
        resolve(code);
      });
    });
  }

  close(): void {
    try {
      this.ws.close(1000, "test done");
    } catch {
      // already closed
    }
  }
}

async function connectClient(roomId: string): Promise<TestClient> {
  const res = await SELF.fetch(`https://signaling.test/v1/rooms/${roomId}/ws`, {
    headers: { Upgrade: "websocket" },
  });
  expect(res.status).toBe(101);
  expect(res.webSocket).toBeTruthy();
  return new TestClient(res.webSocket!);
}

async function joinPeer(
  roomId: string,
  opts: {
    nickname?: string;
    platform?: "windows" | "macos";
    inviteCode?: string;
  } = {},
): Promise<{
  client: TestClient;
  peerId: string;
  resumeToken: string;
  snapshot: RoomCoordSnapshot;
}> {
  const client = await connectClient(roomId);
  client.send("hello", {
    nickname: opts.nickname,
    platform: opts.platform ?? "macos",
    capabilities: DEFAULT_CAPS,
    ...(opts.inviteCode !== undefined ? { inviteCode: opts.inviteCode } : {}),
  });
  const welcome = await client.nextJson<WelcomePayload>();
  expect(welcome.type).toBe("welcome");
  return {
    client,
    peerId: welcome.payload.selfPeerId,
    resumeToken: welcome.payload.resumeToken,
    snapshot: welcome.payload.snapshot,
  };
}

describe("V3 Invite Code Helpers", () => {
  it("generates unambiguous 12-char XXXX-XXXX-XXXX codes excluding 0/O/1/I and normalizes variants", () => {
    expect(INVITE_ALPHABET.length).toBe(32);
    expect(INVITE_ALPHABET).not.toMatch(/[0O1I]/);

    const seen = new Set<string>();
    for (let i = 0; i < 40; i++) {
      const code = generateInviteCode(seen);
      expect(code).toMatch(/^[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}$/);
      expect(code).not.toMatch(/[0O1I]/);
      seen.add(code);
    }
    expect(seen.size).toBe(40);

    const sample = Array.from(seen)[0]!;
    const strippedLower = sample.replace(/-/g, "").toLowerCase();
    expect(normalizeInviteCode(`  ${strippedLower}  `)).toBe(sample);
    expect(normalizeInviteCode("0000-1111-OOOO")).toBeNull();
    expect(normalizeInviteCode("SHORT")).toBeNull();
  });
});

describe("V3 One-Time / TTL Revocable Invite Codes (RoomCoordinatorDO)", () => {
  it("creates one-time invite, allows exactly 1 use (case/hyphen-insensitive), and rejects 2nd use with 4003", async () => {
    const roomId = makeRoomId("onetime");
    const host = await joinPeer(roomId, { nickname: "Host" });

    // Create default one-time invite (ttlSec=600, maxUses=1)
    host.client.send("invite_create", { ttlSec: 600, maxUses: 1 }, { reqId: "inv-1" });
    const stateMsg = await host.client.nextOfType<InviteStatePayload>("invite_state");
    expect(stateMsg.reqId).toBe("inv-1");
    expect(stateMsg.payload.entryApprovalEnabled).toBe(false);
    expect(stateMsg.payload.createdInvite).toBeTruthy();
    expect(stateMsg.payload.invites).toHaveLength(1);

    const code = stateMsg.payload.createdInvite!.code;
    expect(code).toMatch(/^[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}$/);
    expect(stateMsg.payload.createdInvite!.maxUses).toBe(1);
    expect(stateMsg.payload.createdInvite!.uses).toBe(0);

    // invite_list returns active invite
    host.client.send("invite_list", {}, { reqId: "list-1" });
    const listMsg = await host.client.nextOfType<InviteStatePayload>("invite_state");
    expect(listMsg.reqId).toBe("list-1");
    expect(listMsg.payload.invites).toHaveLength(1);
    expect(listMsg.payload.invites[0]!.code).toBe(code);

    // 1st guest joins with lowercase unhyphenated code -> succeeds
    const guest1 = await joinPeer(roomId, {
      nickname: "Guest1",
      inviteCode: code.replace(/-/g, "").toLowerCase(),
    });
    expect(guest1.snapshot.peers).toHaveLength(2);
    await host.client.nextOfType<StateSyncPayload>("state_sync");
    const afterUseInviteState = await host.client.nextOfType<InviteStatePayload>("invite_state");
    expect(afterUseInviteState.payload.invites).toHaveLength(0);

    // 2nd guest attempting same one-time invite -> rejected with INVITE_INVALID_OR_EXPIRED + close 4003
    const guest2 = await connectClient(roomId);
    guest2.send(
      "hello",
      {
        nickname: "Guest2",
        platform: "windows",
        capabilities: DEFAULT_CAPS,
        inviteCode: code,
      },
      { reqId: "reuse-1" },
    );
    const errMsg = await guest2.nextJson<ErrorPayload>();
    expect(errMsg.type).toBe("error");
    expect(errMsg.reqId).toBe("reuse-1");
    expect(errMsg.payload.code).toBe("LL_E_INVALID_STATE");
    expect(errMsg.payload.detail).toBe("INVITE_INVALID_OR_EXPIRED");
    expect(await guest2.waitForClose()).toBe(4003);

    host.client.close();
    guest1.client.close();
  });

  it("rejects expired invites and revoked invites with INVITE_INVALID_OR_EXPIRED and WS close 4003", async () => {
    const roomId = makeRoomId("exp_rev");
    const host = await joinPeer(roomId, { nickname: "Host" });

    // Create invite A (will be revoked) and invite B (will be expired)
    host.client.send("invite_create", { ttlSec: 600, maxUses: 2 }, { reqId: "c-a" });
    const resA = await host.client.nextOfType<InviteStatePayload>("invite_state");
    const codeA = resA.payload.createdInvite!.code;

    host.client.send("invite_create", { ttlSec: 60, maxUses: 1 }, { reqId: "c-b" });
    const resB = await host.client.nextOfType<InviteStatePayload>("invite_state");
    const codeB = resB.payload.createdInvite!.code;
    expect(resB.payload.invites).toHaveLength(2);

    // Revoke invite A
    host.client.send("invite_revoke", { code: codeA }, { reqId: "rev-a" });
    const afterRevoke = await host.client.nextOfType<InviteStatePayload>("invite_state");
    expect(afterRevoke.reqId).toBe("rev-a");
    expect(afterRevoke.payload.invites.map((i) => i.code)).toEqual([codeB]);

    // Attempt join with revoked invite A -> rejected 4003
    const revokedGuest = await connectClient(roomId);
    revokedGuest.send("hello", {
      nickname: "Revoked",
      platform: "macos",
      capabilities: DEFAULT_CAPS,
      inviteCode: codeA,
    });
    const revErr = await revokedGuest.nextJson<ErrorPayload>();
    expect(revErr.type).toBe("error");
    expect(revErr.payload.code).toBe("LL_E_INVALID_STATE");
    expect(revErr.payload.detail).toBe("INVITE_INVALID_OR_EXPIRED");
    expect(await revokedGuest.waitForClose()).toBe(4003);

    // Force invite B to be expired in DO storage
    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    await runInDurableObject(stub, async (_instance, state) => {
      const stored = (await state.storage.get("room_state")) as {
        invites: Record<string, InviteRecord>;
      };
      stored.invites[codeB]!.expiresAtMs = Date.now() - 1000;
      await state.storage.put("room_state", stored);
    });

    // Attempt join with expired invite B -> rejected 4003
    const expiredGuest = await connectClient(roomId);
    expiredGuest.send("hello", {
      nickname: "Expired",
      platform: "windows",
      capabilities: DEFAULT_CAPS,
      inviteCode: codeB,
    });
    const expErr = await expiredGuest.nextJson<ErrorPayload>();
    expect(expErr.type).toBe("error");
    expect(expErr.payload.code).toBe("LL_E_INVALID_STATE");
    expect(expErr.payload.detail).toBe("INVITE_INVALID_OR_EXPIRED");
    expect(await expiredGuest.waitForClose()).toBe(4003);

    // Attempt join with unknown invite code -> rejected 4003
    const unknownGuest = await connectClient(roomId);
    unknownGuest.send("hello", {
      nickname: "Unknown",
      platform: "windows",
      capabilities: DEFAULT_CAPS,
      inviteCode: "2345-6789-ABCD",
    });
    const unkErr = await unknownGuest.nextJson<ErrorPayload>();
    expect(unkErr.type).toBe("error");
    expect(unkErr.payload.detail).toBe("INVITE_INVALID_OR_EXPIRED");
    expect(await unknownGuest.waitForClose()).toBe(4003);

    host.client.close();
  });

  it("destroys all invite codes via deleteAll() when the room empties", async () => {
    const roomId = makeRoomId("destroy_all");
    const host = await joinPeer(roomId, { nickname: "Host" });

    host.client.send("invite_create", { ttlSec: 3600, maxUses: 3 }, { reqId: "inv-stay" });
    const created = await host.client.nextOfType<InviteStatePayload>("invite_state");
    const oldCode = created.payload.createdInvite!.code;

    // Last peer leaves -> room empties -> deleteAll() wipes invites
    host.client.close();
    await new Promise((resolve) => setTimeout(resolve, 100));

    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    const storageSize = await runInDurableObject(stub, async (_instance, state) => {
      const entries = await state.storage.list();
      return entries.size;
    });
    expect(storageSize).toBe(0);

    // Trying to join with the destroyed code MUST fail with 4003
    const lateGuest = await connectClient(roomId);
    lateGuest.send("hello", {
      nickname: "LateGuest",
      platform: "macos",
      capabilities: DEFAULT_CAPS,
      inviteCode: oldCode,
    });
    const err = await lateGuest.nextJson<ErrorPayload>();
    expect(err.type).toBe("error");
    expect(err.payload.code).toBe("LL_E_INVALID_STATE");
    expect(err.payload.detail).toBe("INVITE_INVALID_OR_EXPIRED");
    expect(await lateGuest.waitForClose()).toBe(4003);
  });
});

describe("V3 Entry Approval Waiting Lobby & Zero-Leakage Security Invariant", () => {
  it("isolates waiting guest with ZERO state_sync/rtc_signal/invite_state leakage, rejects guest commands, and promotes cleanly on approve", async () => {
    const roomId = makeRoomId("lobby_zero_leak");
    const alice = await joinPeer(roomId, { nickname: "Alice" });
    const bob = await joinPeer(roomId, { nickname: "Bob" });
    await alice.client.nextOfType<StateSyncPayload>("state_sync");

    // Alice enables room entry approval
    alice.client.send("room_approval_config", { enabled: true }, { reqId: "cfg-on" });
    const aliceCfg = await alice.client.nextOfType<InviteStatePayload>("invite_state");
    expect(aliceCfg.reqId).toBe("cfg-on");
    expect(aliceCfg.payload.entryApprovalEnabled).toBe(true);
    const bobCfg = await bob.client.nextOfType<InviteStatePayload>("invite_state");
    expect(bobCfg.payload.entryApprovalEnabled).toBe(true);

    // Charlie connects and sends hello -> enters waiting queue
    const charlie = await connectClient(roomId);
    charlie.send(
      "hello",
      { nickname: "Charlie", platform: "windows", capabilities: DEFAULT_CAPS },
      { reqId: "join-c" },
    );

    const waitingMsg = await charlie.nextJson<EntryWaitingPayload>();
    expect(waitingMsg.type).toBe("entry_waiting");
    expect(waitingMsg.reqId).toBe("join-c");
    expect(waitingMsg.payload.requestId).toBeTruthy();
    expect(waitingMsg.payload.expiresAtMs).toBeGreaterThan(Date.now());
    const requestId = waitingMsg.payload.requestId;

    // Both room members receive entry_request
    const reqForAlice = await alice.client.nextOfType<EntryRequestPayload>("entry_request");
    const reqForBob = await bob.client.nextOfType<EntryRequestPayload>("entry_request");
    expect(reqForAlice.payload.requestId).toBe(requestId);
    expect(reqForAlice.payload.nickname).toBe("Charlie");
    expect(reqForAlice.payload.platform).toBe("windows");
    expect(reqForBob.payload.requestId).toBe(requestId);

    // Active members perform sensitive room activity while Charlie waits:
    // 1. Voice toggle
    alice.client.send("voice_state", { muted: false });
    await alice.client.nextOfType<StateSyncPayload>("state_sync");
    await bob.client.nextOfType<StateSyncPayload>("state_sync");

    // 2. Screen share start
    alice.client.send("share_start", DISPLAY_SHARE);
    await alice.client.nextOfType<StateSyncPayload>("state_sync");
    await bob.client.nextOfType<StateSyncPayload>("state_sync");

    // 3. Point-to-point WebRTC SDP/ICE relay between Alice and Bob
    alice.client.send("rtc_signal", {
      toPeerId: bob.peerId,
      mediaEpoch: 1,
      kind: "offer",
      data: { sdp: "v=0 secret-sdp" },
      dtlsProof: "fixture-proof",
    });
    const bobRtc = await bob.client.nextOfType("rtc_signal");
    expect(bobRtc.type).toBe("rtc_signal");

    // 4. Create invite (invite_state must NEVER leak to waiting guest)
    alice.client.send("invite_create", { ttlSec: 600, maxUses: 1 });
    await alice.client.nextOfType<InviteStatePayload>("invite_state");
    await bob.client.nextOfType<InviteStatePayload>("invite_state");

    // 5. Charlie tries to inject unauthorized commands while waiting -> ALL MUST BE REJECTED
    const forbiddenMessages: Array<[string, unknown, string]> = [
      ["rtc_signal", { toPeerId: alice.peerId, mediaEpoch: 1, kind: "offer", data: {} }, "w-rtc"],
      ["voice_state", { muted: false }, "w-voice"],
      ["share_start", DISPLAY_SHARE, "w-share"],
      ["ctrl_req", { targetPeerId: alice.peerId, requestedScope: 1 }, "w-ctrl"],
      ["invite_list", {}, "w-inv"],
      ["entry_decide", { requestId, decision: "approve" }, "w-self-approve"],
    ];

    for (const [type, payload, reqId] of forbiddenMessages) {
      charlie.send(type, payload, { reqId });
      const err = await charlie.nextJson<ErrorPayload>();
      expect(err.type).toBe("error");
      expect(err.reqId).toBe(reqId);
      expect(err.payload.code).toBe("LL_E_INVALID_STATE");
      expect(err.payload.detail).toBe("WAITING_APPROVAL");
    }

    // CRITICAL SECURITY ASSERTION: Charlie received ZERO welcome / state_sync / rtc_signal / invite_state / entry_request!
    const forbiddenReceivedTypes = charlie.received.filter((m) =>
      ["welcome", "state_sync", "rtc_signal", "invite_state", "entry_request"].includes(m.type),
    );
    expect(forbiddenReceivedTypes).toEqual([]);

    for (const [command, value] of [
      ["invite_create", { ttlSec: 600, maxUses: 1 }],
      ["invite_revoke", { code: "ABCD-EFGH-JKLM" }],
      ["room_approval_config", { enabled: false }],
    ] as const) {
      bob.client.send(command, value, { reqId: command });
      const refused = await bob.client.nextOfType<ErrorPayload>("error");
      expect(refused.reqId).toBe(command);
      expect(refused.payload.detail).toContain("coordinator");
    }
    // Only the coordinator may decide; rejection does not consume the request.
    bob.client.send("entry_decide", { requestId, decision: "approve" }, { reqId: "not-coordinator" });
    expect((await bob.client.nextOfType<ErrorPayload>("error")).reqId).toBe("not-coordinator");
    alice.client.send("entry_decide", { requestId, decision: "approve" });

    const charlieWelcome = await charlie.nextOfType<WelcomePayload>("welcome");
    expect(charlieWelcome.payload.selfPeerId).toBeTruthy();
    expect(charlieWelcome.payload.snapshot.peers).toHaveLength(3);
    expect(charlieWelcome.payload.snapshot.share.status).toBe("active");

    const aliceJoinSync = await alice.client.nextOfType<StateSyncPayload>("state_sync");
    const bobJoinSync = await bob.client.nextOfType<StateSyncPayload>("state_sync");
    expect(aliceJoinSync.payload.reason).toBe("peer_joined");
    expect(aliceJoinSync.payload.snapshot.peers).toHaveLength(3);
    expect(bobJoinSync.payload.snapshot.peers).toHaveLength(3);

    const aliceResolved = await alice.client.nextOfType<EntryResolvedPayload>("entry_resolved");
    expect(aliceResolved.payload.requestId).toBe(requestId);
    expect(aliceResolved.payload.decision).toBe("approved");
    expect(aliceResolved.payload.decidedByPeerId).toBe(alice.peerId);

    // Promoted Charlie can now participate normally
    charlie.send("voice_state", { muted: false });
    const voiceSync = await alice.client.nextOfType<StateSyncPayload>("state_sync");
    expect(
      voiceSync.payload.snapshot.peers.find(
        (p) => p.peerId === charlieWelcome.payload.selfPeerId,
      )?.voiceMuted,
    ).toBe(false);

    alice.client.close();
    bob.client.close();
    charlie.close();
  });

  it("handles deny decision, per-invite requireApproval without consuming invite on deny, and 60s DO alarm timeout", async () => {
    const roomId = makeRoomId("deny_timeout");
    const host = await joinPeer(roomId, { nickname: "Host" });

    // Create a one-time invite with requireApproval=true (while room-level approval is still false!)
    host.client.send(
      "invite_create",
      { ttlSec: 600, maxUses: 1, requireApproval: true },
      { reqId: "inv-appr" },
    );
    const invState = await host.client.nextOfType<InviteStatePayload>("invite_state");
    const code = invState.payload.createdInvite!.code;
    expect(invState.payload.createdInvite!.requireApproval).toBe(true);

    // Guest 1 joins with invite -> enters waiting lobby
    const guest1 = await connectClient(roomId);
    guest1.send("hello", {
      nickname: "Unwanted",
      platform: "macos",
      capabilities: DEFAULT_CAPS,
      inviteCode: code,
    });
    const wait1 = await guest1.nextJson<EntryWaitingPayload>();
    expect(wait1.type).toBe("entry_waiting");
    const req1 = await host.client.nextOfType<EntryRequestPayload>("entry_request");
    expect(req1.payload.requestId).toBe(wait1.payload.requestId);

    // Host denies Guest 1 -> Guest 1 receives entry_rejected(denied) + close 4004
    host.client.send("entry_decide", { requestId: wait1.payload.requestId, decision: "deny" });
    const rejected1 = await guest1.nextJson<EntryRejectedPayload>();
    expect(rejected1.type).toBe("entry_rejected");
    expect(rejected1.payload.requestId).toBe(wait1.payload.requestId);
    expect(rejected1.payload.reason).toBe("denied");
    expect(await guest1.waitForClose()).toBe(4004);
    const resolved1 = await host.client.nextOfType<EntryResolvedPayload>("entry_resolved");
    expect(resolved1.payload.decision).toBe("denied");

    // Because Guest 1 was denied, the one-time invite MUST NOT have been consumed!
    // Guest 2 can still enter waiting lobby with the same code, then time out via 60s DO alarm
    const guest2 = await connectClient(roomId);
    guest2.send("hello", {
      nickname: "Sleeper",
      platform: "windows",
      capabilities: DEFAULT_CAPS,
      inviteCode: code,
    });
    const wait2 = await guest2.nextJson<EntryWaitingPayload>();
    expect(wait2.type).toBe("entry_waiting");
    await host.client.nextOfType<EntryRequestPayload>("entry_request");

    // Trigger DO Alarm (simulates 60s timeout)
    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    await runInDurableObject(stub, async (_room, state) => {
      const room = await state.storage.get<{ waitingGuests: Record<string, { expiresAtMs: number }> }>("room_state");
      room!.waitingGuests[wait2.payload.requestId]!.expiresAtMs = Date.now() - 1;
      await state.storage.put("room_state", room);
    });
    const ranAlarm = await runDurableObjectAlarm(stub);
    expect(ranAlarm).toBe(true);

    const rejected2 = await guest2.nextJson<EntryRejectedPayload>();
    expect(rejected2.type).toBe("entry_rejected");
    expect(rejected2.payload.requestId).toBe(wait2.payload.requestId);
    expect(rejected2.payload.reason).toBe("timeout");
    expect(await guest2.waitForClose()).toBe(4004);
    const resolved2 = await host.client.nextOfType<EntryResolvedPayload>("entry_resolved");
    expect(resolved2.payload.requestId).toBe(wait2.payload.requestId);
    expect(resolved2.payload.decision).toBe("expired");

    // Guest 3 uses the still-unconsumed invite and gets approved -> invite is now consumed
    const guest3 = await connectClient(roomId);
    guest3.send("hello", {
      nickname: "Friend",
      platform: "macos",
      capabilities: DEFAULT_CAPS,
      inviteCode: code,
    });
    const wait3 = await guest3.nextJson<EntryWaitingPayload>();
    await host.client.nextOfType<EntryRequestPayload>("entry_request");

    host.client.send("entry_decide", { requestId: wait3.payload.requestId, decision: "approve" });
    const welcome3 = await guest3.nextOfType<WelcomePayload>("welcome");
    expect(welcome3.payload.snapshot.peers).toHaveLength(2);
    await host.client.nextOfType<StateSyncPayload>("state_sync");
    const invAfterApprove = await host.client.nextOfType<InviteStatePayload>("invite_state");
    expect(invAfterApprove.payload.invites).toHaveLength(0);

    host.client.close();
    guest3.close();
  });

  it("enforces room capacity (<3) on approval and closes waiting guests cleanly if last active member leaves", async () => {
    const roomId = makeRoomId("cap_and_close");
    const p1 = await joinPeer(roomId, { nickname: "P1" });
    const p2 = await joinPeer(roomId, { nickname: "P2" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");

    p1.client.send("room_approval_config", { enabled: true });
    await p1.client.nextOfType<InviteStatePayload>("invite_state");
    await p2.client.nextOfType<InviteStatePayload>("invite_state");

    // Two guests enter waiting lobby concurrently
    const gA = await connectClient(roomId);
    gA.send("hello", { nickname: "GuestA", platform: "macos", capabilities: DEFAULT_CAPS });
    const wA = await gA.nextJson<EntryWaitingPayload>();
    await p1.client.nextOfType<EntryRequestPayload>("entry_request");
    await p2.client.nextOfType<EntryRequestPayload>("entry_request");

    const gB = await connectClient(roomId);
    gB.send("hello", { nickname: "GuestB", platform: "windows", capabilities: DEFAULT_CAPS });
    const wB = await gB.nextJson<EntryWaitingPayload>();
    await p1.client.nextOfType<EntryRequestPayload>("entry_request");
    await p2.client.nextOfType<EntryRequestPayload>("entry_request");

    // Approve GuestA -> succeeds (room now 3/3)
    p1.client.send("entry_decide", { requestId: wA.payload.requestId, decision: "approve" });
    const gAWelcome = await gA.nextOfType<WelcomePayload>("welcome");
    expect(gAWelcome.payload.snapshot.peers).toHaveLength(3);
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");

    // Approve GuestB -> room full -> approver gets LL_E_ROOM_FULL, GuestB gets entry_rejected(room_full) + close 4000
    p1.client.send(
      "entry_decide",
      { requestId: wB.payload.requestId, decision: "approve" },
      { reqId: "appr-full" },
    );
    const fullErr = await p1.client.nextOfType<ErrorPayload>("error");
    expect(fullErr.reqId).toBe("appr-full");
    expect(fullErr.payload.code).toBe("LL_E_ROOM_FULL");

    const rejB = await gB.nextJson<EntryRejectedPayload>();
    expect(rejB.type).toBe("entry_rejected");
    expect(rejB.payload.reason).toBe("room_full");
    expect(await gB.waitForClose()).toBe(4000);

    // Now test room_closed when last active member leaves while a new guest is waiting
    p2.client.close();
    gA.close();
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p1.client.nextOfType<StateSyncPayload>("state_sync");

    const gC = await connectClient(roomId);
    gC.send("hello", { nickname: "GuestC", platform: "macos", capabilities: DEFAULT_CAPS });
    const wC = await gC.nextJson<EntryWaitingPayload>();
    expect(wC.type).toBe("entry_waiting");
    await p1.client.nextOfType<EntryRequestPayload>("entry_request");

    // Last active peer P1 leaves -> GuestC gets room_closed + 4004, DO storage wiped
    p1.client.close();
    const rejC = await gC.nextJson<EntryRejectedPayload>();
    expect(rejC.type).toBe("entry_rejected");
    expect(rejC.payload.reason).toBe("room_closed");
    expect(await gC.waitForClose()).toBe(4004);

    await new Promise((resolve) => setTimeout(resolve, 100));
    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    const keysAfter = await runInDurableObject(stub, async (_instance, state) => {
      const entries = await state.storage.list();
      return entries.size;
    });
    expect(keysAfter).toBe(0);
  });

  it("validates invite_create bounds, supports multi-use invites, and notifies members when a waiting guest cancels early", async () => {
    const roomId = makeRoomId("bounds_multi_cancel");
    const host = await joinPeer(roomId, { nickname: "Host" });

    // Out-of-bounds TTL and maxUses rejected
    host.client.send("invite_create", { ttlSec: 30, maxUses: 1 }, { reqId: "bad-ttl-low" });
    expect((await host.client.nextOfType<ErrorPayload>("error")).reqId).toBe("bad-ttl-low");

    host.client.send("invite_create", { ttlSec: 3601, maxUses: 1 }, { reqId: "bad-ttl-hi" });
    expect((await host.client.nextOfType<ErrorPayload>("error")).reqId).toBe("bad-ttl-hi");

    host.client.send("invite_create", { ttlSec: 600, maxUses: 4 }, { reqId: "bad-uses" });
    expect((await host.client.nextOfType<ErrorPayload>("error")).reqId).toBe("bad-uses");

    // Multi-use invite (maxUses=2) allows 2 guests and exhausts cleanly
    host.client.send("invite_create", { ttlSec: 1800, maxUses: 2 }, { reqId: "multi-2" });
    const created = await host.client.nextOfType<InviteStatePayload>("invite_state");
    const multiCode = created.payload.createdInvite!.code;

    const g1 = await joinPeer(roomId, { nickname: "M1", inviteCode: multiCode });
    await host.client.nextOfType<StateSyncPayload>("state_sync");
    const after1 = await host.client.nextOfType<InviteStatePayload>("invite_state");
    expect(after1.payload.invites).toHaveLength(1);
    expect(after1.payload.invites[0]!.uses).toBe(1);
    expect(after1.payload.invites[0]!.maxUses).toBe(2);

    const g2 = await joinPeer(roomId, { nickname: "M2", inviteCode: multiCode });
    await host.client.nextOfType<StateSyncPayload>("state_sync");
    await g1.client.nextOfType<StateSyncPayload>("state_sync");
    const after2 = await host.client.nextOfType<InviteStatePayload>("invite_state");
    expect(after2.payload.invites).toHaveLength(0);

    // Waiting guest cancels early -> host receives entry_resolved(cancelled)
    g1.client.close();
    g2.client.close();
    await host.client.nextOfType<StateSyncPayload>("state_sync");
    await host.client.nextOfType<StateSyncPayload>("state_sync");

    host.client.send("room_approval_config", { enabled: true });
    await host.client.nextOfType<InviteStatePayload>("invite_state");

    const quitter = await connectClient(roomId);
    quitter.send("hello", { nickname: "Quitter", platform: "windows", capabilities: DEFAULT_CAPS });
    const waitMsg = await quitter.nextJson<EntryWaitingPayload>();
    await host.client.nextOfType<EntryRequestPayload>("entry_request");

    quitter.close();
    const resolved = await host.client.nextOfType<EntryResolvedPayload>("entry_resolved");
    expect(resolved.payload.requestId).toBe(waitMsg.payload.requestId);
    expect(resolved.payload.decision).toBe("cancelled");

    host.client.close();
  });
});
