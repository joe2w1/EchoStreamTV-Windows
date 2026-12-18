use std::collections::{HashMap, HashSet};
use parking_lot::RwLock;
use std::sync::Arc;

use chrono::Utc;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use tauri::{Manager, State};
use url::Url;
use uuid::Uuid;

use crate::db::sqlite::{
    apply_watch_progress_ops, make_source_key, ChannelInsert, Database, GroupInsert, WatchProgressOp,
};
use crate::error::{AppError, AppResult};
use crate::models::{
    CatalogStats, ChannelEditInput, ChannelGroup, ChannelItem, ConnectionTestResult,
    DisplaySettings, EpgChannelHit, EpgMapping, EpgProgram, M3uCredentials, MultiViewPersistedState, MultiViewSlotStatusInfo,
    NameCleanupConfig, PlaybackSettings, ReminderItem, ScheduleRecordingInput, SourceCredentials,
    SourceSummary, SourceType, UnifiedSearchResults, VodCategory, VodLanguageCount, VodMovieDetail,
    VodCopy, VodResumeEntry, VodSeriesDetail, VodTitle, VodTitlePage, VodWatchlistEntry, XtreamCredentials,
};
use crate::parsers::{backup, catchup, cleanup, m3u, xmltv, xtream};
use crate::player::manager::{CatchupContext, PlayTarget, PlayerManager, PlayerTelemetry, SourceFallback};
use crate::player::win32_host::VideoRect;
use crate::recording::{live_share::LiveShare, DvrManager, RecordingItem};
use crate::relay::{
    pairing::{self, PairingPollResponse, PairingSessionInfo},
    remote_edit::{self, EditSessionInfo, ParsedEditBatch},
    RelaySession, RelaySessions,
};
use crate::security::{
    parental::{self, ParentalStatus, PinVerifyResult},
    vault::{self, ZeroizingSourceCredentials},
};

pub(crate) const VOD_CACHE_TTL_MS: i64 = 86_400_000;
pub(crate) const VOD_DETAILS_CACHE_TTL_MS: i64 = 7 * 86_400_000;
/// Guide data fetched for channels the imported guide does not cover: kept 5 minutes, at most
/// 2,000 entries (P2-18).
pub(crate) const EPG_FALLBACK_CACHE_TTL_MS: i64 = 5 * 60_000;
pub(crate) const EPG_FALLBACK_CACHE_ENTRIES: usize = 2_000;
const MULTIVIEW_STATE_SETTINGS_KEY: &str = "multiview_state_v1";

pub struct AppState {
    pub db: Arc<Database>,
    pub http: Client,
    pub player: Arc<PlayerManager>,
    pub live_share: Arc<LiveShare>,
    pub dvr: Arc<DvrManager>,
    pub epg_fallback_cache: Arc<parking_lot::Mutex<crate::epg_cache::EpgFallbackCache>>,
    pub installer_setup_mode: bool,
    pub playback_settings: Arc<RwLock<PlaybackSettings>>,
    pub creds_cache: Arc<RwLock<HashMap<String, ZeroizingSourceCredentials>>>,
    pub relay_sessions: Arc<RelaySessions>,
    /// Last/previous/recent channel writes, off the zap path (P2-02).
    pub zap_book: Arc<crate::bookkeeping::ZapBookkeeper>,
    /// Refreshes and syncs with progress and cancellation (P2-12).
    pub jobs: Arc<crate::jobs::JobManager>,
    /// The mpv or VLC a stream was handed to (P4-10).
    pub external: Arc<crate::player::external::ExternalPlayers>,
    pub downloads: Arc<crate::downloads::DownloadManager>,
    /// TMDB lookups (P4-15), shared so a 429 pause holds for every lookup.
    pub tmdb: Arc<crate::parsers::tmdb::TmdbClient>,
}

type CredentialsCache = RwLock<HashMap<String, ZeroizingSourceCredentials>>;

fn missing_credentials_error() -> AppError {
    AppError::Security("Missing credentials in Windows Credential Manager".into())
}

/// Clones the cached credentials for `source_id`. The read guard is dropped before this returns.
fn cached_credentials(cache: &CredentialsCache, source_id: &str) -> Option<SourceCredentials> {
    let hit = cache.read().get(source_id).map(ZeroizingSourceCredentials::clone_inner);
    hit
}

fn store_cached_credentials(cache: &CredentialsCache, source_id: &str, creds: &SourceCredentials) {
    cache
        .write()
        .insert(source_id.to_string(), ZeroizingSourceCredentials::new(creds.clone()));
}

/// Returns the cached credentials for `source_id`, or loads them with `load` and caches them.
///
/// Always take the cache through this helper (or `cached_credentials`). Under Rust 2021 a guard
/// created in an `if let` condition lives until the end of the whole statement, `else` block
/// included, so `if let Some(c) = cache.read()..get(..) { .. } else { cache.write().. }` asks for
/// the write lock while the same thread still holds the read lock and deadlocks on every cache
/// miss (P1-34).
fn cached_or_load(
    cache: &CredentialsCache,
    source_id: &str,
    load: impl FnOnce() -> AppResult<Option<SourceCredentials>>,
) -> AppResult<SourceCredentials> {
    if let Some(creds) = cached_credentials(cache, source_id) {
        return Ok(creds);
    }
    let creds = load()?.ok_or_else(missing_credentials_error)?;
    store_cached_credentials(cache, source_id, &creds);
    Ok(creds)
}

impl AppState {
    pub fn get_credentials(&self, source_id: &str) -> AppResult<SourceCredentials> {
        cached_or_load(&self.creds_cache, source_id, || vault::load_source_credentials(source_id))
    }

    pub async fn get_credentials_async(&self, source_id: &str) -> AppResult<SourceCredentials> {
        if let Some(creds) = cached_credentials(&self.creds_cache, source_id) {
            return Ok(creds);
        }
        let sid = source_id.to_string();
        let creds = run_blocking(move || {
            vault::load_source_credentials(&sid)?.ok_or_else(missing_credentials_error)
        })
        .await?;
        store_cached_credentials(&self.creds_cache, source_id, &creds);
        Ok(creds)
    }

    pub fn cache_credentials(&self, source_id: &str, creds: &SourceCredentials) {
        store_cached_credentials(&self.creds_cache, source_id, creds);
    }

    pub fn invalidate_credentials(&self, source_id: &str) {
        self.creds_cache.write().remove(source_id);
    }

    pub fn get_playback_settings_cached(&self) -> PlaybackSettings {
        self.playback_settings.read().clone()
    }
}

pub(crate) async fn run_blocking<F, T>(f: F) -> AppResult<T>
where
    F: FnOnce() -> AppResult<T> + Send + 'static,
    T: Send + 'static,
{
    // A job's blocking steps check for cancellation and report progress (P2-12).
    let job = crate::jobs::current();
    tokio::task::spawn_blocking(move || {
        let _job = job.map(crate::jobs::enter);
        f()
    })
    .await
    .map_err(|e| AppError::Invalid(format!("Background task failed: {e}")))?
}

async fn run_blocking_infallible<F, T>(f: F) -> AppResult<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let job = crate::jobs::current();
    tokio::task::spawn_blocking(move || {
        let _job = job.map(crate::jobs::enter);
        f()
    })
    .await
    .map_err(|e| AppError::Invalid(format!("Background task failed: {e}")))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsBundle {
    pub playback: PlaybackSettings,
    pub display: DisplaySettings,
    pub name_cleanup: NameCleanupConfig,
    pub keybindings: Value,
    pub last_channel_id: Option<String>,
    pub prev_channel_id: Option<String>,
    pub active_group_preset: Option<String>,
    pub ui_prefs: Value,
}

fn host_from_url(raw: &str) -> String {
    Url::parse(raw.trim())
        .ok()
        .and_then(|u| {
            u.host_str().map(|h| {
                if let Some(p) = u.port() {
                    format!("{h}:{p}")
                } else {
                    h.to_string()
                }
            })
        })
        .unwrap_or_else(|| "source".into())
}

/// The renderer has shown the channel list for the first time since launch (P2-21). Closes the
/// `perf.launch` "ready" span and logs the time once; later calls do nothing.
#[tauri::command]
pub fn perf_launch_ready(state: State<'_, AppState>) {
    if let Some(ms) = crate::perf::launch_ready() {
        state.player.push_log(&format!("Launch: channel list shown {ms:.0} ms after start"));
    }
}

#[tauri::command]
pub fn is_installer_setup_mode(state: State<'_, AppState>) -> bool {
    state.installer_setup_mode
}

#[tauri::command]
pub fn finish_installer_setup(app: tauri::AppHandle) {
    app.exit(0);
}

#[tauri::command]
pub async fn list_sources(state: State<'_, AppState>, stored_counts: Option<bool>) -> AppResult<Vec<SourceSummary>> {
    // The Settings and account lists show live counts; playback and search use the stored ones,
    // as does the first paint at launch (P3-05), which then loads the live ones.
    let db = Arc::clone(&state.db);
    if stored_counts == Some(true) {
        return run_blocking(move || db.list_sources()).await;
    }
    run_blocking(move || db.list_sources_with_counts()).await
}

#[tauri::command]
pub async fn test_xtream_connection_cmd(
    state: State<'_, AppState>,
    server: String,
    username: String,
    password: String,
) -> AppResult<ConnectionTestResult> {
    let creds = XtreamCredentials {
        server,
        username,
        password,
        epg_url: String::new(),
    };
    Ok(xtream::test_xtream_connection(&state.http, &creds).await)
}

#[tauri::command]
pub async fn add_xtream_source(
    state: State<'_, AppState>,
    name: String,
    server: String,
    username: String,
    password: String,
    make_primary: bool,
) -> AppResult<SourceSummary> {
    require_settings_access_async(&state).await?;
    add_xtream_source_inner(&state, name, server, username, password, make_primary).await
}

async fn find_matching_existing_source(
    state: &AppState,
    xtream_match: Option<(&str, &str)>,
    m3u_playlist_url: Option<&str>,
) -> AppResult<Option<(SourceSummary, Option<SourceCredentials>)>> {
    let db = Arc::clone(&state.db);
    let existing_sources = run_blocking(move || db.list_sources()).await?;
    let mut orphaned_host_match: Option<SourceSummary> = None;
    for src in existing_sources {
        let creds_opt = state.get_credentials_async(&src.id).await.ok();
        if let Some((target_host, target_user)) = xtream_match {
            match creds_opt {
                Some(SourceCredentials::Xtream(ref xc)) => {
                    if host_from_url(&xc.server).eq_ignore_ascii_case(target_host)
                        && xc.username.trim().eq_ignore_ascii_case(target_user.trim())
                    {
                        return Ok(Some((src, creds_opt)));
                    }
                }
                Some(SourceCredentials::M3u(ref mc)) => {
                    if let Some(parsed_xc) = xtream::parse_xtream_from_url(&mc.playlist_url) {
                        if host_from_url(&parsed_xc.server).eq_ignore_ascii_case(target_host)
                            && parsed_xc
                                .username
                                .trim()
                                .eq_ignore_ascii_case(target_user.trim())
                        {
                            return Ok(Some((src, creds_opt)));
                        }
                    }
                }
                None => {
                    if orphaned_host_match.is_none()
                        && src.display_host.eq_ignore_ascii_case(target_host)
                    {
                        orphaned_host_match = Some(src);
                    }
                }
            }
        } else if let Some(target_url) = m3u_playlist_url {
            match creds_opt {
                Some(SourceCredentials::M3u(ref mc)) => {
                    if mc.playlist_url.trim() == target_url.trim() {
                        return Ok(Some((src, creds_opt)));
                    }
                }
                None => {
                    let target_host = host_from_url(target_url);
                    if orphaned_host_match.is_none()
                        && src.source_type == SourceType::M3u
                        && src.display_host.eq_ignore_ascii_case(&target_host)
                    {
                        orphaned_host_match = Some(src);
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(orphan) = orphaned_host_match {
        return Ok(Some((orphan, None)));
    }
    Ok(None)
}

async fn add_xtream_source_inner(
    state: &AppState,
    name: String,
    server: String,
    username: String,
    password: String,
    make_primary: bool,
) -> AppResult<SourceSummary> {
    add_xtream_source_with_epg(
        state,
        name,
        server,
        username,
        password,
        String::new(),
        make_primary,
    )
    .await
}

async fn add_xtream_source_with_epg(
    state: &AppState,
    name: String,
    server: String,
    username: String,
    password: String,
    epg_url: String,
    make_primary: bool,
) -> AppResult<SourceSummary> {
    let mut creds = XtreamCredentials {
        server: server.trim().trim_end_matches('/').to_string(),
        username: username.trim().to_string(),
        password,
        epg_url: epg_url.trim().to_string(),
    };
    if let Some(mut parsed) = xtream::parse_xtream_from_url(&creds.server) {
        parsed.epg_url = creds.epg_url.clone();
        creds = parsed;
    }

    let test_res = xtream::test_xtream_connection(&state.http, &creds).await;
    if let Some(resolved) = test_res.resolved_server {
        creds.server = resolved;
    }

    let display_host = host_from_url(&creds.server);
    let matched = find_matching_existing_source(
        state,
        Some((&display_host, &creds.username)),
        None,
    )
    .await?;

    let (id, existing_opt, existing_epg) = match matched {
        Some((existing_src, existing_creds)) => {
            let prev_epg = match existing_creds {
                Some(SourceCredentials::Xtream(xc)) => xc.epg_url,
                Some(SourceCredentials::M3u(mc)) => mc.epg_url,
                None => String::new(),
            };
            (existing_src.id.clone(), Some(existing_src), prev_epg)
        }
        None => (format!("src_{}", Uuid::new_v4().simple()), None, String::new()),
    };

    if creds.epg_url.is_empty() && !existing_epg.is_empty() {
        creds.epg_url = existing_epg;
    }

    let source_name = if !name.trim().is_empty() {
        name.trim().to_string()
    } else if let Some(ref existing_src) = existing_opt {
        existing_src.name.clone()
    } else {
        display_host.clone()
    };

    let db = Arc::clone(&state.db);
    let id_for_db = id.clone();
    let creds_for_vault = creds.clone();
    let summary = run_blocking(move || {
        let existing = db.list_sources()?;
        let (slot, is_primary, epg_offset_minutes, user_agent, referrer, last_sync_ms) =
            if let Some(ref ex) = existing_opt {
                if ex.source_type == SourceType::M3u {
                    let _ = db.clear_m3u_vod_items(&id_for_db);
                }
                (
                    ex.slot,
                    make_primary || ex.is_primary,
                    ex.epg_offset_minutes,
                    ex.user_agent.clone(),
                    ex.referrer.clone(),
                    ex.last_sync_ms,
                )
            } else {
                (
                    db.next_source_slot()?,
                    make_primary || existing.is_empty(),
                    0,
                    String::new(),
                    String::new(),
                    0,
                )
            };
        vault::store_xtream_credentials(&id_for_db, &creds_for_vault)?;

        let summary = SourceSummary {
            id: id_for_db.clone(),
            name: source_name,
            source_type: SourceType::Xtream,
            display_host,
            slot,
            is_active: true,
            is_primary,
            epg_offset_minutes,
            user_agent,
            referrer,
            last_sync_ms,
            expiry_epoch: test_res.expiry_epoch,
            max_connections: test_res.max_connections,
            server_offset_sec: test_res.server_offset_sec,
            has_epg_url: true,
            channel_count: 0,
            vod_count: 0,
            allow_insecure_tls: false,
        };
        db.upsert_source(&summary)?;
        Ok(summary)
    })
    .await?;

    state.cache_credentials(&id, &SourceCredentials::Xtream(creds));

    if !state.installer_setup_mode {
        let _ = refresh_source_catalog_inner(state, &id).await;
    }

    let db = Arc::clone(&state.db);
    let id_lookup = id.clone();
    Ok(run_blocking(move || db.get_source_by_id(&id_lookup))
        .await?
        .unwrap_or(summary))
}

#[tauri::command]
pub async fn add_m3u_source(
    state: State<'_, AppState>,
    name: String,
    playlist_url: String,
    epg_url: String,
    make_primary: bool,
) -> AppResult<SourceSummary> {
    require_settings_access_async(&state).await?;
    add_m3u_source_inner(&state, name, playlist_url, epg_url, make_primary, true).await
}

/// With `strict` (the Add dialogs), a new source whose playlist cannot be loaded is removed again
/// and the error returned, so a wrong address is reported instead of leaving an empty source
/// (Sprint 12 finding). A source that was already there keeps its catalogue and stays, as does
/// one whose first load the user cancelled.
async fn add_m3u_source_inner(
    state: &AppState,
    name: String,
    playlist_url: String,
    epg_url: String,
    make_primary: bool,
    strict: bool,
) -> AppResult<SourceSummary> {
    let url = playlist_url.trim().to_string();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(AppError::Invalid("Playlist URL must start with http:// or https://".into()));
    }

    if let Some(xc) = xtream::parse_xtream_from_url(&url) {
        return add_xtream_source_with_epg(
            state,
            name,
            xc.server,
            xc.username,
            xc.password,
            epg_url,
            make_primary,
        )
        .await;
    }

    let mut epg = epg_url.trim().to_string();
    let matched = find_matching_existing_source(state, None, Some(&url)).await?;
    let (id, existing_opt, existing_epg) = match matched {
        Some((existing_src, existing_creds)) => {
            let prev_epg = match existing_creds {
                Some(SourceCredentials::M3u(mc)) => mc.epg_url,
                Some(SourceCredentials::Xtream(xc)) => xc.epg_url,
                None => String::new(),
            };
            (existing_src.id.clone(), Some(existing_src), prev_epg)
        }
        None => (format!("src_{}", Uuid::new_v4().simple()), None, String::new()),
    };
    let is_new = existing_opt.is_none();
    if epg.is_empty() && !existing_epg.is_empty() {
        epg = existing_epg;
    }

    let display_host = host_from_url(&url);
    let source_name = if !name.trim().is_empty() {
        name.trim().to_string()
    } else if let Some(ref existing_src) = existing_opt {
        existing_src.name.clone()
    } else {
        display_host.clone()
    };

    let m3u_creds = M3uCredentials {
        playlist_url: url,
        epg_url: epg.clone(),
    };
    let creds_for_vault = m3u_creds.clone();
    let db = Arc::clone(&state.db);
    let id_for_db = id.clone();

    let summary = run_blocking(move || {
        let existing = db.list_sources()?;
        let (slot, is_primary, epg_offset_minutes, user_agent, referrer, last_sync_ms) =
            if let Some(ref ex) = existing_opt {
                (
                    ex.slot,
                    make_primary || ex.is_primary,
                    ex.epg_offset_minutes,
                    ex.user_agent.clone(),
                    ex.referrer.clone(),
                    ex.last_sync_ms,
                )
            } else {
                (
                    db.next_source_slot()?,
                    make_primary || existing.is_empty(),
                    0,
                    String::new(),
                    String::new(),
                    0,
                )
            };
        vault::store_m3u_credentials(&id_for_db, &creds_for_vault)?;

        let summary = SourceSummary {
            id: id_for_db.clone(),
            name: source_name,
            source_type: SourceType::M3u,
            display_host,
            slot,
            is_active: true,
            is_primary,
            epg_offset_minutes,
            user_agent,
            referrer,
            last_sync_ms,
            expiry_epoch: None,
            max_connections: None,
            server_offset_sec: 0,
            has_epg_url: !epg.is_empty(),
            channel_count: 0,
            vod_count: 0,
            allow_insecure_tls: false,
        };
        db.upsert_source(&summary)?;
        Ok(summary)
    })
    .await?;

    state.cache_credentials(&id, &SourceCredentials::M3u(m3u_creds));

    if !state.installer_setup_mode {
        let refreshed = refresh_source_catalog_inner(state, &id).await;
        if let Err(e) = refreshed {
            if strict && is_new && should_drop_new_source(&e) {
                state.player.push_log(&format!("M3U add: the playlist could not be loaded; the new source is removed: {e}"));
                remove_source(state, &id).await?;
                // The reason without its own "Invalid input:" prefix, which the outer error adds.
                let why = match &e {
                    AppError::Invalid(m) => m.clone(),
                    other => other.to_string(),
                };
                return Err(AppError::Invalid(format!("The playlist could not be loaded: {why}")));
            }
        }
    }

    let db = Arc::clone(&state.db);
    let id_lookup = id.clone();
    Ok(run_blocking(move || db.get_source_by_id(&id_lookup))
        .await?
        .unwrap_or(summary))
}

#[tauri::command]
pub async fn update_source(
    state: State<'_, AppState>,
    source_id: String,
    name: String,
    epg_offset_minutes: i32,
    user_agent: String,
    referrer: String,
) -> AppResult<SourceSummary> {
    require_settings_access_async(&state).await?;
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        let mut src = db
            .get_source_by_id(&source_id)?
            .ok_or_else(|| AppError::Invalid("Source not found".into()))?;
        if !name.trim().is_empty() {
            src.name = name.trim().to_string();
        }
        src.epg_offset_minutes = epg_offset_minutes.clamp(-720, 720);
        src.user_agent = user_agent.trim().to_string();
        src.referrer = referrer.trim().to_string();
        db.upsert_source(&src)?;
        Ok(src)
    })
    .await
}

#[tauri::command]
pub async fn toggle_source_active(
    state: State<'_, AppState>,
    source_id: String,
    active: bool,
) -> AppResult<()> {
    require_settings_access_async(&state).await?;
    let db = Arc::clone(&state.db);
    run_blocking(move || db.set_source_active(&source_id, active)).await
}

#[tauri::command]
pub async fn set_source_primary(state: State<'_, AppState>, source_id: String) -> AppResult<()> {
    require_settings_access_async(&state).await?;
    let db = Arc::clone(&state.db);
    run_blocking(move || db.set_source_primary(&source_id)).await
}

/// "Trust anyway" for a provider whose stream certificate is not trusted, or undo it (P1-31).
/// A settings change, so it needs the settings unlock when the settings lock is on.
#[tauri::command]
pub async fn set_source_insecure_tls(
    state: State<'_, AppState>,
    source_id: String,
    allow: bool,
) -> AppResult<()> {
    require_settings_access_async(&state).await?;
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        if !db.set_source_insecure_tls(&source_id, allow)? {
            return Err(AppError::Invalid("Source missing".into()));
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn delete_source(state: State<'_, AppState>, source_id: String) -> AppResult<()> {
    require_settings_access_async(&state).await?;
    remove_source(&state, &source_id).await
}

async fn remove_source(state: &AppState, source_id: &str) -> AppResult<()> {
    state.invalidate_credentials(source_id);
    let db = Arc::clone(&state.db);
    let source_id = source_id.to_string();
    run_blocking(move || {
        db.delete_source(&source_id)?;
        vault::delete_source_credentials(&source_id)?;
        Ok(())
    })
    .await
}

/// Whether a failed first load removes a new source: any failure but the user's Cancel.
fn should_drop_new_source(e: &AppError) -> bool {
    !matches!(e, AppError::Cancelled)
}

#[tauri::command]
pub async fn refresh_source_catalog(
    state: State<'_, AppState>,
    source_id: String,
) -> AppResult<SourceSummary> {
    refresh_source_catalog_inner(&state, &source_id).await
}

/// Guide URLs a playlist's header enables by itself; more are a provider's catalogue (P4-12,
/// IPTVnator enables five the same way).
const MAX_HEADER_GUIDE_URLS: usize = 5;
/// Guide URLs one source imports.
const MAX_GUIDE_URLS: usize = 8;

/// The guide URLs of a source (P4-12): the ones the user entered (several: one per line, or
/// separated by spaces or commas), else `fallback` (the playlist header's, or the one an Xtream
/// login gives).
fn guide_urls(entered: &str, fallback: Vec<String>) -> Vec<String> {
    let mut urls = m3u::split_guide_urls(entered);
    if urls.is_empty() {
        urls = fallback;
    }
    urls.truncate(MAX_GUIDE_URLS);
    urls
}

/// The key a guide URL's programmes and channels are stored under (P4-12): FNV-1a of the URL,
/// never 0 (0 marks rows from before, which belong to the source's first URL).
fn guide_feed_key(url: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in url.trim().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    match h as i64 {
        0 => 1,
        k => k,
    }
}

/// A guide URL's host, for messages: its path and query may carry a login.
fn guide_url_host(url: &str) -> String {
    reqwest::Url::parse(url.trim())
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "a guide URL".into())
}

async fn run_epg_sync_for_source(
    jobs: Arc<crate::jobs::JobManager>,
    http: Client,
    db: Arc<Database>,
    player: Arc<PlayerManager>,
    source_id: String,
    source_name: String,
    xmltv_urls: Vec<String>,
    user_agent: String,
    referrer: String,
    now_ms: i64,
) {
    let xmltv_urls: Vec<String> =
        xmltv_urls.into_iter().map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).collect();
    if xmltv_urls.is_empty() {
        player.push_log(&format!("EPG sync skipped for '{}': empty XMLTV URL", source_name));
        return;
    }
    // Runs as a job: progress events, and Cancel discards the staged guide (P2-12). One guide
    // sync per source at a time (P2-05): a second one started meanwhile is skipped.
    let guard = match jobs.start_single("epg", "", &source_id, &source_name, "Downloading guide") {
        crate::jobs::Flight::Lead(g) => g,
        crate::jobs::Flight::Follow(f) => {
            player.push_log(&format!(
                "EPG sync for '{}' is already running (job {}); not starting another",
                source_name,
                f.job_id()
            ));
            return;
        }
    };
    let res = crate::jobs::scope(
        guard.job().clone(),
        epg_sync_job(http, db, player, source_id.clone(), source_name, xmltv_urls, user_agent, referrer, now_ms),
    )
    .await;
    if guard.finish(res).is_ok() {
        jobs.catalog_updated(&source_id, &["guide"]);
    }
}

/// One guide URL of an import (P4-12): downloads it and writes its programmes into the
/// import's generation `gen` under `feed`. Returns the programmes written and the channels the
/// guide lists.
#[allow(clippy::too_many_arguments)]
async fn import_guide_url(
    http: &Client,
    db: &Arc<Database>,
    player: &Arc<PlayerManager>,
    source_id: &str,
    source_name: &str,
    xmltv_url: &str,
    user_agent: &str,
    referrer: &str,
    keys: Arc<xmltv::ChannelKeys>,
    gen: i64,
    feed: i64,
    id_tag: String,
    window: (i64, i64),
) -> AppResult<(usize, Vec<xmltv::XmltvChannel>)> {
    player.push_log(&format!(
        "EPG sync starting for '{}': {} (allowed_ids={})",
        source_name,
        xmltv_url.trim(),
        keys.allowed.len()
    ));

    // Through the host's breaker (P4-13) since Sprint 13.
    let permit = crate::net::host_guard::admit(xmltv_url.trim()).inspect_err(|e| {
        player.push_log(&format!("EPG fetch held for '{source_name}': {e}"));
    })?;
    let mut req = http.get(xmltv_url.trim());
    if !user_agent.trim().is_empty() {
        req = req.header("User-Agent", user_agent.trim());
    }
    if !referrer.trim().is_empty() {
        req = req.header("Referer", referrer.trim());
    }

    let sent = crate::jobs::cancellable(async {
        let sent = req.send().await;
        match &sent {
            Ok(_) => permit.settle(crate::net::host_guard::Outcome::Answered),
            Err(e) => permit.settle(crate::net::host_guard::classify(e)),
        }
        Ok(sent)
    })
    .await?;
    let resp = match sent {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            player.push_log(&format!(
                "EPG fetch for '{}' returned HTTP {}",
                source_name,
                r.status()
            ));
            return Err(AppError::Invalid(format!("EPG fetch returned HTTP {}", r.status())));
        }
        Err(e) => {
            // without_url: an Xtream XMLTV URL carries the username and password.
            let e = e.without_url();
            player.push_log(&format!("EPG fetch failed for '{}': {}", source_name, e));
            return Err(AppError::from(e));
        }
    };

    let (reader, pump_handle) = xtream::spawn_response_reader(resp);
    let sid = source_id.to_string();
    let db_for_epg = Arc::clone(db);
    let parsed = run_blocking(move || {
        let mut channels = Vec::new();
        let res = xmltv::parse_xmltv_feed(&sid, &id_tag, reader, &keys, window.0, window.1, 5000, &mut channels, |batch| {
            crate::jobs::check()?; // Cancel lands between batches
            db_for_epg.stage_epg_feed_batch(gen, feed, batch)
        });
        Ok((res, channels))
    })
    .await;

    let pump_err = match pump_handle.await {
        Ok(Err(pe)) => Some(pe),
        Err(je) => Some(je.to_string()),
        Ok(Ok(())) => None,
    };
    let (parse_res, channels) = parsed?;
    let count = match (parse_res, pump_err) {
        (_, Some(pe)) => Err(AppError::Invalid(format!("EPG download failed: {pe}"))),
        (res, None) => res,
    }?;
    crate::jobs::check()?;
    Ok((count, channels))
}

#[allow(clippy::too_many_arguments)]
async fn epg_sync_job(
    http: Client,
    db: Arc<Database>,
    player: Arc<PlayerManager>,
    source_id: String,
    source_name: String,
    xmltv_urls: Vec<String>,
    user_agent: String,
    referrer: String,
    now_ms: i64,
) -> AppResult<usize> {
    // Wall time of the whole sync, download included (closed when this function returns).
    let _perf = tracing::info_span!("perf.epg_import");

    let allowed = match run_blocking({
        let db = Arc::clone(&db);
        let sid = source_id.clone();
        move || db.epg_channel_keys_for_source(&sid)
    })
    .await
    {
        Ok(ids) => Arc::new(ids),
        Err(e) => {
            player.push_log(&format!(
                "EPG allowed-ids query failed for '{}': {}",
                source_name, e
            ));
            return Err(e);
        }
    };

    // Every guide URL of the source goes into one new generation, which becomes the guide only
    // after the last one; until then every read shows the previous guide, and an import that
    // fails keeps it (P1-01, P2-08). A URL that fails while others load keeps its previous
    // programmes (P4-12).
    let gen = {
        let db_c = Arc::clone(&db);
        let sid = source_id.clone();
        run_blocking(move || db_c.begin_epg_stage(&sid)).await?
    };
    let window = (now_ms - 7 * 86_400_000, now_ms + 48 * 3_600_000);
    let total_urls = xmltv_urls.len();
    let mut count = 0usize;
    let mut listed: Vec<(i64, xmltv::XmltvChannel)> = Vec::new();
    // (position, feed, URL, error) of each URL that failed.
    let mut failed: Vec<(usize, i64, String, AppError)> = Vec::new();
    for (idx, url) in xmltv_urls.iter().enumerate() {
        if crate::jobs::check().is_err() {
            break;
        }
        let feed = guide_feed_key(url);
        // A source with one guide URL writes the programme ids it always has; with several,
        // each URL's ids carry its key, so no two can be the same (P4-12).
        let id_tag = if total_urls > 1 { format!("{:016x}-", feed as u64) } else { String::new() };
        if total_urls > 1 {
            if let Some(j) = crate::jobs::current() {
                j.phase(&format!("Downloading guide {} of {}", idx + 1, total_urls), 0);
            }
        }
        let res = import_guide_url(
            &http, &db, &player, &source_id, &source_name, url, &user_agent, &referrer,
            Arc::clone(&allowed), gen, feed, id_tag, window,
        )
        .await;
        match res {
            Ok((n, channels)) => {
                count += n;
                listed.extend(channels.into_iter().map(|c| (feed, c)));
            }
            Err(e) => failed.push((idx, feed, url.clone(), e)),
        }
    }

    let parse_res: AppResult<usize> = if crate::jobs::check().is_err() {
        Err(AppError::Cancelled)
    } else if failed.len() == total_urls {
        Err(failed.remove(0).3)
    } else if failed.is_empty() {
        Ok(count)
    } else {
        let feeds: Vec<i64> = failed.iter().map(|f| f.1).collect();
        let legacy_as = failed.iter().find(|f| f.0 == 0).map(|f| f.1);
        let db_c = Arc::clone(&db);
        let sid_c = source_id.clone();
        run_blocking(move || db_c.carry_epg_feeds(&sid_c, gen, &feeds, legacy_as))
            .await
            .map(|carried| {
                player.push_log(&format!(
                    "EPG sync for '{}': {} of {} guide URLs failed; kept their {} previous programmes",
                    source_name,
                    failed.len(),
                    total_urls,
                    carried
                ));
                count + carried
            })
    };

    if parse_res.is_ok() {
        // The channels the guide lists, for matching channels by hand. Written even when no
        // programme matched: that is when a match is needed.
        let kept: Vec<i64> = failed.iter().map(|f| f.1).collect();
        let listed = std::mem::take(&mut listed);
        let n = listed.len();
        let db_c = Arc::clone(&db);
        let sid_c = source_id.clone();
        if let Err(e) = run_blocking(move || db_c.replace_epg_channels(&sid_c, &kept, &listed)).await {
            player.push_log(&format!("EPG channel list for '{}' not saved ({} channels): {}", source_name, n, e));
        }
    }

    let parse_res = match parse_res {
        Ok(count) => {
            if let Some(j) = crate::jobs::current() {
                j.phase("Saving guide", 0);
            }
            let db_c = Arc::clone(&db);
            let sid_c = source_id.clone();
            match run_blocking(move || db_c.flip_epg_stage(&sid_c, gen)).await {
                Ok(None) => Ok(0),
                Ok(Some(old)) => {
                    // The new guide shows from here; removing the old one is housekeeping
                    // (P2-08). It is not cancelled; if the app closes first, the next start
                    // finishes it.
                    player.push_log(&format!("EPG synced for '{}': {} programs", source_name, count));
                    if let Some(j) = crate::jobs::current() {
                        j.phase("Removing the old guide", 0);
                    }
                    let t0 = std::time::Instant::now();
                    let db_c = Arc::clone(&db);
                    let sid_c = source_id.clone();
                    match run_blocking(move || db_c.delete_epg_gen(&sid_c, old)).await {
                        Ok(n) => player.push_log(&format!(
                            "EPG cleanup for '{}': removed {} old programmes in {} ms",
                            source_name,
                            n,
                            t0.elapsed().as_millis()
                        )),
                        Err(e) => player.push_log(&format!(
                            "EPG cleanup for '{}' stopped: {} (the next start finishes it)",
                            source_name, e
                        )),
                    }
                    Ok(count.max(1))
                }
                Err(e) => Err(e),
            }
        }
        Err(e) => {
            let db_c = Arc::clone(&db);
            let sid_c = source_id.clone();
            let _ = run_blocking(move || db_c.discard_epg_stage(&sid_c, gen)).await;
            Err(e)
        }
    };
    if parse_res.is_ok() && !failed.is_empty() {
        let what: Vec<String> =
            failed.iter().map(|(_, _, url, e)| format!("{}: {}", guide_url_host(url), e)).collect();
        player.notify_sync_problem(&format!(
            "Guide for '{}': {} of {} guide URLs failed ({}); kept their previous programmes",
            source_name,
            failed.len(),
            total_urls,
            what.join("; ")
        ));
    }
    match parse_res {
        Ok(0) => {
            player.push_log(&format!(
                "EPG sync for '{}' found no programmes for its channels; kept the previous guide",
                source_name
            ));
            Ok(0)
        }
        Ok(count) => Ok(count), // logged at the flip
        Err(e) => {
            if crate::jobs::check().is_err() {
                player.push_log(&format!("EPG sync cancelled for '{}'; kept the previous guide", source_name));
                return Err(AppError::Cancelled);
            }
            player.notify_sync_problem(&format!(
                "EPG sync failed for '{}': {} (kept the previous guide)",
                source_name, e
            ));
            Err(e)
        }
    }
}

/// The groups and channels an M3U playlist stores (shared with the benchmarks, P2-01).
pub fn m3u_catalog_inserts(
    sid: &str,
    parsed_channels: &[m3u::ParsedM3uChannel],
    src_ua: &str,
    src_ref: &str,
) -> (Vec<GroupInsert>, Vec<ChannelInsert>) {
    let group_names = m3u::build_group_order(parsed_channels);
    let groups: Vec<GroupInsert> = group_names
        .iter()
        .enumerate()
        .map(|(idx, gname)| GroupInsert {
            id: m3u::m3u_group_id(sid, gname),
            source_id: sid.to_string(),
            raw_id: String::new(),
            name: gname.clone(),
            order_index: idx as i32,
        })
        .collect();
    let ids = m3u::stable_channel_ids(sid, parsed_channels);
    let channels: Vec<ChannelInsert> = parsed_channels
        .iter()
        .zip(ids)
        .map(|(ch, id)| ChannelInsert {
            id,
            source_id: sid.to_string(),
            group_id: m3u::m3u_group_id(sid, &ch.group),
            group_title: ch.group.clone(),
            provider_name: ch.name.clone(),
            stream_id: ch.stream_id.clone(),
            raw_m3u_url: Some(m3u::with_header_suffix(&ch.url, &ch.header_suffix)),
            logo_url: ch.logo.clone(),
            tvg_id: ch.tvg_id.clone(),
            tvg_name: ch.tvg_name.clone(),
            channel_number: ch.channel_number,
            user_agent: if ch.user_agent.is_empty() { src_ua.to_string() } else { ch.user_agent.clone() },
            http_referrer: if ch.referrer.is_empty() { src_ref.to_string() } else { ch.referrer.clone() },
            catchup_type: ch.catchup_type.clone(),
            catchup_days: ch.catchup_days,
            catchup_source: ch.catchup_source.clone(),
            tvg_shift_minutes: ch.tvg_shift_minutes,
        })
        .collect();
    (groups, channels)
}

fn spawn_background_epg_sync(
    jobs: Arc<crate::jobs::JobManager>,
    http: Client,
    db: Arc<Database>,
    player: Arc<PlayerManager>,
    source_id: String,
    source_name: String,
    xmltv_urls: Vec<String>,
    user_agent: String,
    referrer: String,
    now_ms: i64,
) {
    if xmltv_urls.iter().all(|u| u.trim().is_empty()) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        run_epg_sync_for_source(
            jobs,
            http,
            db,
            player,
            source_id,
            source_name,
            xmltv_urls,
            user_agent,
            referrer,
            now_ms,
        )
        .await;
    });
}

