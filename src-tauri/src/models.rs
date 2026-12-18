use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SourceType {
    Xtream,
    M3u,
}

impl SourceType {
    pub fn as_str(&self) -> &'static str {
        match self {
            SourceType::Xtream => "xtream",
            SourceType::M3u => "m3u",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        if s.eq_ignore_ascii_case("m3u") {
            SourceType::M3u
        } else {
            SourceType::Xtream
        }
    }
}

/// Public, credential-free source metadata stored in SQLite and sent to the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSummary {
    pub id: String,
    pub name: String,
    pub source_type: SourceType,
    pub display_host: String,
    pub slot: i64,
    pub is_active: bool,
    pub is_primary: bool,
    pub epg_offset_minutes: i32,
    pub user_agent: String,
    pub referrer: String,
    pub last_sync_ms: i64,
    pub expiry_epoch: Option<i64>,
    pub max_connections: Option<i32>,
    pub server_offset_sec: i32,
    pub has_epg_url: bool,
    pub channel_count: usize,
    pub vod_count: usize,
    /// The user chose "Trust anyway" for this provider's untrusted certificate (P1-31):
    /// playback from it skips certificate checks. Off by default.
    #[serde(default)]
    pub allow_insecure_tls: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct XtreamCredentials {
    pub server: String,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub epg_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct M3uCredentials {
    pub playlist_url: String,
    pub epg_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SourceCredentials {
    Xtream(XtreamCredentials),
    M3u(M3uCredentials),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelGroup {
    pub id: String,
    pub source_id: String,
    pub raw_id: String,
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    pub order_index: i32,
    pub is_hidden: bool,
    pub channel_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelItem {
    pub id: String,
    pub source_id: String,
    pub group_id: String,
    pub group_title: String,
    pub provider_name: String,
    pub display_name: String,
    pub stream_id: String,
    pub logo_url: String,
    pub tvg_id: String,
    pub tvg_name: String,
    pub channel_number: i32,
    pub catchup_type: String,
    pub catchup_days: i32,
    pub catchup_source: String,
    pub tvg_shift_minutes: i32,
    pub hls_audio_fallback: bool,
    pub is_favorite: bool,
    pub favorite_order: Option<i32>,
    pub is_hidden: bool,
    pub custom_name: Option<String>,
    pub group_order: Option<i32>,
    pub is_locked: bool,
    pub channel_ref: String,
    /// Where the channel sits in the full channel list (P3-05): the source's rank in the list
    /// times 2^40 plus the row id of the list position, after channels are ordered within their
    /// category. A category's own list (`list_group_channels`) carries the same keys, so it can
    /// be merged into the full list. 0 where no list position applies.
    #[serde(default)]
    pub list_order: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpgProgram {
    pub id: String,
    pub source_id: String,
    pub channel_tvg_id: String,
    pub title: String,
    pub description: String,
    pub start_utc_ms: i64,
    pub stop_utc_ms: i64,
    pub category: String,
    pub episode: String,
    pub poster_url: String,
}

/// A channel matched by hand to a channel of a guide (P4-12).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpgMapping {
    pub channel_ref: String,
    pub epg_source_id: String,
    pub epg_channel_id: String,
}

/// A channel a source's guide lists, for the match dialog (P4-12).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EpgChannelHit {
    pub source_id: String,
    pub source_name: String,
    pub xmltv_id: String,
    pub names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReminderItem {
    pub id: String,
    pub channel_id: String,
    pub channel_ref: String,
    pub channel_name: String,
    pub title: String,
    pub start_utc_ms: i64,
    pub stop_utc_ms: i64,
    pub fired: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NameCleanupConfig {
    pub country_prefixes: bool,
    pub prefixes: Vec<String>,
}

impl Default for NameCleanupConfig {
    fn default() -> Self {
        Self {
            country_prefixes: false,
            prefixes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlaybackSettings {
    pub hwdec: String,
    pub audio_device: String,
    pub audio_exclusive: bool,
    pub audio_passthrough: bool,
    pub deinterlace: String,
    pub default_format: String,
    pub single_connection_release: bool,
    pub audio_delay_ms: i32,
    pub pause_on_minimize: bool,
    pub buffer_size_mb: u32,
    pub network_timeout_sec: u32,
    pub auto_reconnect: bool,
    pub aspect_mode: String,
    pub preferred_audio_lang: String,
    pub preferred_sub_lang: String,
    pub subtitles_default_on: bool,
    pub buffer_preset: String,
    pub sub_font: String,
    pub sub_font_size: u32,
    pub sub_color: String,
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            hwdec: "d3d11va-copy,auto-safe,no".to_string(),
            audio_device: "auto".to_string(),
            audio_exclusive: false,
            audio_passthrough: false,
            deinterlace: "auto".to_string(),
            default_format: "ts".to_string(),
            single_connection_release: false,
            audio_delay_ms: 0,
            pause_on_minimize: false,
            buffer_size_mb: 64,
            network_timeout_sec: 10,
            auto_reconnect: true,
            aspect_mode: "fit".to_string(),
            preferred_audio_lang: String::new(),
            preferred_sub_lang: String::new(),
            subtitles_default_on: false,
            buffer_preset: "BALANCED".to_string(),
            sub_font: String::new(),
            sub_font_size: 48,
            sub_color: "#FFFFFFFF".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInfo {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DisplaySettings {
    pub text_scale: f32,
    pub high_contrast: bool,
    pub safe_zone_overlay: bool,
    pub hud_timeout_sec: u32,
    pub auto_refresh_hours: u32,
    pub global_epg_offset_minutes: i32,
    pub parental_lock_settings: bool,
    pub parental_lock_vod: bool,
    #[serde(default)]
    pub inactivity_timeout_min: u32,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            text_scale: 1.0,
            high_contrast: false,
            safe_zone_overlay: false,
            hud_timeout_sec: 5,
            auto_refresh_hours: 6,
            global_epg_offset_minutes: 0,
            parental_lock_settings: false,
            parental_lock_vod: false,
            inactivity_timeout_min: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogStats {
    pub source_count: usize,
    pub group_count: usize,
    pub channel_count: usize,
    pub hidden_channel_count: usize,
    pub vod_movie_count: usize,
    pub vod_series_count: usize,
    pub epg_program_count: usize,
    pub data_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestResult {
    pub status: String,
    pub summary: String,
    pub resolved_server: Option<String>,
    pub expiry_epoch: Option<i64>,
    pub max_connections: Option<i32>,
    pub active_connections: Option<i32>,
    pub server_offset_sec: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodCategory {
    pub id: String,
    pub name: String,
}

/// P4-21: one copy of a movie, in one source: the same film by title and year.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VodCopy {
    pub source_id: String,
    pub source_name: String,
    pub vod_id: String,
    pub title: String,
    pub year: String,
    pub ext: String,
    /// The same title word for word, not only once tags and a year are set aside.
    pub exact: bool,
    /// The copy the request was made from.
    #[serde(default)]
    pub current: bool,
    /// The user's preferred copy of this movie.
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodTitle {
    pub id: String,
    pub name: String,
    pub poster: String,
    pub rating: String,
    pub year: String,
    pub ext: String,
    pub plot: String,
    pub is_series: bool,
    #[serde(default)]
    pub category_id: String,
    #[serde(default)]
    pub added: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodMovieDetail {
    pub id: String,
    pub name: String,
    pub plot: String,
    pub duration: String,
    pub genre: String,
    pub cast: String,
    pub director: String,
    pub year: String,
    pub rating: String,
    pub poster: String,
    pub ext: String,
    pub picture: String,
    pub sound: String,
    #[serde(default)]
    pub duration_secs: i32,
    #[serde(default)]
    pub audio_language: String,
    #[serde(default)]
    pub audio_languages: Vec<String>,
    #[serde(default)]
    pub subtitles: Vec<String>,
    #[serde(default)]
    pub country: String,
    #[serde(default)]
    pub backdrop: String,
    #[serde(default)]
    pub release_date: String,
    /// The TMDB id the provider gives (Xtream `tmdb_id`), digits only; a hint for P4-15.
    #[serde(default)]
    pub tmdb_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodEpisode {
    pub id: String,
    pub title: String,
    pub ext: String,
    pub plot: String,
    pub duration: String,
    pub num: i32,
    pub image: String,
    #[serde(default)]
    pub season: i32,
    #[serde(default)]
    pub duration_secs: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodSeason {
    pub season: i32,
    pub episodes: Vec<VodEpisode>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodSeriesDetail {
    pub id: String,
    pub name: String,
    pub plot: String,
    pub genre: String,
    pub cast: String,
    pub director: String,
    pub year: String,
    pub rating: String,
    pub poster: String,
    pub seasons: Vec<VodSeason>,
    #[serde(default)]
    pub backdrop: String,
    #[serde(default)]
    pub episode_run_time: i32,
    #[serde(default)]
    pub release_date: String,
    /// The TMDB id the provider gives, if any (P4-15).
    #[serde(default)]
    pub tmdb_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodResumeEntry {
    pub item_key: String,
    pub source_id: String,
    pub position_sec: f64,
    pub duration_sec: f64,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub stream_id: String,
    #[serde(default)]
    pub ext: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub poster_url: String,
    #[serde(default)]
    pub finished: bool,
    #[serde(default)]
    pub series_id: String,
    #[serde(default)]
    pub season: i32,
    #[serde(default)]
    pub episode: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodWatchlistEntry {
    pub item_key: String,
    pub source_id: String,
    pub kind: String,
    pub title: String,
    pub poster_url: String,
    pub year: String,
    pub rating: String,
    pub added_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelEditInput {
    pub channel_ref: String,
    pub is_favorite: Option<bool>,
    pub favorite_order: Option<i32>,
    pub is_hidden: Option<bool>,
    pub custom_name: Option<String>,
    pub group_order: Option<i32>,
    pub is_locked: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodLanguageCount {
    pub code: String,
    pub label: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodTitlePage {
    pub items: Vec<VodTitle>,
    pub total: usize,
    /// The list is older than its refresh interval and a background sync is refreshing it
    /// (P2-07); `catalog-updated` follows when it commits.
    #[serde(default)]
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelSearchHit {
    pub channel: ChannelItem,
    pub hidden_badge: Option<String>,
    pub rank: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSearchHit {
    pub group: ChannelGroup,
    pub rank: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodSearchHit {
    pub source_id: String,
    pub item: VodTitle,
    pub category_name: String,
    pub rank: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpgSearchHit {
    pub program: EpgProgram,
    pub channel_id: String,
    pub channel_name: String,
    pub channel_logo: String,
    pub catchup_days: i32,
    pub when_kind: String,
    pub time_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedSearchResults {
    pub query: String,
    pub elapsed_ms: f64,
    pub channels: Vec<ChannelSearchHit>,
    pub groups: Vec<GroupSearchHit>,
    pub movies: Vec<VodSearchHit>,
    pub series: Vec<VodSearchHit>,
    pub programs: Vec<EpgSearchHit>,
    /// The guide's search rows are still being refilled after an update (P2-21).
    #[serde(default)]
    pub indexing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiViewSlotStatusInfo {
    pub index: usize,
    pub channel_id: Option<String>,
    pub status: String,
    pub label: String,
    pub is_problem: bool,
    /// The tile's video window is shown (P3-09). Tiles start one second apart, so a tile can be
    /// TUNING for seconds before its window appears; the page cuts a hole only over a shown one.
    #[serde(default)]
    pub video_visible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiViewPersistedState {
    pub layout: String,
    pub channel_ids: Vec<Option<String>>,
    pub audio_tile: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRecordingInput {
    pub channel_id: String,
    pub title: String,
    pub start_utc_ms: i64,
    pub stop_utc_ms: i64,
    pub pre_pad_sec: Option<i64>,
    pub post_pad_sec: Option<i64>,
    pub repeat_rule: Option<String>,
}
