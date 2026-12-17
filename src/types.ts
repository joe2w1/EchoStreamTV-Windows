export type SourceType = "xtream" | "m3u";

export interface SourceSummary {
  id: string;
  name: string;
  sourceType: SourceType;
  displayHost: string;
  slot: number;
  isActive: boolean;
  isPrimary: boolean;
  epgOffsetMinutes: number;
  userAgent: string;
  referrer: string;
  lastSyncMs: number;
  expiryEpoch: number | null;
  maxConnections: number | null;
  serverOffsetSec: number;
  hasEpgUrl: boolean;
  channelCount: number;
  vodCount: number;
  /** "Trust anyway" was chosen for this provider's untrusted certificate. */
  allowInsecureTls: boolean;
}

export interface ChannelGroup {
  id: string;
  sourceId: string;
  rawId: string;
  name: string;
  displayName?: string;
  orderIndex: number;
  isHidden: boolean;
  channelCount: number;
}

export interface ChannelItem {
  id: string;
  sourceId: string;
  groupId: string;
  groupTitle: string;
  providerName: string;
  displayName: string;
  streamId: string;
  logoUrl: string;
  tvgId: string;
  tvgName: string;
  channelNumber: number;
  catchupType: string;
  catchupDays: number;
  catchupSource: string;
  tvgShiftMinutes: number;
  hlsAudioFallback: boolean;
  isFavorite: boolean;
  favoriteOrder: number | null;
  isHidden: boolean;
  customName: string | null;
  groupOrder: number | null;
  isLocked: boolean;
  channelRef: string;
  /** Position key in the full channel list (P3-05): a category's own list merges in by it. */
  listOrder: number;
}

/** A channel matched by hand to a guide channel (P4-12). */
export interface EpgMapping {
  channelRef: string;
  epgSourceId: string;
  epgChannelId: string;
}

/** A channel a source's guide lists (P4-12). */
export interface EpgChannelHit {
  sourceId: string;
  sourceName: string;
  xmltvId: string;
  names: string[];
}

export interface EpgProgram {
  id: string;
  sourceId: string;
  channelTvgId: string;
  title: string;
  description: string;
  startUtcMs: number;
  stopUtcMs: number;
  category: string;
  episode: string;
  posterUrl: string;
}

export interface ReminderItem {
  id: string;
  channelId: string;
  channelRef: string;
  channelName: string;
  title: string;
  startUtcMs: number;
  stopUtcMs: number;
  fired: boolean;
}

export interface NameCleanupConfig {
  countryPrefixes: boolean;
  prefixes: string[];
}

export interface PlaybackSettings {
  hwdec: string;
  audioDevice: string;
  audioExclusive: boolean;
  audioPassthrough: boolean;
  deinterlace: string;
  defaultFormat: string;
  singleConnectionRelease: boolean;
  audioDelayMs: number;
  pauseOnMinimize: boolean;
  bufferSizeMb: number;
  bufferPreset: "FAST" | "BALANCED" | "STEADY";
  networkTimeoutSec: number;
  autoReconnect: boolean;
  aspectMode: string;
  preferredAudioLang: string;
  preferredSubLang: string;
  subtitlesDefaultOn: boolean;
  subFont: string;
  subFontSize: number;
  subColor: string;
}

export interface DisplaySettings {
  textScale: number;
  highContrast: boolean;
  safeZoneOverlay: boolean;
  hudTimeoutSec: number;
  autoRefreshHours: number;
  globalEpgOffsetMinutes: number;
  parentalLockSettings: boolean;
  parentalLockVod: boolean;
  inactivityTimeoutMin: number;
}

export interface CatalogStats {
  sourceCount: number;
  groupCount: number;
  channelCount: number;
  hiddenChannelCount: number;
  vodMovieCount: number;
  vodSeriesCount: number;
  epgProgramCount: number;
  dataDir: string;
}

export interface UiPreferences {
  activeGroupPreset: string | null;
  liveSortMode: LiveSortMode;
  vodSortMode: VodSortMode;
  vodLang: string;
  vodSourceId: string;
  selectedGroupId: string;
}

export interface SettingsBundle {
  playback: PlaybackSettings;
  display: DisplaySettings;
  nameCleanup: NameCleanupConfig;
  keybindings: Record<string, string> | null;
  lastChannelId: string | null;
  prevChannelId: string | null;
  activeGroupPreset: string | null;
  uiPrefs: Partial<UiPreferences> | null;
}