/// What [`sync_vod_single`] did.
pub(crate) enum VodSyncRun {
    /// This call ran the sync: categories and titles stored.
    Synced(usize, usize),
    /// The same sync was already running; this call waited for it.
    Joined(crate::jobs::Outcome),
}

/// The one way to sync an Xtream VOD list (P2-05): at most one sync per (source, movies or
/// series) runs at a time, as a job with progress and Cancel (P2-12). A second caller waits
/// for the running sync instead of downloading the list again.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sync_vod_single(
    jobs: &Arc<crate::jobs::JobManager>,
    http: &Client,
    db: Arc<Database>,
    player: &Arc<PlayerManager>,
    source_id: &str,
    source_name: &str,
    creds: &XtreamCredentials,
    user_agent: &str,
    referrer: &str,
    is_series: bool,
    now_ms: i64,
) -> AppResult<VodSyncRun> {
    let (variant, phase) = if is_series { ("series", "Downloading series") } else { ("movies", "Downloading movies") };
    match jobs.start_single("vod", variant, source_id, source_name, phase) {
        crate::jobs::Flight::Follow(f) => Ok(VodSyncRun::Joined(f.outcome().await)),
        crate::jobs::Flight::Lead(guard) => {
            let (res, stale_gen) = crate::jobs::scope(
                guard.job().clone(),
                xtream::sync_xtream_vod_cache(http, Arc::clone(&db), source_id, creds, user_agent, referrer, is_series, now_ms),
            )
            .await;
            let res = guard.finish(res);
            if res.is_ok() {
                jobs.catalog_updated(source_id, &[variant]);
            }
            if let Some(gen) = stale_gen {
                spawn_vod_cleanup(db, Arc::clone(player), source_id, source_name, is_series, gen);
            }
            res.map(|(cats, titles)| VodSyncRun::Synced(cats, titles))
        }
    }
}

/// The refresh log line for a catalogue save (P2-22): the new catalogue is shown after one short
/// transaction; the longest writer transaction is what a toggle or a zap could wait behind.
fn catalog_save_log(name: &str, saved: &crate::db::sqlite::CatalogWriteStats) -> String {
    let tail = if saved.cleanup_incomplete { "; the old rows' removal stopped (the next start finishes it)" } else { "" };
    format!(
        "Catalogue saved for '{}': shown after {:.0} ms, {} writer transactions, longest {:.0} ms; removed {} old rows in {:.0} ms total{}",
        name, saved.shown_after_ms, saved.transactions, saved.longest_tx_ms, saved.removed, saved.total_ms, tail
    )
}

/// Deletes a VOD generation nobody reads any more (the list a sync replaced, or a failed or
/// cancelled import) after the sync has ended, so nobody waiting for the sync waits for it
/// too (P2-09). A teardown stops it; the next start finishes it.
fn spawn_vod_cleanup(
    db: Arc<Database>,
    player: Arc<PlayerManager>,
    source_id: &str,
    source_name: &str,
    is_series: bool,
    gen: i64,
) {
    let (source_id, source_name) = (source_id.to_string(), source_name.to_string());
    let label = if is_series { "Series" } else { "Movies" };
    tauri::async_runtime::spawn_blocking(move || {
        let t0 = std::time::Instant::now();
        match db.delete_xtream_vod_gen(&source_id, is_series, gen) {
            Ok(n) => player.push_log(&format!(
                "VOD {label} cleanup for '{source_name}': removed {n} titles in {} ms",
                t0.elapsed().as_millis()
            )),
            Err(e) => player.push_log(&format!(
                "VOD {label} cleanup for '{source_name}' stopped: {e} (the next start finishes it)"
            )),
        }
    });
}

/// For the VOD commands: syncs a stale list through [`sync_vod_single`], waiting for a sync
/// already running; errors as the command's own.
async fn sync_stale_vod_for_command(
    state: &AppState,
    source_id: &str,
    creds: &XtreamCredentials,
    is_series: bool,
    now_ms: i64,
) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    let sid = source_id.to_string();
    let src = run_blocking(move || db.get_source_by_id(&sid)).await?;
    let (name, ua, rf) = src
        .map(|s| (s.name, s.user_agent, s.referrer))
        .unwrap_or_else(|| (source_id.to_string(), String::new(), String::new()));
    match sync_vod_single(
        &state.jobs,
        &state.http,
        Arc::clone(&state.db),
        &state.player,
        source_id,
        &name,
        creds,
        &ua,
        &rf,
        is_series,
        now_ms,
    )
    .await?
    {
        VodSyncRun::Synced(..) => Ok(()),
        VodSyncRun::Joined(outcome) => outcome.into_result(),
    }
}

/// When an Xtream VOD list can be shown (P2-07): a fresh list at once; a stale list that has
/// titles at once too, while a background sync refreshes it (its `catalog-updated` reloads the
/// open page); a list never synced, or empty, waits for the sync. Returns whether the titles
/// served are stale.
async fn serve_xtream_vod(
    state: &AppState,
    source_id: &str,
    creds: &XtreamCredentials,
    is_series: bool,
) -> AppResult<bool> {
    let now_ms = Utc::now().timestamp_millis();
    let db = Arc::clone(&state.db);
    let sid = source_id.to_string();
    let (synced_at, has_titles) = run_blocking(move || {
        Ok((db.get_xtream_vod_cache_synced_at(&sid, is_series)?, db.has_xtream_vod_titles(&sid, is_series)?))
    })
    .await?;
    if synced_at.is_some_and(|ts| now_ms - ts < VOD_CACHE_TTL_MS) {
        return Ok(false);
    }
    if !has_titles {
        sync_stale_vod_for_command(state, source_id, creds, is_series, now_ms).await?;
        return Ok(false);
    }
    spawn_background_vod_sync(state, source_id, creds, is_series);
    Ok(true)
}

/// Starts the sync of a stale VOD list behind a page already shown (P2-07), through P2-05's single
/// flight (a running sync is joined, not repeated). A list tried in the last
/// [`crate::scheduler::RETRY_BACKOFF`] is not tried again from here: a provider that is down, or
/// a sync the user cancelled, is not retried on every page; the scheduler keeps its own backoff.
fn spawn_background_vod_sync(state: &AppState, source_id: &str, creds: &XtreamCredentials, is_series: bool) {
    static TRIED: std::sync::OnceLock<parking_lot::Mutex<HashMap<(String, bool), std::time::Instant>>> =
        std::sync::OnceLock::new();
    {
        let mut tried = TRIED.get_or_init(Default::default).lock();
        let key = (source_id.to_string(), is_series);
        if tried.get(&key).is_some_and(|t| t.elapsed() < crate::scheduler::RETRY_BACKOFF) {
            return;
        }
        tried.insert(key, std::time::Instant::now());
    }
    let (jobs, http, db, player) =
        (Arc::clone(&state.jobs), state.http.clone(), Arc::clone(&state.db), Arc::clone(&state.player));
    let (source_id, creds) = (source_id.to_string(), creds.clone());
    tauri::async_runtime::spawn(async move {
        let db2 = Arc::clone(&db);
        let sid = source_id.clone();
        let src = run_blocking(move || db2.get_source_by_id(&sid)).await.ok().flatten();
        let (name, ua, rf) = src
            .map(|s| (s.name, s.user_agent, s.referrer))
            .unwrap_or_else(|| (source_id.clone(), String::new(), String::new()));
        let label = if is_series { "series" } else { "movies" };
        let res = sync_vod_single(
            &jobs,
            &http,
            db,
            &player,
            &source_id,
            &name,
            &creds,
            &ua,
            &rf,
            is_series,
            Utc::now().timestamp_millis(),
        )
        .await;
        match res {
            Ok(VodSyncRun::Synced(cats, titles)) => player.push_log(&format!(
                "VOD {label} list for '{name}' was stale and was shown; refreshed in the background: {cats} categories, {titles} titles"
            )),
            Ok(VodSyncRun::Joined(_)) => {}
            Err(e) => player.push_log(&format!(
                "VOD {label} list for '{name}' was stale and was shown; its background refresh failed: {e}"
            )),
        }
    });
}

fn spawn_background_xtream_post_sync(
    jobs: Arc<crate::jobs::JobManager>,
    http: Client,
    db: Arc<Database>,
    player: Arc<PlayerManager>,
    source_id: String,
    source_name: String,
    xmltv_urls: Vec<String>,
    creds: XtreamCredentials,
    user_agent: String,
    referrer: String,
    now_ms: i64,
) {
    tauri::async_runtime::spawn(async move {
        run_epg_sync_for_source(
            Arc::clone(&jobs),
            http.clone(),
            Arc::clone(&db),
            Arc::clone(&player),
            source_id.clone(),
            source_name.clone(),
            xmltv_urls,
            user_agent.clone(),
            referrer.clone(),
            now_ms,
        )
        .await;

        for is_series in [false, true] {
            let label = if is_series { "Series" } else { "Movies" };
            let res = sync_vod_single(
                &jobs,
                &http,
                Arc::clone(&db),
                &player,
                &source_id,
                &source_name,
                &creds,
                &user_agent,
                &referrer,
                is_series,
                now_ms,
            )
            .await;
            match res {
                Ok(VodSyncRun::Joined(outcome)) => {
                    // Whoever started that sync reports its result.
                    player.push_log(&format!(
                        "VOD {} sync for '{}' was already running; it ended {:?}",
                        label, source_name, outcome.state
                    ));
                    if outcome.state == crate::jobs::JobState::Cancelled {
                        break;
                    }
                }
                Err(AppError::Cancelled) => {
                    player.push_log(&format!(
                        "VOD {} sync cancelled for '{}'; kept the previous list",
                        label, source_name
                    ));
                    break; // a cancelled VOD sync stops this source's remaining VOD sync
                }
                Ok(VodSyncRun::Synced(cats, titles)) => {
                    player.push_log(&format!(
                        "VOD {} cache synced for '{}': {} categories, {} titles",
                        label, source_name, cats, titles
                    ));
                }
                Err(e) => {
                    player.notify_sync_problem(&format!(
                        "VOD {} sync failed for '{}': {} (kept the previous list)",
                        label, source_name, e
                    ));
                }
            }
        }
    });
}

