use std::sync::Arc;

use chrono::Utc;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use tauri::State;
use url::Url;
use uuid::Uuid;

use crate::db::sqlite::{make_source_key, ChannelInsert, Database, GroupInsert};
use crate::error::{AppError, AppResult};
use crate::models::{
    ChannelEditInput, ChannelGroup, ChannelItem, ConnectionTestResult, DisplaySettings, EpgProgram,
    M3uCredentials, NameCleanupConfig, PlaybackSettings, ReminderItem, SourceCredentials,
    SourceSummary, SourceType, VodCategory, VodMovieDetail, VodResumeEntry, VodSeriesDetail,
    VodTitle, VodWatchlistEntry, XtreamCredentials,
};
use crate::parsers::{backup, catchup, cleanup, m3u, xmltv, xtream};
use crate::player::manager::{PlayTarget, PlayerManager, PlayerTelemetry};
use crate::player::win32_host::VideoRect;
use crate::relay::{
    pairing::{self, PairingPollResponse, PairingSessionInfo},
    remote_edit::{self, EditSessionInfo, ParsedEditBatch},
};
use crate::security::{
    parental::{self, ParentalStatus, PinVerifyResult},
    vault,
};

pub struct AppState {
    pub db: Arc<Database>,
    pub http: Client,
    pub player: Arc<PlayerManager>,
    pub installer_setup_mode: bool,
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

#[tauri::command]
pub fn is_installer_setup_mode(state: State<'_, AppState>) -> bool {
    state.installer_setup_mode
}

#[tauri::command]
pub fn finish_installer_setup(app: tauri::AppHandle) {
    app.exit(0);
}

#[tauri::command]
pub fn list_sources(state: State<'_, AppState>) -> AppResult<Vec<SourceSummary>> {
    state.db.list_sources()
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
    let mut creds = XtreamCredentials {
        server: server.trim().trim_end_matches('/').to_string(),
        username: username.trim().to_string(),
        password,
    };
    if let Some(parsed) = xtream::parse_xtream_from_url(&creds.server) {
        creds = parsed;
    }

    let test_res = xtream::test_xtream_connection(&state.http, &creds).await;
    if let Some(resolved) = test_res.resolved_server {
        creds.server = resolved;
    }

    let existing = state.db.list_sources()?;
    let is_primary = make_primary || existing.is_empty();
    let slot = state.db.next_source_slot()?;
    let id = format!("src_{}", Uuid::new_v4().simple());
    let display_host = host_from_url(&creds.server);
    let source_name = if name.trim().is_empty() {
        display_host.clone()
    } else {
        name.trim().to_string()
    };

    vault::store_xtream_credentials(&id, &creds)?;

    let summary = SourceSummary {
        id: id.clone(),
        name: source_name,
        source_type: SourceType::Xtream,
        display_host,
        slot,
        is_active: true,
        is_primary,
        epg_offset_minutes: 0,
        user_agent: String::new(),
        referrer: String::new(),
        last_sync_ms: 0,
        expiry_epoch: test_res.expiry_epoch,
        max_connections: test_res.max_connections,
        server_offset_sec: test_res.server_offset_sec,
        has_epg_url: true,
        channel_count: 0,
    };
    state.db.upsert_source(&summary)?;

    // Auto-sync catalog immediately if not in headless setup mode
    if !state.installer_setup_mode {
        let _ = refresh_source_catalog_inner(&state, &id).await;
    }

    Ok(state.db.get_source(&id)?.unwrap_or(summary))
}

#[tauri::command]
pub async fn add_m3u_source(
    state: State<'_, AppState>,
    name: String,
    playlist_url: String,
    epg_url: String,
    make_primary: bool,
) -> AppResult<SourceSummary> {
    let url = playlist_url.trim().to_string();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(AppError::Invalid("Playlist URL must start with http:// or https://".into()));
    }
    let epg = epg_url.trim().to_string();

    let existing = state.db.list_sources()?;
    let is_primary = make_primary || existing.is_empty();
    let slot = state.db.next_source_slot()?;
    let id = format!("src_{}", Uuid::new_v4().simple());
    let display_host = host_from_url(&url);
    let source_name = if name.trim().is_empty() {
        display_host.clone()
    } else {
        name.trim().to_string()
    };