export interface ConnectionTestResult {
  status: string;
  summary: string;
  resolvedServer: string | null;
  expiryEpoch: number | null;
  maxConnections: number | null;
  activeConnections: number | null;
  serverOffsetSec: number;
}

export interface TrackInfo {
  id: number;
  kind: "audio" | "sub";
  title: string;
  lang: string;
  codec: string;
  selected: boolean;
}

export interface PlayerTelemetry {
  state: "idle" | "loading" | "slot-wait" | "playing" | "paused" | "ended" | "reconnecting" | "error";
  channelId: string | null;
  title: string;
  paused: boolean;
  muted: boolean;
  volume: number;
  timePos: number;
  duration: number;
  videoCodec: string;
  audioCodec: string;
  width: number;
  height: number;
  fps: number;
  hwdec: string;
  audioChannels: string;
  formatLabel: string;
  errorMessage: string;
  problemKind: string;
  problemHint: string;
  problemHintShort: string;
  problemSourceId: string;
  streamInfoLines: string[];
  videoBitrate: number;
  bandwidth: number;
  droppedFrames: number;
  voConfigured: boolean;
  activeVo: string;
  tracks: TrackInfo[];
  isCatchup: boolean;
  catchupChannelId: string | null;
  catchupStartMs: number;
  catchupStopMs: number;
  catchupOffsetSec: number;
  timeshiftActive: boolean;
  timeshiftBufferedSec: number;
  timeshiftBehindLiveSec: number;
  isRecordingChannel: boolean;
  reconnectAttempt: number;
  reconnectMax: number;
  canRetry: boolean;
}

export interface VideoRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface VodCategory {
  id: string;
  name: string;
}

export interface VodTitle {
  id: string;
  name: string;
  poster: string;
  rating: string;
  year: string;
  ext: string;
  plot: string;
  isSeries: boolean;
  categoryId?: string;
  added?: string;
}

export interface VodMovieDetail {
  id: string;
  name: string;
  plot: string;
  duration: string;
  durationSecs: number;
  genre: string;
  cast: string;
  director: string;
  year: string;
  rating: string;
  poster: string;
  ext: string;
  picture: string;
  sound: string;
  audioLanguage: string;
  audioLanguages: string[];
  subtitles: string[];
  country: string;
  backdrop: string;
  releaseDate: string;
  /** The provider's TMDB id, digits only (P4-15). */
  tmdbId?: string;
}

export interface VodEpisode {
  id: string;
  title: string;
  ext: string;
  plot: string;
  duration: string;
  durationSecs: number;
  num: number;
  season: number;
  image: string;
}

export interface VodSeason {
  season: number;
  episodes: VodEpisode[];
}

export interface VodSeriesDetail {
  id: string;
  name: string;
  plot: string;
  genre: string;
  cast: string;
  director: string;
  year: string;
  rating: string;
  poster: string;
  backdrop: string;
  episodeRunTime: number;
  releaseDate: string;
  seasons: VodSeason[];
  tmdbId?: string;
}

// ---- One movie in several sources (P4-21) ----

export interface VodCopy {
  sourceId: string;
  sourceName: string;
  vodId: string;
  title: string;
  year: string;
  ext: string;
  /** The same title word for word, once tags are set aside. */
  exact: boolean;
  /** The copy the request was made from. */
  current: boolean;
  /** The user's preferred copy of this movie. */
  pinned: boolean;
}

export interface TitleSources {
  matchKey: string;
  copies: VodCopy[];
}

/** The copy play_vod_movie started: the preferred one when a movie has one. */
export interface PlayedCopy {
  sourceId: string;
  vodId: string;
  sourceName: string;
  pinned: boolean;
  fallbacks: number;
}

/** A movie moved to another source's copy: its server said it doesn't have it. */
export interface VodSourceFallbackEvent {
  fromSourceId: string;
  toSourceId: string;
  toVodId: string;
  httpStatus: number;
  remaining: number;
}

// ---- TMDB details (P4-15) ----

export interface TmdbPerson {
  name: string;
  /** The character, or "Director" / "Creator". */
  role: string;
  profileUrl: string;
}

export interface TmdbInfo {
  tmdbId: number;
  media: "movie" | "tv";
  title: string;
  originalTitle: string;
  overview: string;
  tagline: string;
  year: number;
  releaseDate: string;
  runtimeMin: number;
  genres: string[];
  voteAverage: number;
  voteCount: number;
  backdropUrl: string;
  posterUrl: string;
  cast: TmdbPerson[];
  directors: TmdbPerson[];
  status: string;
  pageUrl: string;
}

