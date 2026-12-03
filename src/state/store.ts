import { api } from "../api/tauri";
import type {
  ChannelGroup,
  ChannelItem,
  DisplaySettings,
  NameCleanupConfig,
  PlaybackSettings,
  PlayerTelemetry,
  ReminderItem,
  SourceSummary,
} from "../types";
import { defaultKeybindings, ShortcutAction } from "./shortcuts";

export type ActiveView = "live" | "quick-guide" | "epg" | "multiview" | "vod" | "search";
export type SettingsTab = "account" | "playback" | "guide" | "shortcuts" | "display";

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
  currentChannelId: string | null;
  prevChannelId: string | null;
  selectedGroupId: string; // "all" | "favorites" | "recent" | group.id
  telemetry: PlayerTelemetry;
  playback: PlaybackSettings;
  display: DisplaySettings;
  nameCleanup: NameCleanupConfig;
  keybindings: Record<ShortcutAction, string>;
  fullscreen: boolean;
  hudVisible: boolean;
  modalStack: string[];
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
  tracks: [],
};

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
    currentChannelId: null,
    prevChannelId: null,
    selectedGroupId: "all",
    telemetry: initialTelemetry,
    playback: {
      hwdec: "auto-safe",
      audioDevice: "auto",
      audioExclusive: false,
      audioPassthrough: false,
      deinterlace: "auto",
      defaultFormat: "ts",
      singleConnectionRelease: true,
      audioDelayMs: 0,
      pauseOnMinimize: false,
    },
    display: {
      textScale: 1.0,
      highContrast: false,
      safeZoneOverlay: false,
      hudTimeoutSec: 5,
      autoRefreshHours: 12,
    },
    nameCleanup: { countryPrefixes: true, prefixes: [] },
    keybindings: defaultKeybindings(),
    fullscreen: false,
    hudVisible: true,
    modalStack: [],
  };

  private listeners = new Set<Listener>();

  get(): AppStoreState {
    return this.state;
  }

  subscribe(fn: Listener): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  set(partial: Partial<AppStoreState>): void {
    this.state = { ...this.state, ...partial };
    this.applyBodyClasses();
    for (const fn of this.listeners) fn(this.state);
  }

  private applyBodyClasses(): void {
    const b = document.body;
    const playing =
      this.state.telemetry.state !== "idle" &&
      this.state.activeView !== "multiview";
    b.classList.toggle("video-active", playing);
    b.classList.toggle("no-video", !playing);
    b.classList.toggle("hud-hidden", !this.state.hudVisible && this.state.activeView === "live" && !this.state.drawerOpen);
    b.classList.toggle("high-contrast", this.state.display.highContrast);
    b.classList.toggle("is-fullscreen", this.state.fullscreen);
    document.documentElement.style.setProperty("--text-scale", String(this.state.display.textScale));
  }

  async reloadCatalogData(): Promise<void> {
    const [sources, groups, channels, recentIds, reminders, bundle] = await Promise.all([
      api.listSources(),
      api.listGroups(),
      api.listChannels(false),
      api.listRecentChannelIds(40),
      api.listReminders(),
      api.getSettingsBundle(),
    ]);

    const kb = { ...defaultKeybindings(), ...(bundle.keybindings || {}) } as Record<ShortcutAction, string>;
    this.set({
      sources,
      groups,
      channels,
      recentIds,
      reminders,
      playback: bundle.playback,
      display: bundle.display,
      nameCleanup: bundle.nameCleanup,
      keybindings: kb,
      currentChannelId: this.state.currentChannelId ?? bundle.lastChannelId,
      prevChannelId: this.state.prevChannelId ?? bundle.prevChannelId,
    });
  }

  pushModal(id: string): void {
    if (!this.state.modalStack.includes(id)) {
      this.set({ modalStack: [...this.state.modalStack, id] });
    }
  }

  popModal(id?: string): void {
    if (!id) {
      this.set({ modalStack: this.state.modalStack.slice(0, -1) });
    } else {
      this.set({ modalStack: this.state.modalStack.filter((m) => m !== id) });
    }
  }
}

export const store = new Store();
