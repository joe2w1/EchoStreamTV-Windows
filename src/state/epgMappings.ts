import { api } from "../api/tauri";
import type { ChannelItem } from "../types";
import { guideChanged } from "./guideChanges";
import { store } from "./store";

// P4-12: channels matched by hand to a guide channel, by channel reference. Every guide view
// asks for a channel's programmes with `guideKeys`, so a match comes first.

const byRef = new Map<string, string>();

/** Loads the matches; at launch, before the first guide view asks for programmes. */
export async function loadEpgMappings(): Promise<void> {
  try {
    const list = await api.listEpgMappings();
    byRef.clear();
    for (const m of list) byRef.set(m.channelRef, m.epgChannelId);
  } catch {
    // no matches shown: the views use the channels' own keys
  }
}

export function guideMatchFor(channelRef: string): string | undefined {
  return byRef.get(channelRef);
}

/**
 * The keys a channel's programmes are stored under, best first: a guide channel matched by hand,
 * then the channel's tvg-id, tvg-name, provider name and name.
 */
export function guideKeys(ch: ChannelItem): string[] {
  const out: string[] = [];
  for (const raw of [byRef.get(ch.channelRef) ?? "", ch.tvgId, ch.tvgName, ch.providerName, ch.displayName]) {
    const key = (raw || "").trim().toLowerCase();
    if (key && !out.includes(key)) out.push(key);
  }
  return out;
}

/** The programmes of the channel's best key that has any, from programmes keyed by lower-case key. */
export function programsByKey<T>(ch: ChannelItem, byKey: Map<string, T[]>): T[] | undefined {
  for (const key of guideKeys(ch)) {
    const list = byKey.get(key);
    if (list && list.length > 0) return list;
  }
  return undefined;
}

export async function setGuideMatch(ch: ChannelItem, epgSourceId: string, epgChannelId: string): Promise<void> {
  await api.setEpgMapping(ch.channelRef, epgSourceId, epgChannelId);
  byRef.set(ch.channelRef, epgChannelId.trim());
  // A new channel object, so the views showing it redraw, and their programmes asked again.
  store.patchChannelEdit(ch.channelRef, {});
  guideChanged();
}

export async function clearGuideMatch(ch: ChannelItem): Promise<void> {
  await api.deleteEpgMapping(ch.channelRef);
  byRef.delete(ch.channelRef);
  store.patchChannelEdit(ch.channelRef, {});
  guideChanged();
}
