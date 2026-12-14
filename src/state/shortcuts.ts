export type ShortcutAction =
  | "playPause"
  | "fullscreen"
  | "mute"
  | "quickGuide"
  | "fullEpg"
  | "multiview"
  | "vod"
  | "search"
  | "settings"
  | "lastChannel"
  | "channelUp"
  | "channelDown"
  | "volumeUp"
  | "volumeDown"
  | "favorite"
  | "safeZone"
  | "stopVod"
  | "back";

export interface ShortcutMeta {
  action: ShortcutAction;
  label: string;
  defaultKey: string;
}

export const SHORTCUT_DEFS: ShortcutMeta[] = [
  { action: "playPause", label: "Play / Pause", defaultKey: "Space" },
  { action: "fullscreen", label: "Toggle Fullscreen", defaultKey: "KeyF" },
  { action: "mute", label: "Mute / Unmute", defaultKey: "KeyM" },
  { action: "quickGuide", label: "Quick Guide Overlay", defaultKey: "KeyG" },
  { action: "fullEpg", label: "Full EPG Grid", defaultKey: "KeyE" },
  { action: "multiview", label: "Multi-View Grid", defaultKey: "KeyW" },
  { action: "vod", label: "On-Demand (VOD)", defaultKey: "KeyV" },
  { action: "search", label: "Search", defaultKey: "Slash" },
  { action: "settings", label: "Settings Drawer", defaultKey: "Comma" },
  { action: "lastChannel", label: "Last Channel", defaultKey: "KeyL" },
  { action: "channelUp", label: "Channel Up", defaultKey: "PageUp" },
  { action: "channelDown", label: "Channel Down", defaultKey: "PageDown" },
  { action: "volumeUp", label: "Volume Up", defaultKey: "Equal" },
  { action: "volumeDown", label: "Volume Down", defaultKey: "Minus" },
  { action: "favorite", label: "Toggle Favorite", defaultKey: "KeyB" },
  { action: "safeZone", label: "Toggle 5% Safe-Zone Grid", defaultKey: "KeyS" },
  // P3-21: was a fixed KeyS, which also toggled the safe-zone grid's key during VOD playback.
  { action: "stopVod", label: "Stop VOD (back to details)", defaultKey: "KeyX" },
  { action: "back", label: "Back / Close Overlay", defaultKey: "Escape" },
];

export function defaultKeybindings(): Record<ShortcutAction, string> {
  const out = {} as Record<ShortcutAction, string>;
  for (const def of SHORTCUT_DEFS) {
    out[def.action] = def.defaultKey;
  }
  return out;
}

export function formatKeyCode(code: string): string {
  if (!code) return "Unbound";
  return code
    .replace(/^Key/, "")
    .replace(/^Digit/, "")
    .replace("Space", "Space")
    .replace("Slash", "/")
    .replace("Comma", ",")
    .replace("Equal", "+")
    .replace("Minus", "-")
    .replace("PageUp", "PgUp")
    .replace("PageDown", "PgDn")
    .replace("Escape", "Esc");
}