pub(crate) async fn refresh_source_catalog_inner(
    state: &AppState,
    source_id: &str,
) -> AppResult<SourceSummary> {
    let db = Arc::clone(&state.db);
    let sid = source_id.to_string();
    let src = match run_blocking(move || {
        db.get_source_by_id(&sid)?
            .ok_or_else(|| AppError::Invalid("Source not found".into()))
    })
    .await
    {
        Ok(s) => s,
        Err(e) => {
            state
                .player
                .push_log(&format!("Source refresh failed ({}): {}", source_id, e));
            return Err(e);
        }
    };
    let creds = match state.get_credentials_async(source_id).await {
        Ok(c) => c,
        Err(e) => {
            state
                .player
                .push_log(&format!("Source refresh credentials failed for '{}': {}", src.name, e));
            return Err(e);
        }
    };
    // The rest runs as a job: progress events, and Cancel stops it at the next batch with the
    // previous catalogue intact (P2-12).
    // One refresh per source at a time (P2-05): a second caller (a double click, the
    // auto-refresh) waits for the running one and returns its result.
    let guard = match state.jobs.start_single("catalog", "", source_id, &src.name, "Downloading") {
        crate::jobs::Flight::Lead(g) => g,
        crate::jobs::Flight::Follow(f) => {
            state.player.push_log(&format!(
                "Source refresh for '{}' is already running (job {}); waiting for it",
                src.name,
                f.job_id()
            ));
            f.outcome().await.into_result()?;
            let db = Arc::clone(&state.db);
            let sid = source_id.to_string();
            return run_blocking(move || {
                db.get_source_by_id(&sid)?
                    .ok_or_else(|| AppError::Invalid("Source not found".into()))
            })
            .await;
        }
    };
    let res = crate::jobs::scope(guard.job().clone(), refresh_catalog_job(state, source_id, src, creds)).await;
    if matches!(res, Err(AppError::Cancelled)) || guard.job().is_cancelled() {
        state.player.push_log(&format!("Source refresh cancelled for {source_id}; kept the previous catalog"));
    }
    let res = guard.finish(res);
    if res.is_ok() {
        state.jobs.catalog_updated(source_id, &["channels"]);
    }
    res
}

async fn refresh_catalog_job(
    state: &AppState,
    source_id: &str,
    src: SourceSummary,
    creds: SourceCredentials,
) -> AppResult<SourceSummary> {
    let now_ms = Utc::now().timestamp_millis();

    match creds {
        SourceCredentials::Xtream(xc) => {
            let cat_res = crate::jobs::cancellable(xtream::fetch_live_catalog(
                &state.http,
                source_id,
                &xc,
                &src.user_agent,
                &src.referrer,
            ))
            .await;
            match cat_res {
                Ok((groups, channels)) => {
                    let test_res = xtream::test_xtream_connection_with_headers(
                        &state.http,
                        &xc,
                        &src.user_agent,
                        &src.referrer,
                    )
                    .await;
                    let g_cnt = groups.len();
                    let c_cnt = channels.len();
                    let db = Arc::clone(&state.db);
                    let sid = source_id.to_string();
                    let should_update_account = matches!(
                        test_res.status.as_str(),
                        "ok" | "connectionLimit" | "inactive"
                    );
                    let expiry_epoch = test_res.expiry_epoch;
                    let max_connections = test_res.max_connections;
                    let server_offset_sec = test_res.server_offset_sec;
                    let saved = match run_blocking(move || {
                        let saved = db.replace_catalog(&sid, &groups, &channels, now_ms)?;
                        db.update_source_epg_flag(&sid, true)?;
                        if should_update_account {
                            db.update_source_account_info(
                                &sid,
                                expiry_epoch,
                                max_connections,
                                server_offset_sec,
                            )?;
                        }
                        Ok(saved)
                    })
                    .await
                    {
                        Ok(saved) => saved,
                        Err(e) => {
                            state
                                .player
                                .push_log(&format!("Xtream DB save failed for '{}': {}", src.name, e));
                            return Err(e);
                        }
                    };
                    state.player.push_log(&catalog_save_log(&src.name, &saved));

                    state.player.push_log(&format!(
                        "Synced Xtream '{}': {} groups, {} channels",
                        src.name, g_cnt, c_cnt
                    ));

                    let xmltv_urls = guide_urls(&xc.epg_url, vec![xtream::build_xmltv_url(&xc)]);
                    spawn_background_xtream_post_sync(
                        Arc::clone(&state.jobs),
                        state.http.clone(),
                        Arc::clone(&state.db),
                        Arc::clone(&state.player),
                        source_id.to_string(),
                        src.name.clone(),
                        xmltv_urls,
                        xc,
                        src.user_agent.clone(),
                        src.referrer.clone(),
                        now_ms,
                    );
                }
                Err(e) => {
                    state
                        .player
                        .push_log(&format!("Xtream sync failed for '{}': {}", src.name, e));
                    return Err(e);
                }
            }
        }
        SourceCredentials::M3u(mc) => {
            let derived_xc = xtream::parse_xtream_from_url(&mc.playlist_url);
            // Through the host's breaker (P4-13), as the Xtream calls are since Sprint 13: a dead
            // server fails at once, and this download's own failure counts toward it.
            let permit = crate::net::host_guard::admit(&mc.playlist_url).inspect_err(|e| {
                state.player.push_log(&format!("M3U fetch held for '{}': {}", src.name, e));
            })?;
            let mut req = state.http.get(&mc.playlist_url);
            if !src.user_agent.is_empty() {
                req = req.header("User-Agent", &src.user_agent);
            }
            if !src.referrer.is_empty() {
                req = req.header("Referer", &src.referrer);
            }
            let resp = crate::jobs::cancellable(async {
                let sent = req.send().await;
                match &sent {
                    Ok(_) => permit.settle(crate::net::host_guard::Outcome::Answered),
                    Err(e) => permit.settle(crate::net::host_guard::classify(e)),
                }
                sent.map_err(|e| {
                    // without_url: playlist URLs often carry the username and password.
                    let e = e.without_url();
                    state
                        .player
                        .push_log(&format!("M3U fetch failed for '{}': {}", src.name, e));
                    AppError::from(e)
                })
            })
            .await?;
            if !resp.status().is_success() {
                let msg = format!("M3U playlist returned HTTP {}", resp.status());
                state
                    .player
                    .push_log(&format!("M3U sync failed for '{}': {}", src.name, msg));
                return Err(AppError::Invalid(msg));
            }

            let (reader, pump_handle) = xtream::spawn_response_reader(resp);
            let sid = source_id.to_string();
            let src_ua = src.user_agent.clone();
            let src_ref = src.referrer.clone();
            let mc_epg = mc.epg_url.clone();
            let derived_epg = derived_xc
                .as_ref()
                .map(xtream::build_xmltv_url)
                .unwrap_or_default();

            let parse_res = run_blocking(move || {
                let parsed = m3u::parse_m3u_reader(reader)?;
                m3u::require_entries(&parsed)?;
                let (groups, channels) = m3u_catalog_inserts(&sid, &parsed.channels, &src_ua, &src_ref);

                let header: Vec<String> = parsed.guide_urls.iter().take(MAX_HEADER_GUIDE_URLS).cloned().collect();
                let fallback = if !header.is_empty() {
                    header
                } else if !derived_epg.is_empty() {
                    vec![derived_epg]
                } else {
                    Vec::new()
                };
                let found_epg = guide_urls(&mc_epg, fallback);
                Ok((groups, channels, parsed.vod_items, found_epg))
            })
            .await;

            // Commit only after the whole playlist downloaded and parsed: a cut-off body
            // would otherwise replace the catalog with its first half (P1-01).
            let pump_err = match pump_handle.await {
                Ok(Err(pe)) => Some(pe),
                Err(je) => Some(je.to_string()),
                Ok(Ok(())) => None,
            };
            if let Some(pe) = pump_err {
                let msg = format!("M3U download failed: {pe}");
                state
                    .player
                    .push_log(&format!("M3U sync failed for '{}': {} (kept the previous catalog)", src.name, msg));
                return Err(AppError::Invalid(msg));
            }
            let (groups, channels, vod_items, found_epg) = match parse_res {
                Ok(v) => v,
                Err(e) => {
                    state.player.push_log(&format!(
                        "M3U sync failed for '{}': {} (kept the previous catalog)",
                        src.name, e
                    ));
                    return Err(e);
                }
            };
            let has_epg = !found_epg.is_empty();
            let (grp_cnt, ch_cnt, vod_cnt) = (groups.len(), channels.len(), vod_items.len());
            let db = Arc::clone(&state.db);
            let sid = source_id.to_string();
            let saved = run_blocking(move || {
                db.replace_m3u_catalog_and_vod(&sid, &groups, &channels, &vod_items, now_ms, has_epg)
            })
            .await
            .map_err(|e| {
                state
                    .player
                    .push_log(&format!("M3U save failed for '{}': {}", src.name, e));
                e
            })?;
            state.player.push_log(&catalog_save_log(&src.name, &saved));

            if let Some(ref xc) = derived_xc {
                let test_res = xtream::test_xtream_connection_with_headers(
                    &state.http,
                    xc,
                    &src.user_agent,
                    &src.referrer,
                )
                .await;
                let should_update_account = matches!(
                    test_res.status.as_str(),
                    "ok" | "connectionLimit" | "inactive"
                ) || test_res.expiry_epoch.is_some()
                    || test_res.max_connections.is_some();
                if should_update_account {
                    let db = Arc::clone(&state.db);
                    let sid = source_id.to_string();
                    let _ = run_blocking(move || {
                        db.update_source_account_info(
                            &sid,
                            test_res.expiry_epoch,
                            test_res.max_connections,
                            test_res.server_offset_sec,
                        )
                    })
                    .await;
                }
            }

            state.player.push_log(&format!(
                "Synced M3U '{}': {} groups, {} live channels, {} VOD items",
                src.name, grp_cnt, ch_cnt, vod_cnt
            ));

            spawn_background_epg_sync(
                Arc::clone(&state.jobs),
                state.http.clone(),
                Arc::clone(&state.db),
                Arc::clone(&state.player),
                source_id.to_string(),
                src.name.clone(),
                found_epg,
                src.user_agent.clone(),
                src.referrer.clone(),
                now_ms,
            );
        }
    }

    let db = Arc::clone(&state.db);
    let sid = source_id.to_string();
    Ok(run_blocking(move || db.get_source_by_id(&sid))
        .await?
        .unwrap_or(src))
}

#[tauri::command]
pub async fn list_groups(
    state: State<'_, AppState>,
    source_id: Option<String>,
) -> AppResult<Vec<ChannelGroup>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.list_groups(source_id.as_deref())).await
}

#[tauri::command]
pub async fn set_group_hidden(
    state: State<'_, AppState>,
    group_id: String,
    hidden: bool,
) -> AppResult<()> {
    require_settings_access_async(&state).await?;
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        db.set_group_hidden(&group_id, hidden)?;
        let _ = db.set_setting("active_group_preset", &Option::<String>::None);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn apply_group_preset(
    state: State<'_, AppState>,
    preset: String,
    source_id: Option<String>,
) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        let groups = db.list_groups(source_id.as_deref())?;
        let updates: Vec<(String, bool)> = groups
            .into_iter()
            .map(|g| {
                let show = cleanup::group_preset_includes(&preset, &g.name);
                (g.id, !show)
            })
            .collect();
        db.bulk_set_groups_hidden(&updates)?;
        db.set_setting("active_group_preset", &preset)?;
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn list_channels(
    state: State<'_, AppState>,
    include_hidden_groups: bool,
) -> AppResult<Vec<ChannelItem>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.list_channels(include_hidden_groups)).await
}

/// The first rows to show at launch while the full list loads (P3-05): one category's channels,
/// or the first `limit` channels of the list.
#[tauri::command]
pub async fn list_channels_window(
    state: State<'_, AppState>,
    group_id: Option<String>,
    limit: usize,
) -> AppResult<Vec<ChannelItem>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || match group_id {
        Some(g) => db.list_group_channels(&g),
        None => db.list_channels_head(limit.clamp(1, 2000)),
    })
    .await
}

/// One category's channels, keyed for merging into the full list (P3-05).
#[tauri::command]
pub async fn list_group_channels(state: State<'_, AppState>, group_id: String) -> AppResult<Vec<ChannelItem>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.list_group_channels(&group_id)).await
}

#[tauri::command]
pub async fn save_channel_edit(
    state: State<'_, AppState>,
    edit: ChannelEditInput,
) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    let player = Arc::clone(&state.player);
    run_blocking(move || {
        if edit.is_locked.is_some() && parental::is_pin_set()? {
            parental::require_scope_access("lock_toggle")
                .or_else(|_| parental::require_scope_access("settings"))?;
        }
        db.upsert_channel_edit(&edit)?;
        if edit.is_locked == Some(true) {
            if let Some(cur_id) = player.current_channel_id() {
                if let Ok(Some(cur_ch)) = db.get_channel_by_id(&cur_id) {
                    if cur_ch.channel_ref == edit.channel_ref {
                        parental::set_watching_grace(Some(&cur_id));
                    }
                }
            }
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn list_recent_channel_ids(
    state: State<'_, AppState>,
    limit: usize,
) -> AppResult<Vec<String>> {
    let db = Arc::clone(&state.db);
    let zap_book = Arc::clone(&state.zap_book);
    run_blocking(move || Ok(zap_book.merge_recents(db.list_recent_channel_ids(limit)?, limit))).await
}

#[tauri::command]
pub async fn query_epg_window(
    state: State<'_, AppState>,
    tvg_ids: Vec<String>,
    from_ms: i64,
    to_ms: i64,
    margin_ms: Option<i64>,
) -> AppResult<Vec<EpgProgram>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        let _perf = tracing::info_span!("perf.epg_window", channels = tvg_ids.len() as u64);
        let margin = match margin_ms {
            Some(m) => m,
            None => db.max_guide_shift_margin_ms().unwrap_or(0),
        };
        db.query_epg_window_shifted(&tvg_ids, from_ms, to_ms, margin)
    })
    .await
}

/// Per-channel guide calls to the provider in flight (`perf.epg_fallback`'s `in_flight`).
static EPG_FALLBACK_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct FallbackCall {
    count: usize,
}

impl FallbackCall {
    fn start() -> Self {
        Self { count: EPG_FALLBACK_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1 }
    }
}

impl Drop for FallbackCall {
    fn drop(&mut self) {
        EPG_FALLBACK_CALLS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[tauri::command]
pub async fn fetch_channel_epg_fallback(
    state: State<'_, AppState>,
    channel_id: String,
    mode: String,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
) -> AppResult<Vec<EpgProgram>> {
    let now_ms = Utc::now().timestamp_millis();
    let cache_key = if mode == "table" {
        format!("{channel_id}:table:{}:{}", from_ms.unwrap_or(0), to_ms.unwrap_or(0))
    } else {
        format!("{channel_id}:short")
    };
    let cached = state.epg_fallback_cache.lock().get(&cache_key, now_ms);
    if let Some(items) = cached {
        return Ok(items);
    }

    let db = Arc::clone(&state.db);
    let cid = channel_id.clone();
    let ch = run_blocking(move || {
        db.get_channel_by_id(&cid)?
            .ok_or_else(|| AppError::Invalid("Channel not found".into()))
    })
    .await?;

    let creds = state.get_credentials_async(&ch.source_id).await?;
    let SourceCredentials::Xtream(xc) = creds else {
        return Ok(Vec::new());
    };

    let db = Arc::clone(&state.db);
    let sid = ch.source_id.clone();
    let cid = ch.id.clone();
    let (src_ua, src_rf, ch_ua, ch_rf) = run_blocking(move || {
        let src = db.get_source_by_id(&sid)?;
        let (c_ua, c_rf) = db.get_channel_headers(&cid).unwrap_or_default();
        Ok((
            src.as_ref().map(|s| s.user_agent.clone()).unwrap_or_default(),
            src.as_ref().map(|s| s.referrer.clone()).unwrap_or_default(),
            c_ua,
            c_rf,
        ))
    })
    .await?;
    let (ua, rf) = merge_headers("", "", &ch_ua, &ch_rf, &src_ua, &src_rf);
    let guide_key = if !ch.tvg_id.trim().is_empty() {
        ch.tvg_id.clone()
    } else {
        ch.provider_name.clone()
    };

    // Provider calls running now, this one included, for the perf log (P3-08: the frontend's
    // shared queue keeps it at two or fewer).
    let in_flight = FallbackCall::start();
    let _perf = tracing::info_span!("perf.epg_fallback", mode = mode.as_str(), in_flight = in_flight.count as u64);
    let programs = if mode == "table" {
        let lo = from_ms.unwrap_or(now_ms - 7 * 86_400_000);
        let hi = to_ms.unwrap_or(now_ms + 2 * 86_400_000);
        xtream::fetch_simple_data_table(
            &state.http,
            &xc,
            &ua,
            &rf,
            &ch.source_id,
            &ch.stream_id,
            &guide_key,
            lo,
            hi,
        )
        .await?
    } else {
        xtream::fetch_short_epg(
            &state.http,
            &xc,
            &ua,
            &rf,
            &ch.source_id,
            &ch.stream_id,
            &guide_key,
            6,
        )
        .await?
    };

    state.epg_fallback_cache.lock().put(cache_key, now_ms, programs.clone());
    Ok(programs)
}

#[tauri::command]
pub async fn search_epg(
    state: State<'_, AppState>,
    query: String,
    limit: usize,
) -> AppResult<Vec<EpgProgram>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.search_epg(&query, limit)).await
}

#[tauri::command]
pub async fn list_reminders(state: State<'_, AppState>) -> AppResult<Vec<ReminderItem>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.list_reminders()).await
}

#[tauri::command]
pub async fn add_reminder(state: State<'_, AppState>, reminder: ReminderItem) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.add_reminder(&reminder)).await
}

#[tauri::command]
pub async fn delete_reminder(state: State<'_, AppState>, id: String) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.delete_reminder(&id)).await
}

#[tauri::command]
pub async fn mark_reminder_fired(state: State<'_, AppState>, id: String) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.mark_reminder_fired(&id)).await
}

struct ResolvedStream {
    url: String,
    fallback_hls_url: Option<String>,
    fallback_ts_url: Option<String>,
    default_format: String,
    hls_audio_fallback: bool,
    is_single_connection_source: bool,
    user_agent: String,
    referrer: String,
    extra_headers: Vec<(String, String)>,
    allow_insecure_tls: bool,
}

fn merge_headers(
    pipe_ua: &str,
    pipe_ref: &str,
    ch_ua: &str,
    ch_ref: &str,
    src_ua: &str,
    src_ref: &str,
) -> (String, String) {
    let ua = if !pipe_ua.trim().is_empty() {
        pipe_ua.trim().to_string()
    } else if !ch_ua.trim().is_empty() {
        ch_ua.trim().to_string()
    } else {
        src_ua.trim().to_string()
    };
    let rf = if !pipe_ref.trim().is_empty() {
        pipe_ref.trim().to_string()
    } else if !ch_ref.trim().is_empty() {
        ch_ref.trim().to_string()
    } else {
        src_ref.trim().to_string()
    };
    (ua, rf)
}

fn resolve_channel_stream(
    db: &Database,
    creds_cache: &CredentialsCache,
    channel: &ChannelItem,
    default_format: &str,
) -> AppResult<ResolvedStream> {
    let src = db
        .get_source_by_id(&channel.source_id)?
        .ok_or_else(|| AppError::Invalid("Channel source missing".into()))?;
    let creds = cached_or_load(creds_cache, &channel.source_id, || {
        vault::load_source_credentials(&channel.source_id)
    })?;
    let single_conn = src.max_connections == Some(1);
    let (ch_ua, ch_ref) = db.get_channel_headers(&channel.id).unwrap_or_default();

    match creds {
        SourceCredentials::Xtream(xc) => {
            let is_numeric_id =
                !channel.stream_id.is_empty() && channel.stream_id.bytes().all(|b| b.is_ascii_digit());
            if !is_numeric_id {
                if let Some(raw) = db.get_channel_raw_m3u_url(&channel.id)? {
                    let parsed = m3u::parse_pipe_headers(&raw);
                    let (user_agent, referrer) = merge_headers(
                        &parsed.user_agent,
                        &parsed.referrer,
                        &ch_ua,
                        &ch_ref,
                        &src.user_agent,
                        &src.referrer,
                    );
                    return Ok(ResolvedStream {
                        url: parsed.url,
                        fallback_hls_url: None,
                        fallback_ts_url: None,
                        default_format: default_format.to_string(),
                        hls_audio_fallback: false,
                        is_single_connection_source: single_conn,
                        user_agent,
                        referrer,
                        extra_headers: parsed.extra_headers,
                        allow_insecure_tls: src.allow_insecure_tls,
                    });
                }
            }
            let ts_url = xtream::build_live_stream_url(&xc, &channel.stream_id, "ts");
            let hls_url = xtream::build_live_stream_url(&xc, &channel.stream_id, "m3u8");
            let effective_fmt = if channel.hls_audio_fallback {
                "m3u8"
            } else {
                default_format
            };
            let primary = crate::player::resilience::resolve_auto_format_url(
                effective_fmt,
                channel.hls_audio_fallback,
                0,
                &ts_url,
                &hls_url,
            );
            let (user_agent, referrer) =
                merge_headers("", "", &ch_ua, &ch_ref, &src.user_agent, &src.referrer);
            Ok(ResolvedStream {
                url: primary,
                fallback_hls_url: Some(hls_url),
                fallback_ts_url: Some(ts_url),
                default_format: effective_fmt.to_string(),
                hls_audio_fallback: channel.hls_audio_fallback,
                is_single_connection_source: single_conn,
                user_agent,
                referrer,
                extra_headers: Vec::new(),
                allow_insecure_tls: src.allow_insecure_tls,
            })
        }
        SourceCredentials::M3u(mc) => {
            if let Some(raw) = db.get_channel_raw_m3u_url(&channel.id)? {
                let parsed = m3u::parse_pipe_headers(&raw);
                let (user_agent, referrer) = merge_headers(
                    &parsed.user_agent,
                    &parsed.referrer,
                    &ch_ua,
                    &ch_ref,
                    &src.user_agent,
                    &src.referrer,
                );
                Ok(ResolvedStream {
                    url: parsed.url,
                    fallback_hls_url: None,
                    fallback_ts_url: None,
                    default_format: default_format.to_string(),
                    hls_audio_fallback: false,
                    is_single_connection_source: single_conn,
                    user_agent,
                    referrer,
                    extra_headers: parsed.extra_headers,
                    allow_insecure_tls: src.allow_insecure_tls,
                })
            } else if let Some(xc) = xtream::parse_xtream_from_url(&mc.playlist_url) {
                let ts_url = xtream::build_live_stream_url(&xc, &channel.stream_id, "ts");
                let hls_url = xtream::build_live_stream_url(&xc, &channel.stream_id, "m3u8");
                let effective_fmt = if channel.hls_audio_fallback {
                    "m3u8"
                } else {
                    default_format
                };
                let primary = crate::player::resilience::resolve_auto_format_url(
                    effective_fmt,
                    channel.hls_audio_fallback,
                    0,
                    &ts_url,
                    &hls_url,
                );
                let (user_agent, referrer) =
                    merge_headers("", "", &ch_ua, &ch_ref, &src.user_agent, &src.referrer);
                Ok(ResolvedStream {
                    url: primary,
                    fallback_hls_url: Some(hls_url),
                    fallback_ts_url: Some(ts_url),
                    default_format: effective_fmt.to_string(),
                    hls_audio_fallback: channel.hls_audio_fallback,
                    is_single_connection_source: single_conn,
                    user_agent,
                    referrer,
                    extra_headers: Vec::new(),
                    allow_insecure_tls: src.allow_insecure_tls,
                })
            } else {
                Err(AppError::Invalid("Stream URL unavailable".into()))
            }
        }
    }
}

