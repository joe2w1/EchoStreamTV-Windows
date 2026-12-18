import { Channel, invoke } from "@tauri-apps/api/core";
import { listen, UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type {
  AudioDeviceInfo,
  PlayedCopy,
  TitleSources,
  VodSourceFallbackEvent,
  TmdbCacheStats,
  TmdbEnrichOutcome,
  TmdbEnrichRequest,
  TmdbSettingsInput,
  TmdbSettingsView,
  DownloadItem,
  DownloadProgress,
  EnqueueDownloadInput,
  EnqueueDownloadResult,
  CatalogStats,
  ChannelGroup,
  ChannelItem,
  ConnectionTestResult,
  DisplaySettings,
  JobEvent,
  CatalogUpdated,
  StartupStatus,
  EditSessionInfo,
  EpgChannelHit,
  EpgMapping,
  EpgProgram,
  MultiViewPersistedState,
  MultiViewSlotStatusInfo,
  NameCleanupConfig,
  PairingPollResponse,
  PairingSessionInfo,
  ParentalStatus,
  ParsedEditBatch,
  PinVerifyResult,
  PlaybackSettings,
  PlayerTelemetry,
  RecordingItem,
  RecordingProgress,
  RepeatRule,
  ReminderItem,
  ScheduleRecordingInput,
  SettingsBundle,
  SourceSummary,
  UiPreferences,
  UnifiedSearchResults,
  VideoRect,
  VodCategory,
  VodLanguageCount,
  VodMovieDetail,
  VodResumeEntry,
  VodSeriesDetail,
  VodTitle,
  VodTitlePage,
  VodWatchlistEntry,
  ExternalEnded,
  ExternalPlayerSettings,
  ExternalPlayersFound,
  ExternalStatus,
} from "../types";

export const api = {
  /** Answers while the database is still being updated, unlike every command below (P2-24). */
  startupStatus: () => invoke<StartupStatus>("startup_status"),
  onStartupProgress: (cb: (s: StartupStatus) => void): Promise<UnlistenFn> =>
    listen<StartupStatus>("startup-progress", (ev) => cb(ev.payload)),
  isInstallerSetupMode: () => invoke<boolean>("is_installer_setup_mode"),
  perfLaunchReady: () => invoke<void>("perf_launch_ready"),
  finishInstallerSetup: () => invoke<void>("finish_installer_setup"),

  /** Live counts, or (`storedCounts`) those stored at the last refresh, for the first paint (P3-05). */
  listSources: (storedCounts = false) =>
    invoke<SourceSummary[]>("list_sources", storedCounts ? { storedCounts: true } : {}),
  testXtreamConnection: (server: string, username: string, password: string) =>
    invoke<ConnectionTestResult>("test_xtream_connection_cmd", { server, username, password }),
  addXtreamSource: (name: string, server: string, username: string, password: string, makePrimary: boolean) =>
    invoke<SourceSummary>("add_xtream_source", { name, server, username, password, makePrimary }),
  addM3uSource: (name: string, playlistUrl: string, epgUrl: string, makePrimary: boolean) =>
    invoke<SourceSummary>("add_m3u_source", { name, playlistUrl, epgUrl, makePrimary }),
  updateSource: (sourceId: string, name: string, epgOffsetMinutes: number, userAgent: string, referrer: string) =>
    invoke<SourceSummary>("update_source", { sourceId, name, epgOffsetMinutes, userAgent, referrer }),
  updateSourceEpgUrl: (sourceId: string, epgUrl: string) =>
    invoke<SourceSummary>("update_source_epg_url", { sourceId, epgUrl }),
  // P4-12: guide channels matched by hand.
  listEpgMappings: () => invoke<EpgMapping[]>("list_epg_mappings"),
  setEpgMapping: (channelRef: string, epgSourceId: string, epgChannelId: string) =>
    invoke<void>("set_epg_mapping", { channelRef, epgSourceId, epgChannelId }),
  deleteEpgMapping: (channelRef: string) => invoke<boolean>("delete_epg_mapping", { channelRef }),
  searchEpgChannels: (query: string, limit?: number) =>
    invoke<EpgChannelHit[]>("search_epg_channels", { query, limit }),
  refreshSourceGuide: (sourceId: string) => invoke<void>("refresh_source_guide", { sourceId }),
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
  listGroupChannels: (groupId: string) => invoke<ChannelItem[]>("list_group_channels", { groupId }),
  /** First rows at launch (P3-05): one category's channels, or the first `limit` of the list. */
  listChannelsWindow: (groupId: string | null, limit: number) =>
    invoke<ChannelItem[]>("list_channels_window", { groupId, limit }),
  listHiddenChannels: () => invoke<ChannelItem[]>("list_hidden_channels"),
  unhideAllChannelsAndGroups: () => invoke<number>("unhide_all_channels_and_groups"),
  getCatalogStats: () => invoke<CatalogStats>("get_catalog_stats"),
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
  reorderChannels: (scope: "favorite" | "group", orderedRefs: string[]) =>
    invoke<void>("reorder_channels", { scope, orderedRefs }),

  /** With `requestId`, a newer search stops this one in the backend; it then rejects (P3-04). */
  unifiedSearch: (query: string, vodLanguages?: string[], limitPerKind?: number, requestId?: number) =>
    invoke<UnifiedSearchResults>("unified_search", {
      query,
      vodLanguages: vodLanguages ?? null,
      limitPerKind: limitPerKind ?? null,
      requestId: requestId ?? null,
    }),

  // At most 100 channels' keys (4 each) per call, so one long request does not hold the IPC
  // channel and its reply stays small (P2-17).
  queryEpgWindow: async (tvgIds: string[], fromMs: number, toMs: number, marginMs?: number): Promise<EpgProgram[]> => {
    const out: EpgProgram[] = [];
    for (let i = 0; i === 0 || i < tvgIds.length; i += 400) {
      out.push(
        ...(await invoke<EpgProgram[]>("query_epg_window", {
          tvgIds: tvgIds.slice(i, i + 400),
          fromMs,
          toMs,
          marginMs: marginMs ?? null,
        }))
      );
    }
    return out;
  },
  fetchChannelEpgFallback: (channelId: string, mode: "short" | "table", fromMs?: number, toMs?: number) =>
    invoke<EpgProgram[]>("fetch_channel_epg_fallback", {
      channelId,
      mode,
      fromMs: fromMs ?? null,
      toMs: toMs ?? null,
    }),
  searchEpg: (query: string, limit = 60) =>
    invoke<EpgProgram[]>("search_epg", { query, limit }),

  listReminders: () => invoke<ReminderItem[]>("list_reminders"),
  addReminder: (reminder: ReminderItem) => invoke<void>("add_reminder", { reminder }),
  deleteReminder: (id: string) => invoke<void>("delete_reminder", { id }),
  markReminderFired: (id: string) => invoke<void>("mark_reminder_fired", { id }),

  playChannel: (channelId: string) => invoke<void>("play_channel", { channelId }),
  playCatchup: (channelId: string, programTitle: string, startUtcMs: number, stopUtcMs: number) =>
    invoke<void>("play_catchup", { channelId, programTitle, startUtcMs, stopUtcMs }),
  /** Plays the movie's preferred copy when it has one (P4-21), with its other copies to fall back to. */
  playVodMovie: (sourceId: string, vodId: string, title: string, ext: string, resumeSec?: number) =>
    invoke<PlayedCopy>("play_vod_movie", { sourceId, vodId, title, ext, resumeSec: resumeSec ?? null }),
  vodTitleSources: (sourceId: string, vodId: string) => invoke<TitleSources>("vod_title_sources", { sourceId, vodId }),
  setVodSourcePin: (sourceId: string, vodId: string, pinned: boolean) =>
    invoke<TitleSources>("set_vod_source_pin", { sourceId, vodId, pinned }),
  onVodSourceFallback: (cb: (ev: VodSourceFallbackEvent) => void): Promise<UnlistenFn> =>
    listen<VodSourceFallbackEvent>("vod-source-fallback", (ev) => cb(ev.payload)),
  playVodEpisode: (
    sourceId: string,
    episodeId: string,
    title: string,
    ext: string,
    resumeSec?: number,
    seriesId?: string,
  ) =>
    invoke<void>("play_vod_episode", {
      sourceId,
      episodeId,
      title,
      ext,
      resumeSec: resumeSec ?? null,
      seriesId: seriesId ?? null,
    }),
  stopPlayback: () => invoke<void>("stop_playback"),
  retryPlayback: () => invoke<void>("retry_playback"),
  togglePause: () => invoke<boolean>("toggle_pause"),
  toggleMute: () => invoke<boolean>("toggle_mute"),
  setVolume: (volume: number) => invoke<void>("set_volume", { volume }),
  seekRelative: (deltaSec: number) => invoke<void>("seek_relative", { deltaSec }),
  seekAbsolute: (positionSec: number) => invoke<void>("seek_absolute", { positionSec }),
  selectTrack: (kind: "audio" | "sub", id: number) => invoke<void>("select_track", { kind, id }),
  getTelemetry: () => invoke<PlayerTelemetry>("get_telemetry"),
  getPlayerLogs: () => invoke<string[]>("get_player_logs"),
  /** The log with every saved source's credentials and URL tokens removed (Sprint 13). */
  getDiagnosticLogs: () => invoke<string[]>("get_diagnostic_logs"),
  /** Copyable playback report without credentials (P4-13). */
  getPlaybackReport: () => invoke<string>("get_playback_report"),
  getPlaybackLogPath: () => invoke<string>("get_playback_log_path"),
  listAudioDevices: () => invoke<AudioDeviceInfo[]>("list_audio_devices"),
  syncVideoBounds: () => invoke<void>("sync_video_bounds"),
  startLiveTimeshift: () => invoke<void>("start_live_timeshift"),
  timeshiftBackToLive: () => invoke<void>("timeshift_back_to_live"),

  listRecordings: () => invoke<RecordingItem[]>("list_recordings"),
  scheduleRecording: (input: ScheduleRecordingInput) =>
    invoke<RecordingItem>("schedule_recording", { input }),
  stopRecording: (id: string) => invoke<void>("stop_recording", { id }),
  /** P4-06: padding moves a scheduled recording's window; the rule can change while it records. */
  updateRecordingSchedule: (id: string, prePadSec: number, postPadSec: number, repeatRule: RepeatRule) =>
    invoke<RecordingItem>("update_recording_schedule", { id, prePadSec, postPadSec, repeatRule }),
  /** Once a second while recordings run, then once with an empty list (P4-06). */
  onRecordingProgress: (cb: (p: RecordingProgress[]) => void): Promise<UnlistenFn> =>
    listen<RecordingProgress[]>("recording-progress", (ev) => cb(ev.payload)),
  deleteRecording: (id: string) => invoke<void>("delete_recording", { id }),
  playRecording: (id: string) => invoke<void>("play_recording", { id }),

  setMultiviewTile: (index: number, rect: VideoRect, channelId: string, pinUnlocked?: boolean) =>
    invoke<void>("set_multiview_tile", { index, rect, channelId, pinUnlocked: pinUnlocked ?? false }),
  clearMultiviewTile: (index: number) => invoke<void>("clear_multiview_tile", { index }),
  setMultiviewLayout: (count: number, rects: (VideoRect | null)[]) =>
    invoke<void>("set_multiview_layout", { count, rects }),
  swapMultiviewTiles: (a: number, b: number) => invoke<void>("swap_multiview_tiles", { a, b }),
  updateMultiviewRects: (rects: (VideoRect | null)[]) =>
    invoke<void>("update_multiview_rects", { rects }),
  setMultiviewAudioTile: (index: number) =>
    invoke<void>("set_multiview_audio_tile", { index }),
  stopMultiview: () => invoke<void>("stop_multiview"),
  getMultiviewState: () => invoke<MultiViewPersistedState | null>("get_multiview_state"),
  saveMultiviewState: (layout: string, channelIds: (string | null)[], audioTile: number) =>
    invoke<void>("save_multiview_state", { mvState: { layout, channelIds, audioTile } }),
  getMultiviewStatuses: () => invoke<MultiViewSlotStatusInfo[]>("get_multiview_statuses"),

  fetchVodCategories: (sourceId: string, isSeries: boolean) =>
    invoke<VodCategory[]>("fetch_vod_categories_cmd", { sourceId, isSeries }),
  fetchVodTitles: (sourceId: string, categoryId: string, isSeries: boolean) =>
    invoke<VodTitle[]>("fetch_vod_titles_cmd", { sourceId, categoryId, isSeries }),
  listVodLanguages: (sourceId: string, isSeries: boolean) =>
    invoke<VodLanguageCount[]>("list_vod_languages_cmd", { sourceId, isSeries }),
  fetchVodTitlesFiltered: (
    sourceId: string,
    categoryId: string,
    isSeries: boolean,
    languages: string[],
    sortBy: string,
    limit: number,
    offset: number,
    /** A browse search over the whole list (P3-07); empty for none. */
    query = "",
  ) =>
    invoke<VodTitlePage>("fetch_vod_titles_filtered_cmd", {
      sourceId,
      categoryId,
      isSeries,
      languages,
      sortBy,
      limit,
      offset,
      query,
    }),
  fetchMovieDetail: (sourceId: string, vodId: string) =>
    invoke<VodMovieDetail>("fetch_movie_detail_cmd", { sourceId, vodId }),
  fetchSeriesDetail: (sourceId: string, seriesId: string) =>
    invoke<VodSeriesDetail>("fetch_series_detail_cmd", { sourceId, seriesId }),
  saveVodResume: (entry: VodResumeEntry) => invoke<void>("save_vod_resume", { entry }),
  getVodResume: (itemKey: string) => invoke<VodResumeEntry | null>("get_vod_resume", { itemKey }),
  listWatchProgress: (unfinishedOnly: boolean, limit?: number) =>
    invoke<VodResumeEntry[]>("list_watch_progress", {
      unfinishedOnly,
      limit: limit ?? null,
    }),
  listSeriesProgress: (sourceId: string, seriesId: string) =>
    invoke<VodResumeEntry[]>("list_series_progress", { sourceId, seriesId }),
  deleteWatchProgress: (itemKey: string) => invoke<void>("delete_watch_progress", { itemKey }),
  toggleWatchlist: (entry: VodWatchlistEntry) => invoke<boolean>("toggle_watchlist", { entry }),
  listWatchlist: () => invoke<VodWatchlistEntry[]>("list_watchlist"),

  startRelayPairing: () => invoke<PairingSessionInfo>("start_relay_pairing"),
  pollRelayPairing: (handle: string) => invoke<PairingPollResponse>("poll_relay_pairing", { handle }),
  cancelRelayPairing: (handle: string) => invoke<void>("cancel_relay_pairing", { handle }),
  setSourceInsecureTls: (sourceId: string, allow: boolean) =>
    invoke<void>("set_source_insecure_tls", { sourceId, allow }),

  startRemoteEditSession: () => invoke<EditSessionInfo>("start_remote_edit_session"),
  pollRemoteEditChanges: (handle: string, after: number) =>
    invoke<ParsedEditBatch[]>("poll_remote_edit_changes", { handle, after }),
  ackRemoteEditChange: (handle: string, n: number, outcome: string) =>
    invoke<void>("ack_remote_edit_change", { handle, n, outcome }),
  endRemoteEditSession: (handle: string) => invoke<void>("end_remote_edit_session", { handle }),
  uploadRemoteEditSnapshot: (handle: string, rev: number) =>
    invoke<void>("upload_remote_edit_snapshot", { handle, rev }),
  applyRemoteEditBatch: (ops: unknown[]) => invoke<number>("apply_remote_edit_batch", { ops }),

  getSettingsBundle: () => invoke<SettingsBundle>("get_settings_bundle"),
  getVaultStatus: () => invoke<string | null>("get_vault_status"),
  resetUnreadableVaultKey: () => invoke<void>("reset_unreadable_vault_key"),
  savePlaybackSettings: (settings: PlaybackSettings) =>
    invoke<void>("save_playback_settings", { settings }),
  saveDisplaySettings: (settings: DisplaySettings) =>
    invoke<void>("save_display_settings", { settings }),
  saveNameCleanup: (config: NameCleanupConfig) =>
    invoke<void>("save_name_cleanup", { config }),
  saveKeybindings: (keybindings: Record<string, string>) =>
    invoke<void>("save_keybindings", { keybindings }),
  saveUiPrefs: (prefs: UiPreferences) => invoke<void>("save_ui_prefs", { prefs }),

  getParentalStatus: () => invoke<ParentalStatus>("get_parental_status"),
  setParentalPin: (newPin: string, confirmPin: string, currentPin?: string) =>
    invoke<void>("set_parental_pin", { newPin, confirmPin, currentPin: currentPin ?? null }),
  clearParentalPin: (currentPin: string) =>
    invoke<void>("clear_parental_pin", { currentPin }),
  verifyParentalPin: (pin: string, scope?: string, channelId?: string) =>
    invoke<PinVerifyResult>("verify_parental_pin", { pin, scope: scope ?? null, channelId: channelId ?? null }),
  isParentalUnlocked: (scope?: string, channelId?: string) =>
    invoke<boolean>("is_parental_unlocked", { scope: scope ?? null, channelId: channelId ?? null }),
  lockParentalSession: () => invoke<void>("lock_parental_session"),
  isVodLocked: (sourceId: string, kind: "movie" | "series", itemId: string) =>
    invoke<boolean>("is_vod_locked", { sourceId, kind, itemId }),
  setVodLocked: (sourceId: string, kind: "movie" | "series", itemId: string, locked: boolean) =>
    invoke<boolean>("set_vod_locked", { sourceId, kind, itemId, locked }),

  exportBackupV2Json: () => invoke<string>("export_backup_v2_json"),
  importBackupV2Json: (jsonText: string) =>
    invoke<number>("import_backup_v2_json", { jsonText }),
  /** Opens the native save dialog in Rust and writes there; false if the user cancelled. */
  exportFile: (kind: "diagnostics" | "backup", suggestedName: string, contents: string) =>
    invoke<boolean>("export_file", { kind, suggestedName, contents }),

  /** Streams job progress (P2-12) and resolves with the jobs running now. */
  subscribeJobs: (cb: (ev: JobEvent) => void): Promise<JobEvent[]> => {
    const onEvent = new Channel<JobEvent>();
    onEvent.onmessage = cb;
    return invoke<JobEvent[]>("subscribe_jobs", { onEvent });
  },
  /** Asks a running job to stop; false when it already ended. */
  cancelJob: (jobId: number) => invoke<boolean>("cancel_job", { jobId }),

  onTelemetry: (cb: (t: PlayerTelemetry) => void): Promise<UnlistenFn> =>
    listen<PlayerTelemetry>("player-telemetry", (ev) => cb(ev.payload)),
  onSyncProblem: (cb: (message: string) => void): Promise<UnlistenFn> =>
    listen<string>("sync-problem", (ev) => cb(ev.payload)),
  /** A source's data changed in a commit; the backend scheduler refreshes sources (P2-06). */
  onCatalogUpdated: (cb: (ev: CatalogUpdated) => void): Promise<UnlistenFn> =>
    listen<CatalogUpdated>("catalog-updated", (ev) => cb(ev.payload)),
  onMultiviewStatus: (cb: (slots: MultiViewSlotStatusInfo[]) => void): Promise<UnlistenFn> =>
    listen<MultiViewSlotStatusInfo[]>("multiview-status", (ev) => cb(ev.payload)),
  /** P3-09: the backend stopped every tile (leaving Multi-View, Stop All, or a minimize). */
  onMultiviewStopped: (cb: () => void): Promise<UnlistenFn> => listen("multiview-stopped", () => cb()),

  // P4-10: external player handoff.
  getExternalPlayerSettings: () => invoke<ExternalPlayerSettings>("get_external_player_settings"),
  saveExternalPlayerSettings: (settings: ExternalPlayerSettings) =>
    invoke<ExternalPlayerSettings>("save_external_player_settings", { settings }),
  findExternalPlayers: () => invoke<ExternalPlayersFound>("find_external_players"),
  /** Hands what plays (or failed) to mpv or VLC; `resume` keeps a VOD title's position saved. */
  playExternal: (player: "mpv" | "vlc" | null, resume: VodResumeEntry | null) =>
    invoke<ExternalStatus>("play_external", { player, resume }),
  externalPlayerStatus: () => invoke<ExternalStatus>("external_player_status"),
  closeExternalPlayer: () => invoke<ExternalStatus>("close_external_player"),

  // TMDB details (P4-15)
  getTmdbSettings: () => invoke<TmdbSettingsView>("get_tmdb_settings"),
  saveTmdbSettings: (input: TmdbSettingsInput) => invoke<TmdbSettingsView>("save_tmdb_settings", { input }),
  checkTmdbKey: (apiKey: string | null) => invoke<string>("check_tmdb_key", { apiKey }),
  tmdbCacheStats: () => invoke<TmdbCacheStats>("tmdb_cache_stats"),
  clearTmdbCache: () => invoke<number>("clear_tmdb_cache"),
  tmdbEnrich: (request: TmdbEnrichRequest) => invoke<TmdbEnrichOutcome>("tmdb_enrich", { request }),

  // Downloads (P4-11)
  listDownloads: () => invoke<DownloadItem[]>("list_downloads"),
  enqueueDownload: (input: EnqueueDownloadInput) => invoke<EnqueueDownloadResult>("enqueue_download", { input }),
  pauseDownload: (id: string) => invoke<void>("pause_download", { id }),
  resumeDownload: (id: string) => invoke<void>("resume_download", { id }),
  cancelDownload: (id: string) => invoke<void>("cancel_download", { id }),
  removeDownload: (id: string, deleteFile: boolean) => invoke<void>("remove_download", { id, deleteFile }),
  playDownload: (id: string, resumeSec: number | null) => invoke<void>("play_download", { id, resumeSec }),
  showDownload: (id: string | null) => invoke<void>("show_download", { id }),
  onDownloadsChanged: (cb: () => void): Promise<UnlistenFn> => listen("downloads-changed", () => cb()),
  onDownloadProgress: (cb: (list: DownloadProgress[]) => void): Promise<UnlistenFn> =>
    listen<DownloadProgress[]>("download-progress", (ev) => cb(ev.payload)),
  onExternalPlayerEnded: (cb: (ev: ExternalEnded) => void): Promise<UnlistenFn> =>
    listen<ExternalEnded>("external-player-ended", (ev) => cb(ev.payload)),

  win: () => getCurrentWindow(),
};
