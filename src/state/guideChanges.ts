// The guide's programmes changed (P4-12): a guide import finished, or a channel's guide match
// changed. The guide views (Quick Guide, TV guide, banner) then ask for their programmes again
// instead of keeping what they hold until it expires.

const listeners = new Set<() => void>();

export function onGuideChanged(fn: () => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

export function guideChanged(): void {
  for (const l of [...listeners]) l();
}