#[tauri::command]
pub async fn play_channel(state: State<'_, AppState>, channel_id: String) -> AppResult<()> {
    let settings = state.get_playback_settings_cached();
    let db = Arc::clone(&state.db);
    let player = Arc::clone(&state.player);
    let player_log = Arc::clone(&state.player);
    let creds_cache = Arc::clone(&state.creds_cache);
    let dvr = Arc::clone(&state.dvr);
    let zap_book = Arc::clone(&state.zap_book);

    let res = run_blocking(move || {
        let perf_zap = tracing::info_span!("perf.zap");
        player.push_log(&format!("play_channel requested: {}", channel_id));
        let ch = db
            .get_channel_by_id(&channel_id)?
            .ok_or_else(|| AppError::Invalid("Channel not found".into()))?;
        parental::require_channel_access(&ch.id, ch.is_locked)?;
        parental::update_active_watching_channel(Some(&ch.id));
        let resolved = resolve_channel_stream(&db, &creds_cache, &ch, &settings.default_format)?;

        // Memory only: written within 500 ms by the bookkeeping thread, never on the zap path.
        zap_book.note_zap(&ch.id, Utc::now().timestamp_millis());

        let (url, fallback_hls_url, fallback_ts_url, is_recording_channel) =
            if let Some(share_url) = dvr.active_share_url_for_channel(&ch.id) {
                (share_url, None, None, true)
            } else {
                (
                    resolved.url,
                    resolved.fallback_hls_url,
                    resolved.fallback_ts_url,
                    false,
                )
            };

        drop(perf_zap);
        player.play_primary(PlayTarget {
            fallback_sources: Vec::new(),
            channel_id: Some(ch.id),
            channel_ref: Some(ch.channel_ref),
            source_id: Some(ch.source_id),
            title: ch.display_name,
            url,
            fallback_hls_url,
            fallback_ts_url,
            default_format: resolved.default_format,
            hls_audio_fallback: resolved.hls_audio_fallback,
            user_agent: resolved.user_agent,
            referrer: resolved.referrer,
            extra_headers: resolved.extra_headers,
            is_single_connection_source: resolved.is_single_connection_source,
            is_live: true,
            start_position_sec: None,
            catchup: None,
            is_recording_channel,
            allow_insecure_tls: resolved.allow_insecure_tls,
        })
    })
    .await;
    if let Err(ref e) = res {
        player_log.push_log(&format!("play_channel failed: {e}"));
    }
    res
}

// --- Catch-up archive URL forms (P4-02) ---

const CATCHUP_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a programme no form answered for is played without probing again.
const CATCHUP_MISS_HOLD: std::time::Duration = std::time::Duration::from_secs(300);
const CATCHUP_MISS_HOLDS_MAX: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveProbe {
    /// 200 or 206 from the source's own host.
    Answers,
    /// A redirect to another host: not followed, as the URL carries the credentials.
    RedirectsAway,
    Fails,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RememberedCatchupVariant {
    origin: String,
    variant: String,
}

fn url_origin(u: &Url) -> String {
    format!(
        "{}://{}:{}",
        u.scheme(),
        u.host_str().unwrap_or_default().to_ascii_lowercase(),
        u.port_or_known_default().unwrap_or(0)
    )
}

/// An HTTP client for archive probes that follows redirects only within `origin`.
fn catchup_probe_client(origin: String, user_agent: &str, allow_insecure_tls: bool) -> AppResult<Client> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("too many redirects")
        } else if url_origin(attempt.url()) == origin {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    let ua = if user_agent.trim().is_empty() { crate::USER_AGENT } else { user_agent.trim() };
    Ok(Client::builder()
        .redirect(policy)
        .connect_timeout(CATCHUP_PROBE_TIMEOUT)
        .timeout(CATCHUP_PROBE_TIMEOUT)
        .danger_accept_invalid_certs(allow_insecure_tls)
        .user_agent(ua)
        .build()?)
}

/// A 4 KiB ranged GET, the way playback would ask; the body is never read.
async fn probe_catchup_url(client: &Client, url: &str, referrer: &str) -> ArchiveProbe {
    let mut req = client.get(url).header(reqwest::header::RANGE, "bytes=0-4095");
    if !referrer.trim().is_empty() {
        req = req.header(reqwest::header::REFERER, referrer.trim());
    }
    match req.send().await {
        Ok(resp) => match resp.status().as_u16() {
            200 | 206 => ArchiveProbe::Answers,
            300..=399 if resp.headers().contains_key(reqwest::header::LOCATION) => ArchiveProbe::RedirectsAway,
            _ => ArchiveProbe::Fails,
        },
        Err(_) => ArchiveProbe::Fails,
    }
}

fn catchup_miss_holds() -> &'static parking_lot::Mutex<HashMap<String, std::time::Instant>> {
    static HOLDS: std::sync::OnceLock<parking_lot::Mutex<HashMap<String, std::time::Instant>>> =
        std::sync::OnceLock::new();
    HOLDS.get_or_init(Default::default)
}

/// The archive URL form for an Xtream source (P4-02): the one remembered for this source and
/// server; else the first in `XtreamCatchupVariant::PROBE_ORDER` that answers a ranged GET within
/// 2 s. Only a form that answered is remembered. A redirect to another host is used for this play
/// without being followed or remembered. When nothing answers, the REST MPEG-TS form is used (as
/// before P4-02) and this programme is not probed again for 5 minutes. Returns the form and how
/// it was chosen, for the log.
#[allow(clippy::too_many_arguments)]
fn resolve_xtream_catchup_variant(
    db: &Database,
    source_id: &str,
    server: &str,
    hold_key: &str,
    build: &dyn Fn(catchup::XtreamCatchupVariant) -> String,
    user_agent: &str,
    referrer: &str,
    allow_insecure_tls: bool,
) -> (catchup::XtreamCatchupVariant, &'static str) {
    use catchup::XtreamCatchupVariant as V;
    let Ok(server_url) = Url::parse(server.trim()) else {
        return (V::RestTs, "default");
    };
    let origin = url_origin(&server_url);
    let key = catchup::catchup_variant_setting_key(source_id);
    if let Ok(Some(r)) = db.get_setting::<RememberedCatchupVariant>(&key) {
        if r.origin == origin {
            if let Some(v) = V::parse(&r.variant) {
                return (v, "remembered");
            }
        }
    }
    {
        let now = std::time::Instant::now();
        let mut holds = catchup_miss_holds().lock();
        holds.retain(|_, until| *until > now);
        if holds.contains_key(hold_key) {
            return (V::RestTs, "no answer earlier");
        }
    }
    let Ok(client) = catchup_probe_client(origin.clone(), user_agent, allow_insecure_tls) else {
        return (V::RestTs, "default");
    };
    let candidates: Vec<(V, String)> = V::PROBE_ORDER
        .into_iter()
        .map(|v| (v, build(v)))
        // Every form is built from the source's server; never probe anything else.
        .filter(|(_, u)| Url::parse(u).map(|u| url_origin(&u) == origin).unwrap_or(false))
        .collect();
    let found = tauri::async_runtime::block_on(async {
        for (v, url) in &candidates {
            let r = probe_catchup_url(&client, url, referrer).await;
            if r != ArchiveProbe::Fails {
                return Some((*v, r));
            }
        }
        None
    });
    match found {
        Some((v, ArchiveProbe::Answers)) => {
            let _ = db.set_setting(&key, &RememberedCatchupVariant { origin, variant: v.as_str().into() });
            (v, "probed")
        }
        Some((v, _)) => (v, "redirected, not remembered"),
        None => {
            let mut holds = catchup_miss_holds().lock();
            if holds.len() >= CATCHUP_MISS_HOLDS_MAX {
                if let Some(oldest) = holds.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone()) {
                    holds.remove(&oldest);
                }
            }
            holds.insert(hold_key.to_string(), std::time::Instant::now() + CATCHUP_MISS_HOLD);
            (V::RestTs, "no answer")
        }
    }
}

/// The catch-up programme's archive stream as a play target, the channel's lock checked. Shared
/// by playback and downloads (P4-11).
fn catchup_target(
    db: &Database,
    player: &PlayerManager,
    creds_cache: &CredentialsCache,
    channel_id: String,
    program_title: String,
    start_utc_ms: i64,
    stop_utc_ms: i64,
) -> AppResult<PlayTarget> {
    let ch = db
        .get_channel_by_id(&channel_id)?
        .ok_or_else(|| AppError::Invalid("Channel not found".into()))?;
    parental::require_channel_access(&ch.id, ch.is_locked)?;
    let src = db
        .get_source_by_id(&ch.source_id)?
        .ok_or_else(|| AppError::Invalid("Source missing".into()))?;
    let creds = cached_or_load(creds_cache, &ch.source_id, || {
        vault::load_source_credentials(&ch.source_id)
    })?;

    let global_min = db
        .get_display_settings()
        .map(|d| d.global_epg_offset_minutes)
        .unwrap_or(0);
    let shift_ms =
        ((global_min as i64) + (src.epg_offset_minutes as i64) + (ch.tvg_shift_minutes as i64))
            * 60_000;
    let start_sec = (start_utc_ms - shift_ms) / 1000;
    let stop_sec = (stop_utc_ms - shift_ms) / 1000;
    let now_sec = Utc::now().timestamp();
    // The live stream's playlist headers, for a catch-up URL on the same origin (P1-32).
    let mut live_url_for_headers = String::new();
    let mut live_headers: Vec<(String, String)> = Vec::new();

    let (url, cu_ctx) = match creds {
        SourceCredentials::Xtream(xc) => {
            let live = xtream::build_live_stream_url(&xc, &ch.stream_id, "ts");
            // The archive URL form this panel serves (P4-02), probed with the headers
            // playback sends.
            let (ch_ua, ch_ref) = db.get_channel_headers(&ch.id).unwrap_or_default();
            let (probe_ua, probe_ref) =
                merge_headers("", "", &ch_ua, &ch_ref, &src.user_agent, &src.referrer);
            let build = |v| {
                catchup::build_xtream_catchup_url_variant(
                    &xc.server,
                    &xc.username,
                    &xc.password,
                    &ch.stream_id,
                    start_sec,
                    stop_sec,
                    src.server_offset_sec,
                    v,
                )
            };
            let (variant, how) = resolve_xtream_catchup_variant(
                db,
                &ch.source_id,
                &xc.server,
                &format!("{}:{}:{start_sec}", ch.source_id, ch.stream_id),
                &build,
                &probe_ua,
                &probe_ref,
                src.allow_insecure_tls,
            );
            player.push_log(&format!("Catch-up archive form: {} ({how})", variant.as_str()));
            let built = build(variant);
            let ctx = CatchupContext {
                channel_id: ch.id.clone(),
                catchup_type: "xc".into(),
                live_url: live,
                catchup_source: String::new(),
                xtream_server: xc.server,
                xtream_user: xc.username,
                xtream_pass: xc.password,
                stream_id: ch.stream_id.clone(),
                server_offset_sec: src.server_offset_sec,
                prog_start_sec: start_sec,
                prog_stop_sec: stop_sec,
                current_base_sec: start_sec,
                xtream_variant: variant,
            };
            (built, ctx)
        }
        SourceCredentials::M3u(_) => {
            let raw_live = db.get_channel_raw_m3u_url(&ch.id)?.unwrap_or_default();
            let parsed_live = m3u::parse_pipe_headers(&raw_live);
            let live = parsed_live.url;
            live_url_for_headers = live.clone();
            live_headers = parsed_live.extra_headers;
            let cu_type = if ch.catchup_type.trim().is_empty()
                && catchup::parse_xtream_live_url(&live).is_some()
            {
                "xc".to_string()
            } else {
                ch.catchup_type.clone()
            };
            let built = catchup::build_m3u_catchup_url_with_offset(
                &cu_type,
                &live,
                &ch.catchup_source,
                start_sec,
                stop_sec,
                now_sec,
                src.server_offset_sec,
            );
            let ctx = CatchupContext {
                channel_id: ch.id.clone(),
                catchup_type: cu_type,
                live_url: live,
                catchup_source: ch.catchup_source.clone(),
                xtream_server: String::new(),
                xtream_user: String::new(),
                xtream_pass: String::new(),
                stream_id: ch.stream_id.clone(),
                server_offset_sec: src.server_offset_sec,
                prog_start_sec: start_sec,
                prog_stop_sec: stop_sec,
                current_base_sec: start_sec,
                xtream_variant: catchup::XtreamCatchupVariant::RestTs,
            };
            (built, ctx)
        }
    };

    if url.is_empty() {
        return Err(AppError::Invalid(
            "Catch-up URL could not be built for this channel.".into(),
        ));
    }

    let (ch_ua, ch_ref) = db.get_channel_headers(&ch.id).unwrap_or_default();
    let parsed = m3u::parse_pipe_headers(&url);
    let (user_agent, referrer) = merge_headers(
        &parsed.user_agent,
        &parsed.referrer,
        &ch_ua,
        &ch_ref,
        &src.user_agent,
        &src.referrer,
    );

    Ok(PlayTarget {
        fallback_sources: Vec::new(),
        channel_id: Some(ch.id),
        channel_ref: Some(ch.channel_ref),
        source_id: Some(ch.source_id),
        title: format!("{} · {}", ch.display_name, program_title),
        extra_headers: m3u::pinned_headers(&live_url_for_headers, live_headers, &parsed.url, parsed.extra_headers),
        url: parsed.url,
        fallback_hls_url: None,
        fallback_ts_url: None,
        default_format: "ts".into(),
        hls_audio_fallback: false,
        user_agent,
        referrer,
        is_single_connection_source: src.max_connections == Some(1),
        is_live: false,
        start_position_sec: None,
        catchup: Some(cu_ctx),
        is_recording_channel: false,
        allow_insecure_tls: src.allow_insecure_tls,
    })
}

#[tauri::command]
pub async fn play_catchup(
    state: State<'_, AppState>,
    channel_id: String,
    program_title: String,
    start_utc_ms: i64,
    stop_utc_ms: i64,
) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    let player = Arc::clone(&state.player);
    let player_log = Arc::clone(&state.player);
    let creds_cache = Arc::clone(&state.creds_cache);

    let res = run_blocking(move || {
        let target = catchup_target(&db, &player, &creds_cache, channel_id, program_title, start_utc_ms, stop_utc_ms)?;
        player.play_primary(target)
    })
    .await;
    if let Err(ref e) = res {
        player_log.push_log(&format!("play_catchup failed: {e}"));
    }
    res
}

/// The movie's stream as a play target: its locks checked, its URL and headers resolved. Shared
/// by playback and downloads (P4-11).
fn movie_target(
    db: &Database,
    creds: SourceCredentials,
    source_id: String,
    vod_id: String,
    title: String,
    ext: String,
    resume_sec: Option<f64>,
) -> AppResult<PlayTarget> {
    if db.get_display_settings()?.parental_lock_vod {
        parental::require_scope_access("vod")?;
    }
    let item_key = format!("movie:{source_id}:{vod_id}");
    let is_locked = db.is_vod_locked(&item_key)?;
    parental::require_vod_access(&item_key, is_locked)?;
    let src = db
        .get_source_by_id(&source_id)?
        .ok_or_else(|| AppError::Invalid("Source missing".into()))?;
    let (raw_url, item_ua, item_rf) = match creds {
        SourceCredentials::Xtream(xc) => {
            if vod_id.contains(":vod:") {
                if let Some(m3u_row) = db.get_m3u_vod_stream_url(&vod_id)? {
                    m3u_row
                } else {
                    (
                        xtream::build_movie_url(&xc, &vod_id, &ext),
                        String::new(),
                        String::new(),
                    )
                }
            } else {
                (
                    xtream::build_movie_url(&xc, &vod_id, &ext),
                    String::new(),
                    String::new(),
                )
            }
        }
        SourceCredentials::M3u(_) => db
            .get_m3u_vod_stream_url(&vod_id)?
            .ok_or_else(|| AppError::Invalid("Movie stream URL unavailable".into()))?,
    };
    let parsed = m3u::parse_pipe_headers(&raw_url);
    let (user_agent, referrer) = merge_headers(
        &parsed.user_agent,
        &parsed.referrer,
        &item_ua,
        &item_rf,
        &src.user_agent,
        &src.referrer,
    );
    Ok(PlayTarget {
        fallback_sources: Vec::new(),
        channel_id: None,
        channel_ref: None,
        source_id: Some(source_id),
        title,
        url: parsed.url,
        fallback_hls_url: None,
        fallback_ts_url: None,
        default_format: ext,
        hls_audio_fallback: false,
        user_agent,
        referrer,
        extra_headers: parsed.extra_headers,
        is_single_connection_source: src.max_connections == Some(1),
        is_live: false,
        start_position_sec: resume_sec,
        catchup: None,
        is_recording_channel: false,
        allow_insecure_tls: src.allow_insecure_tls,
    })
}

// ---- One movie in several sources (P4-21) ----

/// At most this many copies are tried for one play: the first and three to fall back to.
const MAX_MOVIE_COPIES: usize = 4;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleSources {
    /// Empty when the movie isn't in its source's catalogue (then it has no other copies).
    pub match_key: String,
    pub copies: Vec<VodCopy>,
}

/// The copy that `play_vod_movie` started.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayedCopy {
    pub source_id: String,
    pub vod_id: String,
    pub source_name: String,
    pub pinned: bool,
    /// Copies in other sources it falls back to.
    pub fallbacks: usize,
}

/// The movie's copies in the enabled sources: the requested one first (`current`), then word
/// for word matches, then by source name; the preferred one marked `pinned`.
fn title_sources(db: &Database, source_id: &str, vod_id: &str) -> AppResult<TitleSources> {
    let Some((title, year, ext)) = db.movie_row(source_id, vod_id)? else {
        return Ok(TitleSources { match_key: String::new(), copies: Vec::new() });
    };
    let mut copies = db.movie_copies(&title, crate::parsers::tmdb::release_year(&year, ""))?;
    if !copies.iter().any(|c| c.source_id == source_id && c.vod_id == vod_id) {
        let source_name = db.get_source_by_id(source_id)?.map(|s| s.name).unwrap_or_default();
        copies.push(VodCopy {
            source_id: source_id.into(),
            source_name,
            vod_id: vod_id.into(),
            title: title.clone(),
            year,
            ext,
            exact: true,
            ..Default::default()
        });
    }
    let match_key = crate::db::sqlite::vod_match_key(&title, &copies);
    let pin = db.get_vod_pin(&match_key)?;
    for c in &mut copies {
        c.current = c.source_id == source_id && c.vod_id == vod_id;
        c.pinned = pin.as_ref().is_some_and(|(s, v)| *s == c.source_id && *v == c.vod_id);
    }
    copies.sort_by(|a, b| {
        b.current
            .cmp(&a.current)
            .then(b.exact.cmp(&a.exact))
            .then_with(|| a.source_name.to_lowercase().cmp(&b.source_name.to_lowercase()))
            .then_with(|| a.vod_id.cmp(&b.vod_id))
    });
    Ok(TitleSources { match_key, copies })
}

/// The order to play a movie's copies in: the preferred one, the requested one, the others.
fn movie_play_order(db: &Database, source_id: &str, vod_id: &str) -> AppResult<Vec<VodCopy>> {
    let mut copies = title_sources(db, source_id, vod_id)?.copies;
    if let Some(i) = copies.iter().position(|c| c.pinned) {
        let pinned = copies.remove(i);
        copies.insert(0, pinned);
    }
    copies.truncate(MAX_MOVIE_COPIES);
    Ok(copies)
}

#[tauri::command]
pub async fn vod_title_sources(state: State<'_, AppState>, source_id: String, vod_id: String) -> AppResult<TitleSources> {
    let db = Arc::clone(&state.db);
    run_blocking(move || title_sources(&db, &source_id, &vod_id)).await
}

/// Makes this copy the movie's preferred one (`pinned`), or removes the movie's preference.
#[tauri::command]
pub async fn set_vod_source_pin(
    state: State<'_, AppState>,
    source_id: String,
    vod_id: String,
    pinned: bool,
) -> AppResult<TitleSources> {
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        let ts = title_sources(&db, &source_id, &vod_id)?;
        if ts.match_key.is_empty() {
            return Err(AppError::Invalid("This movie isn't in its source's catalogue".into()));
        }
        let copy = pinned.then_some((source_id.as_str(), vod_id.as_str()));
        db.set_vod_pin(&ts.match_key, copy, chrono::Utc::now().timestamp_millis())?;
        title_sources(&db, &source_id, &vod_id)
    })
    .await
}

/// Plays a movie: its preferred copy when one is pinned, else this one, with the movie's other
/// copies (P4-21) to fall back to if a server says it doesn't have it. The requested copy is
/// always checked (its lock, its credentials) and its error returned; a fallback that can't be
/// played (locked, no credentials) is left out.
#[tauri::command]
pub async fn play_vod_movie(
    state: State<'_, AppState>,
    source_id: String,
    vod_id: String,
    title: String,
    ext: String,
    resume_sec: Option<f64>,
) -> AppResult<PlayedCopy> {
    let player_log = Arc::clone(&state.player);
    let (db0, sid, vid) = (Arc::clone(&state.db), source_id.clone(), vod_id.clone());
    let mut order = run_blocking(move || movie_play_order(&db0, &sid, &vid)).await.unwrap_or_else(|e| {
        player_log.push_log(&format!("play_vod_movie: other sources not looked up: {e}"));
        Vec::new()
    });
    if !order.iter().any(|c| c.current) {
        order = vec![VodCopy { source_id: source_id.clone(), vod_id: vod_id.clone(), current: true, ..Default::default() }];
    }
    let mut plan = Vec::with_capacity(order.len());
    for copy in order {
        let creds = state.get_credentials_async(&copy.source_id).await;
        if copy.current {
            if let Err(ref e) = creds {
                player_log.push_log(&format!("play_vod_movie failed loading credentials: {e}"));
            }
        }
        plan.push((copy, creds));
    }
    let db = Arc::clone(&state.db);
    let player = Arc::clone(&state.player);

    let res = run_blocking(move || {
        player.push_log(&format!("play_vod_movie requested: {} ({})", title, vod_id));
        let mut built: Vec<(VodCopy, PlayTarget)> = Vec::new();
        for (copy, creds) in plan {
            let copy_ext = if copy.current {
                ext.clone()
            } else if copy.ext.is_empty() {
                "mp4".to_string()
            } else {
                copy.ext.clone()
            };
            let target = creds.and_then(|c| {
                movie_target(&db, c, copy.source_id.clone(), copy.vod_id.clone(), title.clone(), copy_ext, resume_sec)
            });
            match target {
                Ok(t) => built.push((copy, t)),
                Err(e) if copy.current => return Err(e),
                Err(e) => player.push_log(&format!("Other source '{}' left out: {e}", copy.source_name)),
            }
        }
        let mut copies = built.into_iter();
        let (first, mut target) = copies.next().ok_or_else(|| AppError::Invalid("Nothing to play".into()))?;
        target.fallback_sources = copies
            .map(|(c, t)| SourceFallback { source_id: c.source_id, vod_id: c.vod_id, target: t })
            .collect();
        let fallbacks = target.fallback_sources.len();
        if first.pinned || fallbacks > 0 {
            player.push_log(&format!(
                "play_vod_movie: from source '{}'{}; {fallbacks} other source(s) to fall back to",
                first.source_name,
                if first.pinned { " (preferred)" } else { "" }
            ));
        }
        player.play_primary(target)?;
        Ok(PlayedCopy { source_id: first.source_id, vod_id: first.vod_id, source_name: first.source_name, pinned: first.pinned, fallbacks })
    })
    .await;
    if let Err(ref e) = res {
        state.player.push_log(&format!("play_vod_movie failed: {e}"));
    }
    res
}