    vault::store_m3u_credentials(
        &id,
        &M3uCredentials {
            playlist_url: url,
            epg_url: epg.clone(),
        },
    )?;

    let summary = SourceSummary {
        id: id.clone(),
        name: source_name,
        source_type: SourceType::M3u,
        display_host,
        slot,
        is_active: true,
        is_primary,
        epg_offset_minutes: 0,
        user_agent: String::new(),
        referrer: String::new(),
        last_sync_ms: 0,
        expiry_epoch: None,
        max_connections: None,
        server_offset_sec: 0,
        has_epg_url: !epg.is_empty(),
        channel_count: 0,
    };
    state.db.upsert_source(&summary)?;

    if !state.installer_setup_mode {
        let _ = refresh_source_catalog_inner(&state, &id).await;
    }

    Ok(state.db.get_source(&id)?.unwrap_or(summary))
}

#[tauri::command]
pub fn update_source(
    state: State<'_, AppState>,
    source_id: String,
    name: String,
    epg_offset_minutes: i32,
    user_agent: String,
    referrer: String,
) -> AppResult<SourceSummary> {
    let mut src = state
        .db
        .get_source(&source_id)?
        .ok_or_else(|| AppError::Invalid("Source not found".into()))?;
    if !name.trim().is_empty() {
        src.name = name.trim().to_string();
    }
    src.epg_offset_minutes = epg_offset_minutes.clamp(-720, 720);
    src.user_agent = user_agent.trim().to_string();
    src.referrer = referrer.trim().to_string();
    state.db.upsert_source(&src)?;
    Ok(src)
}

#[tauri::command]
pub fn toggle_source_active(
    state: State<'_, AppState>,
    source_id: String,
    active: bool,
) -> AppResult<()> {
    state.db.set_source_active(&source_id, active)
}

#[tauri::command]
pub fn set_source_primary(state: State<'_, AppState>, source_id: String) -> AppResult<()> {
    state.db.set_source_primary(&source_id)
}

#[tauri::command]
pub fn delete_source(state: State<'_, AppState>, source_id: String) -> AppResult<()> {
    state.db.delete_source(&source_id)?;
    vault::delete_source_credentials(&source_id)?;
    Ok(())
}

#[tauri::command]
pub async fn refresh_source_catalog(
    state: State<'_, AppState>,
    source_id: String,
) -> AppResult<SourceSummary> {
    refresh_source_catalog_inner(&state, &source_id).await
}

