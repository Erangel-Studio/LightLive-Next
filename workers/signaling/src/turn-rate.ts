import { DurableObject } from "cloudflare:workers";
import { TURN_RATE_LIMIT_MAX, TURN_RATE_LIMIT_WINDOW_MS } from "./protocol";

/** One durable sliding window per trusted edge IP, shared across rooms and isolates.
 * Store only timestamps, not IPs or bearer tokens; erase them after the window ends.
 */
export class TurnRateLimiterDO extends DurableObject {
  async consume(): Promise<number> {
    return this.ctx.storage.transaction(async txn => {
      const now = Date.now();
      const timestamps = (await txn.get<number[]>("window") ?? [])
        .filter(time => time > now - TURN_RATE_LIMIT_WINDOW_MS);
      if (timestamps.length >= TURN_RATE_LIMIT_MAX) {
        return Math.max(1, Math.ceil((timestamps[0]! + TURN_RATE_LIMIT_WINDOW_MS - now) / 1000));
      }
      timestamps.push(now);
      await txn.put("window", timestamps);
      await txn.setAlarm(now + TURN_RATE_LIMIT_WINDOW_MS);
      return 0;
    });
  }

  override async alarm(): Promise<void> {
    await this.ctx.storage.transaction(async txn => {
      const entries = await txn.get<number[]>("window");
      const newest = entries?.at(-1);
      const expiry = (newest ?? 0) + TURN_RATE_LIMIT_WINDOW_MS;
      if (newest !== undefined && expiry > Date.now()) await txn.setAlarm(expiry);
      else await txn.delete("window");
    });
  }
}