/// The episode's stream as a play target, its own and its series' locks checked (P1-27).
/// Shared by playback and downloads (P4-11).
#[allow(clippy::too_many_arguments)]
fn episode_target(
    db: &Database,
    book: &crate::bookkeeping::ZapBookkeeper,
    creds: SourceCredentials,
    source_id: String,
    episode_id: String,
    title: String,
    ext: String,
    resume_sec: Option<f64>,
    series_id: Option<String>,
) -> AppResult<PlayTarget> {
    if db.get_display_settings()?.parental_lock_vod {
        parental::require_scope_access("vod")?;
    }
    let ep_key = format!("episode:{source_id}:{episode_id}");
    if db.is_vod_locked(&ep_key)? {
        parental::require_vod_access(&ep_key, true)?;
    }
    // The owning series is looked up here, not taken from the caller (P1-27): leaving out
    // series_id used to skip the series lock. The argument only adds a candidate.
    let found = book.read_progress(|ops| -> AppResult<Vec<String>> {
        let mut found = db.episode_series_candidates(&source_id, &episode_id)?;
        // Unwritten progress names series too (P2-10): without them a just-saved episode
        // would skip its series lock until the bookkeeper wrote it.
        for key in progress_op_keys(ops) {
            if let Some(e) = apply_watch_progress_ops(db.get_vod_resume(&key)?, &key, ops) {
                let same_episode = e.item_key == ep_key || e.stream_id == episode_id;
                if e.source_id == source_id && same_episode && !e.series_id.is_empty() && !found.contains(&e.series_id) {
                    found.push(e.series_id);
                }
            }
        }
        Ok(found)
    })?;
    let mut candidates = found.clone();
    if let Some(sid) = series_id.as_deref().filter(|s| !s.is_empty()) {
        if !candidates.iter().any(|c| c == sid) {
            candidates.push(sid.to_string());
        }
    }
    for sid in &candidates {
        let ser_key = format!("series:{source_id}:{sid}");
        if db.is_vod_locked(&ser_key)? {
            parental::require_vod_access(&ser_key, true)?;
        }
    }
    // Owner unknown and something on this source is locked: fail closed.
    if found.is_empty() && db.source_has_locked_series(&source_id)? {
        parental::require_scope_access("vod")?;
    }
    let src = db
        .get_source_by_id(&source_id)?
        .ok_or_else(|| AppError::Invalid("Source missing".into()))?;
    let (raw_url, item_ua, item_rf) = match creds {
        SourceCredentials::Xtream(xc) => {
            if episode_id.contains(":vod:") {
                if let Some(m3u_row) = db.get_m3u_vod_stream_url(&episode_id)? {
                    m3u_row
                } else {
                    (
                        xtream::build_episode_url(&xc, &episode_id, &ext),
                        String::new(),
                        String::new(),
                    )
                }
            } else {
                (
                    xtream::build_episode_url(&xc, &episode_id, &ext),
                    String::new(),
                    String::new(),
                )
            }
        }
        SourceCredentials::M3u(_) => db
            .get_m3u_vod_stream_url(&episode_id)?
            .ok_or_else(|| AppError::Invalid("Episode stream URL unavailable".into()))?,
    };
    let parsed = m3u::parse_pipe_headers(&raw_url);
    let (user_agent, referrer) = merge_headers(
        &parsed.user_agent,
        &parsed.referrer,
        &item_ua,
        &item_rf,
        &src.user_agent,
        &src.referrer,
    );
    Ok(PlayTarget {
        fallback_sources: Vec::new(),
        channel_id: None,
        channel_ref: None,
        source_id: Some(source_id),
        title,
        url: parsed.url,
        fallback_hls_url: None,
        fallback_ts_url: None,
        default_format: ext,
        hls_audio_fallback: false,
        user_agent,
        referrer,
        extra_headers: parsed.extra_headers,
        is_single_connection_source: src.max_connections == Some(1),
        is_live: false,
        start_position_sec: resume_sec,
        catchup: None,
        is_recording_channel: false,
        allow_insecure_tls: src.allow_insecure_tls,
    })
}

#[tauri::command]
pub async fn play_vod_episode(
    state: State<'_, AppState>,
    source_id: String,
    episode_id: String,
    title: String,
    ext: String,
    resume_sec: Option<f64>,
    series_id: Option<String>,
) -> AppResult<()> {
    let player_log = Arc::clone(&state.player);
    let creds = match state.get_credentials_async(&source_id).await {
        Ok(c) => c,
        Err(e) => {
            player_log.push_log(&format!("play_vod_episode failed loading credentials: {e}"));
            return Err(e);
        }
    };
    let db = Arc::clone(&state.db);
    let book = Arc::clone(&state.zap_book);
    let player = Arc::clone(&state.player);

    let res = run_blocking(move || {
        player.push_log(&format!("play_vod_episode requested: {} ({})", title, episode_id));
        let target = episode_target(&db, &book, creds, source_id, episode_id, title, ext, resume_sec, series_id)?;
        player.play_primary(target)
    })
    .await;
    if let Err(ref e) = res {
        player_log.push_log(&format!("play_vod_episode failed: {e}"));
    }
    res
}

#[tauri::command]
pub async fn start_live_timeshift(
    state: State<'_, AppState>,
    pause_immediately: Option<bool>,
) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    let pause = pause_immediately.unwrap_or(false);
    run_blocking(move || player.start_live_timeshift(pause)).await
}

#[tauri::command]
pub async fn timeshift_back_to_live(state: State<'_, AppState>) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking(move || player.timeshift_back_to_live()).await
}

#[tauri::command]
pub async fn list_recordings(state: State<'_, AppState>) -> AppResult<Vec<RecordingItem>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.list_recordings()).await
}

#[tauri::command]
pub async fn schedule_recording(
    state: State<'_, AppState>,
    input: ScheduleRecordingInput,
) -> AppResult<RecordingItem> {
    let db = Arc::clone(&state.db);
    let creds_cache = Arc::clone(&state.creds_cache);
    let dvr = Arc::clone(&state.dvr);

    run_blocking(move || {
        let ch = db
            .get_channel_by_id(&input.channel_id)?
            .ok_or_else(|| AppError::Invalid("Channel not found".into()))?;
        parental::require_channel_access(&ch.id, ch.is_locked)?;
        let resolved = resolve_channel_stream(&db, &creds_cache, &ch, "ts")?;

        let pre_pad_sec = input.pre_pad_sec.unwrap_or(crate::recording::DEFAULT_PRE_PAD_SEC);
        let post_pad_sec = input.post_pad_sec.unwrap_or(crate::recording::DEFAULT_POST_PAD_SEC);
        let repeat_rule = input.repeat_rule.clone().unwrap_or_else(|| "once".into());
        check_recording_rules(pre_pad_sec, post_pad_sec, &repeat_rule)?;
        let start_ms = input.start_utc_ms.saturating_sub(pre_pad_sec * 1000);
        let stop_ms = input.stop_utc_ms.saturating_add(post_pad_sec * 1000);
        if stop_ms <= start_ms {
            return Err(AppError::Invalid("Recording stop time must be after start time".into()));
        }

        let item = RecordingItem {
            id: format!("rec_{}", Uuid::new_v4().simple()),
            channel_id: ch.id,
            source_id: ch.source_id,
            channel_name: ch.display_name,
            title: input.title,
            start_utc_ms: start_ms,
            stop_utc_ms: stop_ms,
            state: "scheduled".into(),
            file_path: String::new(),
            bytes_written: 0,
            note: String::new(),
            position_ms: 0,
            has_stream: !resolved.url.is_empty(),
            // Playlist headers ride along as a pipe suffix in the encrypted URL (P1-32).
            stream_url: m3u::with_header_suffix(&resolved.url, &m3u::header_suffix(&resolved.extra_headers)),
            user_agent: resolved.user_agent,
            referrer: resolved.referrer,
            pre_pad_sec,
            post_pad_sec,
            repeat_rule,
        };
        db.upsert_recording(&item)?;

        let now_ms = Utc::now().timestamp_millis();
        if item.start_utc_ms <= now_ms && now_ms < item.stop_utc_ms {
            dvr.start_recording_job(item.clone());
        } else {
            dvr.schedule_changed();
        }
        Ok(item)
    })
    .await
}

/// Padding on each side within 0..=1 h; a known repeat rule (P4-06).
fn check_recording_rules(pre_pad_sec: i64, post_pad_sec: i64, repeat_rule: &str) -> AppResult<()> {
    let max = crate::recording::MAX_PAD_SEC;
    if !(0..=max).contains(&pre_pad_sec) || !(0..=max).contains(&post_pad_sec) {
        return Err(AppError::Invalid(format!("Padding must be between 0 and {} minutes", max / 60)));
    }
    if !crate::recording::REPEAT_RULES.contains(&repeat_rule) {
        return Err(AppError::Invalid(format!("Unknown repeat rule \"{repeat_rule}\"")));
    }
    Ok(())
}

/// The window `item` would have with new padding: the programme's own times are the stored ones
/// less the padding they carry (P4-06).
fn repadded_window(item: &RecordingItem, pre_pad_sec: i64, post_pad_sec: i64) -> (i64, i64) {
    let programme_start = item.start_utc_ms + item.pre_pad_sec * 1000;
    let programme_stop = item.stop_utc_ms - item.post_pad_sec * 1000;
    (programme_start - pre_pad_sec * 1000, programme_stop + post_pad_sec * 1000)
}

/// Changes a recording's padding and repeat rule (P4-06). Padding moves its window and can only
/// change before it starts; the rule can change while it records too.
#[tauri::command]
pub async fn update_recording_schedule(
    state: State<'_, AppState>,
    id: String,
    pre_pad_sec: i64,
    post_pad_sec: i64,
    repeat_rule: String,
) -> AppResult<RecordingItem> {
    let db = Arc::clone(&state.db);
    let dvr = Arc::clone(&state.dvr);
    run_blocking(move || {
        check_recording_rules(pre_pad_sec, post_pad_sec, &repeat_rule)?;
        let mut item = db.get_recording(&id)?.ok_or_else(|| AppError::Invalid("Recording not found".into()))?;
        let now_ms = Utc::now().timestamp_millis();
        match item.state.as_str() {
            "scheduled" => {
                let (start, stop) = repadded_window(&item, pre_pad_sec, post_pad_sec);
                if stop <= start || stop <= now_ms {
                    return Err(AppError::Invalid("With that padding the recording would already be over".into()));
                }
                item.start_utc_ms = start;
                item.stop_utc_ms = stop;
                item.pre_pad_sec = pre_pad_sec;
                item.post_pad_sec = post_pad_sec;
            }
            "recording" => {
                if pre_pad_sec != item.pre_pad_sec || post_pad_sec != item.post_pad_sec {
                    return Err(AppError::Invalid("Padding can only be changed before the recording starts".into()));
                }
            }
            _ => return Err(AppError::Invalid("Only scheduled or running recordings can be changed".into())),
        }
        let was_repeating = crate::recording::repeat_period_ms(&item.repeat_rule).is_some();
        item.repeat_rule = repeat_rule;
        db.upsert_recording(&item)?;
        if item.state == "scheduled" {
            if item.start_utc_ms <= now_ms {
                dvr.start_recording_job(item.clone());
            } else {
                dvr.schedule_changed();
            }
        } else if !was_repeating {
            // Already started: its next occurrence is scheduled now.
            if let Some(next) = crate::recording::next_occurrence(&item, now_ms) {
                db.insert_recording_if_absent(&next)?;
                dvr.schedule_changed();
            }
        }
        Ok(item)
    })
    .await
}

#[tauri::command]
pub async fn stop_recording(state: State<'_, AppState>, id: String) -> AppResult<()> {
    state.dvr.stop_recording(&id).await
}

#[tauri::command]
pub async fn delete_recording(state: State<'_, AppState>, id: String) -> AppResult<()> {
    // The player opens a file without delete sharing, so stop it first if it is playing this
    // recording; otherwise the delete fails with a sharing violation (P1-20).
    if let Some(rec) = state.db.get_recording(&id)? {
        let player = Arc::clone(&state.player);
        if !rec.file_path.trim().is_empty() && player.primary_is_on(&rec.file_path) {
            run_blocking_infallible(move || player.stop_primary()).await?;
        }
    }
    state.dvr.delete_recording(&id).await
}

#[tauri::command]
pub async fn play_recording(state: State<'_, AppState>, id: String) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    let player = Arc::clone(&state.player);
    let live_share = Arc::clone(&state.live_share);

    run_blocking(move || {
        let rec = db
            .get_recording(&id)?
            .ok_or_else(|| AppError::Invalid("Recording not found".into()))?;
        if let Some(ch) = db.get_channel_by_id(&rec.channel_id)? {
            parental::require_channel_access(&ch.id, ch.is_locked)?;
        }
        let is_live_rec = live_share.is_open(&rec.id);
        let url = if is_live_rec {
            live_share.url(&rec.id)
        } else {
            if rec.file_path.trim().is_empty() {
                return Err(AppError::Invalid("Recording file not available".into()));
            }
            rec.file_path.clone()
        };
        let pos_sec = if !is_live_rec && rec.position_ms > 0 {
            Some((rec.position_ms as f64) / 1000.0)
        } else {
            None
        };
        player.play_primary(PlayTarget {
            fallback_sources: Vec::new(),
            channel_id: Some(rec.channel_id),
            channel_ref: None,
            source_id: Some(rec.source_id),
            title: format!("{} · {}", rec.channel_name, rec.title),
            url,
            fallback_hls_url: None,
            fallback_ts_url: None,
            default_format: "ts".into(),
            hls_audio_fallback: false,
            user_agent: String::new(),
            referrer: String::new(),
            extra_headers: Vec::new(),
            is_single_connection_source: false,
            is_live: is_live_rec,
            start_position_sec: pos_sec,
            catchup: None,
            is_recording_channel: is_live_rec,
            allow_insecure_tls: false,
        })
    })
    .await
}

/// The Retry action after a playback error: plays the last target again (P1-12).
#[tauri::command]
pub async fn retry_playback(state: State<'_, AppState>) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking(move || player.retry_primary()).await
}

#[tauri::command]
pub async fn stop_playback(state: State<'_, AppState>) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.stop_primary()).await
}

// --- External player handoff (P4-10) ---

use crate::player::external::{
    self, ExternalEnded, ExternalPlayerSettings, ExternalPlayersFound, ExternalSink, ExternalStatus, HandoffMedia,
    PlayerKind,
};

const EXTERNAL_PLAYER_KEY: &str = "external_player";

fn external_settings(db: &Database) -> ExternalPlayerSettings {
    db.get_setting(EXTERNAL_PLAYER_KEY).ok().flatten().unwrap_or_default()
}

/// A session's saves go through the progress bookkeeping (P2-10); its last one is flushed
/// before the UI hears that the player closed, so a reload of Continue Watching shows it.
struct ExternalSessionSink {
    app: tauri::AppHandle,
    zap_book: Arc<crate::bookkeeping::ZapBookkeeper>,
    player: Arc<PlayerManager>,
}

impl ExternalSink for ExternalSessionSink {
    fn save_progress(&self, entry: VodResumeEntry) {
        self.zap_book.note_progress(WatchProgressOp::Save(entry));
    }

    fn ended(&self, ended: ExternalEnded) {
        let zap_book = Arc::clone(&self.zap_book);
        let app = self.app.clone();
        tauri::async_runtime::spawn(async move {
            let _ = tokio::task::spawn_blocking(move || zap_book.flush()).await;
            let _ = tauri::Emitter::emit(&app, "external-player-ended", ended);
        });
    }

    fn log(&self, line: &str) {
        self.player.push_log(line);
    }
}

#[tauri::command]
pub async fn get_external_player_settings(state: State<'_, AppState>) -> AppResult<ExternalPlayerSettings> {
    let db = Arc::clone(&state.db);
    run_blocking(move || Ok(external_settings(&db))).await
}

#[tauri::command]
pub async fn save_external_player_settings(
    state: State<'_, AppState>,
    settings: ExternalPlayerSettings,
) -> AppResult<ExternalPlayerSettings> {
    require_settings_access_async(&state).await?;
    let checked = settings.validated()?;
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        db.set_setting(EXTERNAL_PLAYER_KEY, &checked)?;
        Ok(checked)
    })
    .await
}

#[tauri::command]
pub async fn find_external_players(state: State<'_, AppState>) -> AppResult<ExternalPlayersFound> {
    let db = Arc::clone(&state.db);
    run_blocking(move || Ok(external::find_players(&external_settings(&db)))).await
}

/// Hands what the primary player plays (or failed on) to mpv or VLC: stops it here first, so
/// a single-connection source has its connection free, then starts the external player at
/// the same position. `resume` is the VOD title's resume entry, kept up to date while the
/// external player runs.
#[tauri::command]
pub async fn play_external(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    player: Option<String>,
    resume: Option<VodResumeEntry>,
) -> AppResult<ExternalStatus> {
    let asked = match player.as_deref().map(str::trim).filter(|p| !p.is_empty() && *p != "auto") {
        Some(p) => Some(PlayerKind::parse(p).ok_or_else(|| AppError::Invalid(format!("Unknown external player '{p}'")))?),
        None => None,
    };
    let db = Arc::clone(&state.db);
    let pm = Arc::clone(&state.player);
    let (kind, exe, target, pos) = run_blocking(move || {
        let (kind, exe) = external::choose_player(&external_settings(&db), asked)?;
        let (target, pos) = pm.handoff_target()?;
        pm.stop_primary();
        Ok((kind, exe, target, pos))
    })
    .await?;
    let start_sec = if target.is_live {
        None
    } else if pos >= 1.0 {
        Some(pos)
    } else {
        target.start_position_sec
    };
    let media = HandoffMedia {
        url: target.url,
        title: target.title,
        user_agent: target.user_agent,
        referrer: target.referrer,
        extra_headers: target.extra_headers,
        start_sec,
    };
    let resume = resume.filter(|_| !target.is_live);
    let sink: Arc<dyn ExternalSink> = Arc::new(ExternalSessionSink {
        app,
        zap_book: Arc::clone(&state.zap_book),
        player: Arc::clone(&state.player),
    });
    let res = state.external.launch(kind, &exe, media, resume, sink).await;
    if let Err(ref e) = res {
        state.player.push_log(&format!("External player: {} could not take the stream: {e}", kind.label()));
    }
    res
}

#[tauri::command]
pub async fn external_player_status(state: State<'_, AppState>) -> AppResult<ExternalStatus> {
    Ok(state.external.status())
}

#[tauri::command]
pub async fn close_external_player(state: State<'_, AppState>) -> AppResult<ExternalStatus> {
    state.external.close().await;
    Ok(state.external.status())
}

/// Moves the external player, for the P4-10 app test. Debug builds only.
#[tauri::command]
pub async fn debug_external_seek(state: State<'_, AppState>, sec: f64) -> AppResult<()> {
    if !cfg!(debug_assertions) {
        return Err(AppError::Invalid("debug_external_seek is only available in debug builds".into()));
    }
    state.external.seek(sec)
}

// ---- TMDB details (P4-15) ----

use crate::parsers::tmdb::{self, EnrichOutcome, EnrichRequest, TmdbSettings};

const TMDB_SETTINGS_KEY: &str = "tmdb";
/// The user's TMDB key or token, in the vault (the Credential Manager; a test profile's own vault
/// folder in perf-fixtures builds). Never in the database, a log or a backup.
const TMDB_KEY_SECRET: &str = "tmdb/api_key";

fn tmdb_settings(db: &Database) -> TmdbSettings {
    db.get_setting(TMDB_SETTINGS_KEY).ok().flatten().unwrap_or_default()
}

fn tmdb_key() -> AppResult<Option<String>> {
    Ok(vault::load_secret(TMDB_KEY_SECRET)?.and_then(|b| String::from_utf8(b).ok()).filter(|k| !k.is_empty()))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbSettingsView {
    pub enabled: bool,
    pub language: String,
    pub has_key: bool,
    /// Seconds left of a 429 pause.
    pub paused_sec: u64,
    pub attribution: &'static str,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbSettingsInput {
    pub enabled: bool,
    pub language: String,
    /// None keeps the saved key, "" removes it, anything else replaces it.
    #[serde(default)]
    pub api_key: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TmdbCacheStats {
    pub rows: i64,
    pub bytes: i64,
}

async fn tmdb_view(state: &State<'_, AppState>) -> AppResult<TmdbSettingsView> {
    let db = Arc::clone(&state.db);
    let (s, has_key) = run_blocking(move || Ok((tmdb_settings(&db), tmdb_key()?.is_some()))).await?;
    Ok(TmdbSettingsView {
        enabled: s.enabled,
        language: s.language,
        has_key,
        paused_sec: state.tmdb.backoff_remaining_sec(),
        attribution: tmdb::ATTRIBUTION,
    })
}

#[tauri::command]
pub async fn get_tmdb_settings(state: State<'_, AppState>) -> AppResult<TmdbSettingsView> {
    tmdb_view(&state).await
}

#[tauri::command]
pub async fn save_tmdb_settings(state: State<'_, AppState>, input: TmdbSettingsInput) -> AppResult<TmdbSettingsView> {
    require_settings_access_async(&state).await?;
    let settings = TmdbSettings { enabled: input.enabled, language: input.language }.validated().map_err(AppError::Invalid)?;
    let key = match input.api_key.as_deref().map(str::trim) {
        Some("") => Some(None),
        Some(k) if tmdb::key_kind(k).is_some() => Some(Some(k.to_string())),
        Some(_) => {
            return Err(AppError::Invalid(
                "That isn't a TMDB API key (32 letters and digits) or read access token (starts with eyJ)".into(),
            ))
        }
        None => None,
    };
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        match key {
            Some(Some(k)) => vault::store_secret(TMDB_KEY_SECRET, k.as_bytes())?,
            Some(None) => vault::delete_secret(TMDB_KEY_SECRET)?,
            None => {}
        }
        db.set_setting(TMDB_SETTINGS_KEY, &settings)
    })
    .await?;
    tmdb_view(&state).await
}

/// Checks a key with TMDB (`/configuration`): the one given, else the saved one.
#[tauri::command]
pub async fn check_tmdb_key(state: State<'_, AppState>, api_key: Option<String>) -> AppResult<String> {
    let key = match api_key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty()) {
        Some(k) => k,
        None => run_blocking(tmdb_key).await?.ok_or_else(|| AppError::Invalid("No TMDB key is saved".into()))?,
    };
    match state.tmdb.check_key(&key).await {
        Ok(()) => Ok("TMDB accepted the key".into()),
        Err(e) => Err(AppError::Invalid(e.to_string())),
    }
}

#[tauri::command]
pub async fn tmdb_cache_stats(state: State<'_, AppState>) -> AppResult<TmdbCacheStats> {
    let db = Arc::clone(&state.db);
    let (rows, bytes) = run_blocking(move || db.tmdb_cache_stats()).await?;
    Ok(TmdbCacheStats { rows, bytes })
}

#[tauri::command]
pub async fn clear_tmdb_cache(state: State<'_, AppState>) -> AppResult<usize> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.clear_tmdb_cache()).await
}

/// TMDB details for a movie or series the detail pane already shows from the provider. Off, or
/// without a key, it answers at once and sends nothing.
#[tauri::command]
pub async fn tmdb_enrich(state: State<'_, AppState>, request: EnrichRequest) -> AppResult<EnrichOutcome> {
    let db = Arc::clone(&state.db);
    let (settings, key) = run_blocking(move || Ok((tmdb_settings(&db), tmdb_key()?))).await?;
    if !settings.enabled {
        return Ok(EnrichOutcome { note: "off".into(), ..Default::default() });
    }
    let Some(key) = key else {
        return Ok(EnrichOutcome { note: "No TMDB key is saved".into(), ..Default::default() });
    };
    let out = tmdb::enrich(&state.db, &state.tmdb, &key, &settings.language, &request).await;
    if out.requests > 0 {
        let what = if request.kind == "series" { "series" } else { "movie" };
        let line = match &out.info {
            Some(i) => format!("TMDB: {what} '{}' matched TMDB {} ({} requests, {} ms)", request.title, i.tmdb_id, out.requests, out.ms),
            None => format!("TMDB: {what} '{}': {} ({} requests, {} ms)", request.title, out.note, out.requests, out.ms),
        };
        state.player.push_log(&line);
    } else if out.info.is_none() && out.note.contains("slow down") {
        state.player.push_log(&format!("TMDB: '{}' not looked up: {}", request.title, out.note));
    }
    Ok(out)
}

// ---- Downloads (P4-11) ----

use crate::downloads::transfer::Resolved as DownloadSource;
use crate::downloads::DownloadItem;

/// Builds a download's URL and headers the way playback does (same locks, same headers), every
/// time a transfer starts: credentials are never stored with a download.
pub struct DownloadResolver {
    pub db: Arc<Database>,
    pub player: Arc<PlayerManager>,
    pub zap_book: Arc<crate::bookkeeping::ZapBookkeeper>,
    pub creds_cache: Arc<CredentialsCache>,
}