async fn refresh_source_catalog_inner(
    state: &AppState,
    source_id: &str,
) -> AppResult<SourceSummary> {
    let mut src = state
        .db
        .get_source(source_id)?
        .ok_or_else(|| AppError::Invalid("Source not found".into()))?;
    let creds = vault::load_source_credentials(source_id)?
        .ok_or_else(|| AppError::Security("Missing credentials in Windows Credential Manager".into()))?;

    let now_ms = Utc::now().timestamp_millis();

    let xmltv_url = match creds {
        SourceCredentials::Xtream(xc) => {
            let (groups, channels) =
                xtream::fetch_live_catalog(&state.http, source_id, &xc, &src.user_agent, &src.referrer)
                    .await?;
            state.db.replace_catalog(source_id, &groups, &channels, now_ms)?;
            src.has_epg_url = true;
            xtream::build_xmltv_url(&xc)
        }
        SourceCredentials::M3u(mc) => {
            let mut req = state.http.get(&mc.playlist_url);
            if !src.user_agent.is_empty() {
                req = req.header("User-Agent", &src.user_agent);
            }
            if !src.referrer.is_empty() {
                req = req.header("Referer", &src.referrer);
            }
            let body = req.send().await?.text().await?;
            let parsed = m3u::parse_m3u(&body);
            let group_names = m3u::build_group_order(&parsed.channels);
            let groups: Vec<GroupInsert> = group_names
                .iter()
                .enumerate()
                .map(|(idx, gname)| GroupInsert {
                    id: m3u::m3u_group_id(source_id, gname),
                    source_id: source_id.to_string(),
                    raw_id: String::new(),
                    name: gname.clone(),
                    order_index: idx as i32,
                })
                .collect();

            let channels: Vec<ChannelInsert> = parsed
                .channels
                .iter()
                .enumerate()
                .map(|(idx, ch)| ChannelInsert {
                    id: format!("{source_id}:{}:{}", ch.stream_id, idx),
                    source_id: source_id.to_string(),
                    group_id: m3u::m3u_group_id(source_id, &ch.group),
                    group_title: ch.group.clone(),
                    provider_name: ch.name.clone(),
                    stream_id: ch.stream_id.clone(),
                    raw_m3u_url: Some(ch.url.clone()),
                    logo_url: ch.logo.clone(),
                    tvg_id: ch.tvg_id.clone(),
                    tvg_name: ch.tvg_name.clone(),
                    channel_number: ch.channel_number,
                    user_agent: if ch.user_agent.is_empty() {
                        src.user_agent.clone()
                    } else {
                        ch.user_agent.clone()
                    },
                    http_referrer: if ch.referrer.is_empty() {
                        src.referrer.clone()
                    } else {
                        ch.referrer.clone()
                    },
                    catchup_type: ch.catchup_type.clone(),
                    catchup_days: ch.catchup_days,
                    catchup_source: ch.catchup_source.clone(),
                    tvg_shift_minutes: ch.tvg_shift_minutes,
                })
                .collect();

            state.db.replace_catalog(source_id, &groups, &channels, now_ms)?;
            let found_epg = if !mc.epg_url.is_empty() {
                mc.epg_url
            } else {
                parsed.guide_url
            };
            src.has_epg_url = !found_epg.is_empty();
            state.db.upsert_source(&src)?;
            found_epg
        }
    };

    if !xmltv_url.is_empty() {
        let allowed = state.db.loaded_tvg_ids_for_source(source_id)?;
        if let Ok(resp) = state.http.get(&xmltv_url).send().await {
            if resp.status().is_success() {
                if let Ok(bytes) = resp.bytes().await {
                    let win_start = now_ms - 7 * 86_400_000;
                    let win_end = now_ms + 48 * 3_600_000;
                    if let Ok(progs) =
                        xmltv::parse_xmltv_bytes(source_id, &bytes, &allowed, win_start, win_end)
                    {
                        let _ = state.db.replace_epg_for_source(source_id, &progs);
                    }
                }
            }
        }
    }

    Ok(state.db.get_source(source_id)?.unwrap_or(src))
}

#[tauri::command]
pub fn list_groups(state: State<'_, AppState>, source_id: Option<String>) -> AppResult<Vec<ChannelGroup>> {
    state.db.list_groups(source_id.as_deref())
}

#[tauri::command]
pub fn set_group_hidden(state: State<'_, AppState>, group_id: String, hidden: bool) -> AppResult<()> {
    state.db.set_group_hidden(&group_id, hidden)
}

#[tauri::command]
pub fn apply_group_preset(
    state: State<'_, AppState>,
    preset: String,
    source_id: Option<String>,
) -> AppResult<()> {
    let groups = state.db.list_groups(source_id.as_deref())?;
    let updates: Vec<(String, bool)> = groups
        .into_iter()
        .map(|g| {
            let show = cleanup::group_preset_includes(&preset, &g.name);
            (g.id, !show)
        })
        .collect();
    state.db.bulk_set_groups_hidden(&updates)
}

#[tauri::command]
pub fn list_channels(state: State<'_, AppState>, include_hidden_groups: bool) -> AppResult<Vec<ChannelItem>> {
    state.db.list_channels(include_hidden_groups)
}

#[tauri::command]
pub fn save_channel_edit(state: State<'_, AppState>, edit: ChannelEditInput) -> AppResult<()> {
    state.db.upsert_channel_edit(&edit)
}

#[tauri::command]
pub fn list_recent_channel_ids(state: State<'_, AppState>, limit: usize) -> AppResult<Vec<String>> {
    state.db.list_recent_channel_ids(limit)
}

#[tauri::command]
pub fn query_epg_window(
    state: State<'_, AppState>,
    tvg_ids: Vec<String>,
    from_ms: i64,
    to_ms: i64,
) -> AppResult<Vec<EpgProgram>> {
    state.db.query_epg_window(&tvg_ids, from_ms, to_ms)
}

#[tauri::command]
pub fn search_epg(state: State<'_, AppState>, query: String, limit: usize) -> AppResult<Vec<EpgProgram>> {
    state.db.search_epg(&query, limit)
}

#[tauri::command]
pub fn list_reminders(state: State<'_, AppState>) -> AppResult<Vec<ReminderItem>> {
    state.db.list_reminders()
}

