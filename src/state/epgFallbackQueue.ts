import { api } from "../api/tauri";
import type { EpgProgram } from "../types";

// One queue for the per-channel Xtream guide calls (P3-08), shared by the TV guide grid and the
// Quick Guide, as IPTVnator's epg-queue.service.ts. Each view says which channels it shows; only
// those are asked for, at most two calls run at once, a call starts at least 200 ms after the
// previous one, an answer is kept 5 minutes, and a channel whose call failed is not asked again
// for 60 s. Before this, the grid sent one call per visible channel at once and kept a failure
// as "no programmes" until the next refresh.

export const FALLBACK_MAX_CONCURRENT = 2;
export const FALLBACK_SPACING_MS = 200;
export const FALLBACK_TTL_MS = 5 * 60_000;
export const FALLBACK_FAILURE_COOLDOWN_MS = 60_000;
/** Answers kept at most (the backend keeps as many). */
const MAX_ANSWERS = 2_000;

export interface FallbackRequest {
  channelId: string;
  /** `short`: the next listings (Quick Guide); `table`: listings inside `fromMs`..`toMs` (grid). */
  mode: "short" | "table";
  fromMs?: number;
  toMs?: number;
}

/** `banner`: the bottom banner's now/next line during live playback (P3-13). */
export type FallbackOwner = "guide" | "quick-guide" | "banner";

/** Called for an answer (`programs`) or a failure (`null`) to a channel the owner still shows. */
export type FallbackListener = (req: FallbackRequest, programs: EpgProgram[] | null) => void;

const keyOf = (r: FallbackRequest) => `${r.mode}:${r.channelId}:${r.fromMs ?? ""}:${r.toMs ?? ""}`;

const answers = new Map<string, { atMs: number; programs: EpgProgram[] }>();
const failedAtMs = new Map<string, number>();
const inFlight = new Set<string>();
/** Calls not started yet, in the order they were asked for. */
const pending = new Map<string, FallbackRequest>();
const wanted = new Map<FallbackOwner, Set<string>>();
const listeners = new Map<FallbackOwner, FallbackListener>();
let running = 0;
let lastStartMs = -Infinity;
let timer: number | null = null;
/** Bumped by `clearFallbacks`: an answer to a call started before is not kept. */
let epoch = 0;

const isWanted = (key: string) => {
  for (const keys of wanted.values()) if (keys.has(key)) return true;
  return false;
};

const coolingDown = (key: string, nowMs: number) => {
  const at = failedAtMs.get(key);
  if (at === undefined) return false;
  if (nowMs - at < FALLBACK_FAILURE_COOLDOWN_MS) return true;
  failedAtMs.delete(key);
  return false;
};

/** The programmes of an answer younger than 5 minutes, or `undefined`. */
export function cachedFallback(req: FallbackRequest): EpgProgram[] | undefined {
  const key = keyOf(req);
  const a = answers.get(key);
  if (!a) return undefined;
  if (Date.now() - a.atMs >= FALLBACK_TTL_MS) {
    answers.delete(key);
    return undefined;
  }
  return a.programs;
}

export function onFallback(owner: FallbackOwner, listener: FallbackListener): void {
  listeners.set(owner, listener);
}

/**
 * Replaces the channels `owner` shows with `reqs`, in the order to ask for them. Queues those
 * without a fresh answer, a call in flight or a recent failure, ahead of the calls queued before
 * (the latest list is what is on screen), and drops queued calls no view shows any more. A view
 * that is hidden passes `[]`.
 */
export function wantFallbacks(owner: FallbackOwner, reqs: FallbackRequest[]): void {
  const nowMs = Date.now();
  const keys = new Set<string>();
  const first = new Map<string, FallbackRequest>();
  for (const r of reqs) {
    const key = keyOf(r);
    keys.add(key);
    if (first.has(key) || inFlight.has(key)) continue;
    if (!pending.has(key) && (coolingDown(key, nowMs) || cachedFallback(r) !== undefined)) continue;
    first.set(key, r);
  }
  wanted.set(owner, keys);
  const rest = [...pending].filter(([key]) => !first.has(key) && isWanted(key));
  pending.clear();
  for (const [key, r] of first) pending.set(key, r);
  for (const [key, r] of rest) pending.set(key, r);
  pump();
}

/** Forgets every answer and failure (the user refreshed the guide). */
export function clearFallbacks(): void {
  answers.clear();
  failedAtMs.clear();
  pending.clear();
  epoch++;
}

/**
 * `rows` (a view's rows on screen with their overscan, top to bottom; the first on screen at
 * `firstInView`) in the order to ask for them: the rows on screen and below, then the rows above,
 * nearest first. The rows on screen fill first.
 */
export function inViewFirst<T>(rows: T[], firstInView: number): T[] {
  const k = Math.min(Math.max(0, firstInView), rows.length);
  return [...rows.slice(k), ...rows.slice(0, k).reverse()];
}

/** For tests and diagnostics. */
export function fallbackQueueState() {
  return { running, pending: pending.size, answers: answers.size, coolingDown: failedAtMs.size };
}

function pump(): void {
  if (timer !== null) return;
  while (running < FALLBACK_MAX_CONCURRENT && pending.size > 0) {
    const waitMs = lastStartMs + FALLBACK_SPACING_MS - Date.now();
    if (waitMs > 0) {
      timer = window.setTimeout(() => {
        timer = null;
        pump();
      }, waitMs);
      return;
    }
    const [key, req] = pending.entries().next().value as [string, FallbackRequest];
    pending.delete(key);
    start(key, req);
  }
}

function start(key: string, req: FallbackRequest): void {
  running++;
  inFlight.add(key);
  lastStartMs = Date.now();
  const startedEpoch = epoch;
  api.fetchChannelEpgFallback(req.channelId, req.mode, req.fromMs, req.toMs).then(
    (programs) => finish(key, req, startedEpoch, programs),
    () => finish(key, req, startedEpoch, null)
  );
}

function finish(key: string, req: FallbackRequest, startedEpoch: number, programs: EpgProgram[] | null): void {
  running--;
  inFlight.delete(key);
  if (startedEpoch !== epoch) {
    // Started before a refresh: ask again if a view still shows the channel.
    if (isWanted(key)) pending.set(key, req);
  } else {
    if (programs) {
      answers.delete(key);
      answers.set(key, { atMs: Date.now(), programs });
      if (answers.size > MAX_ANSWERS) answers.delete(answers.keys().next().value as string);
    } else {
      failedAtMs.set(key, Date.now());
    }
    for (const [owner, listener] of listeners) {
      if (!wanted.get(owner)?.has(key)) continue;
      try {
        listener(req, programs);
      } catch (err) {
        console.error("EPG fallback listener failed", err);
      }
    }
  }
  pump();
}