/// An HLS playlist is a list of segments, not one file to download.
fn is_hls_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    path.ends_with(".m3u8") || path.ends_with(".m3u")
}

impl crate::downloads::Resolve for DownloadResolver {
    fn resolve(&self, item: &DownloadItem) -> AppResult<DownloadSource> {
        let creds = || {
            cached_or_load(&self.creds_cache, &item.source_id, || vault::load_source_credentials(&item.source_id))
        };
        let target = match item.kind.as_str() {
            "movie" => movie_target(&self.db, creds()?, item.source_id.clone(), item.ref_id.clone(), item.title.clone(), item.ext.clone(), None)?,
            "episode" => episode_target(
                &self.db,
                &self.zap_book,
                creds()?,
                item.source_id.clone(),
                item.ref_id.clone(),
                item.title.clone(),
                item.ext.clone(),
                None,
                (!item.series_id.is_empty()).then(|| item.series_id.clone()),
            )?,
            "catchup" => catchup_target(&self.db, &self.player, &self.creds_cache, item.ref_id.clone(), item.title.clone(), item.start_utc_ms, item.stop_utc_ms)?,
            k => return Err(AppError::Invalid(format!("Unknown download kind: {k}"))),
        };
        if is_hls_url(&target.url) {
            return Err(AppError::Invalid("This stream is an HLS playlist, which can't be downloaded as one file".into()));
        }
        Ok(DownloadSource {
            url: target.url,
            user_agent: target.user_agent,
            referrer: target.referrer,
            extra_headers: target.extra_headers,
            allow_insecure_tls: target.allow_insecure_tls,
        })
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnqueueDownloadInput {
    pub kind: String,
    #[serde(default)]
    pub source_id: String,
    /// The VOD or episode id, or the channel id for catch-up.
    pub ref_id: String,
    #[serde(default)]
    pub series_id: String,
    #[serde(default)]
    pub ext: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub poster_url: String,
    #[serde(default)]
    pub start_utc_ms: i64,
    #[serde(default)]
    pub stop_utc_ms: i64,
    #[serde(default)]
    pub season: i64,
    #[serde(default)]
    pub episode_num: i64,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnqueueDownloadResult {
    pub item: DownloadItem,
    /// The title was already downloaded or in the queue: nothing new was added.
    pub existing: bool,
}

#[tauri::command]
pub async fn list_downloads(state: State<'_, AppState>) -> AppResult<Vec<DownloadItem>> {
    let dl = Arc::clone(&state.downloads);
    run_blocking(move || dl.list()).await
}

#[tauri::command]
pub async fn enqueue_download(state: State<'_, AppState>, input: EnqueueDownloadInput) -> AppResult<EnqueueDownloadResult> {
    let dl = Arc::clone(&state.downloads);
    let db = Arc::clone(&state.db);
    let resolver = DownloadResolver {
        db: Arc::clone(&state.db),
        player: Arc::clone(&state.player),
        zap_book: Arc::clone(&state.zap_book),
        creds_cache: Arc::clone(&state.creds_cache),
    };
    run_blocking(move || {
        let mut item = DownloadItem {
            id: String::new(),
            source_id: input.source_id.trim().to_string(),
            kind: input.kind.trim().to_string(),
            item_key: String::new(),
            ref_id: input.ref_id.trim().to_string(),
            series_id: input.series_id.trim().to_string(),
            ext: input.ext,
            title: input.title.trim().to_string(),
            subtitle: input.subtitle,
            poster_url: input.poster_url,
            start_utc_ms: input.start_utc_ms,
            stop_utc_ms: input.stop_utc_ms,
            file_path: String::new(),
            status: String::new(),
            bytes_done: 0,
            total_bytes: 0,
            validator: String::new(),
            error: String::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
            completed_at_ms: 0,
            season: input.season,
            episode_num: input.episode_num,
            file_present: false,
        };
        if item.ref_id.is_empty() || item.title.is_empty() {
            return Err(AppError::Invalid("A download needs a title and what to download".into()));
        }
        match item.kind.as_str() {
            "movie" | "episode" => {
                if item.source_id.is_empty() {
                    return Err(AppError::Invalid("A download needs its source".into()));
                }
                item.item_key = format!("{}:{}:{}", item.kind, item.source_id, item.ref_id);
            }
            "catchup" => {
                let ch = db
                    .get_channel_by_id(&item.ref_id)?
                    .ok_or_else(|| AppError::Invalid("Channel not found".into()))?;
                if item.stop_utc_ms <= item.start_utc_ms || item.stop_utc_ms > chrono::Utc::now().timestamp_millis() {
                    return Err(AppError::Invalid("Only a programme that has ended can be downloaded".into()));
                }
                item.source_id = ch.source_id;
                item.ext = "ts".into();
                item.item_key = format!("catchup:{}:{}", item.ref_id, item.start_utc_ms);
            }
            k => return Err(AppError::Invalid(format!("Unknown download kind: {k}"))),
        }
        // Checks the locks and that a URL can be built before anything is queued.
        crate::downloads::Resolve::resolve(&resolver, &item)?;
        let (item, existing) = dl.enqueue(item)?;
        Ok(EnqueueDownloadResult { item, existing })
    })
    .await
}

#[tauri::command]
pub async fn pause_download(state: State<'_, AppState>, id: String) -> AppResult<()> {
    let dl = Arc::clone(&state.downloads);
    run_blocking(move || dl.pause(&id)).await
}

#[tauri::command]
pub async fn resume_download(state: State<'_, AppState>, id: String) -> AppResult<()> {
    let dl = Arc::clone(&state.downloads);
    run_blocking(move || dl.resume(&id)).await
}

#[tauri::command]
pub async fn cancel_download(state: State<'_, AppState>, id: String) -> AppResult<()> {
    state.downloads.cancel(&id).await
}

#[tauri::command]
pub async fn remove_download(state: State<'_, AppState>, id: String, delete_file: bool) -> AppResult<()> {
    state.downloads.remove(&id, delete_file).await
}

/// The locks a downloaded title had online, checked again before it plays offline.
fn check_download_locks(db: &Database, book: &crate::bookkeeping::ZapBookkeeper, item: &DownloadItem) -> AppResult<()> {
    match item.kind.as_str() {
        "movie" | "episode" => {
            if db.get_display_settings()?.parental_lock_vod {
                parental::require_scope_access("vod")?;
            }
            if db.is_vod_locked(&item.item_key)? {
                parental::require_vod_access(&item.item_key, true)?;
            }
            if item.kind == "episode" {
                let mut series = book.read_progress(|_| db.episode_series_candidates(&item.source_id, &item.ref_id))?;
                if !item.series_id.is_empty() && !series.contains(&item.series_id) {
                    series.push(item.series_id.clone());
                }
                for sid in series {
                    let key = format!("series:{}:{sid}", item.source_id);
                    if db.is_vod_locked(&key)? {
                        parental::require_vod_access(&key, true)?;
                    }
                }
            }
        }
        _ => {
            if let Some(ch) = db.get_channel_by_id(&item.ref_id)? {
                parental::require_channel_access(&ch.id, ch.is_locked)?;
            }
        }
    }
    Ok(())
}

/// Plays a finished download from its file, from `resume_sec` when given.
#[tauri::command]
pub async fn play_download(state: State<'_, AppState>, id: String, resume_sec: Option<f64>) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    let player = Arc::clone(&state.player);
    let book = Arc::clone(&state.zap_book);
    run_blocking(move || {
        let item = db.get_download(&id)?.ok_or_else(|| AppError::Invalid("Download not found".into()))?;
        if item.status != "completed" {
            return Err(AppError::Invalid("This download hasn't finished".into()));
        }
        if !std::path::Path::new(&item.file_path).is_file() {
            return Err(AppError::Invalid("The downloaded file is missing".into()));
        }
        check_download_locks(&db, &book, &item)?;
        player.push_log(&format!("play_download requested: {} ({})", item.title, item.kind));
        player.play_primary(PlayTarget {
            fallback_sources: Vec::new(),
            channel_id: None,
            channel_ref: None,
            source_id: Some(item.source_id),
            title: item.title,
            url: item.file_path,
            fallback_hls_url: None,
            fallback_ts_url: None,
            default_format: item.ext,
            hls_audio_fallback: false,
            user_agent: String::new(),
            referrer: String::new(),
            extra_headers: Vec::new(),
            is_single_connection_source: false,
            is_live: false,
            start_position_sec: resume_sec.filter(|s| *s >= 1.0),
            catchup: None,
            is_recording_channel: false,
            allow_insecure_tls: false,
        })
    })
    .await
}

/// Shows a finished download in Explorer, or the downloads folder.
#[tauri::command]
pub async fn show_download(state: State<'_, AppState>, id: Option<String>) -> AppResult<()> {
    let dl = Arc::clone(&state.downloads);
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        let file = match id {
            Some(id) => db.get_download(&id)?.filter(|d| d.status == "completed").map(|d| std::path::PathBuf::from(d.file_path)),
            None => None,
        };
        let res = match file.filter(|f| f.is_file()) {
            Some(f) => tauri_plugin_opener::reveal_item_in_dir(f),
            None => tauri_plugin_opener::open_path(dl.dir(), None::<&str>),
        };
        res.map_err(|e| AppError::Invalid(format!("Could not open the folder: {e}")))
    })
    .await
}

#[tauri::command]
pub async fn toggle_pause(state: State<'_, AppState>) -> AppResult<bool> {
    let player = Arc::clone(&state.player);
    run_blocking(move || player.toggle_pause()).await
}

#[tauri::command]
pub async fn toggle_mute(state: State<'_, AppState>) -> AppResult<bool> {
    let player = Arc::clone(&state.player);
    run_blocking(move || player.toggle_mute()).await
}

#[tauri::command]
pub async fn set_volume(state: State<'_, AppState>, volume: i32) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking(move || player.set_volume(volume)).await
}

#[tauri::command]
pub async fn seek_relative(state: State<'_, AppState>, delta_sec: f64) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking(move || player.seek_relative(delta_sec)).await
}

#[tauri::command]
pub async fn seek_absolute(state: State<'_, AppState>, position_sec: f64) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking(move || player.seek_absolute(position_sec)).await
}

#[tauri::command]
pub async fn select_track(
    state: State<'_, AppState>,
    kind: String,
    id: i64,
) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking(move || player.select_track(&kind, id)).await
}

#[tauri::command]
pub async fn get_telemetry(state: State<'_, AppState>) -> AppResult<PlayerTelemetry> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.get_telemetry()).await
}

/// The copyable playback report (P4-13): what is playing or failed, the HTTP status, codecs,
/// decoder, dropped frames, the server's state, a recommendation and the last 50 log lines, with
/// every credential of the stream's source removed.
#[tauri::command]
pub async fn get_playback_report(state: State<'_, AppState>, app: tauri::AppHandle) -> AppResult<String> {
    let player = Arc::clone(&state.player);
    let snap = run_blocking_infallible(move || player.report_snapshot()).await?;
    let secrets = match snap.source_id.as_deref() {
        Some(id) => state
            .get_credentials_async(id)
            .await
            .map(|c| crate::player::report::source_secrets(&c))
            .unwrap_or_default(),
        None => Vec::new(),
    };
    // The stream's own URL can carry a token the source's credentials don't (an M3U entry).
    let mut secrets = secrets;
    secrets.extend(crate::player::report::url_secrets(&snap.url));
    let version = app.package_info().version.to_string();
    Ok(crate::player::report::build_report(&crate::player::report::ReportInput {
        app_version: &version,
        mpv_version: &snap.mpv_version,
        telemetry: &snap.telemetry,
        http_status: snap.http_status,
        is_live: snap.is_live,
        vo_fallback_level: snap.vo_fallback_level,
        host: crate::net::host_guard::status_for_url(&snap.url),
        logs: &snap.logs,
        secrets: &secrets,
    }))
}

#[tauri::command]
pub async fn get_player_logs(state: State<'_, AppState>) -> AppResult<Vec<String>> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.get_logs()).await
}

/// The player log as Settings › About & Diagnostics shows, copies and exports it (Sprint 13):
/// every saved source's credentials and every URL's query values, user info and token-like path
/// parts removed (`report::redact_diagnostics`). It was only regex-scrubbed before.
#[tauri::command]
pub async fn get_diagnostic_logs(state: State<'_, AppState>) -> AppResult<Vec<String>> {
    let player = Arc::clone(&state.player);
    let lines = run_blocking_infallible(move || player.get_logs()).await?;
    let db = Arc::clone(&state.db);
    let sources = run_blocking(move || db.list_sources()).await?;
    let mut secrets = Vec::new();
    for s in &sources {
        if let Ok(c) = state.get_credentials_async(&s.id).await {
            secrets.extend(crate::player::report::source_secrets(&c));
        }
    }
    Ok(crate::player::report::redact_diagnostics(&lines, &secrets))
}

/// P4-17 test hook, debug builds only: `start` and `stop` the underlay sync probe (`stop`
/// reports it); `early` (the default), `batched` or `sequential` picks how the video windows
/// follow the main window.
#[tauri::command]
pub async fn debug_underlay_sync(action: String) -> AppResult<serde_json::Value> {
    crate::player::win32_host::debug_underlay_sync(&action).map_err(AppError::Invalid)
}

/// Sprint 9 test hook (P3-09/P3-11), debug builds only: each video window's visibility and
/// screen rect, so a test can check tiles against their cutouts.
#[tauri::command]
pub async fn debug_video_windows(
    state: State<'_, AppState>,
) -> AppResult<crate::player::win32_host::HostSnapshot> {
    if !cfg!(debug_assertions) {
        return Err(AppError::Invalid("debug_video_windows is only available in debug builds".into()));
    }
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.debug_host_snapshot()).await
}

/// Sprint 10 test hook (P4-05), debug builds only: a recording's LiveShare URL (with the
/// process's token) and how many viewers it has.
#[tauri::command]
pub async fn debug_live_share(state: State<'_, AppState>, rec_id: String) -> AppResult<(String, usize)> {
    if !cfg!(debug_assertions) {
        return Err(AppError::Invalid("debug_live_share is only available in debug builds".into()));
    }
    let live_share = Arc::clone(&state.live_share);
    Ok((live_share.url(&rec_id), live_share.viewer_count(&rec_id)))
}

/// Test hook, debug builds only: a property of the main player as text, set to `value` first if
/// given (P4-08 test).
#[tauri::command]
pub async fn debug_mpv_property(state: State<'_, AppState>, name: String, value: Option<String>) -> AppResult<Option<String>> {
    if !cfg!(debug_assertions) {
        return Err(AppError::Invalid("debug_mpv_property is only available in debug builds".into()));
    }
    let player = Arc::clone(&state.player);
    Ok(tauri::async_runtime::spawn_blocking(move || player.debug_mpv_property(&name, value.as_deref())).await.unwrap_or(None))
}

/// Sprint 0 repro hook (P1-02). Debug builds only; returns immediately and runs
/// the fallback on its own named thread, like the watchdog would.
#[tauri::command]
pub async fn debug_force_vo_fallback(state: State<'_, AppState>) -> AppResult<()> {
    if !cfg!(debug_assertions) {
        return Err(AppError::Invalid("debug_force_vo_fallback is only available in debug builds".into()));
    }
    let player = Arc::clone(&state.player);
    std::thread::Builder::new()
        .name("debug-vo-fallback".into())
        .spawn(move || player.debug_force_vo_fallback())
        .map_err(|e| AppError::Invalid(format!("spawn failed: {e}")))?;
    Ok(())
}

/// P1-20 test hook, debug builds only: runs `DvrManager::shutdown` (3 s cap) and reports it. No
/// recording starts afterwards in this session.
#[tauri::command]
pub async fn debug_dvr_shutdown(state: State<'_, AppState>) -> AppResult<crate::recording::DvrShutdownReport> {
    if !cfg!(debug_assertions) {
        return Err(AppError::Invalid("debug_dvr_shutdown is only available in debug builds".into()));
    }
    Ok(state.dvr.shutdown(std::time::Duration::from_secs(3)).await)
}

/// P1-16 test hook, debug builds only: panics on a named thread with the given message, so the
/// crash hook writes its log (debug builds unwind, so only that thread dies).
#[tauri::command]
pub async fn debug_panic(message: String) -> AppResult<()> {
    if !cfg!(debug_assertions) {
        return Err(AppError::Invalid("debug_panic is only available in debug builds".into()));
    }
    std::thread::Builder::new()
        .name("debug-panic".into())
        .spawn(move || panic!("{message}"))
        .map_err(|e| AppError::Invalid(format!("spawn failed: {e}")))?;
    Ok(())
}

#[tauri::command]
pub async fn sync_video_bounds(state: State<'_, AppState>) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.sync_video_bounds()).await
}

#[tauri::command]
pub async fn set_multiview_tile(
    state: State<'_, AppState>,
    index: usize,
    rect: VideoRect,
    channel_id: String,
    _pin_unlocked: Option<bool>,
) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    let player = Arc::clone(&state.player);
    let creds_cache = Arc::clone(&state.creds_cache);

    run_blocking(move || {
        let ch = db
            .get_channel_by_id(&channel_id)?
            .ok_or_else(|| AppError::Invalid("Channel not found".into()))?;
        let pin_is_set = parental::is_pin_set().unwrap_or(false);
        let unlocked = parental::is_channel_unlocked(&ch.id);
        let locked_blocked = ch.is_locked && pin_is_set && !unlocked;
        let resolved = resolve_channel_stream(&db, &creds_cache, &ch, "ts")?;
        player.set_multiview_tile(
            index,
            rect,
            ch.id,
            resolved.url,
            resolved.user_agent,
            resolved.referrer,
            resolved.extra_headers,
            resolved.allow_insecure_tls,
            locked_blocked,
        )
    })
    .await
}

#[tauri::command]
pub async fn clear_multiview_tile(state: State<'_, AppState>, index: usize) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.clear_multiview_tile(index)).await
}

#[tauri::command]
pub async fn set_multiview_layout(
    state: State<'_, AppState>,
    count: usize,
    rects: Vec<Option<VideoRect>>,
) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.set_multiview_layout(count, &rects)).await
}

#[tauri::command]
pub async fn swap_multiview_tiles(
    state: State<'_, AppState>,
    a: usize,
    b: usize,
) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking(move || player.swap_multiview_tiles(a, b)).await
}

#[tauri::command]
pub async fn update_multiview_rects(
    state: State<'_, AppState>,
    rects: Vec<Option<VideoRect>>,
) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.update_multiview_rects(&rects)).await
}

#[tauri::command]
pub async fn get_multiview_state(state: State<'_, AppState>) -> AppResult<MultiViewPersistedState> {
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        Ok(db
            .get_setting::<MultiViewPersistedState>(MULTIVIEW_STATE_SETTINGS_KEY)?
            .unwrap_or(MultiViewPersistedState {
                layout: "2x2".into(),
                channel_ids: vec![None; 9],
                audio_tile: 0,
            }))
    })
    .await
}

#[tauri::command]
pub async fn save_multiview_state(
    state: State<'_, AppState>,
    mv_state: MultiViewPersistedState,
) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.set_setting(MULTIVIEW_STATE_SETTINGS_KEY, &mv_state)).await
}

#[tauri::command]
pub async fn get_multiview_statuses(
    state: State<'_, AppState>,
) -> AppResult<Vec<MultiViewSlotStatusInfo>> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.get_multiview_statuses()).await
}

#[tauri::command]
pub async fn set_multiview_audio_tile(state: State<'_, AppState>, index: usize) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.set_multiview_audio_tile(index)).await
}

#[tauri::command]
pub async fn stop_multiview(state: State<'_, AppState>) -> AppResult<()> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.stop_multiview()).await
}

#[tauri::command]
pub async fn fetch_vod_categories_cmd(
    state: State<'_, AppState>,
    source_id: String,
    is_series: bool,
) -> AppResult<Vec<VodCategory>> {
    let creds = state.get_credentials_async(&source_id).await?;
    match creds {
        SourceCredentials::Xtream(xc) => {
            serve_xtream_vod(&state, &source_id, &xc, is_series).await?;

            let db = Arc::clone(&state.db);
            run_blocking(move || db.list_xtream_vod_categories(&source_id, is_series)).await
        }
        SourceCredentials::M3u(_) => {
            let db = Arc::clone(&state.db);
            run_blocking(move || db.list_m3u_vod_categories(&source_id, is_series)).await
        }
    }
}

#[tauri::command]
pub async fn fetch_vod_titles_cmd(
    state: State<'_, AppState>,
    source_id: String,
    category_id: String,
    is_series: bool,
) -> AppResult<Vec<VodTitle>> {
    let creds = state.get_credentials_async(&source_id).await?;
    match creds {
        SourceCredentials::Xtream(xc) => {
            serve_xtream_vod(&state, &source_id, &xc, is_series).await?;

            let db = Arc::clone(&state.db);
            run_blocking(move || db.list_xtream_vod_titles(&source_id, &category_id, is_series))
                .await
        }
        SourceCredentials::M3u(_) => {
            let db = Arc::clone(&state.db);
            run_blocking(move || db.list_m3u_vod_titles(&source_id, &category_id, is_series))
                .await
        }
    }
}

#[tauri::command]
pub async fn fetch_movie_detail_cmd(
    state: State<'_, AppState>,
    source_id: String,
    vod_id: String,
) -> AppResult<VodMovieDetail> {
    let creds = state.get_credentials_async(&source_id).await?;
    match creds {
        SourceCredentials::Xtream(xc) => {
            let now_ms = Utc::now().timestamp_millis();
            let cache_key = format!("movie:{source_id}:{vod_id}");
            let db = Arc::clone(&state.db);
            let key_for_get = cache_key.clone();
            if let Some(cached) = run_blocking(move || {
                db.get_cached_vod_detail::<VodMovieDetail>(
                    &key_for_get,
                    now_ms,
                    VOD_DETAILS_CACHE_TTL_MS,
                )
            })
            .await?
            {
                return Ok(cached);
            }

            let db = Arc::clone(&state.db);
            let sid = source_id.clone();
            let src = run_blocking(move || db.get_source_by_id(&sid)).await?;
            let (ua, rf) = src
                .map(|s| (s.user_agent, s.referrer))
                .unwrap_or_default();
            let detail = xtream::fetch_movie_detail(&state.http, &xc, &ua, &rf, &vod_id).await?;

            let db = Arc::clone(&state.db);
            let detail_for_cache = detail.clone();
            let put_now_ms = Utc::now().timestamp_millis();
            run_blocking(move || {
                db.put_cached_vod_detail(
                    &cache_key,
                    &source_id,
                    "movie",
                    &vod_id,
                    &detail_for_cache,
                    put_now_ms,
                )
            })
            .await?;

            Ok(detail)
        }
        SourceCredentials::M3u(_) => {
            let db = Arc::clone(&state.db);
            run_blocking(move || {
                db.get_m3u_movie_detail(&source_id, &vod_id)?
                    .ok_or_else(|| AppError::Invalid("Movie not found".into()))
            })
            .await
        }
    }
}

#[tauri::command]
pub async fn fetch_series_detail_cmd(
    state: State<'_, AppState>,
    source_id: String,
    series_id: String,
) -> AppResult<VodSeriesDetail> {
    let creds = state.get_credentials_async(&source_id).await?;
    match creds {
        SourceCredentials::Xtream(xc) => {
            let now_ms = Utc::now().timestamp_millis();
            let cache_key = format!("series:{source_id}:{series_id}");
            let db = Arc::clone(&state.db);
            let key_for_get = cache_key.clone();
            if let Some(cached) = run_blocking(move || {
                db.get_cached_vod_detail::<VodSeriesDetail>(
                    &key_for_get,
                    now_ms,
                    VOD_DETAILS_CACHE_TTL_MS,
                )
            })
            .await?
            {
                return Ok(cached);
            }

            let db = Arc::clone(&state.db);
            let sid = source_id.clone();
            let src = run_blocking(move || db.get_source_by_id(&sid)).await?;
            let (ua, rf) = src
                .map(|s| (s.user_agent, s.referrer))
                .unwrap_or_default();
            let detail =
                xtream::fetch_series_detail(&state.http, &xc, &ua, &rf, &series_id).await?;

            let db = Arc::clone(&state.db);
            let detail_for_cache = detail.clone();
            let put_now_ms = Utc::now().timestamp_millis();
            run_blocking(move || {
                db.put_cached_vod_detail(
                    &cache_key,
                    &source_id,
                    "series",
                    &series_id,
                    &detail_for_cache,
                    put_now_ms,
                )
            })
            .await?;

            Ok(detail)
        }
        SourceCredentials::M3u(_) => {
            let db = Arc::clone(&state.db);
            run_blocking(move || {
                db.get_m3u_series_detail(&source_id, &series_id)?
                    .ok_or_else(|| AppError::Invalid("Series not found".into()))
            })
            .await
        }
    }
}

