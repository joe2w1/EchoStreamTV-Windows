// External player handoff (P4-10): which players are found, and the handoff itself.

import { api } from "../api/tauri";
import type { ExternalPlayersFound } from "../types";
import { formatDurationSec, showToast } from "../utils/dom";
import { vodContinuity } from "./vodContinuity";

let found: ExternalPlayersFound = { mpv: null, vlc: null, preferred: "auto" };
const listeners = new Set<() => void>();

export function onExternalPlayersChanged(fn: () => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

/** Looks for mpv and VLC again (at launch, and after the settings change). */
export async function refreshExternalPlayers(): Promise<ExternalPlayersFound> {
  try {
    found = await api.findExternalPlayers();
  } catch {
    // keep what was found before
  }
  for (const l of [...listeners]) l();
  return found;
}

export function externalPlayersFound(): ExternalPlayersFound {
  return found;
}

/** The player a handoff would use, or null when none is found. */
export function externalPlayerName(): string | null {
  const pref = found.preferred;
  if (pref === "mpv") return found.mpv ? "mpv" : null;
  if (pref === "vlc") return found.vlc ? "VLC" : null;
  return found.mpv ? "mpv" : found.vlc ? "VLC" : null;
}

let handingOff = false;

/** Hands what plays (or failed) to the external player, a VOD title with its resume entry. */
export async function handOffToExternal(): Promise<void> {
  if (handingOff) return;
  handingOff = true;
  const resume = vodContinuity.handoffEntry();
  try {
    const st = await api.playExternal(null, resume);
    const from = resume && st.positionSec >= 1 ? ` from ${formatDurationSec(st.positionSec)}` : "";
    showToast(`Playing in ${st.player}${from}`, "ok");
  } catch (e) {
    showToast(`Could not open the external player: ${e}`, "error");
  } finally {
    handingOff = false;
  }
}