#[tauri::command]
pub fn add_reminder(state: State<'_, AppState>, reminder: ReminderItem) -> AppResult<()> {
    state.db.add_reminder(&reminder)
}

#[tauri::command]
pub fn delete_reminder(state: State<'_, AppState>, id: String) -> AppResult<()> {
    state.db.delete_reminder(&id)
}

fn resolve_channel_stream(
    db: &Database,
    channel: &ChannelItem,
    default_format: &str,
) -> AppResult<(String, Option<String>, bool, String, String)> {
    let src = db
        .get_source(&channel.source_id)?
        .ok_or_else(|| AppError::Invalid("Channel source missing".into()))?;
    let creds = vault::load_source_credentials(&channel.source_id)?
        .ok_or_else(|| AppError::Security("Credentials missing".into()))?;
    let single_conn = src.max_connections == Some(1);

    match creds {
        SourceCredentials::Xtream(xc) => {
            let fmt = if channel.hls_audio_fallback {
                "m3u8"
            } else {
                default_format
            };
            let primary = xtream::build_live_stream_url(&xc, &channel.stream_id, fmt);
            let fallback_hls = Some(xtream::build_live_stream_url(&xc, &channel.stream_id, "m3u8"));
            Ok((primary, fallback_hls, single_conn, src.user_agent, src.referrer))
        }
        SourceCredentials::M3u(_) => {
            let raw = db
                .get_channel_raw_m3u_url(&channel.id)?
                .ok_or_else(|| AppError::Invalid("Stream URL unavailable".into()))?;
            Ok((raw, None, single_conn, src.user_agent, src.referrer))
        }
    }
}

#[tauri::command]
pub fn play_channel(state: State<'_, AppState>, channel_id: String) -> AppResult<()> {
    let channels = state.db.list_channels(true)?;
    let ch = channels
        .into_iter()
        .find(|c| c.id == channel_id)
        .ok_or_else(|| AppError::Invalid("Channel not found".into()))?;
    let settings = state.db.get_playback_settings()?;
    let (url, fallback_hls, single_conn, src_ua, src_ref) =
        resolve_channel_stream(&state.db, &ch, &settings.default_format)?;

    if let Some(prev) = state.db.get_setting::<String>("last_channel_id")? {
        if prev != ch.id {
            let _ = state.db.set_setting("prev_channel_id", &prev);
        }
    }
    let _ = state.db.set_setting("last_channel_id", &ch.id);
    let _ = state
        .db
        .record_recent_channel(&ch.id, Utc::now().timestamp_millis());

    state.player.play_primary(PlayTarget {
        channel_id: Some(ch.id),
        title: ch.display_name,
        url,
        fallback_hls_url: fallback_hls,
        user_agent: src_ua,
        referrer: src_ref,
        is_single_connection_source: single_conn,
        is_live: true,
        start_position_sec: None,
    })
}

#[tauri::command]
pub fn play_catchup(
    state: State<'_, AppState>,
    channel_id: String,
    program_title: String,
    start_utc_ms: i64,
    stop_utc_ms: i64,
) -> AppResult<()> {
    let channels = state.db.list_channels(true)?;
    let ch = channels
        .into_iter()
        .find(|c| c.id == channel_id)
        .ok_or_else(|| AppError::Invalid("Channel not found".into()))?;
    let src = state
        .db
        .get_source(&ch.source_id)?
        .ok_or_else(|| AppError::Invalid("Source missing".into()))?;
    let creds = vault::load_source_credentials(&ch.source_id)?
        .ok_or_else(|| AppError::Security("Credentials missing".into()))?;

    let start_sec = start_utc_ms / 1000;
    let stop_sec = stop_utc_ms / 1000;
    let now_sec = Utc::now().timestamp();

    let url = match creds {
        SourceCredentials::Xtream(xc) => {
            let live = xtream::build_live_stream_url(&xc, &ch.stream_id, "ts");
            catchup::build_xtream_catchup_url(
                &xc.server,
                &xc.username,
                &xc.password,
                &live,
                &ch.stream_id,
                start_sec,
                stop_sec,
                src.server_offset_sec,
            )
        }
        SourceCredentials::M3u(_) => {
            let live = state
                .db
                .get_channel_raw_m3u_url(&ch.id)?
                .unwrap_or_default();
            catchup::build_m3u_catchup_url(
                &ch.catchup_type,
                &live,
                &ch.catchup_source,
                start_sec,
                stop_sec,
                now_sec,
            )
        }
    };

    if url.is_empty() {
        return Err(AppError::Invalid("Catch-up URL could not be built for this channel.".into()));
    }

    state.player.play_primary(PlayTarget {
        channel_id: Some(ch.id),
        title: format!("{} · {}", ch.display_name, program_title),
        url,
        fallback_hls_url: None,
        user_agent: src.user_agent,
        referrer: src.referrer,
        is_single_connection_source: src.max_connections == Some(1),
        is_live: false,
        start_position_sec: None,
    })
}

