import { api } from "../api/tauri";
import type {
  ChannelGroup,
  ChannelItem,
  DisplaySettings,
  NameCleanupConfig,
  PlaybackSettings,
  PlayerTelemetry,
  RecordingItem,
  ReminderItem,
  SettingsBundle,
  SourceSummary,
  UiPreferences,
} from "../types";
import { defaultKeybindings, ShortcutAction } from "./shortcuts";

export type ActiveView = "live" | "quick-guide" | "epg" | "multiview" | "vod" | "search";
export type SettingsTab = "account" | "playback" | "guide" | "shortcuts" | "display" | "about";

export interface AppStoreState {
  installerSetupMode: boolean;
  activeView: ActiveView;
  drawerOpen: boolean;
  settingsTab: SettingsTab;
  sources: SourceSummary[];
  groups: ChannelGroup[];
  channels: ChannelItem[];
  recentIds: string[];
  reminders: ReminderItem[];
  recordings: RecordingItem[];
  currentChannelId: string | null;
  prevChannelId: string | null;
  selectedGroupId: string; // "all" | "favorites" | "recent" | group.id
  telemetry: PlayerTelemetry;
  playback: PlaybackSettings;
  display: DisplaySettings;
  nameCleanup: NameCleanupConfig;
  keybindings: Record<ShortcutAction, string>;
  uiPrefs: UiPreferences;
  fullscreen: boolean;
  hudVisible: boolean;
  modalStack: string[];
  sleepTimerEndMs: number | null;
}

type Listener = (s: AppStoreState) => void;

const initialTelemetry: PlayerTelemetry = {
  state: "idle",
  channelId: null,
  title: "",
  paused: false,
  muted: false,
  volume: 100,
  timePos: 0,
  duration: 0,
  videoCodec: "",
  audioCodec: "",
  width: 0,
  height: 0,
  fps: 0,
  hwdec: "",
  audioChannels: "",
  formatLabel: "",
  errorMessage: "",
  problemKind: "",
  problemHint: "",
  problemHintShort: "",
  problemSourceId: "",
  streamInfoLines: [],
  videoBitrate: 0,
  bandwidth: 0,
  droppedFrames: 0,
  voConfigured: false,
  activeVo: "",
  tracks: [],
  isCatchup: false,
  catchupChannelId: null,
  catchupStartMs: 0,
  catchupStopMs: 0,
  catchupOffsetSec: 0,
  timeshiftActive: false,
  timeshiftBufferedSec: 0,
  timeshiftBehindLiveSec: 0,
  isRecordingChannel: false,
  reconnectAttempt: 0,
  reconnectMax: 6,
  canRetry: false,
};

const UI_PREFS_STORAGE_KEY = "echostream_ui_prefs_v1";
const VOD_LANG_STORAGE_KEY = "echostream_vod_lang";

function defaultUiPrefs(): UiPreferences {
  let fallbackLang = "all";
  try {
    fallbackLang = localStorage.getItem(VOD_LANG_STORAGE_KEY) || "all";
  } catch {
    // ignore
  }
  return {
    activeGroupPreset: null,
    liveSortMode: "custom",
    vodSortMode: "provider",
    vodLang: fallbackLang,
    vodSourceId: "",
    selectedGroupId: "all",
  };
}

function loadLocalUiPrefs(): UiPreferences {
  const defs = defaultUiPrefs();
  try {
    const raw = localStorage.getItem(UI_PREFS_STORAGE_KEY);
    if (!raw) return defs;
    const parsed = JSON.parse(raw) as Partial<UiPreferences>;
    return {
      activeGroupPreset: parsed.activeGroupPreset ?? defs.activeGroupPreset,
      liveSortMode: parsed.liveSortMode ?? defs.liveSortMode,
      vodSortMode: parsed.vodSortMode ?? defs.vodSortMode,
      vodLang: parsed.vodLang ?? defs.vodLang,
      vodSourceId: parsed.vodSourceId ?? defs.vodSourceId,
      selectedGroupId: parsed.selectedGroupId ?? defs.selectedGroupId,
    };
  } catch {
    return defs;
  }
}

