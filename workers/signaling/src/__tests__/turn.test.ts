import { describe, expect, it } from "vitest";
import { issueTurnCredentials } from "../index";

describe("TURN provider boundary (local fixtures only)", () => {
  it("returns provider entries and expiry without exposing provider authorization", async () => {
    const reply = { iceServers: [{ urls: "turn:relay.example.test", username: "temporary", credential: "session" }] };
    const res = await issueTurnCredentials("fixture", "provider-secret", 99,
      async () => Response.json(reply));
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({
      iceServers: [{ urls: ["turn:relay.example.test"], username: "temporary", credential: "session" }],
      expiresAtMs: 99,
    });
  });

  it("returns controlled uncached errors for failed or invalid provider responses", async () => {
    for (const producer of [
      async () => { throw Error("offline"); },
      async () => new Response("sensitive provider text", { status: 401 }),
      async () => new Response("<html/>"),
      async () => Response.json({ iceServers: [] }),
    ]) {
      const res = await issueTurnCredentials("fixture", "provider-secret", 99, producer);
      expect(res.status).toBe(502);
      expect(res.headers.get("Cache-Control")).toBe("no-store");
      expect(await res.json()).toEqual({ error: "TURN_UPSTREAM_ERROR" });
    }
  });

  it("aborts a stalled upstream and returns a timeout", async () => {
    const res = await issueTurnCredentials("fixture", "provider-secret", 99,
      (_url, init) => new Promise((_resolve, reject) =>
        init?.signal?.addEventListener("abort", () => reject(Error("aborted")), { once: true })), 5);
    expect(res.status).toBe(504);
    expect(await res.json()).toEqual({ error: "TURN_UPSTREAM_TIMEOUT" });
  });
});