#[tauri::command]
pub fn play_vod_movie(
    state: State<'_, AppState>,
    source_id: String,
    vod_id: String,
    title: String,
    ext: String,
    resume_sec: Option<f64>,
) -> AppResult<()> {
    let src = state
        .db
        .get_source(&source_id)?
        .ok_or_else(|| AppError::Invalid("Source missing".into()))?;
    let SourceCredentials::Xtream(xc) = vault::load_source_credentials(&source_id)?
        .ok_or_else(|| AppError::Security("Credentials missing".into()))?
    else {
        return Err(AppError::Invalid("VOD requires an Xtream source".into()));
    };
    let url = xtream::build_movie_url(&xc, &vod_id, &ext);
    state.player.play_primary(PlayTarget {
        channel_id: None,
        title,
        url,
        fallback_hls_url: None,
        user_agent: src.user_agent,
        referrer: src.referrer,
        is_single_connection_source: src.max_connections == Some(1),
        is_live: false,
        start_position_sec: resume_sec,
    })
}

#[tauri::command]
pub fn play_vod_episode(
    state: State<'_, AppState>,
    source_id: String,
    episode_id: String,
    title: String,
    ext: String,
    resume_sec: Option<f64>,
) -> AppResult<()> {
    let src = state
        .db
        .get_source(&source_id)?
        .ok_or_else(|| AppError::Invalid("Source missing".into()))?;
    let SourceCredentials::Xtream(xc) = vault::load_source_credentials(&source_id)?
        .ok_or_else(|| AppError::Security("Credentials missing".into()))?
    else {
        return Err(AppError::Invalid("VOD requires an Xtream source".into()));
    };
    let url = xtream::build_episode_url(&xc, &episode_id, &ext);
    state.player.play_primary(PlayTarget {
        channel_id: None,
        title,
        url,
        fallback_hls_url: None,
        user_agent: src.user_agent,
        referrer: src.referrer,
        is_single_connection_source: src.max_connections == Some(1),
        is_live: false,
        start_position_sec: resume_sec,
    })
}

#[tauri::command]
pub fn stop_playback(state: State<'_, AppState>) {
    state.player.stop_primary();
}

#[tauri::command]
pub fn toggle_pause(state: State<'_, AppState>) -> AppResult<bool> {
    state.player.toggle_pause()
}

#[tauri::command]
pub fn toggle_mute(state: State<'_, AppState>) -> AppResult<bool> {
    state.player.toggle_mute()
}

#[tauri::command]
pub fn set_volume(state: State<'_, AppState>, volume: i32) -> AppResult<()> {
    state.player.set_volume(volume)
}

#[tauri::command]
pub fn seek_relative(state: State<'_, AppState>, delta_sec: f64) -> AppResult<()> {
    state.player.seek_relative(delta_sec)
}

#[tauri::command]
pub fn seek_absolute(state: State<'_, AppState>, position_sec: f64) -> AppResult<()> {
    state.player.seek_absolute(position_sec)
}

#[tauri::command]
pub fn select_track(state: State<'_, AppState>, kind: String, id: i64) -> AppResult<()> {
    state.player.select_track(&kind, id)
}

#[tauri::command]
pub fn get_telemetry(state: State<'_, AppState>) -> PlayerTelemetry {
    state.player.get_telemetry()
}

#[tauri::command]
pub fn get_player_logs(state: State<'_, AppState>) -> Vec<String> {
    state.player.get_logs()
}

#[tauri::command]
pub fn sync_video_bounds(state: State<'_, AppState>) {
    state.player.sync_video_bounds();
}