/// Streams the progress of every refresh and sync (P2-12) and returns the ones running now.
#[tauri::command]
pub async fn subscribe_jobs(
    state: State<'_, AppState>,
    on_event: tauri::ipc::Channel<crate::jobs::JobEvent>,
) -> AppResult<Vec<crate::jobs::JobEvent>> {
    Ok(state.jobs.subscribe(move |ev| on_event.send(ev.clone()).is_ok()))
}

/// Asks a running job to stop at its next batch; false when it already ended.
#[tauri::command]
pub async fn cancel_job(state: State<'_, AppState>, job_id: u64) -> AppResult<bool> {
    let found = state.jobs.cancel(job_id);
    if found {
        state.player.push_log(&format!("Job {job_id}: cancel requested"));
    }
    Ok(found)
}

#[tauri::command]
pub async fn save_vod_resume(
    state: State<'_, AppState>,
    entry: VodResumeEntry,
) -> AppResult<()> {
    // Written behind (P2-10): a resume save no longer waits for a catalogue replace.
    state.zap_book.note_progress(WatchProgressOp::Save(entry));
    Ok(())
}

#[tauri::command]
pub async fn get_vod_resume(
    state: State<'_, AppState>,
    item_key: String,
) -> AppResult<Option<VodResumeEntry>> {
    let db = Arc::clone(&state.db);
    let book = Arc::clone(&state.zap_book);
    run_blocking(move || {
        book.read_progress(|ops| Ok(apply_watch_progress_ops(db.get_vod_resume(&item_key)?, &item_key, ops)))
    })
    .await
}

#[tauri::command]
pub async fn toggle_watchlist(
    state: State<'_, AppState>,
    entry: VodWatchlistEntry,
) -> AppResult<bool> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.toggle_watchlist(&entry)).await
}

#[tauri::command]
pub async fn list_watchlist(state: State<'_, AppState>) -> AppResult<Vec<VodWatchlistEntry>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.list_watchlist()).await
}

#[tauri::command]
pub async fn start_relay_pairing(state: State<'_, AppState>) -> AppResult<PairingSessionInfo> {
    let (mut info, secrets) = pairing::start_pairing(&state.http).await?;
    info.handle = state.relay_sessions.insert(secrets);
    Ok(info)
}

#[tauri::command]
pub async fn poll_relay_pairing(
    state: State<'_, AppState>,
    handle: String,
) -> AppResult<PairingPollResponse> {
    let RelaySession::Pairing { base_url, pairing_id, key } = state.relay_sessions.get(&handle)? else {
        return Err(AppError::Relay("Relay session not found or expired".into()));
    };
    let res = pairing::poll_pairing(&state.http, &base_url, &pairing_id, &key).await?;
    if res.status != "waiting" {
        state.relay_sessions.remove(&handle);
    }
    Ok(res)
}

#[tauri::command]
pub async fn cancel_relay_pairing(state: State<'_, AppState>, handle: String) -> AppResult<()> {
    state.relay_sessions.remove(&handle);
    Ok(())
}

fn edit_session(state: &AppState, handle: &str) -> AppResult<(String, String, String, String)> {
    match state.relay_sessions.get(handle)? {
        RelaySession::Edit { base_url, session_id, key, tv_token } => Ok((base_url, session_id, key, tv_token)),
        RelaySession::Pairing { .. } => Err(AppError::Relay("Relay session not found or expired".into())),
    }
}

async fn gather_custom_epg_sources(state: &AppState) -> AppResult<HashSet<String>> {
    let db = Arc::clone(&state.db);
    let sources = run_blocking(move || db.list_sources()).await?;
    let mut custom = HashSet::new();
    for s in sources {
        if s.source_type == SourceType::Xtream {
            if let Ok(SourceCredentials::Xtream(xc)) = state.get_credentials_async(&s.id).await {
                if !xc.epg_url.trim().is_empty() {
                    custom.insert(s.id);
                }
            }
        }
    }
    Ok(custom)
}

#[tauri::command]
pub async fn start_remote_edit_session(state: State<'_, AppState>) -> AppResult<EditSessionInfo> {
    let custom_epg_sources = gather_custom_epg_sources(&state).await?;
    let db = Arc::clone(&state.db);
    let snap_val = run_blocking(move || remote_edit::build_edit_snapshot(&db, &custom_epg_sources)).await?;
    let (mut info, secrets) = remote_edit::start_edit_session(&state.http, &snap_val).await?;
    info.handle = state.relay_sessions.insert(secrets);
    Ok(info)
}

#[tauri::command]
pub async fn upload_remote_edit_snapshot(
    state: State<'_, AppState>,
    handle: String,
    rev: u32,
) -> AppResult<()> {
    let (base_url, session_id, key, tv_token) = edit_session(&state, &handle)?;
    let custom_epg_sources = gather_custom_epg_sources(&state).await?;
    let db = Arc::clone(&state.db);
    let snap_val = run_blocking(move || remote_edit::build_edit_snapshot(&db, &custom_epg_sources)).await?;
    remote_edit::upload_snapshot(&state.http, &base_url, &session_id, &key, &tv_token, rev, &snap_val).await
}

#[tauri::command]
pub async fn poll_remote_edit_changes(
    state: State<'_, AppState>,
    handle: String,
    after: u32,
) -> AppResult<Vec<ParsedEditBatch>> {
    let (base_url, session_id, key, tv_token) = edit_session(&state, &handle)?;
    remote_edit::poll_edit_changes(&state.http, &base_url, &session_id, &key, &tv_token, after).await
}

#[tauri::command]
pub async fn ack_remote_edit_change(
    state: State<'_, AppState>,
    handle: String,
    n: u32,
    outcome: String,
) -> AppResult<()> {
    let (base_url, session_id, _key, tv_token) = edit_session(&state, &handle)?;
    remote_edit::ack_edit_change(&state.http, &base_url, &session_id, &tv_token, n, &outcome).await
}

#[tauri::command]
pub async fn end_remote_edit_session(state: State<'_, AppState>, handle: String) -> AppResult<()> {
    let (base_url, session_id, _key, tv_token) = edit_session(&state, &handle)?;
    state.relay_sessions.remove(&handle);
    remote_edit::end_edit_session(&state.http, &base_url, &session_id, &tv_token).await
}

#[tauri::command]
pub async fn apply_remote_edit_batch(
    state: State<'_, AppState>,
    ops: Vec<Value>,
) -> AppResult<usize> {
    use remote_edit::ValidOp;
    // Only operations that parse into a ValidOp are applied (P1-25); the PIN requirement is
    // decided from the same list, so nothing unvalidated can slip past it.
    let mut typed = Vec::with_capacity(ops.len());
    for op in &ops {
        match remote_edit::parse_op(op) {
            Ok(v) => typed.push(v),
            Err(reason) => {
                let kind = op.get("op").and_then(|v| v.as_str()).unwrap_or("?");
                state.player.push_log(&format!("Remote edit: rejected a '{kind}' change ({reason})"));
            }
        }
    }
    let needs_pin = typed.iter().any(ValidOp::needs_pin);
    let db_pin = Arc::clone(&state.db);
    run_blocking(move || {
        let display = db_pin.get_display_settings()?;
        if (needs_pin || display.parental_lock_settings) && parental::is_pin_set()? {
            parental::require_scope_access("remote_edit")
                .or_else(|_| parental::require_scope_access("settings"))?;
        }
        Ok(())
    })
    .await?;

    let mut applied = 0usize;
    for op in typed {
        match op {
            ValidOp::AddM3uSource { name, url } => {
                let _ = add_m3u_source_inner(&state, name, url, String::new(), false, false).await;
                applied += 1;
                continue;
            }
            ValidOp::AddXtreamSource { name, server, username, password } => {
                let _ = add_xtream_source_inner(&state, name, server, username, password, false).await;
                applied += 1;
                continue;
            }
            _ => {}
        }

        let db = Arc::clone(&state.db);
        let creds_cache = Arc::clone(&state.creds_cache);
        let edit = |channel_ref: String| ChannelEditInput {
            channel_ref,
            is_favorite: None,
            favorite_order: None,
            is_hidden: None,
            custom_name: None,
            group_order: None,
            is_locked: None,
        };
        let did_apply = run_blocking(move || {
            let matches_key = |s: &SourceSummary, key: &str| {
                make_source_key(&s.source_type, &s.display_host) == key || s.id == key
            };
            match op {
                ValidOp::Rename { channel_ref, name } => {
                    db.upsert_channel_edit(&ChannelEditInput { custom_name: Some(name), ..edit(channel_ref) })?;
                    Ok(true)
                }
                ValidOp::Favourite { channel_ref, on } => {
                    db.upsert_channel_edit(&ChannelEditInput { is_favorite: Some(on), ..edit(channel_ref) })?;
                    Ok(true)
                }
                ValidOp::FavouriteOrder { refs } => {
                    db.bulk_update_channel_orders("favorite", &refs)?;
                    Ok(true)
                }
                ValidOp::Move { channel_ref, to } => db.move_channel_in_group(&channel_ref, &to),
                ValidOp::Hide { channel_ref, on } => {
                    db.upsert_channel_edit(&ChannelEditInput { is_hidden: Some(on), ..edit(channel_ref) })?;
                    Ok(true)
                }
                ValidOp::Lock { channel_ref, on } => {
                    db.upsert_channel_edit(&ChannelEditInput { is_locked: Some(on), ..edit(channel_ref) })?;
                    Ok(true)
                }
                ValidOp::NameCleanup { country_prefixes, prefixes } => {
                    db.set_setting("name_cleanup", &NameCleanupConfig { country_prefixes, prefixes })?;
                    db.rebuild_channels_fts()?;
                    Ok(true)
                }
                ValidOp::Groups { source, shown } => {
                    for s in db.list_sources()? {
                        if matches_key(&s, &source) {
                            let groups = db.list_groups(Some(&s.id))?;
                            let updates: Vec<(String, bool)> = groups
                                .into_iter()
                                .map(|g| {
                                    let is_shown = shown.iter().any(|(sh_id, sh_name)| match sh_id {
                                        Some(id) if !id.is_empty() && !g.raw_id.is_empty() => *id == g.raw_id,
                                        _ => sh_name.eq_ignore_ascii_case(&g.name),
                                    });
                                    (g.id, !is_shown)
                                })
                                .collect();
                            db.bulk_set_groups_hidden(&updates)?;
                        }
                    }
                    Ok(true)
                }
                ValidOp::SourceOn { key, on } => {
                    let mut changed = false;
                    for s in db.list_sources()? {
                        if matches_key(&s, &key) {
                            match db.set_source_active(&s.id, on) {
                                Ok(()) => changed = true,
                                Err(AppError::Invalid(ref msg)) if msg.contains("last active source") => {}
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    Ok(changed)
                }
                ValidOp::RemoveSource { key } => {
                    let sources = db.list_sources()?;
                    if sources.len() <= 1 {
                        return Ok(false);
                    }
                    let mut removed = false;
                    for s in sources {
                        if matches_key(&s, &key) {
                            db.delete_source(&s.id)?;
                            let _ = vault::delete_source_credentials(&s.id);
                            creds_cache.write().remove(&s.id);
                            removed = true;
                            break;
                        }
                    }
                    Ok(removed)
                }
                ValidOp::GuideAddress { key, url } => {
                    let clean_url = validate_epg_url(&url)?;
                    let mut updated = false;
                    for s in db.list_sources()? {
                        if matches_key(&s, &key) {
                            update_source_epg_url_blocking(&db, &creds_cache, &s.id, clean_url.clone())?;
                            updated = true;
                        }
                    }
                    Ok(updated)
                }
                ValidOp::GuideTime { key, minutes } => {
                    let mut updated = false;
                    for mut s in db.list_sources()? {
                        if matches_key(&s, &key) {
                            s.epg_offset_minutes = minutes;
                            db.upsert_source(&s)?;
                            updated = true;
                        }
                    }
                    Ok(updated)
                }
                ValidOp::Headers { key, user_agent, referrer } => {
                    let ua = user_agent.trim().to_string();
                    let rf_opt = referrer.map(|s| s.trim().to_string());
                    let mut updated = false;
                    for mut s in db.list_sources()? {
                        if matches_key(&s, &key) {
                            s.user_agent = ua.clone();
                            if let Some(ref rf) = rf_opt {
                                s.referrer = rf.clone();
                            }
                            db.upsert_source(&s)?;
                            updated = true;
                        }
                    }
                    Ok(updated)
                }
                ValidOp::AddM3uSource { .. } | ValidOp::AddXtreamSource { .. } => Ok(false),
            }
        })
        .await?;
        if did_apply {
            applied += 1;
        }
    }
    Ok(applied)
}

/// `None` when saved stream addresses can be decrypted, otherwise the reason (P1-22).
#[tauri::command]
pub async fn get_vault_status() -> AppResult<Option<String>> {
    run_blocking(|| Ok(crate::security::vault::db_key_status().err())).await
}

/// Replaces an unreadable database key after the user confirmed it; refuses while the key is
/// readable. The caller refreshes every source afterwards so the stream addresses are encrypted
/// again with the new key.
#[tauri::command]
pub async fn reset_unreadable_vault_key() -> AppResult<()> {
    run_blocking(crate::security::vault::reset_unreadable_db_key).await
}

/// Test hook (debug builds only): `ECHOSTREAM_DEBUG_FAIL_SETTINGS_BUNDLE=N` makes the first N
/// `get_settings_bundle` calls fail, so the boot error screen and its Retry can be tested (P3-17).
fn debug_fail_settings_bundle() -> bool {
    if !cfg!(debug_assertions) {
        return false;
    }
    static FAILED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let Some(n) = std::env::var("ECHOSTREAM_DEBUG_FAIL_SETTINGS_BUNDLE")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
    else {
        return false;
    };
    FAILED.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < n
}

#[tauri::command]
pub async fn get_settings_bundle(state: State<'_, AppState>) -> AppResult<SettingsBundle> {
    if debug_fail_settings_bundle() {
        return Err(AppError::Invalid(
            "debug: settings bundle failure (ECHOSTREAM_DEBUG_FAIL_SETTINGS_BUNDLE)".into(),
        ));
    }
    let db = Arc::clone(&state.db);
    let zap_book = Arc::clone(&state.zap_book);
    run_blocking(move || {
        let mut last_channel_id = db.get_setting::<String>("last_channel_id")?;
        let mut prev_channel_id = db.get_setting::<String>("prev_channel_id")?;
        zap_book.overlay_last_prev(&mut last_channel_id, &mut prev_channel_id);
        Ok(SettingsBundle {
            playback: db.get_playback_settings()?,
            display: db.get_display_settings()?,
            name_cleanup: db
                .get_setting::<NameCleanupConfig>("name_cleanup")?
                .unwrap_or_default(),
            keybindings: db
                .get_setting::<Value>("keybindings")?
                .unwrap_or(Value::Null),
            last_channel_id,
            prev_channel_id,
            active_group_preset: active_group_preset(&db)?,
            ui_prefs: db.get_setting::<Value>("ui_prefs")?.unwrap_or(Value::Null),
        })
    })
    .await
}

/// The category preset last applied. Hiding or showing one category stores a JSON null (no preset),
/// which a plain `String` read rejects: the whole settings bundle failed, so after one checkbox
/// in Category Visibility the catalogue reload and every later launch came up empty (Sprint 8).
fn active_group_preset(db: &Database) -> AppResult<Option<String>> {
    Ok(db.get_setting::<Option<String>>("active_group_preset")?.flatten())
}

/// `parental::require_settings_access` off the async runtime.
async fn require_settings_access_async(state: &State<'_, AppState>) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    run_blocking(move || parental::require_settings_access(&db)).await
}

#[tauri::command]
pub async fn save_playback_settings(
    state: State<'_, AppState>,
    settings: PlaybackSettings,
) -> AppResult<()> {
    require_settings_access_async(&state).await?;
    let db = Arc::clone(&state.db);
    let player = Arc::clone(&state.player);
    let cache = Arc::clone(&state.playback_settings);
    run_blocking(move || {
        db.set_setting("playback", &settings)?;
        *cache.write() = settings.clone();
        player.apply_live_settings(&settings);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn save_display_settings(
    state: State<'_, AppState>,
    settings: DisplaySettings,
) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        if parental::is_pin_set()? {
            let current = db.get_display_settings()?;
            // The HUD's safe-zone toggle saves from outside the settings drawer; any other change
            // is a settings change (P1-28).
            let mut cur_v = serde_json::to_value(&current)?;
            let mut new_v = serde_json::to_value(&settings)?;
            for v in [&mut cur_v, &mut new_v] {
                if let Some(o) = v.as_object_mut() {
                    o.remove("safeZoneOverlay");
                }
            }
            if cur_v != new_v {
                parental::require_settings_access(&db)?;
            }
            if (current.parental_lock_settings && !settings.parental_lock_settings)
                || (current.parental_lock_vod && !settings.parental_lock_vod)
            {
                parental::require_scope_access("lock_toggle")
                    .or_else(|_| parental::require_scope_access("settings"))?;
            }
        }
        db.set_setting("display", &settings)
    })
    .await
}

#[tauri::command]
pub async fn save_name_cleanup(
    state: State<'_, AppState>,
    config: NameCleanupConfig,
) -> AppResult<()> {
    require_settings_access_async(&state).await?;
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        db.set_setting("name_cleanup", &config)?;
        db.rebuild_channels_fts()?;
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn save_keybindings(state: State<'_, AppState>, keybindings: Value) -> AppResult<()> {
    require_settings_access_async(&state).await?;
    let db = Arc::clone(&state.db);
    run_blocking(move || db.set_setting("keybindings", &keybindings)).await
}

#[tauri::command]
pub async fn save_ui_prefs(state: State<'_, AppState>, prefs: Value) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.set_setting("ui_prefs", &prefs)).await
}

#[tauri::command]
pub async fn get_parental_status() -> AppResult<ParentalStatus> {
    run_blocking(move || parental::get_status(Utc::now().timestamp())).await
}

#[tauri::command]
pub async fn set_parental_pin(
    new_pin: String,
    confirm_pin: Option<String>,
    current_pin: Option<String>,
) -> AppResult<()> {
    run_blocking(move || {
        parental::set_pin_confirmed(
            &new_pin,
            confirm_pin.as_deref().unwrap_or(""),
            current_pin.as_deref(),
            Utc::now().timestamp(),
        )
    })
    .await
}

#[tauri::command]
pub async fn clear_parental_pin(state: State<'_, AppState>, current_pin: String) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        parental::clear_pin(&current_pin, Utc::now().timestamp())?;
        db.clear_all_channel_locks()?;
        db.clear_all_vod_locks()?;
        let mut display = db.get_display_settings()?;
        display.parental_lock_settings = false;
        display.parental_lock_vod = false;
        db.set_setting("display", &display)?;
        parental::reset_session_unlocks();
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn verify_parental_pin(
    pin: String,
    scope: Option<String>,
    channel_id: Option<String>,
) -> AppResult<PinVerifyResult> {
    run_blocking(move || {
        let res = parental::verify_pin(&pin, Utc::now().timestamp())?;
        if res.ok {
            parental::mark_unlocked(scope.as_deref(), channel_id.as_deref());
        }
        Ok(res)
    })
    .await
}

#[tauri::command]
pub async fn is_parental_unlocked(
    scope: Option<String>,
    channel_id: Option<String>,
) -> AppResult<bool> {
    run_blocking(move || {
        if !parental::is_pin_set()? {
            return Ok(true);
        }
        if let Some(cid) = channel_id.as_deref() {
            return Ok(parental::is_channel_unlocked(cid));
        }
        if let Some(sc) = scope.as_deref() {
            return Ok(parental::is_scope_unlocked(sc));
        }
        Ok(false)
    })
    .await
}

#[tauri::command]
pub async fn lock_parental_session() -> AppResult<()> {
    parental::reset_session_unlocks();
    Ok(())
}

#[tauri::command]
pub async fn is_vod_locked(
    state: State<'_, AppState>,
    source_id: String,
    kind: String,
    item_id: String,
) -> AppResult<bool> {
    let db = Arc::clone(&state.db);
    let item_key = format!("{kind}:{source_id}:{item_id}");
    run_blocking(move || db.is_vod_locked(&item_key)).await
}

#[tauri::command]
pub async fn set_vod_locked(
    state: State<'_, AppState>,
    source_id: String,
    kind: String,
    item_id: String,
    locked: bool,
) -> AppResult<bool> {
    let db = Arc::clone(&state.db);
    let item_key = format!("{kind}:{source_id}:{item_id}");
    run_blocking(move || {
        if parental::is_pin_set()? {
            parental::require_scope_access("lock_toggle")
                .or_else(|_| parental::require_scope_access("settings"))?;
        }
        db.set_vod_locked(&item_key, locked)?;
        Ok(locked)
    })
    .await
}

#[tauri::command]
pub async fn export_backup_v2_json(state: State<'_, AppState>) -> AppResult<String> {
    require_settings_access_async(&state).await?;
    let db_list = Arc::clone(&state.db);
    let sources = run_blocking(move || db_list.list_sources()).await?;
    let mut creds = Vec::with_capacity(sources.len());
    for s in sources {
        if let Ok(c) = state.get_credentials_async(&s.id).await {
            creds.push(c);
        }
    }
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        let b = backup::export_backup_v2_checked(&db, &creds, Utc::now().timestamp_millis())?;
        Ok(serde_json::to_string_pretty(&b)?)
    })
    .await
}

#[tauri::command]
pub async fn import_backup_v2_json(
    state: State<'_, AppState>,
    json_text: String,
) -> AppResult<usize> {
    require_settings_access_async(&state).await?;
    let db = Arc::clone(&state.db);
    let report = run_blocking(move || {
        backup::import_backup_v2(&db, &json_text, Utc::now().timestamp_millis())
    })
    .await?;
    if let Some(pb) = report.restored_playback {
        *state.playback_settings.write() = pb.clone();
        let player = Arc::clone(&state.player);
        run_blocking_infallible(move || player.apply_live_settings(&pb)).await?;
    }
    Ok(report.restored_items)
}

#[tauri::command]
pub async fn list_hidden_channels(state: State<'_, AppState>) -> AppResult<Vec<ChannelItem>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.list_hidden_channels()).await
}

#[tauri::command]
pub async fn unhide_all_channels_and_groups(state: State<'_, AppState>) -> AppResult<usize> {
    require_settings_access_async(&state).await?;
    let db = Arc::clone(&state.db);
    run_blocking(move || {
        let n = db.unhide_all_channels_and_groups()?;
        let _ = db.set_setting("active_group_preset", &"all");
        Ok(n)
    })
    .await
}

#[tauri::command]
pub async fn get_catalog_stats(state: State<'_, AppState>) -> AppResult<CatalogStats> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.get_catalog_stats()).await
}

/// Only a file name from the caller is kept: no folders, no drive, no `..`.
fn export_file_name(suggested: &str, fallback: &str) -> String {
    std::path::Path::new(suggested.trim().replace('\\', "/").as_str())
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| fallback.to_string())
}

/// Saves an export to a file the user picks in the native save dialog (P1-30). The UI never
/// supplies a path: the only path written is the one the dialog returns. Returns false when the
/// user cancels.
#[tauri::command]
pub async fn export_file(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    kind: String,
    suggested_name: String,
    contents: String,
) -> AppResult<bool> {
    use tauri_plugin_dialog::DialogExt;
    let (filter, exts, fallback): (&str, &[&str], &str) = match kind.as_str() {
        "diagnostics" => ("Text", &["txt", "log"], "echostream-diagnostics.txt"),
        "backup" => {
            require_settings_access_async(&state).await?;
            ("JSON", &["json"], "echostream-backup-v2.json")
        }
        _ => return Err(AppError::Invalid(format!("Unknown export kind '{kind}'"))),
    };
    let name = export_file_name(&suggested_name, fallback);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut dialog = app.dialog().file().set_file_name(name).add_filter(filter, exts);
    if let Some(w) = app.get_webview_window("main") {
        dialog = dialog.set_parent(&w);
    }
    dialog.save_file(move |picked| {
        let _ = tx.send(picked);
    });
    let Some(picked) = rx.await.map_err(|_| AppError::Invalid("Save dialog closed unexpectedly".into()))? else {
        return Ok(false);
    };
    let path = picked
        .into_path()
        .map_err(|e| AppError::Invalid(format!("Unusable save location: {e}")))?;
    run_blocking(move || {
        std::fs::write(&path, contents.as_bytes())?;
        Ok(true)
    })
    .await
}

/// Several guide URLs are kept one per line (P4-12).
fn validate_epg_url(epg_url: &str) -> AppResult<String> {
    let urls = m3u::split_guide_urls(epg_url);
    for url in &urls {
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            return Err(AppError::Invalid(
                "EPG URL must start with http:// or https://".into(),
            ));
        }
    }
    if urls.len() > MAX_GUIDE_URLS {
        return Err(AppError::Invalid(format!("At most {MAX_GUIDE_URLS} guide URLs per source")));
    }
    Ok(urls.join("\n"))
}

fn update_source_epg_url_blocking(
    db: &Database,
    creds_cache: &CredentialsCache,
    source_id: &str,
    epg_url: String,
) -> AppResult<SourceSummary> {
    let creds = match cached_credentials(creds_cache, source_id) {
        Some(cached) => cached,
        None => vault::load_source_credentials(source_id)?.ok_or_else(missing_credentials_error)?,
    };
    let (new_creds, has_epg) = match creds {
        SourceCredentials::M3u(mut mc) => {
            mc.epg_url = epg_url;
            let has = !mc.epg_url.is_empty();
            (SourceCredentials::M3u(mc), has)
        }
        SourceCredentials::Xtream(mut xc) => {
            xc.epg_url = epg_url;
            (SourceCredentials::Xtream(xc), true)
        }
    };
    vault::store_source_credentials(source_id, &new_creds)?;
    creds_cache
        .write()
        .insert(source_id.to_string(), ZeroizingSourceCredentials::new(new_creds));
    db.update_source_epg_flag(source_id, has_epg)?;
    db.get_source_by_id(source_id)?
        .ok_or_else(|| AppError::Invalid("Source not found".into()))
}

/// The channels matched by hand to a guide channel (P4-12).
#[tauri::command]
pub async fn list_epg_mappings(state: State<'_, AppState>) -> AppResult<Vec<EpgMapping>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.list_epg_mappings()).await
}

/// Matches a channel to a channel of a source's guide (P4-12). Its programmes show after that
/// guide's next import (`refresh_source_guide`); the match is kept by the channel's reference,
/// so it survives refreshes.
#[tauri::command]
pub async fn set_epg_mapping(
    state: State<'_, AppState>,
    channel_ref: String,
    epg_source_id: String,
    epg_channel_id: String,
) -> AppResult<()> {
    if channel_ref.trim().is_empty() || epg_channel_id.trim().is_empty() {
        return Err(AppError::Invalid("A channel and a guide channel are needed".into()));
    }
    let db = Arc::clone(&state.db);
    let now_ms = Utc::now().timestamp_millis();
    run_blocking(move || db.set_epg_mapping(&channel_ref, &epg_source_id, &epg_channel_id, now_ms)).await
}

#[tauri::command]
pub async fn delete_epg_mapping(state: State<'_, AppState>, channel_ref: String) -> AppResult<bool> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.delete_epg_mapping(&channel_ref)).await
}

/// Channels the sources' guides list, for the match dialog (P4-12).
#[tauri::command]
pub async fn search_epg_channels(
    state: State<'_, AppState>,
    query: String,
    limit: Option<usize>,
) -> AppResult<Vec<EpgChannelHit>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.search_epg_channels(&query, limit.unwrap_or(50))).await
}