export interface TmdbEnrichRequest {
  kind: "movie" | "series";
  title: string;
  originalTitle: string;
  year: number | null;
  tmdbId: string;
}

export interface TmdbEnrichOutcome {
  info: TmdbInfo | null;
  fromCache: boolean;
  /** Why there is no info: "off", "No confident TMDB match", a pause or an outage. */
  note: string;
  requests: number;
  ms: number;
}

export interface TmdbSettingsView {
  enabled: boolean;
  language: string;
  hasKey: boolean;
  pausedSec: number;
  attribution: string;
}

export interface TmdbSettingsInput {
  enabled: boolean;
  language: string;
  /** Omitted: keep the saved key; "": remove it. */
  apiKey?: string;
}

export interface TmdbCacheStats {
  rows: number;
  bytes: number;
}

/** Sent after a refresh, guide import or VOD sync commits (P2-06). */
export interface CatalogUpdated {
  sourceId: string;
  /** "channels" (catalogue, M3U VOD included), "guide", "movies" or "series". */
  kinds: string[];
}

/** Progress of a long-running job (P2-12): a catalogue refresh, guide sync or VOD sync. */
export interface JobEvent {
  jobId: number;
  kind: "catalog" | "epg" | "vod" | "index";
  sourceId: string;
  sourceName: string;
  phase: string;
  current: number;
  /** 0 when unknown. */
  total: number;
  state: "running" | "completed" | "failed" | "cancelled";
  message: string | null;
}

/** Settings › Playback › External Player (P4-10); kept apart from playback settings. */
export interface ExternalPlayerSettings {
  preferred: "auto" | "mpv" | "vlc";
  mpvPath: string;
  vlcPath: string;
}

/** The players found (configured path, PATH, install folders), with their paths. */
export interface ExternalPlayersFound {
  mpv: string | null;
  vlc: string | null;
  preferred: string;
}

export interface ExternalStatus {
  running: boolean;
  player: string;
  pid: number;
  title: string;
  itemKey: string;
  positionSec: number;
  durationSec: number;
}

/** A movie, episode or catch-up programme in the download queue (P4-11). */
export interface DownloadItem {
  id: string;
  sourceId: string;
  kind: "movie" | "episode" | "catchup";
  itemKey: string;
  refId: string;
  seriesId: string;
  ext: string;
  title: string;
  subtitle: string;
  posterUrl: string;
  startUtcMs: number;
  stopUtcMs: number;
  filePath: string;
  status: "queued" | "downloading" | "paused" | "completed" | "failed" | "canceled";
  bytesDone: number;
  totalBytes: number;
  error: string;
  createdAtMs: number;
  updatedAtMs: number;
  completedAtMs: number;
  season: number;
  episodeNum: number;
  filePresent: boolean;
}

export interface DownloadProgress {
  id: string;
  bytesDone: number;
  totalBytes: number;
  bytesPerSec: number;
  note: string;
}

export interface EnqueueDownloadInput {
  kind: "movie" | "episode" | "catchup";
  sourceId?: string;
  refId: string;
  seriesId?: string;
  ext?: string;
  title: string;
  subtitle?: string;
  posterUrl?: string;
  startUtcMs?: number;
  stopUtcMs?: number;
  season?: number;
  episodeNum?: number;
}

export interface EnqueueDownloadResult {
  item: DownloadItem;
  existing: boolean;
}

export interface ExternalEnded {
  player: string;
  title: string;
  itemKey: string;
  positionSec: number;
  durationSec: number;
  finished: boolean;
  saved: boolean;
}

export interface VodResumeEntry {
  itemKey: string;
  sourceId: string;
  kind: string;
  streamId: string;
  ext: string;
  title: string;
  subtitle: string;
  posterUrl: string;
  positionSec: number;
  durationSec: number;
  finished: boolean;
  seriesId: string;
  season: number;
  episode: number;
  updatedAtMs: number;
}

export interface VodWatchlistEntry {
  itemKey: string;
  sourceId: string;
  kind: string;
  title: string;
  posterUrl: string;
  year: string;
  rating: string;
  addedAtMs: number;
}

export interface PairingSessionInfo {
  handle: string;
  linkUrl: string;
  qrSvg: string;
}

export interface IncomingPairingAccount {
  kind: "xtream" | "m3u";
  server: string;
  username: string;
  password: string;
  playlistUrl: string;
}