#[tauri::command]
pub fn set_multiview_tile(
    state: State<'_, AppState>,
    index: usize,
    rect: VideoRect,
    channel_id: String,
) -> AppResult<()> {
    let channels = state.db.list_channels(true)?;
    let ch = channels
        .into_iter()
        .find(|c| c.id == channel_id)
        .ok_or_else(|| AppError::Invalid("Channel not found".into()))?;
    let settings = state.db.get_playback_settings()?;
    let (url, _, _, ua, rf) = resolve_channel_stream(&state.db, &ch, &settings.default_format)?;
    state.player.set_multiview_tile(index, rect, &url, &ua, &rf)
}

#[tauri::command]
pub fn update_multiview_rects(state: State<'_, AppState>, rects: Vec<VideoRect>) {
    state.player.update_multiview_rects(&rects);
}

#[tauri::command]
pub fn set_multiview_audio_tile(state: State<'_, AppState>, index: usize) {
    state.player.set_multiview_audio_tile(index);
}

#[tauri::command]
pub fn stop_multiview(state: State<'_, AppState>) {
    state.player.stop_multiview();
}

#[tauri::command]
pub async fn fetch_vod_categories_cmd(
    state: State<'_, AppState>,
    source_id: String,
    is_series: bool,
) -> AppResult<Vec<VodCategory>> {
    let SourceCredentials::Xtream(xc) = vault::load_source_credentials(&source_id)?
        .ok_or_else(|| AppError::Security("Credentials missing".into()))?
    else {
        return Ok(Vec::new());
    };
    xtream::fetch_vod_categories(&state.http, &xc, is_series).await
}

#[tauri::command]
pub async fn fetch_vod_titles_cmd(
    state: State<'_, AppState>,
    source_id: String,
    category_id: String,
    is_series: bool,
) -> AppResult<Vec<VodTitle>> {
    let SourceCredentials::Xtream(xc) = vault::load_source_credentials(&source_id)?
        .ok_or_else(|| AppError::Security("Credentials missing".into()))?
    else {
        return Ok(Vec::new());
    };
    xtream::fetch_vod_titles(&state.http, &xc, &category_id, is_series).await
}

#[tauri::command]
pub async fn fetch_movie_detail_cmd(
    state: State<'_, AppState>,
    source_id: String,
    vod_id: String,
) -> AppResult<VodMovieDetail> {
    let SourceCredentials::Xtream(xc) = vault::load_source_credentials(&source_id)?
        .ok_or_else(|| AppError::Security("Credentials missing".into()))?
    else {
        return Err(AppError::Invalid("Not an Xtream source".into()));
    };
    xtream::fetch_movie_detail(&state.http, &xc, &vod_id).await
}

#[tauri::command]
pub async fn fetch_series_detail_cmd(
    state: State<'_, AppState>,
    source_id: String,
    series_id: String,
) -> AppResult<VodSeriesDetail> {
    let SourceCredentials::Xtream(xc) = vault::load_source_credentials(&source_id)?
        .ok_or_else(|| AppError::Security("Credentials missing".into()))?
    else {
        return Err(AppError::Invalid("Not an Xtream source".into()));
    };
    xtream::fetch_series_detail(&state.http, &xc, &series_id).await
}

#[tauri::command]
pub fn save_vod_resume(state: State<'_, AppState>, entry: VodResumeEntry) -> AppResult<()> {
    state.db.save_vod_resume(&entry)
}

#[tauri::command]
pub fn get_vod_resume(state: State<'_, AppState>, item_key: String) -> AppResult<Option<VodResumeEntry>> {
    state.db.get_vod_resume(&item_key)
}

#[tauri::command]
pub fn toggle_watchlist(state: State<'_, AppState>, entry: VodWatchlistEntry) -> AppResult<bool> {
    state.db.toggle_watchlist(&entry)
}

#[tauri::command]
pub fn list_watchlist(state: State<'_, AppState>) -> AppResult<Vec<VodWatchlistEntry>> {
    state.db.list_watchlist()
}

#[tauri::command]
pub async fn start_relay_pairing(state: State<'_, AppState>) -> AppResult<PairingSessionInfo> {
    pairing::start_pairing(&state.http).await
}

