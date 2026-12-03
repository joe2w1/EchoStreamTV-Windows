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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct XtreamCredentials {
    pub server: String,
    pub username: String,
    pub password: String,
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
            country_prefixes: true,
            prefixes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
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
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            hwdec: "auto-safe".to_string(),
            audio_device: "auto".to_string(),
            audio_exclusive: false,
            audio_passthrough: false,
            deinterlace: "auto".to_string(),
            default_format: "ts".to_string(),
            single_connection_release: true,
            audio_delay_ms: 0,
            pause_on_minimize: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplaySettings {
    pub text_scale: f32,
    pub high_contrast: bool,
    pub safe_zone_overlay: bool,
    pub hud_timeout_sec: u32,
    pub auto_refresh_hours: u32,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            text_scale: 1.0,
            high_contrast: false,
            safe_zone_overlay: false,
            hud_timeout_sec: 5,
            auto_refresh_hours: 12,
        }
    }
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodEpisode {
    pub id: String,
    pub title: String,
    pub ext: String,
    pub plot: String,
    pub duration: String,
    pub num: i32,
    pub image: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodSeason {
    pub season: i32,
    pub episodes: Vec<VodEpisode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VodResumeEntry {
    pub item_key: String,
    pub source_id: String,
    pub position_sec: f64,
    pub duration_sec: f64,
    pub updated_at_ms: i64,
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
