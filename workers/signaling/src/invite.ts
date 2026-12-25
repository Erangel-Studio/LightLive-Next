/**
 * One-time / TTL revocable invite codes and entry-approval waiting lobby helpers.
 * All invite codes live ONLY inside the room's Durable Object storage and are
 * automatically destroyed via `storage.deleteAll()` when the room empties.
 */

import type { PeerCapabilities, Platform } from "./protocol";

/**
 * 32-character Crockford-inspired uppercase alphabet excluding ambiguous
 * characters (`0`, `O`, `1`, `I`). Exact power of two (32 = 2^5) so indexing
 * with `byte & 31` has zero modulo bias. 12 chars = 60 bits of entropy.
 */
export const INVITE_ALPHABET = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
export const INVITE_RAW_LENGTH = 12;

export const INVITE_MIN_TTL_SEC = 60;
export const INVITE_MAX_TTL_SEC = 3600;
export const INVITE_DEFAULT_TTL_SEC = 600;

export const INVITE_MIN_MAX_USES = 1;
export const INVITE_MAX_MAX_USES = 3;
export const INVITE_DEFAULT_MAX_USES = 1;

export const ENTRY_APPROVAL_TTL_MS = 60_000;
export const MAX_ACTIVE_INVITES_PER_ROOM = 32;
export const MAX_WAITING_GUESTS_PER_ROOM = 10;

const INVITE_ALPHABET_SET: ReadonlySet<string> = new Set(INVITE_ALPHABET.split(""));

export interface InviteRecord {
  code: string;
  createdByPeerId: string;
  createdAtMs: number;
  expiresAtMs: number;
  maxUses: number;
  uses: number;
  requireApproval: boolean;
  revoked: boolean;
}

export interface WaitingGuestRecord {
  requestId: string;
  nickname: string;
  rawNickname?: string;
  platform: Platform;
  capabilities: PeerCapabilities;
  inviteCode?: string;
  requestedAtMs: number;
  expiresAtMs: number;
}

/**
 * Stored via `ws.serializeAttachment` for a guest waiting in the approval lobby.
 * Deliberately has `kind: "waiting_guest"` and NO `peerId`, so it can NEVER be
 * confused with an authenticated `PeerAttachment`.
 */
export interface WaitingGuestAttachment {
  kind: "waiting_guest";
  requestId: string;
  nickname: string;
  rawNickname?: string;
  platform: Platform;
  capabilities: PeerCapabilities;
  inviteCode?: string;
  requestedAtMs: number;
  expiresAtMs: number;
}

export type InviteValidationResult =
  | { ok: true; invite: InviteRecord }
  | {
      ok: false;
      reason: "malformed" | "not_found" | "revoked" | "expired" | "exhausted";
    };

/** Formats a 12-char normalized code as `XXXX-XXXX-XXXX`. */
export function formatInviteCode(raw12: string): string {
  return `${raw12.slice(0, 4)}-${raw12.slice(4, 8)}-${raw12.slice(8, 12)}`;
}

/**
 * Normalizes user-supplied invite code: trims, uppercases, removes hyphens and
 * whitespace, validates length and alphabet, and returns canonical `XXXX-XXXX-XXXX`.
 */
export function normalizeInviteCode(raw: string): string | null {
  if (typeof raw !== "string") return null;
  const cleaned = raw.trim().toUpperCase().replace(/[-\s]/g, "");
  if (cleaned.length !== INVITE_RAW_LENGTH) return null;
  for (let i = 0; i < cleaned.length; i++) {
    if (!INVITE_ALPHABET_SET.has(cleaned[i]!)) {
      return null;
    }
  }
  return formatInviteCode(cleaned);
}

/** Generates a cryptographically random 12-char `XXXX-XXXX-XXXX` invite code. */
export function generateInviteCode(existingCodes?: ReadonlySet<string>): string {
  const bytes = new Uint8Array(INVITE_RAW_LENGTH);
  for (let attempt = 0; attempt < 32; attempt++) {
    crypto.getRandomValues(bytes);
    let raw = "";
    for (let i = 0; i < INVITE_RAW_LENGTH; i++) {
      raw += INVITE_ALPHABET[bytes[i]! & 31];
    }
    const formatted = formatInviteCode(raw);
    if (!existingCodes || !existingCodes.has(formatted)) {
      return formatted;
    }
  }
  crypto.getRandomValues(bytes);
  let raw = "";
  for (let i = 0; i < INVITE_RAW_LENGTH; i++) {
    raw += INVITE_ALPHABET[bytes[i]! & 31];
  }
  return formatInviteCode(raw);
}

export function createInviteRecord(params: {
  createdByPeerId: string;
  nowMs: number;
  ttlSec: number;
  maxUses: number;
  requireApproval: boolean;
  existingCodes?: ReadonlySet<string>;
}): InviteRecord {
  const code = generateInviteCode(params.existingCodes);
  return {
    code,
    createdByPeerId: params.createdByPeerId,
    createdAtMs: params.nowMs,
    expiresAtMs: params.nowMs + params.ttlSec * 1000,
    maxUses: params.maxUses,
    uses: 0,
    requireApproval: params.requireApproval,
    revoked: false,
  };
}

export function isInviteActive(invite: InviteRecord, nowMs: number): boolean {
  return !invite.revoked && nowMs < invite.expiresAtMs && invite.uses < invite.maxUses;
}

export function validateInviteCode(
  invites: Record<string, InviteRecord>,
  rawCode: string,
  nowMs: number,
): InviteValidationResult {
  const canonical = normalizeInviteCode(rawCode);
  if (!canonical) {
    return { ok: false, reason: "malformed" };
  }
  const invite = invites[canonical];
  if (!invite) {
    return { ok: false, reason: "not_found" };
  }
  if (invite.revoked) {
    return { ok: false, reason: "revoked" };
  }
  if (nowMs >= invite.expiresAtMs) {
    return { ok: false, reason: "expired" };
  }
  if (invite.uses >= invite.maxUses) {
    return { ok: false, reason: "exhausted" };
  }
  return { ok: true, invite };
}

/**
 * Atomically consumes 1 use of a validated invite code.
 * Returns false if the code is no longer active at `nowMs`.
 */
export function consumeInviteUse(
  invites: Record<string, InviteRecord>,
  rawCode: string,
  nowMs: number,
): boolean {
  const validation = validateInviteCode(invites, rawCode, nowMs);
  if (!validation.ok) return false;
  validation.invite.uses += 1;
  return true;
}

export function revokeInviteCode(
  invites: Record<string, InviteRecord>,
  rawCode: string,
): InviteRecord | null {
  const canonical = normalizeInviteCode(rawCode);
  if (!canonical) return null;
  const invite = invites[canonical];
  if (!invite || invite.revoked) return null;
  invite.revoked = true;
  return invite;
}

export function listActiveInvites(
  invites: Record<string, InviteRecord>,
  nowMs: number,
): InviteRecord[] {
  return Object.values(invites)
    .filter((inv) => isInviteActive(inv, nowMs))
    .sort((a, b) => b.createdAtMs - a.createdAtMs);
}

/**
 * Removes expired/revoked/exhausted invite records from storage map to keep
 * DO storage compact. Returns true if at least one record was removed.
 */
export function pruneInactiveInvites(
  invites: Record<string, InviteRecord>,
  nowMs: number,
): boolean {
  let removed = false;
  for (const [code, invite] of Object.entries(invites)) {
    if (!isInviteActive(invite, nowMs)) {
      delete invites[code];
      removed = true;
    }
  }
  return removed;
}