function saveLocalUiPrefs(prefs: UiPreferences): void {
  try {
    localStorage.setItem(UI_PREFS_STORAGE_KEY, JSON.stringify(prefs));
    localStorage.setItem(VOD_LANG_STORAGE_KEY, prefs.vodLang || "all");
  } catch {
    // ignore localStorage errors
  }
}

function mergeUiPrefsFromBundle(bundle: SettingsBundle): UiPreferences {
  const local = loadLocalUiPrefs();
  const remote = bundle.uiPrefs || {};
  const merged: UiPreferences = {
    activeGroupPreset:
      bundle.activeGroupPreset !== undefined
        ? bundle.activeGroupPreset
        : remote.activeGroupPreset !== undefined
          ? remote.activeGroupPreset
          : local.activeGroupPreset,
    liveSortMode: remote.liveSortMode ?? local.liveSortMode,
    vodSortMode: remote.vodSortMode ?? local.vodSortMode,
    vodLang: remote.vodLang ?? local.vodLang,
    vodSourceId: remote.vodSourceId ?? local.vodSourceId,
    selectedGroupId: remote.selectedGroupId ?? local.selectedGroupId,
  };
  return merged;
}

const initialUiPrefs = loadLocalUiPrefs();

class Store {
  private state: AppStoreState = {
    installerSetupMode: false,
    activeView: "quick-guide",
    drawerOpen: false,
    settingsTab: "account",
    sources: [],
    groups: [],
    channels: [],
    recentIds: [],
    reminders: [],
    recordings: [],
    currentChannelId: null,
    prevChannelId: null,
    selectedGroupId: initialUiPrefs.selectedGroupId || "all",
    telemetry: initialTelemetry,
    playback: {
      hwdec: "d3d11va-copy,auto-safe,no",
      audioDevice: "auto",
      audioExclusive: false,
      audioPassthrough: false,
      deinterlace: "auto",
      defaultFormat: "ts",
      singleConnectionRelease: false,
      audioDelayMs: 0,
      pauseOnMinimize: false,
      bufferSizeMb: 64,
      networkTimeoutSec: 10,
      autoReconnect: true,
      aspectMode: "fit",
      preferredAudioLang: "",
      preferredSubLang: "",
      subtitlesDefaultOn: false,
      bufferPreset: "BALANCED",
      subFont: "",
      subFontSize: 48,
      subColor: "#FFFFFFFF",
    },
    display: {
      textScale: 1.0,
      highContrast: false,
      safeZoneOverlay: false,
      hudTimeoutSec: 5,
      autoRefreshHours: 6,
      globalEpgOffsetMinutes: 0,
      parentalLockSettings: false,
      parentalLockVod: false,
      inactivityTimeoutMin: 0,
    },
    nameCleanup: { countryPrefixes: false, prefixes: [] },
    keybindings: defaultKeybindings(),
    uiPrefs: initialUiPrefs,
    fullscreen: false,
    hudVisible: true,
    modalStack: [],
    sleepTimerEndMs: null,
  };

  private listeners = new Set<{ fn: Listener; keys?: Set<keyof AppStoreState> }>();
  private channelById = new Map<string, ChannelItem>();
  private modalClosers: { id: string; onClose?: () => void }[] = [];
  /** When the last catalogue reload started (a `catalog-updated` older than this is covered). */
  lastCatalogReloadAt = 0;

  get(): AppStoreState {
    return this.state;
  }

  getChannelById(id: string | null | undefined): ChannelItem | undefined {
    return id ? this.channelById.get(id) : undefined;
  }

  subscribe(fn: Listener, keys?: (keyof AppStoreState)[]): () => void {
    const entry = { fn, keys: keys ? new Set(keys) : undefined };
    this.listeners.add(entry);
    return () => this.listeners.delete(entry);
  }

