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
}

export interface ChannelGroup {
  id: string;
  sourceId: string;
  rawId: string;
  name: string;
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
}

export interface DisplaySettings {
  textScale: number;
  highContrast: boolean;
  safeZoneOverlay: boolean;
  hudTimeoutSec: number;
  autoRefreshHours: number;
}

export interface SettingsBundle {
  playback: PlaybackSettings;
  display: DisplaySettings;
  nameCleanup: NameCleanupConfig;
  keybindings: Record<string, string> | null;
  lastChannelId: string | null;
  prevChannelId: string | null;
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
  state: "idle" | "loading" | "slot-wait" | "playing" | "paused" | "reconnecting" | "error";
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
  tracks: TrackInfo[];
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
}

export interface VodMovieDetail {
  id: string;
  name: string;
  plot: string;
  duration: string;
  genre: string;
  cast: string;
  director: string;
  year: string;
  rating: string;
  poster: string;
  ext: string;
  picture: string;
  sound: string;
}

export interface VodEpisode {
  id: string;
  title: string;
  ext: string;
  plot: string;
  duration: string;
  num: number;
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
  seasons: VodSeason[];
}

export interface VodResumeEntry {
  itemKey: string;
  sourceId: string;
  positionSec: number;
  durationSec: number;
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
  pairingId: string;
  key: string;
  baseUrl: string;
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
  formattedCode: string;
  sessionId: string;
  key: string;
  tvToken: string;
  baseUrl: string;
  editUrl: string;
  qrSvg: string;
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
