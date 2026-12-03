import { invoke } from "@tauri-apps/api/core";
import { listen, UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type {
  ChannelGroup,
  ChannelItem,
  ConnectionTestResult,
  DisplaySettings,
  EditSessionInfo,
  EpgProgram,
  NameCleanupConfig,
  PairingPollResponse,
  PairingSessionInfo,
  ParentalStatus,
  ParsedEditBatch,
  PinVerifyResult,
  PlaybackSettings,
  PlayerTelemetry,
  ReminderItem,
  SettingsBundle,
  SourceSummary,
  VideoRect,
  VodCategory,
  VodMovieDetail,
  VodResumeEntry,
  VodSeriesDetail,
  VodTitle,
  VodWatchlistEntry,
} from "../types";

export const api = {
  isInstallerSetupMode: () => invoke<boolean>("is_installer_setup_mode"),
  finishInstallerSetup: () => invoke<void>("finish_installer_setup"),

  listSources: () => invoke<SourceSummary[]>("list_sources"),
  testXtreamConnection: (server: string, username: string, password: string) =>
    invoke<ConnectionTestResult>("test_xtream_connection_cmd", { server, username, password }),
  addXtreamSource: (name: string, server: string, username: string, password: string, makePrimary: boolean) =>
    invoke<SourceSummary>("add_xtream_source", { name, server, username, password, makePrimary }),
  addM3uSource: (name: string, playlistUrl: string, epgUrl: string, makePrimary: boolean) =>
    invoke<SourceSummary>("add_m3u_source", { name, playlistUrl, epgUrl, makePrimary }),
  updateSource: (sourceId: string, name: string, epgOffsetMinutes: number, userAgent: string, referrer: string) =>
    invoke<SourceSummary>("update_source", { sourceId, name, epgOffsetMinutes, userAgent, referrer }),
  toggleSourceActive: (sourceId: string, active: boolean) =>
    invoke<void>("toggle_source_active", { sourceId, active }),
  setSourcePrimary: (sourceId: string) =>
    invoke<void>("set_source_primary", { sourceId }),
  deleteSource: (sourceId: string) =>
    invoke<void>("delete_source", { sourceId }),
  refreshSourceCatalog: (sourceId: string) =>
    invoke<SourceSummary>("refresh_source_catalog", { sourceId }),

  listGroups: (sourceId?: string) =>
    invoke<ChannelGroup[]>("list_groups", { sourceId: sourceId ?? null }),
  setGroupHidden: (groupId: string, hidden: boolean) =>
    invoke<void>("set_group_hidden", { groupId, hidden }),
  applyGroupPreset: (preset: string, sourceId?: string) =>
    invoke<void>("apply_group_preset", { preset, sourceId: sourceId ?? null }),

  listChannels: (includeHiddenGroups = false) =>
    invoke<ChannelItem[]>("list_channels", { includeHiddenGroups }),
  saveChannelEdit: (edit: {
    channelRef: string;
    isFavorite?: boolean;
    favoriteOrder?: number;
    isHidden?: boolean;
    customName?: string;
    groupOrder?: number;
    isLocked?: boolean;
  }) => invoke<void>("save_channel_edit", { edit }),
  listRecentChannelIds: (limit = 40) =>
    invoke<string[]>("list_recent_channel_ids", { limit }),

  queryEpgWindow: (tvgIds: string[], fromMs: number, toMs: number) =>
    invoke<EpgProgram[]>("query_epg_window", { tvgIds, fromMs, toMs }),
  searchEpg: (query: string, limit = 60) =>
    invoke<EpgProgram[]>("search_epg", { query, limit }),

  listReminders: () => invoke<ReminderItem[]>("list_reminders"),
  addReminder: (reminder: ReminderItem) => invoke<void>("add_reminder", { reminder }),
  deleteReminder: (id: string) => invoke<void>("delete_reminder", { id }),

  playChannel: (channelId: string) => invoke<void>("play_channel", { channelId }),
  playCatchup: (channelId: string, programTitle: string, startUtcMs: number, stopUtcMs: number) =>
    invoke<void>("play_catchup", { channelId, programTitle, startUtcMs, stopUtcMs }),
  playVodMovie: (sourceId: string, vodId: string, title: string, ext: string, resumeSec?: number) =>
    invoke<void>("play_vod_movie", { sourceId, vodId, title, ext, resumeSec: resumeSec ?? null }),
  playVodEpisode: (sourceId: string, episodeId: string, title: string, ext: string, resumeSec?: number) =>
    invoke<void>("play_vod_episode", { sourceId, episodeId, title, ext, resumeSec: resumeSec ?? null }),
  stopPlayback: () => invoke<void>("stop_playback"),
  togglePause: () => invoke<boolean>("toggle_pause"),
  toggleMute: () => invoke<boolean>("toggle_mute"),
  setVolume: (volume: number) => invoke<void>("set_volume", { volume }),
  seekRelative: (deltaSec: number) => invoke<void>("seek_relative", { deltaSec }),
  seekAbsolute: (positionSec: number) => invoke<void>("seek_absolute", { positionSec }),
  selectTrack: (kind: "audio" | "sub", id: number) => invoke<void>("select_track", { kind, id }),
  getTelemetry: () => invoke<PlayerTelemetry>("get_telemetry"),
  getPlayerLogs: () => invoke<string[]>("get_player_logs"),
  syncVideoBounds: () => invoke<void>("sync_video_bounds"),

  setMultiviewTile: (index: number, rect: VideoRect, channelId: string) =>
    invoke<void>("set_multiview_tile", { index, rect, channelId }),
  updateMultiviewRects: (rects: VideoRect[]) =>
    invoke<void>("update_multiview_rects", { rects }),
  setMultiviewAudioTile: (index: number) =>
    invoke<void>("set_multiview_audio_tile", { index }),
  stopMultiview: () => invoke<void>("stop_multiview"),

  fetchVodCategories: (sourceId: string, isSeries: boolean) =>
    invoke<VodCategory[]>("fetch_vod_categories_cmd", { sourceId, isSeries }),
  fetchVodTitles: (sourceId: string, categoryId: string, isSeries: boolean) =>
    invoke<VodTitle[]>("fetch_vod_titles_cmd", { sourceId, categoryId, isSeries }),
  fetchMovieDetail: (sourceId: string, vodId: string) =>
    invoke<VodMovieDetail>("fetch_movie_detail_cmd", { sourceId, vodId }),
  fetchSeriesDetail: (sourceId: string, seriesId: string) =>
    invoke<VodSeriesDetail>("fetch_series_detail_cmd", { sourceId, seriesId }),
  saveVodResume: (entry: VodResumeEntry) => invoke<void>("save_vod_resume", { entry }),
  getVodResume: (itemKey: string) => invoke<VodResumeEntry | null>("get_vod_resume", { itemKey }),
  toggleWatchlist: (entry: VodWatchlistEntry) => invoke<boolean>("toggle_watchlist", { entry }),
  listWatchlist: () => invoke<VodWatchlistEntry[]>("list_watchlist"),

  startRelayPairing: () => invoke<PairingSessionInfo>("start_relay_pairing"),
  pollRelayPairing: (baseUrl: string, pairingId: string, key: string) =>
    invoke<PairingPollResponse>("poll_relay_pairing", { baseUrl, pairingId, key }),

  startRemoteEditSession: () => invoke<EditSessionInfo>("start_remote_edit_session"),
  pollRemoteEditChanges: (baseUrl: string, sessionId: string, key: string, tvToken: string, after: number) =>
    invoke<ParsedEditBatch[]>("poll_remote_edit_changes", { baseUrl, sessionId, key, tvToken, after }),
  ackRemoteEditChange: (baseUrl: string, sessionId: string, tvToken: string, n: number, outcome: string) =>
    invoke<void>("ack_remote_edit_change", { baseUrl, sessionId, tvToken, n, outcome }),
  endRemoteEditSession: (baseUrl: string, sessionId: string, tvToken: string) =>
    invoke<void>("end_remote_edit_session", { baseUrl, sessionId, tvToken }),
  applyRemoteEditBatch: (ops: unknown[]) => invoke<number>("apply_remote_edit_batch", { ops }),

  getSettingsBundle: () => invoke<SettingsBundle>("get_settings_bundle"),
  savePlaybackSettings: (settings: PlaybackSettings) =>
    invoke<void>("save_playback_settings", { settings }),
  saveDisplaySettings: (settings: DisplaySettings) =>
    invoke<void>("save_display_settings", { settings }),
  saveNameCleanup: (config: NameCleanupConfig) =>
    invoke<void>("save_name_cleanup", { config }),
  saveKeybindings: (keybindings: Record<string, string>) =>
    invoke<void>("save_keybindings", { keybindings }),

  getParentalStatus: () => invoke<ParentalStatus>("get_parental_status"),
  setParentalPin: (newPin: string, currentPin?: string) =>
    invoke<void>("set_parental_pin", { newPin, currentPin: currentPin ?? null }),
  clearParentalPin: (currentPin: string) =>
    invoke<void>("clear_parental_pin", { currentPin }),
  verifyParentalPin: (pin: string) =>
    invoke<PinVerifyResult>("verify_parental_pin", { pin }),

  exportBackupV2Json: () => invoke<string>("export_backup_v2_json"),
  importBackupV2Json: (jsonText: string) =>
    invoke<number>("import_backup_v2_json", { jsonText }),

  onTelemetry: (cb: (t: PlayerTelemetry) => void): Promise<UnlistenFn> =>
    listen<PlayerTelemetry>("player-telemetry", (ev) => cb(ev.payload)),

  win: () => getCurrentWindow(),
};