  set(partial: Partial<AppStoreState>): void {
    const changed = new Set<keyof AppStoreState>();
    for (const k of Object.keys(partial) as (keyof AppStoreState)[]) {
      if (!Object.is(this.state[k], partial[k])) {
        changed.add(k);
      }
    }
    if (changed.size === 0) return;

    this.state = { ...this.state, ...partial };

    if (changed.has("selectedGroupId") && this.state.selectedGroupId !== this.state.uiPrefs.selectedGroupId) {
      const nextUiPrefs: UiPreferences = {
        ...this.state.uiPrefs,
        selectedGroupId: this.state.selectedGroupId,
      };
      this.state = { ...this.state, uiPrefs: nextUiPrefs };
      changed.add("uiPrefs");
      saveLocalUiPrefs(nextUiPrefs);
      void api.saveUiPrefs(nextUiPrefs).catch(() => {});
    }

    if (changed.has("channels")) {
      this.channelById.clear();
      for (const ch of this.state.channels) {
        this.channelById.set(ch.id, ch);
      }
    }

    if (
      changed.has("telemetry") ||
      changed.has("activeView") ||
      changed.has("hudVisible") ||
      changed.has("drawerOpen") ||
      changed.has("display") ||
      changed.has("fullscreen")
    ) {
      this.applyBodyClasses(changed.has("display"));
    }

    for (const sub of this.listeners) {
      if (!sub.keys) {
        sub.fn(this.state);
        continue;
      }
      for (const k of changed) {
        if (sub.keys.has(k)) {
          sub.fn(this.state);
          break;
        }
      }
    }
  }

  private applyBodyClasses(displayChanged: boolean): void {
    const b = document.body;
    const playing =
      this.state.telemetry.state !== "idle" ||
      this.state.activeView === "multiview";
    b.classList.toggle("video-active", playing);
    b.classList.toggle("no-video", !playing);
    b.classList.toggle("hud-hidden", !this.state.hudVisible && this.state.activeView === "live" && !this.state.drawerOpen);
    b.classList.toggle("high-contrast", this.state.display.highContrast);
    b.classList.toggle("is-fullscreen", this.state.fullscreen);
    if (displayChanged) {
      document.documentElement.style.setProperty("--text-scale", String(this.state.display.textScale));
    }
  }

  patchChannelEdit(
    channelRef: string,
    patch: Partial<
      Pick<
        ChannelItem,
        "isFavorite" | "favoriteOrder" | "isHidden" | "customName" | "displayName" | "groupOrder" | "isLocked"
      >
    >
  ): void {
    let updated = false;
    const nextChannels = this.state.channels.map((ch) => {
      if (ch.channelRef !== channelRef) return ch;
      updated = true;
      return { ...ch, ...patch };
    });
    if (updated) {
      this.set({ channels: nextChannels });
    }
  }

  patchChannelOrders(scope: "favorite" | "group", orderedRefs: string[]): void {
    const orderMap = new Map<string, number>();
    orderedRefs.forEach((ref, idx) => orderMap.set(ref, idx));
    let updated = false;
    const nextChannels = this.state.channels.map((ch) => {
      const idx = orderMap.get(ch.channelRef);
      if (idx === undefined) return ch;
      updated = true;
      return scope === "favorite" ? { ...ch, favoriteOrder: idx } : { ...ch, groupOrder: idx };
    });
    if (updated) {
      this.set({ channels: nextChannels });
    }
  }

  upsertReminder(reminder: ReminderItem): void {
    const idx = this.state.reminders.findIndex((r) => r.id === reminder.id);
    const next =
      idx >= 0
        ? this.state.reminders.map((r, i) => (i === idx ? reminder : r))
        : [...this.state.reminders, reminder];
    this.set({ reminders: next });
  }

  removeReminder(id: string): void {
    const next = this.state.reminders.filter((r) => r.id !== id);
    if (next.length !== this.state.reminders.length) {
      this.set({ reminders: next });
    }
  }

  markReminderFiredLocal(id: string): void {
    let updated = false;
    const next = this.state.reminders.map((r) => {
      if (r.id !== id || r.fired) return r;
      updated = true;
      return { ...r, fired: true };
    });
    if (updated) {
      this.set({ reminders: next });
    }
  }

  upsertRecording(rec: RecordingItem): void {
    const idx = this.state.recordings.findIndex((r) => r.id === rec.id);
    const next =
      idx >= 0
        ? this.state.recordings.map((r, i) => (i === idx ? rec : r))
        : [...this.state.recordings, rec];
    this.set({ recordings: next });
  }

  removeRecording(id: string): void {
    const next = this.state.recordings.filter((r) => r.id !== id);
    if (next.length !== this.state.recordings.length) {
      this.set({ recordings: next });
    }
  }