#[tauri::command]
pub async fn poll_relay_pairing(
    state: State<'_, AppState>,
    base_url: String,
    pairing_id: String,
    key: String,
) -> AppResult<PairingPollResponse> {
    pairing::poll_pairing(&state.http, &base_url, &pairing_id, &key).await
}

#[tauri::command]
pub async fn start_remote_edit_session(state: State<'_, AppState>) -> AppResult<EditSessionInfo> {
    let snap = backup::export_backup_v2(&state.db, Utc::now().timestamp_millis())?;
    let snap_val = serde_json::to_value(&snap)?;
    remote_edit::start_edit_session(&state.http, &snap_val).await
}

#[tauri::command]
pub async fn poll_remote_edit_changes(
    state: State<'_, AppState>,
    base_url: String,
    session_id: String,
    key: String,
    tv_token: String,
    after: u32,
) -> AppResult<Vec<ParsedEditBatch>> {
    remote_edit::poll_edit_changes(&state.http, &base_url, &session_id, &key, &tv_token, after).await
}

#[tauri::command]
pub async fn ack_remote_edit_change(
    state: State<'_, AppState>,
    base_url: String,
    session_id: String,
    tv_token: String,
    n: u32,
    outcome: String,
) -> AppResult<()> {
    remote_edit::ack_edit_change(&state.http, &base_url, &session_id, &tv_token, n, &outcome).await
}

#[tauri::command]
pub async fn end_remote_edit_session(
    state: State<'_, AppState>,
    base_url: String,
    session_id: String,
    tv_token: String,
) -> AppResult<()> {
    remote_edit::end_edit_session(&state.http, &base_url, &session_id, &tv_token).await
}

#[tauri::command]
pub async fn apply_remote_edit_batch(
    state: State<'_, AppState>,
    ops: Vec<Value>,
) -> AppResult<usize> {
    let mut applied = 0usize;
    for op in ops {
        let kind = op.get("op").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "rename" => {
                let ch_ref = op.get("ref").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let name = op.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                state.db.upsert_channel_edit(&ChannelEditInput {
                    channel_ref: ch_ref,
                    is_favorite: None,
                    favorite_order: None,
                    is_hidden: None,
                    custom_name: Some(name),
                    group_order: None,
                    is_locked: None,
                })?;
                applied += 1;
            }
            "favourite" => {
                let ch_ref = op.get("ref").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let on = op.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                state.db.upsert_channel_edit(&ChannelEditInput {
                    channel_ref: ch_ref,
                    is_favorite: Some(on),
                    favorite_order: None,
                    is_hidden: None,
                    custom_name: None,
                    group_order: None,
                    is_locked: None,
                })?;
                applied += 1;
            }
            "hide" => {
                let ch_ref = op.get("ref").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let on = op.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                state.db.upsert_channel_edit(&ChannelEditInput {
                    channel_ref: ch_ref,
                    is_favorite: None,
                    favorite_order: None,
                    is_hidden: Some(on),
                    custom_name: None,
                    group_order: None,
                    is_locked: None,
                })?;
                applied += 1;
            }
            "lock" => {
                let ch_ref = op.get("ref").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let on = op.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                state.db.upsert_channel_edit(&ChannelEditInput {
                    channel_ref: ch_ref,
                    is_favorite: None,
                    favorite_order: None,
                    is_hidden: None,
                    custom_name: None,
                    group_order: None,
                    is_locked: Some(on),
                })?;
                applied += 1;
            }
            "nameCleanup" => {
                let cp = op.get("countryPrefixes").and_then(|v| v.as_bool()).unwrap_or(true);
                let prefixes: Vec<String> = op
                    .get("prefixes")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                state.db.set_setting(
                    "name_cleanup",
                    &NameCleanupConfig {
                        country_prefixes: cp,
                        prefixes,
                    },
                )?;
                applied += 1;
            }
            "groups" => {
                let src_key = op.get("source").and_then(|v| v.as_str()).unwrap_or("");
                let shown = op.get("shown").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                for s in state.db.list_sources()? {
                    if make_source_key(&s.source_type, &s.display_host) == src_key {
                        let groups = state.db.list_groups(Some(&s.id))?;
                        let updates: Vec<(String, bool)> = groups
                            .into_iter()
                            .map(|g| {
                                let is_shown = shown.iter().any(|sh| {
                                    let sh_id = sh.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                    let sh_name = sh.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                    (!sh_id.is_empty() && sh_id == g.raw_id)
                                        || sh_name.eq_ignore_ascii_case(&g.name)
                                });
                                (g.id, !is_shown)
                            })
                            .collect();
                        state.db.bulk_set_groups_hidden(&updates)?;
                    }
                }
                applied += 1;
            }
            "addSource" => {
                let st = op.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let name = op.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if st == "M3U" {
                    let url = op.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let _ = add_m3u_source(state.clone(), name, url, String::new(), false).await;
                    applied += 1;
                } else if st == "XTREAM" {
                    let srv = op.get("server").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let usr = op.get("username").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let pwd = op.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let _ = add_xtream_source(state.clone(), name, srv, usr, pwd, false).await;
                    applied += 1;
                }
            }
            "sourceOn" => {
                let key = op.get("key").and_then(|v| v.as_str()).unwrap_or("");
                let on = op.get("on").and_then(|v| v.as_bool()).unwrap_or(true);
                for s in state.db.list_sources()? {
                    if make_source_key(&s.source_type, &s.display_host) == key {
                        state.db.set_source_active(&s.id, on)?;
                    }
                }
                applied += 1;
            }
            "removeSource" => {
                let key = op.get("key").and_then(|v| v.as_str()).unwrap_or("");
                for s in state.db.list_sources()? {
                    if make_source_key(&s.source_type, &s.display_host) == key {
                        state.db.delete_source(&s.id)?;
                        let _ = vault::delete_source_credentials(&s.id);
                    }
                }
                applied += 1;
            }
            _ => {}
        }
    }
    Ok(applied)
}

