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

export type ActiveView = "live" | "quick-guide" | "epg" | "multiview" | "vod" | "search" | "downloads";
export type SettingsTab = "account" | "playback" | "guide" | "shortcuts" | "display" | "about";

export interface AppStoreState {
  installerSetupMode: boolean;
  activeView: ActiveView;
  drawerOpen: boolean;
  settingsTab: SettingsTab;
  sources: SourceSummary[];
  groups: ChannelGroup[];
  channels: ChannelItem[];
  /** `channels` holds only the first rows while the full list loads at launch (P3-05). */
  channelsPartial: boolean;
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

/** `changed`: the keys this update changed, for a subscriber that can skip some updates. */
type Listener = (s: AppStoreState, changed: ReadonlySet<keyof AppStoreState>) => void;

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
    channelsPartial: false,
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
  /** Set when `channelById` already matches the next `channels` update (P3-05). */
  private channelMapPatched = false;
  /** Category toggles run one at a time, each on the list the previous one left (P3-05). */
  private groupToggles: Promise<void> = Promise.resolve();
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

    const mapPatched = this.channelMapPatched;
    this.channelMapPatched = false;
    if (changed.has("channels") && !mapPatched) {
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
        sub.fn(this.state, changed);
        continue;
      }
      for (const k of changed) {
        if (sub.keys.has(k)) {
          sub.fn(this.state, changed);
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

  /**
   * Hides or shows one category without reloading every channel (P3-05). The channel list holds
   * the channels of shown categories plus the favourites of hidden ones, as `list_channels`
   * returns it: hiding drops the category's other channels, showing merges in the category's
   * own list by `listOrder`. Clears the active preset, as the backend does.
   */
  setGroupHidden(groupId: string, hidden: boolean): Promise<void> {
    const run = this.groupToggles.then(() => this.applyGroupHidden(groupId, hidden));
    this.groupToggles = run.catch(() => {});
    return run;
  }

  private async applyGroupHidden(groupId: string, hidden: boolean): Promise<void> {
    await this.whenChannelsComplete();
    const write = api.setGroupHidden(groupId, hidden);
    if (!hidden) {
      // The category's own list does not depend on the write: both run at once.
      const [, added] = await Promise.all([write, api.listGroupChannels(groupId)]);
      this.patchGroupVisibility(groupId, false, added);
      return;
    }
    // Hiding needs nothing from the backend: the list changes now and the write lands after it.
    // If the write fails, the store is reloaded from the database before the error is passed on.
    write.catch(() => {});
    this.patchGroupVisibility(groupId, true, []);
    try {
      await write;
    } catch (err) {
      await this.reloadCatalogData().catch(() => {});
      throw err;
    }
  }

  private patchGroupVisibility(groupId: string, hidden: boolean, added: ChannelItem[]): void {
    const s = this.state;
    const groups = s.groups.map((g) => (g.id === groupId ? { ...g, isHidden: hidden } : g));
    // The id map changes by this category's channels only; patched here instead of rebuilt.
    const byId = this.channelById;
    const channels = hidden
      ? s.channels.filter((c) => c.groupId !== groupId || c.isFavorite || !byId.delete(c.id))
      : mergeByListOrder(
          s.channels.filter((c) => c.groupId !== groupId || !byId.delete(c.id)),
          added
        );
    for (const c of added) byId.set(c.id, c);
    this.channelMapPatched = true;
    const selectedGroupId = hidden && s.selectedGroupId === groupId ? "all" : s.selectedGroupId;
    const uiPrefs: UiPreferences = { ...s.uiPrefs, activeGroupPreset: null, selectedGroupId };
    saveLocalUiPrefs(uiPrefs);
    void api.saveUiPrefs(uiPrefs).catch(() => {});
    this.set({ groups, channels, uiPrefs, selectedGroupId });
  }

  /** Resolves once `channels` holds the full list (P3-05). */
  whenChannelsComplete(): Promise<void> {
    if (!this.state.channelsPartial) return Promise.resolve();
    return new Promise((resolve) => {
      const off = this.subscribe((st) => {
        if (st.channelsPartial) return;
        off();
        resolve();
      }, ["channelsPartial"]);
    });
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

  /**
   * Loads sources, categories, channels and settings. With `firstWindow` (launch), the first rows
   * are shown before the full channel list arrives (P3-05): the selected category's channels, or
   * the top of the list in its own order; `channelsPartial` is set until the full list lands.
   * The promise resolves once the full list is in the store.
   */
  async reloadCatalogData(opts: { firstWindow?: boolean; includeSettings?: boolean } = {}): Promise<void> {
    this.lastCatalogReloadAt = Date.now();
    const activeChannelId = this.state.currentChannelId ?? this.state.telemetry.channelId;
    const fullList = api.listChannels(false);
    fullList.catch(() => {}); // awaited below; not left unhandled if the settings calls fail first
    const liveSources = api.listSources();
    liveSources.catch(() => {});
    const rest = Promise.all([
      api.listGroups(),
      api.listRecentChannelIds(40),
      api.listReminders(),
      api.listRecordings().catch(() => [] as RecordingItem[]),
      // At boot the settings were just loaded by `hydrateSettingsAndPrefs`: reuse them (P3-18).
      opts.includeSettings === false ? Promise.resolve(this.settingsFromState()) : api.getSettingsBundle(),
    ]);
    rest.catch(() => {});
    const sel0 = this.state.selectedGroupId;
    const customOrder = (this.state.uiPrefs.liveSortMode || "custom") === "custom";
    const firstWindow =
      !opts.firstWindow || this.state.channels.length > 0 || sel0 === "favorites" || sel0 === "recent"
        ? null
        : sel0 === "all"
          ? customOrder
            ? api.listChannelsWindow(null, FIRST_WINDOW_ROWS)
            : null
          : api.listChannelsWindow(sel0, 0);
    if (firstWindow) {
      // The first paint needs only categories, recent channels, settings and the source
      // counts stored at the last refresh; live counts, reminders and recordings follow.
      const [storedSources, groups, recentIds, bundle, rows] = await Promise.all([
        api.listSources(true).catch(() => liveSources),
        rest.then((r) => r[0]),
        rest.then((r) => r[1]),
        rest.then((r) => r[4]),
        firstWindow.catch(() => null),
      ]).catch(() => [null, [], [], null, null] as const);
      const shown =
        rows !== null && bundle !== null && storedSources !== null && this.selectedGroupAfterReload(groups, bundle) === sel0;
      if (shown) {
        const s = this.state;
        this.applyCatalog([storedSources, groups, recentIds, s.reminders, s.recordings, bundle], rows, true, activeChannelId);
      }
      let channels: ChannelItem[];
      let sources: SourceSummary[];
      let r: Awaited<typeof rest>;
      try {
        [channels, sources, r] = await Promise.all([fullList, liveSources, rest]);
      } catch (err) {
        if (this.state.channelsPartial) this.set({ channelsPartial: false });
        throw err;
      }
      if (shown) this.set({ channels, sources, reminders: r[2], recordings: r[3], channelsPartial: false });
      else this.applyCatalog([sources, ...r], channels, false, activeChannelId);
      return;
    }
    const [sources, r, channels] = await Promise.all([liveSources, rest, fullList]);
    this.applyCatalog([sources, ...r], channels, false, activeChannelId);
  }

  /** The settings already in the store, in the shape `get_settings_bundle` returns (P3-18). */
  private settingsFromState(): SettingsBundle {
    const s = this.state;
    return {
      playback: s.playback,
      display: s.display,
      nameCleanup: s.nameCleanup,
      keybindings: s.keybindings,
      lastChannelId: s.currentChannelId,
      prevChannelId: s.prevChannelId,
      activeGroupPreset: s.uiPrefs.activeGroupPreset ?? null,
      uiPrefs: s.uiPrefs,
    };
  }

  /** The selection `applyCatalog` will keep for these categories and settings. */
  private selectedGroupAfterReload(groups: ChannelGroup[], bundle: SettingsBundle): string {
    const curSel = mergeUiPrefsFromBundle(bundle).selectedGroupId || this.state.selectedGroupId || "all";
    const isSpecialGroup = curSel === "all" || curSel === "favorites" || curSel === "recent";
    return isSpecialGroup || groups.some((g) => g.id === curSel && !g.isHidden) ? curSel : "all";
  }

  private applyCatalog(
    [sources, groups, recentIds, reminders, recordings, bundle]: [
      SourceSummary[],
      ChannelGroup[],
      string[],
      ReminderItem[],
      RecordingItem[],
      SettingsBundle,
    ],
    channels: ChannelItem[],
    partial: boolean,
    activeChannelId: string | null
  ): void {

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
      channelsPartial: partial,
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

/** Rows shown at launch before the full channel list arrives (P3-05). */
const FIRST_WINDOW_ROWS = 200;

/** Merges two lists that are each in `listOrder` order into one (P3-05). */
function mergeByListOrder(a: ChannelItem[], b: ChannelItem[]): ChannelItem[] {
  if (b.length === 0) return a;
  const out: ChannelItem[] = new Array(a.length + b.length);
  let i = 0;
  let j = 0;
  let k = 0;
  while (i < a.length && j < b.length) out[k++] = a[i].listOrder <= b[j].listOrder ? a[i++] : b[j++];
  while (i < a.length) out[k++] = a[i++];
  while (j < b.length) out[k++] = b[j++];
  return out;
}

export const store = new Store();