  recordRecentChannel(channelId: string): void {
    const next = [channelId, ...this.state.recentIds.filter((id) => id !== channelId)].slice(0, 40);
    this.set({ recentIds: next });
  }

  updateUiPrefs(patch: Partial<UiPreferences>): void {
    const next: UiPreferences = { ...this.state.uiPrefs, ...patch };
    saveLocalUiPrefs(next);
    void api.saveUiPrefs(next).catch(() => {});
    this.set({
      uiPrefs: next,
      ...(patch.selectedGroupId !== undefined ? { selectedGroupId: patch.selectedGroupId } : {}),
    });
  }

  async hydrateSettingsAndPrefs(): Promise<void> {
    const bundle = await api.getSettingsBundle();
    const kb = { ...defaultKeybindings(), ...(bundle.keybindings || {}) } as Record<ShortcutAction, string>;
    const uiPrefs = mergeUiPrefsFromBundle(bundle);
    saveLocalUiPrefs(uiPrefs);
    this.set({
      playback: bundle.playback,
      display: bundle.display,
      nameCleanup: bundle.nameCleanup,
      keybindings: kb,
      uiPrefs,
      selectedGroupId: uiPrefs.selectedGroupId || "all",
      currentChannelId: this.state.currentChannelId ?? bundle.lastChannelId,
      prevChannelId: this.state.prevChannelId ?? bundle.prevChannelId,
    });
    this.applyBodyClasses(true);
  }

  async reloadCatalogData(): Promise<void> {
    this.lastCatalogReloadAt = Date.now();
    const activeChannelId = this.state.currentChannelId ?? this.state.telemetry.channelId;
    const [sources, groups, channels, recentIds, reminders, recordings, bundle] = await Promise.all([
      api.listSources(),
      api.listGroups(),
      api.listChannels(false),
      api.listRecentChannelIds(40),
      api.listReminders(),
      api.listRecordings().catch(() => []),
      api.getSettingsBundle(),
    ]);

    const kb = { ...defaultKeybindings(), ...(bundle.keybindings || {}) } as Record<ShortcutAction, string>;
    const uiPrefs = mergeUiPrefsFromBundle(bundle);
    const curSel = uiPrefs.selectedGroupId || this.state.selectedGroupId || "all";
    const isSpecialGroup = curSel === "all" || curSel === "favorites" || curSel === "recent";
    const hasVisibleGroup = groups.some((g) => g.id === curSel && !g.isHidden);
    const validSelectedGroupId = isSpecialGroup || hasVisibleGroup ? curSel : "all";
    if (validSelectedGroupId !== uiPrefs.selectedGroupId) {
      uiPrefs.selectedGroupId = validSelectedGroupId;
    }
    saveLocalUiPrefs(uiPrefs);

    this.set({
      sources,
      groups,
      channels,
      recentIds,
      reminders,
      recordings,
      playback: bundle.playback,
      display: bundle.display,
      nameCleanup: bundle.nameCleanup,
      keybindings: kb,
      uiPrefs,
      selectedGroupId: validSelectedGroupId,
      currentChannelId: activeChannelId ?? this.state.currentChannelId ?? bundle.lastChannelId,
      prevChannelId: this.state.prevChannelId ?? bundle.prevChannelId,
    });
  }

  pushModal(id: string, onClose?: () => void): void {
    this.modalClosers = this.modalClosers.filter((m) => m.id !== id);
    this.modalClosers.push({ id, onClose });
    this.set({ modalStack: this.modalClosers.map((m) => m.id) });
  }

  popModal(id?: string): void {
    if (!id) {
      this.modalClosers.pop();
    } else {
      this.modalClosers = this.modalClosers.filter((m) => m.id !== id);
    }
    this.set({ modalStack: this.modalClosers.map((m) => m.id) });
  }

  closeTopModal(): boolean {
    if (this.modalClosers.length === 0) return false;
    const top = this.modalClosers.pop()!;
    this.set({ modalStack: this.modalClosers.map((m) => m.id) });
    top.onClose?.();
    return true;
  }

  hasActiveModal(): boolean {
    return this.state.modalStack.length > 0;
  }
}

export const store = new Store();