/// Imports a source's guide again, alone (P4-12: after a channel is matched, so its programmes
/// show without a full refresh). A playlist whose guide URLs come from its own header is
/// refreshed whole, since the header is where they are.
#[tauri::command]
pub async fn refresh_source_guide(state: State<'_, AppState>, source_id: String) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    let sid = source_id.clone();
    let src = run_blocking(move || db.get_source_by_id(&sid))
        .await?
        .ok_or_else(|| AppError::Invalid("Source not found".into()))?;
    let urls = match state.get_credentials_async(&source_id).await? {
        SourceCredentials::Xtream(xc) => guide_urls(&xc.epg_url, vec![xtream::build_xmltv_url(&xc)]),
        SourceCredentials::M3u(mc) => guide_urls(&mc.epg_url, Vec::new()),
    };
    if urls.is_empty() {
        refresh_source_catalog_inner(&state, &source_id).await?;
        return Ok(());
    }
    run_epg_sync_for_source(
        Arc::clone(&state.jobs),
        state.http.clone(),
        Arc::clone(&state.db),
        Arc::clone(&state.player),
        source_id,
        src.name,
        urls,
        src.user_agent,
        src.referrer,
        Utc::now().timestamp_millis(),
    )
    .await;
    Ok(())
}

#[tauri::command]
pub async fn update_source_epg_url(
    state: State<'_, AppState>,
    source_id: String,
    epg_url: String,
) -> AppResult<SourceSummary> {
    require_settings_access_async(&state).await?;
    let clean_url = validate_epg_url(&epg_url)?;
    let _ = state.get_credentials_async(&source_id).await?;
    let db = Arc::clone(&state.db);
    let creds_cache = Arc::clone(&state.creds_cache);
    run_blocking(move || update_source_epg_url_blocking(&db, &creds_cache, &source_id, clean_url))
        .await
}

#[tauri::command]
pub async fn unified_search(
    state: State<'_, AppState>,
    query: String,
    vod_languages: Option<Vec<String>>,
    limit_per_kind: Option<usize>,
    request_id: Option<u64>,
) -> AppResult<UnifiedSearchResults> {
    let db = Arc::clone(&state.db);
    let langs = vod_languages.unwrap_or_default();
    let limit = limit_per_kind.unwrap_or(40);
    let now_ms = Utc::now().timestamp_millis();
    // A search from the search view (it sends `request_id`) stops the one before it as soon as
    // it arrives (P3-04); the stopped one returns `Cancelled`, which the view drops.
    let ticket = request_id.map(|_| db.search_control.begin());
    run_blocking(move || {
        let _perf = tracing::info_span!("perf.search", q_chars = query.chars().count() as u64);
        match ticket {
            Some(t) => db.unified_search_ticketed(t, &query, &langs, now_ms, limit),
            None => db.unified_search(&query, &langs, now_ms, limit),
        }
    })
    .await
}

#[tauri::command]
pub async fn reorder_channels(
    state: State<'_, AppState>,
    scope: String,
    ordered_refs: Vec<String>,
) -> AppResult<()> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.bulk_update_channel_orders(&scope, &ordered_refs)).await
}

#[tauri::command]
pub async fn list_vod_languages_cmd(
    state: State<'_, AppState>,
    source_id: String,
    is_series: bool,
) -> AppResult<Vec<VodLanguageCount>> {
    let db = Arc::clone(&state.db);
    run_blocking(move || db.list_vod_languages(&source_id, is_series)).await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn fetch_vod_titles_filtered_cmd(
    state: State<'_, AppState>,
    source_id: String,
    category_id: String,
    is_series: bool,
    languages: Option<Vec<String>>,
    sort_by: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    query: Option<String>,
) -> AppResult<VodTitlePage> {
    let langs = languages.unwrap_or_default();
    // A browse search (P3-07): the whole list, not only the pages already shown.
    let query = query.unwrap_or_default();
    let sort = sort_by.unwrap_or_else(|| "default".to_string());
    let lim = limit.unwrap_or(100);
    let off = offset.unwrap_or(0);

    let creds = state.get_credentials_async(&source_id).await?;
    match creds {
        SourceCredentials::Xtream(xc) => {
            let stale = serve_xtream_vod(&state, &source_id, &xc, is_series).await?;

            let db = Arc::clone(&state.db);
            run_blocking(move || {
                let _perf = tracing::info_span!("perf.vod_page", kind = "xtream", offset = off as u64);
                db.list_xtream_vod_titles_filtered(
                    &source_id,
                    &category_id,
                    is_series,
                    &langs,
                    &sort,
                    lim,
                    off,
                    &query,
                )
            })
            .await
            .map(|page| VodTitlePage { stale, ..page })
        }
        SourceCredentials::M3u(_) => {
            let db = Arc::clone(&state.db);
            run_blocking(move || {
                let _perf = tracing::info_span!("perf.vod_page", kind = "m3u", offset = off as u64);
                db.list_m3u_vod_titles_filtered(
                    &source_id,
                    &category_id,
                    is_series,
                    &langs,
                    &sort,
                    lim,
                    off,
                    &query,
                )
            })
            .await
        }
    }
}

#[tauri::command]
pub async fn list_watch_progress(
    state: State<'_, AppState>,
    unfinished_only: bool,
    limit: Option<usize>,
) -> AppResult<Vec<VodResumeEntry>> {
    let db = Arc::clone(&state.db);
    let book = Arc::clone(&state.zap_book);
    let lim = limit.unwrap_or(200);
    run_blocking(move || {
        book.read_progress(|ops| {
            // A pending delete can pull a row out of the stored page: read one extra per key.
            let extra = progress_op_keys(ops).len();
            let stored = db.list_watch_progress(unfinished_only, lim + extra)?;
            let mut out = overlay_progress(&db, stored, ops, |e| {
                !unfinished_only || (!e.finished && e.position_sec >= 30.0)
            })?;
            out.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
            out.truncate(lim);
            Ok(out)
        })
    })
    .await
}

/// The distinct item keys of `ops`, in first-seen order.
fn progress_op_keys(ops: &[WatchProgressOp]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for op in ops {
        if !keys.iter().any(|k| k == op.item_key()) {
            keys.push(op.item_key().to_string());
        }
    }
    keys
}

/// `stored` with the unwritten changes in `ops` applied: each changed row is replaced by its
/// merged state, or dropped, and kept only if `keep` accepts it. The caller re-sorts.
fn overlay_progress(
    db: &Database,
    mut stored: Vec<VodResumeEntry>,
    ops: &[WatchProgressOp],
    keep: impl Fn(&VodResumeEntry) -> bool,
) -> AppResult<Vec<VodResumeEntry>> {
    for key in progress_op_keys(ops) {
        let base = match stored.iter().position(|e| e.item_key == key) {
            Some(i) => Some(stored.remove(i)),
            None => db.get_vod_resume(&key)?,
        };
        if let Some(e) = apply_watch_progress_ops(base, &key, ops).filter(|e| keep(e)) {
            stored.push(e);
        }
    }
    Ok(stored)
}

#[tauri::command]
pub async fn list_series_progress(
    state: State<'_, AppState>,
    source_id: String,
    series_id: String,
) -> AppResult<Vec<VodResumeEntry>> {
    let db = Arc::clone(&state.db);
    let book = Arc::clone(&state.zap_book);
    run_blocking(move || {
        book.read_progress(|ops| {
            let stored = db.list_series_progress(&source_id, &series_id)?;
            let mut out = overlay_progress(&db, stored, ops, |e| e.source_id == source_id && e.series_id == series_id)?;
            out.sort_by(|a, b| {
                (a.season, a.episode).cmp(&(b.season, b.episode)).then(b.updated_at_ms.cmp(&a.updated_at_ms))
            });
            Ok(out)
        })
    })
    .await
}

#[tauri::command]
pub async fn delete_watch_progress(
    state: State<'_, AppState>,
    item_key: String,
) -> AppResult<()> {
    state.zap_book.note_progress(WatchProgressOp::Delete(item_key));
    Ok(())
}

#[tauri::command]
pub async fn list_audio_devices(
    state: State<'_, AppState>,
) -> AppResult<Vec<crate::models::AudioDeviceInfo>> {
    let player = Arc::clone(&state.player);
    run_blocking_infallible(move || player.list_audio_devices()).await
}

#[tauri::command]
pub async fn get_playback_log_path(state: State<'_, AppState>) -> AppResult<String> {
    Ok(state.player.log_file_path())
}

#[cfg(test)]
mod export_tests {
    use super::export_file_name;

    #[test]
    fn export_names_keep_only_the_file_name() {
        let fb = "fallback.txt";
        assert_eq!(export_file_name("echostream-diagnostics.txt", fb), "echostream-diagnostics.txt");
        assert_eq!(export_file_name(r"C:\Windows\System32\evil.dll", fb), "evil.dll");
        assert_eq!(export_file_name("../../AppData/Roaming/x.json", fb), "x.json");
        assert_eq!(export_file_name(r"\\server\share\y.json", fb), "y.json");
        for bad in ["", "   ", "..", ".", "C:\\", "/"] {
            assert_eq!(export_file_name(bad, fb), fb, "{bad:?}");
        }
    }
}

#[cfg(test)]
mod source_add_tests {
    use super::*;

    #[test]
    fn a_new_source_stays_only_when_its_first_load_was_cancelled() {
        assert!(!should_drop_new_source(&AppError::Cancelled));
        assert!(should_drop_new_source(&AppError::Invalid("The playlist has no channels or videos (is the address a playlist?)".into())));
        assert!(should_drop_new_source(&AppError::Http("dead.test:8080 is not answering; trying it again in 30 s".into())));
    }
}

#[cfg(test)]
mod settings_bundle_tests {
    use super::*;

    #[test]
    fn a_category_checkbox_leaves_a_readable_preset() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(active_group_preset(&db).unwrap(), None, "never set");
        db.set_setting("active_group_preset", &"us").unwrap();
        assert_eq!(active_group_preset(&db).unwrap().as_deref(), Some("us"));
        // what set_group_hidden stores: a JSON null, which read as String failed the bundle
        db.set_setting("active_group_preset", &Option::<String>::None).unwrap();
        assert!(db.get_setting::<String>("active_group_preset").is_err(), "the old read");
        assert_eq!(active_group_preset(&db).unwrap(), None);
    }
}

#[cfg(test)]
mod credentials_cache_tests {
    use super::*;
    use crate::models::M3uCredentials;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    fn m3u(url: &str) -> SourceCredentials {
        SourceCredentials::M3u(M3uCredentials {
            playlist_url: url.into(),
            epg_url: String::new(),
        })
    }

    fn playlist_url(creds: &SourceCredentials) -> String {
        match creds {
            SourceCredentials::M3u(m) => m.playlist_url.clone(),
            SourceCredentials::Xtream(_) => panic!("expected M3U credentials"),
        }
    }

    /// Runs `f` on its own thread and fails the test if it has not returned within 1 s,
    /// so a lock deadlock shows up as a failure instead of a hung test run.
    fn within_one_second<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(1))
            .expect("credentials cache call did not return within 1 s (lock deadlock?)")
    }

    #[test]
    fn cold_cache_loads_once_then_serves_from_cache() {
        let cache: Arc<CredentialsCache> = Arc::new(RwLock::new(HashMap::new()));
        let loads = Arc::new(AtomicUsize::new(0));
        let (worker_cache, worker_loads) = (Arc::clone(&cache), Arc::clone(&loads));

        let (first, second) = within_one_second(move || {
            let load = |url: &'static str| {
                let counter = Arc::clone(&worker_loads);
                move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(m3u(url)))
                }
            };
            let first = cached_or_load(&worker_cache, "src_a", load("http://127.0.0.1/a.m3u"));
            let second = cached_or_load(&worker_cache, "src_a", load("http://127.0.0.1/other.m3u"));
            (first, second)
        });

        assert_eq!(playlist_url(&first.unwrap()), "http://127.0.0.1/a.m3u");
        assert_eq!(playlist_url(&second.unwrap()), "http://127.0.0.1/a.m3u");
        assert_eq!(loads.load(Ordering::SeqCst), 1, "the loader must not run on a cache hit");
        assert!(cache.read().contains_key("src_a"));
    }

    #[test]
    fn missing_or_failed_load_is_an_error_and_is_not_cached() {
        let cache: Arc<CredentialsCache> = Arc::new(RwLock::new(HashMap::new()));
        let worker_cache = Arc::clone(&cache);

        let (missing, failed) = within_one_second(move || {
            let missing = cached_or_load(&worker_cache, "src_a", || Ok(None));
            let failed = cached_or_load(&worker_cache, "src_a", || {
                Err(AppError::Invalid("vault unavailable".into()))
            });
            (missing, failed)
        });

        assert!(matches!(missing, Err(AppError::Security(_))));
        assert!(matches!(failed, Err(AppError::Invalid(_))));
        assert!(cache.read().is_empty());
    }

    #[test]
    fn cached_credentials_returns_without_holding_the_lock() {
        let cache: Arc<CredentialsCache> = Arc::new(RwLock::new(HashMap::new()));
        store_cached_credentials(&cache, "src_a", &m3u("http://127.0.0.1/a.m3u"));
        let worker_cache = Arc::clone(&cache);

        // The write inside the `if let` body must not wait on a guard from the condition.
        let replaced = within_one_second(move || {
            if let Some(old) = cached_credentials(&worker_cache, "src_a") {
                store_cached_credentials(&worker_cache, "src_a", &m3u("http://127.0.0.1/b.m3u"));
                Some(old)
            } else {
                None
            }
        });

        assert_eq!(playlist_url(&replaced.unwrap()), "http://127.0.0.1/a.m3u");
        assert_eq!(playlist_url(&cached_credentials(&cache, "src_a").unwrap()), "http://127.0.0.1/b.m3u");
    }
}

#[cfg(test)]
mod catchup_variant_tests {
    use super::*;
    use catchup::XtreamCatchupVariant as V;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// A panel on 127.0.0.1 whose answer depends on `mode`; it records each request's path and
    /// whether it was the 4 KiB ranged probe.
    fn panel(mode: Arc<parking_lot::Mutex<&'static str>>, away_port: u16) -> (u16, Arc<parking_lot::Mutex<Vec<(String, bool)>>>) {
        let srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = srv.local_addr().unwrap().port();
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for s in srv.incoming() {
                let Ok(mut s) = s else { continue };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split(' ').nth(1).unwrap_or("").to_string();
                log.lock().push((path.clone(), req.to_ascii_lowercase().contains("range: bytes=0-4095")));
                let resp = match *mode.lock() {
                    "m3u8" if path.contains(".m3u8") => "HTTP/1.1 206 Partial Content\r\nContent-Length: 0\r\n\r\n".to_string(),
                    "legacy" if path.starts_with("/streaming/timeshift.php") && !path.contains("extension=") => {
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_string()
                    }
                    "away" => format!("HTTP/1.1 302 Found\r\nLocation: http://localhost:{away_port}{path}\r\nContent-Length: 0\r\n\r\n"),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
                };
                let _ = s.write_all(resp.as_bytes());
            }
        });
        (port, seen)
    }

    #[test]
    fn probes_in_order_remembers_only_what_answered_and_never_follows_credentials_away() {
        // Any connection here would be a probe carrying the credentials to another host.
        let away = TcpListener::bind("127.0.0.1:0").unwrap();
        away.set_nonblocking(true).unwrap();
        let mode = Arc::new(parking_lot::Mutex::new("m3u8"));
        let (port, seen) = panel(Arc::clone(&mode), away.local_addr().unwrap().port());
        let server = format!("http://127.0.0.1:{port}");
        let build = |v| catchup::build_xtream_catchup_url_variant(&server, "alice", "s3cr3t", "7", 1_800_000_000, 1_800_003_600, 0, v);
        let db = Database::open_in_memory().unwrap();
        let remembered = |src: &str| db.get_setting::<RememberedCatchupVariant>(&catchup::catchup_variant_setting_key(src)).unwrap().map(|r| r.variant);
        let resolve = |src: &str, hold: &str| resolve_xtream_catchup_variant(&db, src, &server, hold, &build, "", "", false);

        // Only the m3u8 archive answers: REST TS is tried first, then REST m3u8 is used and kept.
        assert_eq!(resolve("p402a", "p402a:7:1"), (V::RestM3u8, "probed"));
        let paths: Vec<_> = seen.lock().drain(..).collect();
        assert_eq!(paths.len(), 2, "{paths:?}");
        assert!(paths[0].0.ends_with("/7.ts") && paths[1].0.ends_with("/7.m3u8") && paths.iter().all(|p| p.1), "{paths:?}");
        assert_eq!(remembered("p402a").as_deref(), Some("rest:m3u8"));
        // The second time: no probe at all, even for another programme.
        assert_eq!(resolve("p402a", "p402a:7:2"), (V::RestM3u8, "remembered"));
        assert!(seen.lock().is_empty());

        // A legacy-only panel: all four other forms are tried first.
        *mode.lock() = "legacy";
        assert_eq!(resolve("p402b", "p402b:7:1"), (V::Legacy, "probed"));
        assert_eq!(seen.lock().drain(..).count(), 5);

        // Nothing answers: the old REST TS form, nothing remembered, and this programme is held.
        *mode.lock() = "none";
        assert_eq!(resolve("p402c", "p402c:7:1"), (V::RestTs, "no answer"));
        assert_eq!(seen.lock().drain(..).count(), 5);
        assert_eq!(remembered("p402c"), None);
        assert_eq!(resolve("p402c", "p402c:7:1"), (V::RestTs, "no answer earlier"));
        assert!(seen.lock().is_empty());
        // Another programme of the same channel is probed again.
        assert_eq!(resolve("p402c", "p402c:7:2"), (V::RestTs, "no answer"));
        seen.lock().clear();

        // A redirect to another host is used for this play only, and never followed.
        *mode.lock() = "away";
        assert_eq!(resolve("p402d", "p402d:7:1"), (V::RestTs, "redirected, not remembered"));
        assert_eq!(seen.lock().drain(..).count(), 1);
        assert_eq!(remembered("p402d"), None);
        assert!(away.accept().is_err(), "a probe followed the redirect to another host");

        // A remembered form is not trusted for another server.
        db.set_setting(
            &catchup::catchup_variant_setting_key("p402e"),
            &RememberedCatchupVariant { origin: "http://elsewhere.example:80".into(), variant: "legacy".into() },
        )
        .unwrap();
        *mode.lock() = "m3u8";
        assert_eq!(resolve("p402e", "p402e:7:1"), (V::RestM3u8, "probed"));
        assert_eq!(remembered("p402e").as_deref(), Some("rest:m3u8"));
    }
}

#[cfg(test)]
mod recording_rule_tests {
    use super::*;

    /// P4-06: new padding moves the window around the programme's own times, which the stored
    /// window and its old padding give.
    #[test]
    fn padding_changes_move_the_window_around_the_programme() {
        let (prog_start, prog_stop) = (1_700_000_000_000i64, 1_700_003_600_000i64);
        let item = RecordingItem {
            id: "rec1".into(),
            channel_id: "s1:1".into(),
            source_id: "s1".into(),
            channel_name: "CNN".into(),
            title: "Morning Brief".into(),
            start_utc_ms: prog_start - 60_000,
            stop_utc_ms: prog_stop + 120_000,
            state: "scheduled".into(),
            file_path: String::new(),
            bytes_written: 0,
            note: String::new(),
            position_ms: 0,
            stream_url: String::new(),
            has_stream: true,
            user_agent: String::new(),
            referrer: String::new(),
            pre_pad_sec: 60,
            post_pad_sec: 120,
            repeat_rule: "once".into(),
        };
        assert_eq!(repadded_window(&item, 300, 0), (prog_start - 300_000, prog_stop));
        assert_eq!(repadded_window(&item, 60, 120), (item.start_utc_ms, item.stop_utc_ms));
        assert!(check_recording_rules(0, 3_600, "weekly").is_ok());
        assert!(check_recording_rules(-1, 0, "once").is_err());
        assert!(check_recording_rules(0, 3_601, "once").is_err());
        assert!(check_recording_rules(60, 60, "hourly").is_err());
    }
}