export interface PairingPollResponse {
  status: "waiting" | "received" | "expired";
  account: IncomingPairingAccount | null;
}

export interface EditSessionInfo {
  handle: string;
  formattedCode: string;
  editUrl: string;
  qrSvg: string;
  rev: number;
}

export interface ParsedEditBatch {
  n: number;
  base: number;
  validOps: unknown[];
  summary: string;
  needsPin: boolean;
}

export interface ParentalStatus {
  isSet: boolean;
  failedTries: number;
  maxTries: number;
  lockedUntilEpoch: number;
  remainingLockoutSec: number;
}

export interface PinVerifyResult {
  ok: boolean;
  lockedOut: boolean;
  remainingLockoutSec: number;
  remainingTries: number;
}

export interface VodLanguageCount {
  code: string;
  label: string;
  count: number;
}

export interface VodTitlePage {
  items: VodTitle[];
  total: number;
  /** Older than its refresh interval; a background sync is refreshing it (P2-07). */
  stale?: boolean;
}

export interface ChannelSearchHit {
  channel: ChannelItem;
  hiddenBadge: string | null;
  rank: number;
}

export interface GroupSearchHit {
  group: ChannelGroup;
  rank: number;
}

export interface VodSearchHit {
  sourceId: string;
  item: VodTitle;
  categoryName: string;
  rank: number;
}

export interface EpgSearchHit {
  program: EpgProgram;
  channelId: string;
  channelName: string;
  channelLogo: string;
  catchupDays: number;
  whenKind: "now" | "later" | "past";
  timeLabel: string;
}

export interface UnifiedSearchResults {
  query: string;
  elapsedMs: number;
  channels: ChannelSearchHit[];
  groups: GroupSearchHit[];
  movies: VodSearchHit[];
  series: VodSearchHit[];
  programs: EpgSearchHit[];
  /** The guide's search rows are still being rebuilt after an update (P2-21). */
  indexing?: boolean;
}

export type LiveSortMode = "custom" | "az" | "za" | "num";

export type VodSortMode =
  | "provider"
  | "az"
  | "za"
  | "year_desc"
  | "year_asc"
  | "rating_desc"
  | "recent";

export type MultiViewSlotStatus =
  | "EMPTY"
  | "TUNING"
  | "PLAYING"
  | "RECONNECTING"
  | "REFUSED"
  | "NO_DECODER"
  | "FAILED"
  | "LOCKED";

export interface MultiViewSlotStatusInfo {
  index: number;
  channelId: string | null;
  status: MultiViewSlotStatus;
  label: string;
  isProblem: boolean;
  /** The tile's video window is shown (P3-09); only such a tile gets a cutout. */
  videoVisible?: boolean;
}

export interface MultiViewPersistedState {
  layout: string;
  channelIds: (string | null)[];
  audioTile: number;
}

export interface RecordingItem {
  id: string;
  channelId: string;
  sourceId: string;
  channelName: string;
  title: string;
  startUtcMs: number;
  stopUtcMs: number;
  state: string;
  filePath: string;
  bytesWritten: number;
  note: string;
  positionMs: number;
  /** Whether a stream address is stored; the address itself never reaches the UI (P1-23). */
  hasStream: boolean;
  userAgent: string;
  referrer: string;
  /** Padding already applied to startUtcMs / stopUtcMs (P4-06). */
  prePadSec: number;
  postPadSec: number;
  repeatRule: RepeatRule;
}

export type RepeatRule = "once" | "daily" | "weekly";

/** A running recording's progress, sent once a second (P4-06). */
export interface RecordingProgress {
  id: string;
  bytesWritten: number;
  elapsedMs: number;
  startedAtMs: number;
}

export interface AudioDeviceInfo {
  name: string;
  description: string;
}

export interface ScheduleRecordingInput {
  channelId: string;
  title: string;
  startUtcMs: number;
  stopUtcMs: number;
  prePadSec?: number;
  postPadSec?: number;
  repeatRule?: RepeatRule;
}

/** The back end's start-up state while the library database is updated after an upgrade (P2-24). */
export interface StartupStatus {
  state: "ready" | "migrating" | "failed";
  fromVersion: number;
  toVersion: number;
  /** The migration step running now (0 before the first). */
  stepVersion: number;
  stepName: string;
  /** Steps started so far, of `stepsTotal`. */
  stepIndex: number;
  stepsTotal: number;
  error: string | null;
}