#[tauri::command]
pub fn get_settings_bundle(state: State<'_, AppState>) -> AppResult<SettingsBundle> {
    Ok(SettingsBundle {
        playback: state.db.get_playback_settings()?,
        display: state.db.get_display_settings()?,
        name_cleanup: state
            .db
            .get_setting::<NameCleanupConfig>("name_cleanup")?
            .unwrap_or_default(),
        keybindings: state
            .db
            .get_setting::<Value>("keybindings")?
            .unwrap_or(Value::Null),
        last_channel_id: state.db.get_setting::<String>("last_channel_id")?,
        prev_channel_id: state.db.get_setting::<String>("prev_channel_id")?,
    })
}

#[tauri::command]
pub fn save_playback_settings(
    state: State<'_, AppState>,
    settings: PlaybackSettings,
) -> AppResult<()> {
    state.db.set_setting("playback", &settings)?;
    state.player.apply_live_settings(&settings);
    Ok(())
}

#[tauri::command]
pub fn save_display_settings(
    state: State<'_, AppState>,
    settings: DisplaySettings,
) -> AppResult<()> {
    state.db.set_setting("display", &settings)
}

#[tauri::command]
pub fn save_name_cleanup(
    state: State<'_, AppState>,
    config: NameCleanupConfig,
) -> AppResult<()> {
    state.db.set_setting("name_cleanup", &config)
}

#[tauri::command]
pub fn save_keybindings(state: State<'_, AppState>, keybindings: Value) -> AppResult<()> {
    state.db.set_setting("keybindings", &keybindings)
}

#[tauri::command]
pub fn get_parental_status() -> AppResult<ParentalStatus> {
    parental::get_status(Utc::now().timestamp())
}

#[tauri::command]
pub fn set_parental_pin(new_pin: String, current_pin: Option<String>) -> AppResult<()> {
    parental::set_pin(&new_pin, current_pin.as_deref(), Utc::now().timestamp())
}

#[tauri::command]
pub fn clear_parental_pin(current_pin: String) -> AppResult<()> {
    parental::clear_pin(&current_pin, Utc::now().timestamp())
}

#[tauri::command]
pub fn verify_parental_pin(pin: String) -> AppResult<PinVerifyResult> {
    parental::verify_pin(&pin, Utc::now().timestamp())
}

#[tauri::command]
pub fn export_backup_v2_json(state: State<'_, AppState>) -> AppResult<String> {
    let b = backup::export_backup_v2(&state.db, Utc::now().timestamp_millis())?;
    Ok(serde_json::to_string_pretty(&b)?)
}

#[tauri::command]
pub fn import_backup_v2_json(state: State<'_, AppState>, json_text: String) -> AppResult<usize> {
    backup::import_backup_v2(&state.db, &json_text)
}
