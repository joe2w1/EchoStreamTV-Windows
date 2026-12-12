import type { SourceSummary } from "../types";

export const ACCOUNT_EXPIRY_WARN_DAYS = 14;

const MS_PER_DAY = 86_400_000;

export function dayNumber(ms: number): number {
  return Math.floor(ms / MS_PER_DAY);
}

export function daysLeft(expiresAtMs: number, nowMs = Date.now()): number {
  return dayNumber(expiresAtMs) - dayNumber(nowMs);
}

export function shouldWarnExpiry(
  expiryEpochSec: number | null | undefined,
  nowMs = Date.now(),
): boolean {
  if (expiryEpochSec == null || !Number.isFinite(expiryEpochSec) || expiryEpochSec <= 0) {
    return false;
  }
  return daysLeft(expiryEpochSec * 1000, nowMs) <= ACCOUNT_EXPIRY_WARN_DAYS;
}

export function expiryBadgeText(expiryEpochSec: number, nowMs = Date.now()): string {
  const left = daysLeft(expiryEpochSec * 1000, nowMs);
  if (left < 0) return "Expired";
  if (left === 0) return "Expires today";
  if (left === 1) return "1d left";
  return `${left}d left`;
}

export function expiryNoticeTitle(expiryEpochSec: number, nowMs = Date.now()): string {
  const left = daysLeft(expiryEpochSec * 1000, nowMs);
  if (left < 0) return "Account expired";
  if (left === 0) return "Account expires today";
  if (left === 1) return "Account expires in 1 day";
  return `Account expires in ${left} days`;
}

export function expiryDateText(expiryEpochSec: number): string {
  return new Date(expiryEpochSec * 1000).toLocaleDateString(undefined, {
    year: "numeric",
    month: "short",
    day: "numeric",
  });
}

export function earliestExpiringSource(
  sources: SourceSummary[],
  nowMs = Date.now(),
): SourceSummary | null {
  let earliest: SourceSummary | null = null;
  for (const src of sources) {
    if (!src.isActive) continue;
    if (!shouldWarnExpiry(src.expiryEpoch, nowMs)) continue;
    if (
      earliest == null ||
      (src.expiryEpoch != null &&
        earliest.expiryEpoch != null &&
        src.expiryEpoch < earliest.expiryEpoch)
    ) {
      earliest = src;
    }
  }
  return earliest;
}
