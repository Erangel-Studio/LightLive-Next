import { env, runDurableObjectAlarm, runInDurableObject, SELF } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import {
  isValidScopeMask,
  validateRtcSignalPayload,
  MAX_HELLO_FRAME_BYTES,
  MAX_SIGNALING_FRAME_BYTES,
  MAX_RTC_SDP_BYTES,
  MAX_RTC_ICE_BYTES,
  parseWsEnvelope,
  type ErrorPayload,
  type PeerCapabilities,
  type RoomCoordSnapshot,
  SCOPE_GAMEPAD,
  SCOPE_KM,
  type ShareStartPayload,
  type StateSyncPayload,
  type WelcomePayload,
  type WsEnvelope,
} from "../protocol";
import { HELLO_DEADLINE_MS, MAX_PENDING_HELLO_SOCKETS } from "../room-do";

const DEFAULT_CAPS: PeerCapabilities = {
  canShareAudio: true,
  canBeControlledKm: true,
  canBeControlledGamepad: false,
  canDecodeHevc: true,
  appVersion: "1.0.0",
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
  const raw = `${tag}_${roomCounter}_${"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-"}`;
  return raw.replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 43).padEnd(43, "a");
}

class TestClient {
  readonly ws: WebSocket;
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

  sendRaw(text: string): void {
    this.ws.send(text);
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

  close(code = 1000): void {
    try {
      this.ws.close(code, "test done");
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
    resumePeerId?: string;
    resumeToken?: string;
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
    resumePeerId: opts.resumePeerId,
    resumeToken: opts.resumeToken,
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

describe("Signaling Worker HTTP routes & rate limiting (W1-A1)", () => {
  it("serves GET /v1/health and rejects wrong methods / unknown paths", async () => {
    const res = await SELF.fetch("https://signaling.test/v1/health");
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({ ok: true, protoVersion: 1 });

    const badMethod = await SELF.fetch("https://signaling.test/v1/health", { method: "POST" });
    expect(badMethod.status).toBe(405);

    const notFound = await SELF.fetch("https://signaling.test/v1/unknown");
    expect(notFound.status).toBe(404);
  });

  it("validates 43-char roomId on /v1/rooms/:roomId/ws and requires WebSocket upgrade", async () => {
    const shortRes = await SELF.fetch("https://signaling.test/v1/rooms/too-short/ws", {
      headers: { Upgrade: "websocket" },
    });
    expect(shortRes.status).toBe(400);

    const validId = makeRoomId("ws_upgrade");
    const noUpgrade = await SELF.fetch(`https://signaling.test/v1/rooms/${validId}/ws`);
    expect(noUpgrade.status).toBe(426);
  });

  it("validates roomId, returns STUN fallback with expiresAtMs, and enforces 10/min per-IP rate limit on /v1/turn-credentials", async () => {
    const badRes = await SELF.fetch("https://signaling.test/v1/turn-credentials", {
      method: "POST",
      headers: { "Content-Type": "application/json", "CF-Connecting-IP": "198.51.100.1" },
      body: JSON.stringify({ roomId: "invalid-short" }),
    });
    expect(badRes.status).toBe(400);

    const roomId = makeRoomId("turn_limit");
    const peer = await joinPeer(roomId);
    const secondRoom = makeRoomId("turn_other");
    const other = await joinPeer(secondRoom);
    const turn = (body: object, bearer?: string, ip = "198.51.100.42") =>
      SELF.fetch("https://signaling.test/v1/turn-credentials", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "CF-Connecting-IP": ip,
          ...(bearer ? { Authorization: `Bearer ${bearer}` } : {}),
        },
        body: JSON.stringify(body),
      });
    const legacy = await turn({ roomId });
    expect(legacy.status).toBe(200);
    expect(await legacy.json()).toMatchObject({
      iceServers: [{ urls: ["stun:stun.cloudflare.com:3478"] }],
      relayAvailable: false, reason: "UPGRADE_FOR_AUTHENTICATED_TURN",
    });
    expect((await turn({ roomId, peerId: peer.peerId })).status).toBe(401);
    expect((await turn({ roomId, peerId: other.peerId }, other.resumeToken)).status).toBe(403);

    const beforeMs = Date.now();
    const results = await Promise.all(Array.from({ length: 10 }, (_, i) =>
      i % 2 === 0
        ? turn({ roomId, peerId: peer.peerId }, peer.resumeToken)
        : turn({ roomId: secondRoom, peerId: other.peerId }, other.resumeToken)));
    for (const response of results) {
      expect(response.status).toBe(200);
      const data = await response.json<{ iceServers: unknown[]; expiresAtMs: number }>();
      expect(data.iceServers).toEqual([{ urls: ["stun:stun.cloudflare.com:3478"] }]);
      expect(data.expiresAtMs).toBeGreaterThanOrEqual(beforeMs + 3_500_000);
    }
    const limited = await turn({ roomId, peerId: peer.peerId }, peer.resumeToken);
    expect(limited.status).toBe(429);
    expect(Number(limited.headers.get("Retry-After"))).toBeGreaterThanOrEqual(1);
    expect((await turn({ roomId, peerId: peer.peerId }, peer.resumeToken, "198.51.100.99")).status).toBe(200);
    const witness = await joinPeer(roomId);
    peer.client.close();
    expect((await witness.client.nextOfType<StateSyncPayload>("state_sync")).payload.reason).toBe("peer_left");
    witness.client.close();
    expect((await turn({ roomId, peerId: peer.peerId }, peer.resumeToken, "198.51.100.99")).status).toBe(403);
    other.client.close();
  });
});

describe("RoomCoordinatorDO Hibernation & Signaling State Machine (W1-A2)", () => {
  it("bounds pre-hello sockets separately from legitimate members and frees a slot on close", async () => {
    const roomId = makeRoomId("pending_cap");
    const idle = await Promise.all(Array.from({ length: MAX_PENDING_HELLO_SOCKETS - 1 }, () => connectClient(roomId)));
    const a = await joinPeer(roomId, { nickname: "A" });
    const b = await joinPeer(roomId, { nickname: "B" });
    await a.client.nextOfType("state_sync");
    const c = await joinPeer(roomId, { nickname: "C" });
    expect(c.snapshot.peers.map(peer => peer.nickname)).toEqual(["A", "B", "C"]);
    idle.push(await connectClient(roomId));
    const overflow = await SELF.fetch(`https://signaling.test/v1/rooms/${roomId}/ws`, { headers: { Upgrade: "websocket" } });
    expect(overflow.status).toBe(429);
    expect(overflow.headers.get("Retry-After")).toBeTruthy();
    expect(await overflow.json()).toEqual({ error: "HELLO_CAPACITY" });
    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    await runInDurableObject(stub, async (_instance, state) => {
      const pending = state.getWebSockets().map(ws=>ws.deserializeAttachment()).filter(att=>att?.kind === "pending_hello");
      expect(pending).toHaveLength(MAX_PENDING_HELLO_SOCKETS);
      expect(pending.every(att=>att.expiresAtMs <= Date.now()+HELLO_DEADLINE_MS)).toBe(true);
    });
    idle[0]!.close();
    // The DO close handler releases only the pending slot, not a member slot.
    await expect.poll(() => runInDurableObject(stub, async (_instance,state) =>
      state.getWebSockets().filter(ws=>ws.deserializeAttachment()?.kind === "pending_hello").length)).toBe(MAX_PENDING_HELLO_SOCKETS-1);
    const extra = await connectClient(roomId);
    extra.send("hello", { platform: "macos", capabilities: DEFAULT_CAPS });
    expect((await extra.nextOfType<ErrorPayload>("error")).payload.code).toBe("LL_E_ROOM_FULL");
    for (const client of idle) client.close();
    a.client.close(); b.client.close(); c.client.close(); extra.close();
  });

  it("expires silent and pinging pending sockets by durable alarm, preserving the next deadline and active members", async () => {
    const roomId = makeRoomId("pending_timeout");
    const a = await joinPeer(roomId);
    const first = await connectClient(roomId);
    const second = await connectClient(roomId);
    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    const deadlines = () => runInDurableObject(stub, async (_instance,state) => state.getWebSockets().map(ws=>ws.deserializeAttachment()).filter(att=>att?.kind === "pending_hello").map(att=>att.expiresAtMs).sort());
    const originalDeadlines = await deadlines();
    first.sendRaw("ping");
    expect(await first.nextRaw()).toBe("pong");
    expect(await deadlines()).toEqual(originalDeadlines);
    let nextDeadline = 0;
    await runInDurableObject(stub, async (_instance, state) => {
      const sockets = state.getWebSockets().filter(ws=>ws.deserializeAttachment()?.kind === "pending_hello");
      expect(sockets).toHaveLength(2);
      const old = sockets[0]!.deserializeAttachment();
      const later = sockets[1]!.deserializeAttachment();
      nextDeadline = Date.now()+HELLO_DEADLINE_MS;
      sockets[0]!.serializeAttachment({...old, expiresAtMs:Date.now()-1});
      sockets[1]!.serializeAttachment({...later, expiresAtMs:nextDeadline});
      await state.storage.setAlarm(Date.now());
    });
    await runDurableObjectAlarm(stub);
    // getWebSockets order is not a client identity contract, so accept either.
    const expired = await Promise.race([first.waitForClose().then(()=>first),second.waitForClose().then(()=>second)]);
    expect(expired.closeCode).toBe(4008);
    const remaining = expired===first ? second : first;
    await runInDurableObject(stub, async (_instance,state)=>expect(await state.storage.getAlarm()).toBe(nextDeadline));
    a.client.close(4000);
    await expect.poll(() => runInDurableObject(stub, async (_instance,state) => (await state.storage.list()).size)).toBe(0);
    await runInDurableObject(stub, async (_instance,state)=>{
      expect((await state.storage.list()).size).toBe(0);
      expect(await state.storage.getAlarm()).toBe(nextDeadline);
      const pending=state.getWebSockets().find(ws=>ws.deserializeAttachment()?.kind === "pending_hello");
      expect(pending).toBeDefined();
      pending!.serializeAttachment({...pending!.deserializeAttachment(),expiresAtMs:Date.now()-1});
      await state.storage.setAlarm(Date.now());
    });
    await runDurableObjectAlarm(stub);
    expect(await remaining.waitForClose()).toBe(4008);
    await runInDurableObject(stub, async (_instance,state)=>expect(await state.storage.getAlarm()).toBeNull());
    const replacement=await joinPeer(roomId); expect(replacement.snapshot.peers).toHaveLength(1); replacement.client.close();
  });

  it("rejects expired queued hello without promotion even before the alarm runs", async () => {
    const roomId = makeRoomId("expired_hello");
    const client=await connectClient(roomId);
    const stub=env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    await runInDurableObject(stub,async (_instance,state)=>{
      const pending=state.getWebSockets().find(ws=>ws.deserializeAttachment()?.kind === "pending_hello");
      pending!.serializeAttachment({...pending!.deserializeAttachment(),expiresAtMs:Date.now()-1});
      // Don't run an alarm: exercise the message-side deadline check directly.
    });
    client.send("hello",{platform:"macos",capabilities:DEFAULT_CAPS});
    expect(await client.waitForClose()).toBe(4008);
    const replacement=await joinPeer(roomId); expect(replacement.snapshot.peers).toHaveLength(1); replacement.client.close();
  });

  it("enforces raw UTF-8 envelope and relay payload bounds while valid SDP and ICE continue", async () => {
    const roomId=makeRoomId("byte_caps");
    const oversizedHello=await connectClient(roomId);
    oversizedHello.send("hello",{platform:"macos",capabilities:DEFAULT_CAPS,nickname:"中".repeat(MAX_HELLO_FRAME_BYTES/3+1)});
    expect((await oversizedHello.nextOfType<ErrorPayload>("error")).payload.detail).toBe("Signaling frame too large");
    expect(await oversizedHello.waitForClose()).toBe(1009);
    const oversizedBinary = await connectClient(roomId);
    oversizedBinary.ws.send(new Uint8Array(MAX_HELLO_FRAME_BYTES + 1));
    expect((await oversizedBinary.nextOfType<ErrorPayload>("error")).payload.detail).toBe("Signaling frame too large");
    expect(await oversizedBinary.waitForClose()).toBe(1009);
    const a=await joinPeer(roomId); const b=await joinPeer(roomId);
    await a.client.nextOfType("state_sync");
    const base={toPeerId:b.peerId,mediaEpoch:1,dtlsProof:"fixture-proof"};
    a.client.send("rtc_signal",{...base,kind:"offer",data:{sdp:"x".repeat(MAX_RTC_SDP_BYTES)}});
    expect((await a.client.nextOfType<ErrorPayload>("error")).payload.detail).toBe("Invalid rtc_signal payload");
    a.client.send("rtc_signal",{...base,kind:"ice",data:{candidate:"x".repeat(MAX_RTC_ICE_BYTES)}});
    expect((await a.client.nextOfType<ErrorPayload>("error")).payload.detail).toBe("Invalid rtc_signal payload");
    a.client.send("rtc_signal",{...base,kind:"offer",data:{sdp:"v=0\r\n"}});
    expect((await b.client.nextOfType<{data:{sdp:string}}>("rtc_signal")).payload.data.sdp).toBe("v=0\r\n");
    a.client.send("rtc_signal",{toPeerId:b.peerId,mediaEpoch:1,kind:"ice",data:{candidate:"candidate:fixture",sdpMid:"0",sdpMlineIndex:0}});
    expect((await b.client.nextOfType<{data:{candidate:string}}>("rtc_signal")).payload.data.candidate).toBe("candidate:fixture");
    a.client.sendRaw(JSON.stringify({v:1,type:"voice_state",payload:{muted:false,extra:"中".repeat(Math.ceil(MAX_SIGNALING_FRAME_BYTES/3))}}));
    expect((await a.client.nextOfType<ErrorPayload>("error")).payload.detail).toBe("Signaling frame too large");
    expect(await a.client.waitForClose()).toBe(1009);
    expect((await b.client.nextOfType<StateSyncPayload>("state_sync")).payload.snapshot.peers).toHaveLength(1);
    b.client.close();
    expect(parseWsEnvelope("x".repeat(MAX_SIGNALING_FRAME_BYTES+1))).toBeNull();
  });

  it("supports edge ping/pong, 3-peer join, rejects 4th with LL_E_ROOM_FULL, and never leaks resumeToken", async () => {
    const roomId = makeRoomId("max_peers");
    const p1 = await joinPeer(roomId, { nickname: "" });
    expect(p1.resumeToken).toMatch(/^[0-9a-f]{32}$/);
    expect(p1.snapshot.coordinatorPeerId).toBe(p1.peerId);
    expect(p1.snapshot.peers[0]?.nickname).toBe("成员 A");
    expect(p1.snapshot.peers[0]?.avatarSlot).toBe(0);
    expect(p1.snapshot.peers[0]?.voiceMuted).toBe(true);
    expect("resumeToken" in (p1.snapshot.peers[0] as unknown as Record<string, unknown>)).toBe(false);

    // Verify Hibernation ping/pong auto-response.
    p1.client.sendRaw("ping");
    expect(await p1.client.nextRaw()).toBe("pong");

    const p2 = await joinPeer(roomId, { nickname: "Bob" });
    const sync1For2 = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    expect(sync1For2.payload.snapshot.peers).toHaveLength(2);
    expect(p2.snapshot.peers.map((p) => p.avatarSlot)).toEqual([0, 1]);

    const p3 = await joinPeer(roomId, { nickname: "Charlie" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(p3.snapshot.peers).toHaveLength(3);
    expect(p3.snapshot.peers.map((p) => p.avatarSlot)).toEqual([0, 1, 2]);

    // 4th peer must be rejected with LL_E_ROOM_FULL.
    const p4 = await connectClient(roomId);
    p4.send(
      "hello",
      { nickname: "Intruder", platform: "windows", capabilities: DEFAULT_CAPS },
      { reqId: "req-full" },
    );
    const errMsg = await p4.nextJson<ErrorPayload>();
    expect(errMsg.type).toBe("error");
    expect(errMsg.reqId).toBe("req-full");
    expect(errMsg.payload.code).toBe("LL_E_ROOM_FULL");
    expect(await p4.waitForClose()).toBe(4000);

    // Verify voice_state & point-to-point rtc_signal relay (with authoritative fromPeerId).
    p2.client.send("voice_state", { muted: false });
    const vs1 = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");
    expect(vs1.payload.snapshot.peers.find((p) => p.peerId === p2.peerId)?.voiceMuted).toBe(false);

    p1.client.send("rtc_signal", {
      toPeerId: p3.peerId,
      fromPeerId: "spoofed_peer",
      mediaEpoch: 1,
      kind: "offer",
      data: { sdp: "v=0..." },
      dtlsProof: "hmac-proof-hex",
    });
    const relayed = await p3.client.nextOfType<{
      fromPeerId: string;
      toPeerId: string;
      dtlsProof: string;
    }>("rtc_signal");
    expect(relayed.payload.fromPeerId).toBe(p1.peerId);
    expect(relayed.payload.toPeerId).toBe(p3.peerId);
    expect(relayed.payload.dtlsProof).toBe("hmac-proof-hex");

    p1.client.close();
    p2.client.close();
    p3.client.close();
  });

  it("handles valid resumeToken takeover vs forged resumeToken safely", async () => {
    const roomId = makeRoomId("resume_tok");
    const p1 = await joinPeer(roomId, { nickname: "Alice" });
    const p2 = await joinPeer(roomId, { nickname: "Bob" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");

    // Case 1: Forged resumeToken with room having space -> MUST NOT kick Alice; allocates brand new peer.
    const forger = await joinPeer(roomId, {
      nickname: "Forger",
      resumePeerId: p1.peerId,
      resumeToken: "00000000000000000000000000000000",
    });
    expect(forger.peerId).not.toBe(p1.peerId);
    expect(forger.snapshot.peers).toHaveLength(3);
    expect(p1.client.closed).toBe(false);
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");

    // Case 2: Forged resumeToken when room is full (3/3) -> rejected LL_E_ROOM_FULL, Alice untouched.
    const fullForger = await connectClient(roomId);
    fullForger.send("hello", {
      nickname: "FullForger",
      platform: "macos",
      capabilities: DEFAULT_CAPS,
      resumePeerId: p1.peerId,
      resumeToken: "ffffffffffffffffffffffffffffffff",
    });
    const forgedErr = await fullForger.nextJson<ErrorPayload>();
    expect(forgedErr.type).toBe("error");
    expect(forgedErr.payload.code).toBe("LL_E_ROOM_FULL");
    expect(p1.client.closed).toBe(false);

    // Case 3: Valid resumeToken when room is full (3/3) -> succeeds, reuses Alice's slot, kicks stale socket cleanly.
    const oldClosePromise = p1.client.waitForClose();
    const p1Resumed = await joinPeer(roomId, {
      nickname: "Alice",
      resumePeerId: p1.peerId,
      resumeToken: p1.resumeToken,
    });
    expect(p1Resumed.peerId).toBe(p1.peerId);
    expect(p1Resumed.resumeToken).toBe(p1.resumeToken);
    expect(p1Resumed.snapshot.coordinatorPeerId).toBe(p1.peerId);
    expect(p1Resumed.snapshot.peers).toHaveLength(3);
    expect(p1Resumed.snapshot.peers.find((p) => p.peerId === p1.peerId)?.avatarSlot).toBe(0);
    expect(await oldClosePromise).toBe(4001);

    const syncAfterResume = await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(syncAfterResume.payload.reason).toBe("peer_resumed");
    expect(syncAfterResume.payload.snapshot.peers).toHaveLength(3);

    p1Resumed.client.close();
    p2.client.close();
    forger.client.close();
  });

  it("preserves authenticated identity after a real transient close, without restoring rights or bypassing admission", async () => {
    const roomId = makeRoomId("resume_closed");
    const host = await joinPeer(roomId, { nickname: "Host" });
    const viewer = await joinPeer(roomId, { nickname: "Viewer" });
    await host.client.nextOfType("state_sync");
    host.client.send("share_start", DISPLAY_SHARE);
    await host.client.nextOfType("state_sync");
    await viewer.client.nextOfType("state_sync");
    host.client.send("ctrl_grant_direct", { controllerPeerId: viewer.peerId, grantedScope: SCOPE_KM });
    await host.client.nextOfType("state_sync");
    await viewer.client.nextOfType("state_sync");
    host.client.send("room_approval_config", { enabled: true });
    await host.client.nextOfType("invite_state");
    await viewer.client.nextOfType("invite_state");
    host.client.send("invite_create", { ttlSec: 600, maxUses: 2 });
    await host.client.nextOfType("invite_state");
    await viewer.client.nextOfType("invite_state");
    const waiting = await connectClient(roomId);
    waiting.send("hello", { platform: "macos", capabilities: DEFAULT_CAPS });
    expect((await waiting.nextJson()).type).toBe("entry_waiting");
    await host.client.nextOfType("entry_request");
    await viewer.client.nextOfType("entry_request");
    host.client.close(4006);
    const left = await viewer.client.nextOfType<StateSyncPayload>("state_sync");
    expect(left.payload.snapshot.coordinatorPeerId).toBe(viewer.peerId);
    expect(left.payload.snapshot.share.status).toBe("idle");
    expect(left.payload.snapshot.control).toMatchObject({status: "none", grantedScope: 0, pendingRequest: null});
    expect((await waiting.nextJson<{reason:string}>()).payload.reason).toBe("room_closed");
    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    await runInDurableObject(stub, async (_instance, state) => {
      const room = await state.storage.get<Record<string, unknown>>("room_state");
      expect(room?.invites).toEqual({});
      expect(room?.waitingGuests).toEqual({});
      expect(room?.entryApprovalEnabled).toBe(true);
      expect(JSON.stringify(room)).not.toContain(host.resumeToken);
      expect(room?.resumeReservations).toMatchObject({
        [host.peerId]: { peerId: host.peerId, tokenHash: expect.stringMatching(/^[0-9a-f]{64}$/), nickname: "Host", avatarSlot: 0 },
      });
      expect(await state.storage.getAlarm()).not.toBeNull();
    });

    const forged = await connectClient(roomId);
    forged.send("hello", { platform: "macos", capabilities: DEFAULT_CAPS, resumePeerId: host.peerId, resumeToken: "0".repeat(32) });
    expect((await forged.nextJson()).type).toBe("entry_waiting");
    forged.close();

    const resumed = await joinPeer(roomId, { resumePeerId: host.peerId, resumeToken: host.resumeToken });
    expect(resumed.peerId).toBe(host.peerId);
    expect(resumed.snapshot.coordinatorPeerId).toBe(viewer.peerId);
    expect(resumed.snapshot.peers.find(p => p.peerId === host.peerId)).toMatchObject({
      nickname: "Host", avatarSlot: 0, voiceMuted: true,
    });
    expect(resumed.snapshot.share.status).toBe("idle");
    expect(resumed.snapshot.control.status).toBe("none");
    resumed.client.send("room_approval_config", { enabled: false });
    expect((await resumed.client.nextOfType<ErrorPayload>("error")).payload.code).toBe("LL_E_INVALID_STATE");
    resumed.client.close(4000);
    viewer.client.close(4000);
  });

  it("reserves all disconnected slots, restores both identities after an empty-room outage, then expires or explicitly leaves", async () => {
    const roomId = makeRoomId("resume_all");
    const a = await joinPeer(roomId, { nickname: "A" });
    const b = await joinPeer(roomId, { nickname: "B" });
    await a.client.nextOfType("state_sync");
    const c = await joinPeer(roomId, { nickname: "C" });
    await a.client.nextOfType("state_sync");
    await b.client.nextOfType("state_sync");
    a.client.close(4006);
    await b.client.nextOfType("state_sync");
    await c.client.nextOfType("state_sync");
    const extra = await connectClient(roomId);
    extra.send("hello", { platform: "macos", capabilities: DEFAULT_CAPS });
    expect((await extra.nextOfType<ErrorPayload>("error")).payload.code).toBe("LL_E_ROOM_FULL");
    b.client.close(4006);
    await c.client.nextOfType("state_sync");
    c.client.close(4006);
    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    await new Promise(resolve => setTimeout(resolve, 50));
    await runInDurableObject(stub, async (_instance, state) => {
      const room = await state.storage.get<{resumeReservations:Record<string, unknown>;coordinatorPeerId:string}>("room_state");
      expect(Object.keys(room!.resumeReservations)).toHaveLength(3);
      expect(room?.coordinatorPeerId).toBe("");
      expect(await state.storage.getAlarm()).not.toBeNull();
    });
    const stranger = await connectClient(roomId);
    stranger.send("hello", { platform: "macos", capabilities: DEFAULT_CAPS });
    expect((await stranger.nextOfType<ErrorPayload>("error")).payload.detail).toBe("ROOM_AWAITING_RESUME");
    const rb = await joinPeer(roomId, { resumePeerId: b.peerId, resumeToken: b.resumeToken });
    const ra = await joinPeer(roomId, { resumePeerId: a.peerId, resumeToken: a.resumeToken });
    expect([ra.peerId, rb.peerId]).toEqual([a.peerId, b.peerId]);
    expect(ra.snapshot.coordinatorPeerId).toBe(b.peerId);
    expect(ra.snapshot.peers.map(p => p.avatarSlot).sort()).toEqual([0,1]);
    // Expire only C's reserved slot via the real DO alarm, rather than a 45s sleep.
    await runInDurableObject(stub, async (_instance, state) => {
      const room = await state.storage.get<{resumeReservations:Record<string,{expiresAtMs:number}>}>("room_state");
      room!.resumeReservations[c.peerId]!.expiresAtMs = Date.now() - 1;
      await state.storage.put("room_state", room);
      await state.storage.setAlarm(Date.now());
    });
    await runDurableObjectAlarm(stub);
    const newC = await joinPeer(roomId, { resumePeerId: c.peerId, resumeToken: c.resumeToken });
    expect(newC.peerId).not.toBe(c.peerId);
    // Explicit leave is never resumable. Remaining members retain identity.
    ra.client.close(4000);
    let afterLeave: WsEnvelope<StateSyncPayload>;
    do { afterLeave = await rb.client.nextOfType<StateSyncPayload>("state_sync"); }
    while (afterLeave.payload.reason !== "peer_left");
    expect(afterLeave.payload.snapshot.peers.some(p => p.peerId === a.peerId)).toBe(false);
    const newA = await joinPeer(roomId, { resumePeerId: a.peerId, resumeToken: a.resumeToken });
    expect(newA.peerId).not.toBe(a.peerId);
    rb.client.close(4006);
    newC.client.close(4000);
    newA.client.close(4000);
    await new Promise(resolve => setTimeout(resolve, 50));
    await runInDurableObject(stub, async (_instance, state) => {
      const room = await state.storage.get<{resumeReservations:Record<string,{expiresAtMs:number}>}>("room_state");
      expect(Object.keys(room!.resumeReservations)).toEqual([b.peerId]);
      room!.resumeReservations[b.peerId]!.expiresAtMs = Date.now()-1;
      await state.storage.put("room_state", room);
      await state.storage.setAlarm(Date.now());
    });
    await runDurableObjectAlarm(stub);
    await runInDurableObject(stub, async (_instance,state) => expect((await state.storage.list()).size).toBe(0));
    const fresh = await joinPeer(roomId, { resumePeerId: b.peerId, resumeToken: b.resumeToken });
    expect(fresh.peerId).not.toBe(b.peerId);
    fresh.client.close(4000);
  });

  it("does not restore gamepad or pending consent on resume; host reset to L1 drops pending consent", async () => {
    const roomId = makeRoomId("consent_lifecycle");
    const host = await joinPeer(roomId);
    const viewer = await joinPeer(roomId);
    const third = await joinPeer(roomId);
    const snapshotAfter = async (reason: string) => {
      for (;;) {
        const { payload } = await host.client.nextOfType<StateSyncPayload>("state_sync");
        if (payload.reason === reason) return payload.snapshot;
      }
    };
    host.client.send("share_start", DISPLAY_SHARE);
    await snapshotAfter("share_start");
    host.client.send("ctrl_grant_direct", { controllerPeerId: viewer.peerId, grantedScope: SCOPE_GAMEPAD });
    const assigned = await snapshotAfter("ctrl_grant_direct");
    expect(assigned.control.gamepadSlots.map(s => s.peerId)).toEqual([viewer.peerId]);
    viewer.client.send("ctrl_req", { targetPeerId: host.peerId, requestedScope: SCOPE_KM });
    await snapshotAfter("ctrl_req");
    const resumed = await joinPeer(roomId, { resumePeerId: viewer.peerId, resumeToken: viewer.resumeToken });
    expect(resumed.snapshot.control).toMatchObject({ status: "none", pendingRequest: null, gamepadSlots: [], grantedScope: 0 });
    expect(resumed.snapshot.peers.find(p => p.peerId === viewer.peerId)?.voiceMuted).toBe(true);
    host.client.send("ctrl_grant_direct", { controllerPeerId: resumed.peerId, grantedScope: SCOPE_KM });
    const active = await snapshotAfter("ctrl_grant_direct");
    third.client.send("ctrl_req", { targetPeerId: host.peerId, requestedScope: SCOPE_GAMEPAD });
    expect((await snapshotAfter("ctrl_req")).control.pendingRequest).not.toBeNull();
    host.client.send("ctrl_revoke", { controlEpoch: active.control.controlEpoch, reason: "user", nextLevel: "L1" });
    const idle = await snapshotAfter("ctrl_revoke");
    expect(idle.share.status).toBe("idle");
    expect(idle.control).toMatchObject({ status: "none", pendingRequest: null, gamepadSlots: [], grantedScope: 0 });
    for (const peer of [host, resumed, third]) peer.client.close();
  });

  it("prunes an elapsed consent request before a newly admitted peer receives its first snapshot", async () => {
    const roomId = makeRoomId("expired_welcome");
    const host = await joinPeer(roomId);
    const viewer = await joinPeer(roomId);
    await host.client.nextOfType("state_sync");
    viewer.client.send("ctrl_req", { targetPeerId: host.peerId, requestedScope: SCOPE_KM });
    const requested = await host.client.nextOfType<StateSyncPayload>("state_sync");
    expect(requested.payload.snapshot.control.pendingRequest).not.toBeNull();
    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    await runInDurableObject(stub, async (_room, state) => {
      const room = await state.storage.get<{ control: RoomCoordSnapshot["control"] }>("room_state");
      room!.control.pendingRequest!.expiresAtMs = Date.now() - 1;
      await state.storage.put("room_state", room);
    });
    const third = await joinPeer(roomId);
    expect(third.snapshot.control).toMatchObject({ status: "none", pendingRequest: null });
    expect((await host.client.nextOfType<StateSyncPayload>("state_sync")).payload.reason).toBe("ctrl_req_expired");
    for (const p of [host, viewer, third]) p.client.close();
  });

  it("supports 2-phase atomic swap_share commit and zero-interruption cancel", async () => {
    const roomId = makeRoomId("swap_share");
    const p1 = await joinPeer(roomId, { nickname: "Alice" });
    const p2 = await joinPeer(roomId, { nickname: "Bob" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");

    // Alice starts sharing.
    p1.client.send("share_start", DISPLAY_SHARE);
    const sStart1 = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(sStart1.payload.snapshot.share.status).toBe("active");
    expect(sStart1.payload.snapshot.share.shareEpoch).toBe(1);
    expect(sStart1.payload.snapshot.share.sharerPeerId).toBe(p1.peerId);

    // Phase 1 + Cancel: Bob requests swap, Alice approves, Bob cancels -> ZERO interruption to Alice.
    p2.client.send("share_swap_req", { targetShareEpoch: 1 });
    const swapReq1 = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    const cancelSwapId = swapReq1.payload.snapshot.share.pendingSwap!.swapId;
    expect(swapReq1.payload.snapshot.share.pendingSwap!.approved).toBe(false);

    p1.client.send("share_swap_decide", { swapId: cancelSwapId, decision: "approve" });
    const swapAppr1 = await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    expect(swapAppr1.payload.snapshot.share.pendingSwap!.approved).toBe(true);
    expect(swapAppr1.payload.snapshot.share.sharerPeerId).toBe(p1.peerId);
    expect(swapAppr1.payload.snapshot.share.shareEpoch).toBe(1);

    p2.client.send("share_swap_cancel", { swapId: cancelSwapId });
    const swapCanceled = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(swapCanceled.payload.snapshot.share.pendingSwap).toBeNull();
    expect(swapCanceled.payload.snapshot.share.status).toBe("active");
    expect(swapCanceled.payload.snapshot.share.sharerPeerId).toBe(p1.peerId);
    expect(swapCanceled.payload.snapshot.share.shareEpoch).toBe(1);

    // Phase 2 Commit: Bob requests again, Alice approves, Bob commits -> atomic switch to Bob, shareEpoch=2.
    p2.client.send("share_swap_req", { targetShareEpoch: 1 });
    const swapReq2 = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    const commitSwapId = swapReq2.payload.snapshot.share.pendingSwap!.swapId;

    p1.client.send("share_swap_decide", { swapId: commitSwapId, decision: "approve" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");

    p2.client.send("share_swap_commit", {
      swapId: commitSwapId,
      presetId: "game_1080p60",
      sourceKind: "display",
      sourceDisplayId: "DISPLAY-BOB",
      displayWidth: 2560,
      displayHeight: 1440,
      hasAudio: false,
    });
    const committed = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(committed.payload.snapshot.share.status).toBe("active");
    expect(committed.payload.snapshot.share.sharerPeerId).toBe(p2.peerId);
    expect(committed.payload.snapshot.share.shareEpoch).toBe(2);
    expect(committed.payload.snapshot.share.pendingSwap).toBeNull();
    expect(committed.payload.snapshot.share.presetId).toBe("game_1080p60");

    p1.client.close();
    p2.client.close();
  });

  it("clears expired pendingSwap and pendingRequest via 30s DO alarm and broadcasts state_sync", async () => {
    const roomId = makeRoomId("alarm_ttl");
    const p1 = await joinPeer(roomId, { nickname: "Alice" });
    const p2 = await joinPeer(roomId, { nickname: "Bob" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");

    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));

    // 1) pendingSwap expiration via alarm.
    p1.client.send("share_start", DISPLAY_SHARE);
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");

    p2.client.send("share_swap_req", { targetShareEpoch: 1 });
    const swapSync = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(swapSync.payload.snapshot.share.pendingSwap).not.toBeNull();

    // A premature/stale alarm must not expire a live request. Miniflare can
    // explicitly deliver alarms before their scheduled time.
    expect(await runDurableObjectAlarm(stub)).toBe(true);
    await runInDurableObject(stub, async (_room, state) => {
      const room = await state.storage.get<{ share: RoomCoordSnapshot["share"] }>("room_state");
      expect(room!.share.pendingSwap?.swapId).toBe(swapSync.payload.snapshot.share.pendingSwap!.swapId);
      expect(await state.storage.getAlarm()).not.toBeNull();
      // Restore an elapsed persisted deadline, as if this object just woke.
      room!.share.pendingSwap!.expiresAtMs = Date.now() - 1;
      await state.storage.put("room_state", room);
    });
    const ranSwapAlarm = await runDurableObjectAlarm(stub);
    expect(ranSwapAlarm).toBe(true);

    const afterSwapAlarm1 = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(afterSwapAlarm1.payload.reason).toContain("swap_expired");
    expect(afterSwapAlarm1.payload.snapshot.share.pendingSwap).toBeNull();
    expect(afterSwapAlarm1.payload.snapshot.share.status).toBe("active");

    // 2) pendingRequest expiration via alarm.
    p2.client.send("ctrl_req", { targetPeerId: p1.peerId, requestedScope: SCOPE_KM });
    const ctrlReqSync = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(ctrlReqSync.payload.snapshot.control.status).toBe("pending");
    expect(ctrlReqSync.payload.snapshot.control.pendingRequest).not.toBeNull();

    await runInDurableObject(stub, async (_room, state) => {
      const room = await state.storage.get<{ control: RoomCoordSnapshot["control"] }>("room_state");
      room!.control.pendingRequest!.expiresAtMs = Date.now() - 1;
      await state.storage.put("room_state", room);
    });
    const ranCtrlAlarm = await runDurableObjectAlarm(stub);
    expect(ranCtrlAlarm).toBe(true);

    const afterCtrlAlarm = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(afterCtrlAlarm.payload.reason).toContain("ctrl_req_expired");
    expect(afterCtrlAlarm.payload.snapshot.control.status).toBe("none");
    expect(afterCtrlAlarm.payload.snapshot.control.pendingRequest).toBeNull();

    p1.client.close();
    p2.client.close();
  });

  it("enforces ctrl_decide privilege escalation guard, blockFuture, cooldown, 3-peer conflict, L1->L3 atomic share, and host-only pause/resume", async () => {
    const roomId = makeRoomId("ctrl_guard");
    const p1 = await joinPeer(roomId, { nickname: "HostA" });
    const p2 = await joinPeer(roomId, { nickname: "CtrlB" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    const p3 = await joinPeer(roomId, { nickname: "PeerC" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");

    // L1 -> L3 request from B to A requesting ONLY SCOPE_KM.
    p2.client.send("ctrl_req", { targetPeerId: p1.peerId, requestedScope: SCOPE_KM });
    const reqSync = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");
    const reqId1 = reqSync.payload.snapshot.control.pendingRequest!.requestId;

    // Privilege escalation attempt: host tries granting SCOPE_KM | SCOPE_GAMEPAD when only SCOPE_KM was requested.
    p1.client.send(
      "ctrl_decide",
      {
        requestId: reqId1,
        decision: "approve",
        grantedScope: SCOPE_KM | SCOPE_GAMEPAD,
        sharePayload: DISPLAY_SHARE,
      },
      { reqId: "esc-1" },
    );
    const escErr = await p1.client.nextOfType<ErrorPayload>("error");
    expect(escErr.reqId).toBe("esc-1");
    expect(escErr.payload.code).toBe("LL_E_CTRL_PRIVILEGE_ESCALATION");

    // Valid L1 -> L3 atomic approval (share + control activated together).
    p1.client.send("ctrl_decide", {
      requestId: reqId1,
      decision: "approve",
      grantedScope: SCOPE_KM,
      sharePayload: DISPLAY_SHARE,
    });
    const approvedSync = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");
    expect(approvedSync.payload.snapshot.share.status).toBe("active");
    expect(approvedSync.payload.snapshot.share.sharerPeerId).toBe(p1.peerId);
    expect(approvedSync.payload.snapshot.control.status).toBe("active");
    expect(approvedSync.payload.snapshot.control.hostPeerId).toBe(p1.peerId);
    expect(approvedSync.payload.snapshot.control.controllerPeerId).toBe(p2.peerId);
    const epoch1 = approvedSync.payload.snapshot.control.controlEpoch;
    expect(epoch1).toBe(1);

    // 3-person conflict check: C requests control of B while A is sharing -> LL_E_CTRL_CONFLICT_SHARER.
    p3.client.send("ctrl_req", { targetPeerId: p2.peerId, requestedScope: SCOPE_KM }, { reqId: "c-conf" });
    const confErr = await p3.client.nextOfType<ErrorPayload>("error");
    expect(confErr.reqId).toBe("c-conf");
    expect(confErr.payload.code).toBe("LL_E_CTRL_CONFLICT_SHARER");

    // Host-only pause/resume enforcement: controller B cannot pause.
    p2.client.send("ctrl_pause", { controlEpoch: epoch1 }, { reqId: "b-pause" });
    const bPauseErr = await p2.client.nextOfType<ErrorPayload>("error");
    expect(bPauseErr.reqId).toBe("b-pause");
    expect(bPauseErr.payload.code).toBe("LL_E_CTRL_HOST_ONLY");

    // Host A pauses -> succeeds, bumps controlEpoch.
    p1.client.send("ctrl_pause", { controlEpoch: epoch1 });
    const pausedSync = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");
    expect(pausedSync.payload.snapshot.control.status).toBe("paused");
    const epoch2 = pausedSync.payload.snapshot.control.controlEpoch;
    expect(epoch2).toBe(2);

    // Controller B cannot resume either.
    p2.client.send("ctrl_resume", { controlEpoch: epoch2 }, { reqId: "b-resume" });
    const bResumeErr = await p2.client.nextOfType<ErrorPayload>("error");
    expect(bResumeErr.payload.code).toBe("LL_E_CTRL_HOST_ONLY");

    // Host A resumes.
    p1.client.send("ctrl_resume", { controlEpoch: epoch2 });
    const resumedSync = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");
    expect(resumedSync.payload.snapshot.control.status).toBe("active");
    const epoch3 = resumedSync.payload.snapshot.control.controlEpoch;
    expect(epoch3).toBe(3);

    // Controller B cannot revoke to L1 (host only), but CAN revoke to L2 (keeps share active).
    p2.client.send(
      "ctrl_revoke",
      { controlEpoch: epoch3, reason: "user", nextLevel: "L1" },
      { reqId: "b-l1" },
    );
    expect((await p2.client.nextOfType<ErrorPayload>("error")).payload.code).toBe("LL_E_CTRL_HOST_ONLY");

    p2.client.send("ctrl_revoke", { controlEpoch: epoch3, reason: "user", nextLevel: "L2" });
    const revokedSync = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");
    expect(revokedSync.payload.snapshot.control.status).toBe("none");
    expect(revokedSync.payload.snapshot.share.status).toBe("active");

    // Host A rejects C with blockFuture=true -> subsequent ctrl_req from C gets LL_E_CTRL_BLOCKED_BY_HOST.
    p3.client.send("ctrl_req", { targetPeerId: p1.peerId, requestedScope: SCOPE_KM });
    const cReqSync = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");
    const cReqId = cReqSync.payload.snapshot.control.pendingRequest!.requestId;

    p1.client.send("ctrl_decide", {
      requestId: cReqId,
      decision: "reject",
      grantedScope: 0,
      blockFuture: true,
    });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");

    p3.client.send("ctrl_req", { targetPeerId: p1.peerId, requestedScope: SCOPE_KM }, { reqId: "c-blk" });
    const blkErr = await p3.client.nextOfType<ErrorPayload>("error");
    expect(blkErr.reqId).toBe("c-blk");
    expect(blkErr.payload.code).toBe("LL_E_CTRL_BLOCKED_BY_HOST");

    // Host A rejects B without blockFuture -> B hits 60s cooldown (LL_E_CTRL_COOLDOWN).
    p2.client.send("ctrl_req", { targetPeerId: p1.peerId, requestedScope: SCOPE_KM });
    const bReqSync = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");
    const bReqId = bReqSync.payload.snapshot.control.pendingRequest!.requestId;

    p1.client.send("ctrl_decide", {
      requestId: bReqId,
      decision: "reject",
      grantedScope: 0,
      blockFuture: false,
    });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");

    p2.client.send("ctrl_req", { targetPeerId: p1.peerId, requestedScope: SCOPE_KM }, { reqId: "b-cd" });
    const cdErr = await p2.client.nextOfType<ErrorPayload>("error");
    expect(cdErr.reqId).toBe("b-cd");
    expect(cdErr.payload.code).toBe("LL_E_CTRL_COOLDOWN");

    p1.client.close();
    p2.client.close();
    p3.client.close();
  });

  it("performs coordinator auto-failover and wipes DO storage with deleteAll() when last socket closes", async () => {
    const roomId = makeRoomId("failover_clean");
    const p1 = await joinPeer(roomId, { nickname: "First" });
    const p2 = await joinPeer(roomId, { nickname: "Second" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    const p3 = await joinPeer(roomId, { nickname: "Third" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");

    // First starts sharing; verify storage is populated.
    p1.client.send("share_start", DISPLAY_SHARE);
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");

    const stub = env.ROOM_DO.get(env.ROOM_DO.idFromName(roomId));
    const keysBeforeLeave = await runInDurableObject(stub, async (_instance, state) => {
      const entries = await state.storage.list();
      return entries.size;
    });
    expect(keysBeforeLeave).toBeGreaterThan(0);

    // Coordinator (p1) leaves -> p2 becomes coordinator, p1's share resets to idle.
    p1.client.close();
    const syncAfterP1 = await p2.client.nextOfType<StateSyncPayload>("state_sync");
    await p3.client.nextOfType<StateSyncPayload>("state_sync");
    expect(syncAfterP1.payload.reason).toBe("peer_left");
    expect(syncAfterP1.payload.snapshot.coordinatorPeerId).toBe(p2.peerId);
    expect(syncAfterP1.payload.snapshot.share.status).toBe("idle");
    expect(syncAfterP1.payload.snapshot.peers).toHaveLength(2);

    // Second (p2) leaves -> p3 becomes coordinator.
    p2.client.close();
    const syncAfterP2 = await p3.client.nextOfType<StateSyncPayload>("state_sync");
    expect(syncAfterP2.payload.snapshot.coordinatorPeerId).toBe(p3.peerId);
    expect(syncAfterP2.payload.snapshot.peers).toHaveLength(1);

    // Last peer (p3) leaves -> DO storage must be completely wiped via deleteAll().
    p3.client.close();
    // Allow close event propagation into the DO.
    await new Promise((resolve) => setTimeout(resolve, 100));

    const keysAfterEmpty = await runInDurableObject(stub, async (_instance, state) => {
      const entries = await state.storage.list();
      return entries.size;
    });
    expect(keysAfterEmpty).toBe(0);
  });

  it("handles ctrl_cancel, downgrade_share_only, ctrl_grant_direct, window-only deny, share_source_change atomic revoke, share_takeover_coord, and optimistic stateEpoch", async () => {
    const roomId = makeRoomId("extra_edges");
    const p1 = await joinPeer(roomId, { nickname: "Host" });
    const p2 = await joinPeer(roomId, { nickname: "Guest" });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");

    // Optimistic stateEpoch mismatch rejected.
    p1.client.send("voice_state", { muted: false }, { reqId: "stale-ep", stateEpoch: 999 });
    const staleErr = await p1.client.nextOfType<ErrorPayload>("error");
    expect(staleErr.reqId).toBe("stale-ep");
    expect(staleErr.payload.code).toBe("LL_E_INVALID_STATE");

    // ctrl_req + ctrl_cancel clears pendingRequest cleanly.
    p2.client.send("ctrl_req", { targetPeerId: p1.peerId, requestedScope: SCOPE_KM });
    const req1 = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    const cancelId = req1.payload.snapshot.control.pendingRequest!.requestId;

    p2.client.send("ctrl_cancel", { requestId: cancelId });
    const canceled = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(canceled.payload.snapshot.control.status).toBe("none");
    expect(canceled.payload.snapshot.control.pendingRequest).toBeNull();

    // L1 -> L2 downgrade_share_only activates share without granting control.
    p2.client.send("ctrl_req", { targetPeerId: p1.peerId, requestedScope: SCOPE_KM });
    const req2 = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    const downgradeId = req2.payload.snapshot.control.pendingRequest!.requestId;

    p1.client.send("ctrl_decide", {
      requestId: downgradeId,
      decision: "downgrade_share_only",
      grantedScope: 0,
      sharePayload: {
        presetId: "office_1080p30",
        sourceKind: "window",
        sourceDisplayId: null,
        displayWidth: 1280,
        displayHeight: 720,
        hasAudio: false,
      },
    });
    const downgraded = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(downgraded.payload.snapshot.share.status).toBe("active");
    expect(downgraded.payload.snapshot.share.sourceKind).toBe("window");
    expect(downgraded.payload.snapshot.control.status).toBe("none");

    // Window-only share rejects direct KM grant with LL_E_CTRL_WINDOW_ONLY_DENY.
    p1.client.send(
      "ctrl_grant_direct",
      { controllerPeerId: p2.peerId, grantedScope: SCOPE_KM },
      { reqId: "win-deny" },
    );
    const winErr = await p1.client.nextOfType<ErrorPayload>("error");
    expect(winErr.reqId).toBe("win-deny");
    expect(winErr.payload.code).toBe("LL_E_CTRL_WINDOW_ONLY_DENY");

    // Switch to full display -> ctrl_grant_direct succeeds -> share_source_change atomically revokes control.
    p1.client.send("share_source_change", {
      sourceKind: "display",
      sourceDisplayId: "DISPLAY-1",
      displayWidth: 1920,
      displayHeight: 1080,
      hasAudio: true,
    });
    await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");

    p1.client.send("ctrl_grant_direct", { controllerPeerId: p2.peerId, grantedScope: SCOPE_KM });
    const granted = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(granted.payload.snapshot.control.status).toBe("active");
    const epochBeforeSwitch = granted.payload.snapshot.control.controlEpoch;
    const shareEpochBeforeSwitch = granted.payload.snapshot.share.shareEpoch;
    const stateEpochBeforeSwitch = granted.payload.snapshot.stateEpoch;

    p1.client.send("share_source_change", {
      sourceKind: "display",
      sourceDisplayId: "DISPLAY-2",
      displayWidth: 2560,
      displayHeight: 1440,
      hasAudio: false,
    });
    const afterSwitch = await p1.client.nextOfType<StateSyncPayload>("state_sync");
    await p2.client.nextOfType<StateSyncPayload>("state_sync");
    expect(afterSwitch.payload.snapshot.control.status).toBe("none");
    expect(afterSwitch.payload.snapshot.control.controlEpoch).toBe(epochBeforeSwitch + 1);
    expect(afterSwitch.payload.snapshot.share.shareEpoch).toBe(shareEpochBeforeSwitch + 1);
    expect(afterSwitch.payload.snapshot.stateEpoch).toBeGreaterThan(stateEpochBeforeSwitch);
    expect(afterSwitch.payload.snapshot.share.sourceDisplayId).toBe("DISPLAY-2");

    // Neither a regular peer nor the coordinator can interrupt a live owner.
    p2.client.send("share_takeover_coord", { reason: "orphan_recovery" });
    expect((await p2.client.nextOfType<ErrorPayload>("error")).payload.code).toBe("LL_E_INVALID_STATE");
    p1.client.send("share_takeover_coord", { reason: "orphan_recovery" });
    expect((await p1.client.nextOfType<ErrorPayload>("error")).payload.code).toBe("LL_E_SHARE_COORD_LOCKED");

    p1.client.close();
    p2.client.close();
  });
});


describe("wire field validation", () => {
  it("accepts nullable ICE proof but requires a proof on SDP", () => {
    const rtc = { toPeerId: "test-peer", mediaEpoch: 1, data: {} };
    for (const proof of [null, undefined]) {
      expect(validateRtcSignalPayload({ ...rtc, kind: "ice", dtlsProof: proof })?.kind).toBe("ice");
      for (const kind of ["offer", "answer"]) {
        expect(validateRtcSignalPayload({ ...rtc, kind, dtlsProof: proof })).toBeNull();
      }
    }
  });

  it("accepts only assigned scope bits on the wire", () => {
    for (const scope of [0, 1, 2, 3]) expect(isValidScopeMask(scope)).toBe(true);
    for (const scope of [4, -1, 1.5, 2 ** 32, 2 ** 32 + 1, Number.MAX_SAFE_INTEGER]) {
      expect(isValidScopeMask(scope)).toBe(false);
    }
  });
});
