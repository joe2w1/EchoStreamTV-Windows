use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use parking_lot::Mutex;
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::db::sqlite::Database;
use crate::error::{AppError, AppResult};
use crate::models::{
    AudioDeviceInfo, MultiViewSlotStatusInfo, PlaybackSettings, SourceCredentials,
};
use crate::parsers::catchup::{
    align_catchup_target_abs_ms, build_m3u_catchup_url_with_offset, build_xtream_catchup_url_variant,
    XtreamCatchupVariant,
};
use crate::parsers::xtream::check_provider_status;
use crate::player::mpv_ffi::{
    parse_end_file, parse_log_message, parse_property_change, MpvInstance, PropertyChangeValue,
    MPV_END_FILE_REASON_EOF, MPV_END_FILE_REASON_ERROR, MPV_END_FILE_REASON_QUIT,
    MPV_END_FILE_REASON_REDIRECT, MPV_END_FILE_REASON_STOP, MPV_EVENT_AUDIO_RECONFIG,
    MPV_EVENT_END_FILE, MPV_EVENT_FILE_LOADED, MPV_EVENT_LOG_MESSAGE, MPV_EVENT_NONE,
    MPV_EVENT_PLAYBACK_RESTART, MPV_EVENT_PROPERTY_CHANGE, MPV_EVENT_SEEK, MPV_EVENT_SHUTDOWN,
    MPV_EVENT_VIDEO_RECONFIG, MPV_FORMAT_DOUBLE, MPV_FORMAT_FLAG, MPV_FORMAT_INT64,
    MPV_FORMAT_NONE,
};
use crate::player::resilience::{
    is_tls_cert_error,
    decide_busy_slot_retry, format_stream_info_lines, parse_http_status_from_mpv_log,
    problem_hint_long, problem_hint_short, reconnect_delay_sec, resolve_auto_format_url,
    should_reconnect, vod_eof_is_premature, with_problem_hint, RECONNECT_MAX_ATTEMPTS,
    ChannelMemory, SlotRetryDecision, StreamInfoInput, CHANNEL_MEMORY_SETTINGS_KEY,
};
use crate::player::timeshift::{TimeshiftBuffer, TimeshiftFeeder};
use crate::player::win32_host::{is_network_connected, VideoHostPool, VideoRect, MAX_MULTIVIEW_TILES};
use crate::recording::live_share::LiveShare;
use crate::security::log_scrub::DiskPlaybackLog;
use crate::security::vault;

const CONNECTION_RELEASE_MS: u64 = 1500;
const STARTUP_LIVE_WATCHDOG_SEC: u64 = 20;
const STARTUP_VOD_WATCHDOG_SEC: u64 = 45;
const STALL_LIVE_WATCHDOG_SEC: u64 = 15;
const STALL_VOD_WATCHDOG_SEC: u64 = 60;
const FROZEN_FRAME_WATCHDOG_SEC: u64 = 10;
const SEEK_GRACE_SEC: u64 = 20;
/// The reconnect budget resets after this long of uninterrupted progress (P1-12).
const HEALTHY_RESET_SEC: u64 = 30;
const AUDIO_CHECK_DELAY_SEC: u64 = 4;
/// In timeshift, a stall this far behind live is the player's, not the stream's: playback is
/// sought where it was rather than given up for live.
const TIMESHIFT_EDGE_SEC: f64 = 20.0;
/// Seeks in place for stalls in timeshift before it gives up for live; the count restarts
/// after `HEALTHY_RESET_SEC` of progress.
const TIMESHIFT_SEEK_RETRIES: u32 = 2;
/// A seek in the local buffer is quick. Kept well under `HEALTHY_RESET_SEC`: a frozen picture
/// over audio that plays on counts as progress, and a longer wait would refill the retries.
const TIMESHIFT_SEEK_GRACE_SEC: u64 = 5;
const NO_AUDIO_MESSAGE: &str = "No decodable audio";
/// Multi-View tile demuxer caps, independent of the primary buffer preset (P1-06).
const TILE_MAX_BYTES: &str = "32MiB";
const TILE_BACK_BUFFER: &str = "8MiB";
/// mpv's built-in scripts; the app uses none of them.
const BUILTIN_MPV_SCRIPTS: [&str; 7] = [
    "load-stats-overlay",
    "load-console",
    "load-auto-profiles",
    "load-select",
    "load-positioning",
    "load-commands",
    "load-context-menu",
];

#[derive(Debug, PartialEq, Eq)]
enum SilentAudioAction {
    /// No alternative to try: leave it (some channels carry no audio).
    Ignore,
    SwitchToHls(String),
    /// Already on the HLS alternative after one switch: report it, do not switch again.
    ReportNoAudio,
}

/// What to do when a stream plays video but no audio (P1-11).
fn silent_audio_action(already_on_hls_fallback: bool, hls_url: Option<&str>, active_url: &str) -> SilentAudioAction {
    if already_on_hls_fallback {
        return SilentAudioAction::ReportNoAudio;
    }
    match hls_url {
        Some(h) if !h.trim().is_empty() && h != active_url => SilentAudioAction::SwitchToHls(h.to_string()),
        _ => SilentAudioAction::Ignore,
    }
}
const TIME_POS_EMIT_THROTTLE_MS: u128 = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackInfo {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub lang: String,
    pub codec: String,
    pub selected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerTelemetry {
    pub state: String,
    pub channel_id: Option<String>,
    pub title: String,
    pub paused: bool,
    pub muted: bool,
    pub volume: i32,
    pub time_pos: f64,
    pub duration: f64,
    pub video_codec: String,
    pub audio_codec: String,
    pub width: i64,
    pub height: i64,
    pub fps: f64,
    pub hwdec: String,
    pub audio_channels: String,
    pub format_label: String,
    pub error_message: String,
    pub tracks: Vec<TrackInfo>,
    pub problem_kind: String,
    pub problem_hint: String,
    pub problem_hint_short: String,
    /// Source of the stream behind a "certUntrusted" problem, for "Trust anyway" (P1-31).
    pub problem_source_id: String,
    pub stream_info_lines: Vec<String>,
    pub video_bitrate: i64,
    pub bandwidth: i64,
    pub dropped_frames: i64,
    pub vo_configured: bool,
    pub active_vo: String,
    pub is_catchup: bool,
    pub catchup_channel_id: Option<String>,
    pub catchup_start_ms: i64,
    pub catchup_stop_ms: i64,
    pub catchup_offset_sec: f64,
    pub timeshift_active: bool,
    pub timeshift_buffered_sec: f64,
    pub timeshift_behind_live_sec: f64,
    pub is_recording_channel: bool,
    /// Current reconnect attempt (1-based) while reconnecting, else 0 (P1-12).
    pub reconnect_attempt: u32,
    pub reconnect_max: u32,
    /// The error is one the Retry action can recover from (P1-12).
    pub can_retry: bool,
}

impl Default for PlayerTelemetry {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            channel_id: None,
            title: String::new(),
            paused: false,
            muted: false,
            volume: 100,
            time_pos: 0.0,
            duration: 0.0,
            video_codec: String::new(),
            audio_codec: String::new(),
            width: 0,
            height: 0,
            fps: 0.0,
            hwdec: String::new(),
            audio_channels: String::new(),
            format_label: String::new(),
            error_message: String::new(),
            tracks: Vec::new(),
            problem_kind: String::new(),
            problem_hint: String::new(),
            problem_hint_short: String::new(),
            problem_source_id: String::new(),
            stream_info_lines: Vec::new(),
            video_bitrate: 0,
            bandwidth: 0,
            dropped_frames: 0,
            vo_configured: false,
            active_vo: String::new(),
            is_catchup: false,
            catchup_channel_id: None,
            catchup_start_ms: 0,
            catchup_stop_ms: 0,
            catchup_offset_sec: 0.0,
            timeshift_active: false,
            timeshift_buffered_sec: 0.0,
            timeshift_behind_live_sec: 0.0,
            is_recording_channel: false,
            reconnect_attempt: 0,
            reconnect_max: RECONNECT_MAX_ATTEMPTS,
            can_retry: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CatchupContext {
    pub channel_id: String,
    pub catchup_type: String,
    pub live_url: String,
    pub catchup_source: String,
    pub xtream_server: String,
    pub xtream_user: String,
    pub xtream_pass: String,
    pub stream_id: String,
    pub server_offset_sec: i32,
    pub prog_start_sec: i64,
    pub prog_stop_sec: i64,
    pub current_base_sec: i64,
    /// The archive URL form `play_catchup` chose for an Xtream source; seeks keep it (P4-02).
    pub xtream_variant: XtreamCatchupVariant,
}

#[derive(Debug, Clone)]
pub struct PlayTarget {
    pub channel_id: Option<String>,
    pub channel_ref: Option<String>,
    pub source_id: Option<String>,
    pub title: String,
    pub url: String,
    pub fallback_hls_url: Option<String>,
    pub fallback_ts_url: Option<String>,
    pub default_format: String,
    /// The channel has no decodable audio on MPEG-TS and plays from its HLS alternative
    /// (persisted per channel). Set once by the silent-audio check (P1-11).
    pub hls_audio_fallback: bool,
    pub user_agent: String,
    pub referrer: String,
    pub extra_headers: Vec<(String, String)>,
    /// The source is trusted despite an untrusted certificate (P1-31).
    pub allow_insecure_tls: bool,
    pub is_single_connection_source: bool,
    pub is_live: bool,
    pub start_position_sec: Option<f64>,
    pub catchup: Option<CatchupContext>,
    pub is_recording_channel: bool,
    /// P4-21: other copies of the same movie in other sources, in the order to try them when
    /// this one's server says it doesn't exist (HTTP 404/410). Empty for everything else.
    pub fallback_sources: Vec<SourceFallback>,
}

/// P4-21: a copy of the movie to fall back to, ready to play.
#[derive(Debug, Clone)]
pub struct SourceFallback {
    pub source_id: String,
    pub vod_id: String,
    pub target: PlayTarget,
}

/// P4-21: told to the UI when a movie moves to another source's copy.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VodSourceFallback {
    pub from_source_id: String,
    pub to_source_id: String,
    pub to_vod_id: String,
    pub http_status: u16,
    /// Copies left to try after this one.
    pub remaining: usize,
}

/// See `report_snapshot`.
pub struct ReportSnapshot {
    pub telemetry: PlayerTelemetry,
    pub http_status: Option<u16>,
    pub url: String,
    pub source_id: Option<String>,
    pub is_live: Option<bool>,
    pub vo_fallback_level: u32,
    pub mpv_version: String,
    pub logs: Vec<String>,
}

struct ActiveStreamState {
    target: Option<PlayTarget>,
    active_url: String,
    last_closed_at: Option<Instant>,
    last_progress_at: Option<Instant>,
    started_at: Option<Instant>,
    seek_grace_until: Option<Instant>,
    last_time_pos: f64,
    reconnect_attempt: u32,
    slot_retry_count: u32,
    slot_wait_started_at: Option<Instant>,
    has_played_this_session: bool,
    refused_with_free_slot_count: u32,
    audio_fallback_checked: bool,
    /// The HLS alternative has no decodable audio either: the notice stays up while playing.
    no_audio_notice: bool,
    /// When progress began after the latest (re)start; reset on every failure (P1-12).
    progress_since: Option<Instant>,
    /// Last playback position of this session, for resuming a VOD after a reconnect (P1-12).
    resume_pos: Option<f64>,
    /// Last known duration of this session; telemetry's is already 0 when END_FILE arrives.
    known_duration: f64,
    frozen_since: Option<Instant>,
    last_http_status: Option<u16>,
    vo_error_seen: bool,
    /// The stream failed certificate verification (P1-31).
    tls_cert_error: bool,
    /// mpv's connection never reached the server (P4-13).
    host_down: bool,
    /// A reconnect has opened its stream (`loadfile` sent): from then the watchdog's startup
    /// limit applies in the `reconnecting` state too, measured from the open. Until Sprint 13 the
    /// watchdog skipped that state, so a server that accepted the connection and never answered
    /// left the player "reconnecting" for good (mpv's open has no read timeout there).
    reconnect_opened: bool,
}

impl Default for ActiveStreamState {
    fn default() -> Self {
        Self {
            target: None,
            active_url: String::new(),
            last_closed_at: None,
            last_progress_at: None,
            started_at: None,
            seek_grace_until: None,
            last_time_pos: -1.0,
            reconnect_attempt: 0,
            slot_retry_count: 0,
            slot_wait_started_at: None,
            has_played_this_session: false,
            refused_with_free_slot_count: 0,
            audio_fallback_checked: false,
            no_audio_notice: false,
            progress_since: None,
            resume_pos: None,
            known_duration: 0.0,
            frozen_since: None,
            last_http_status: None,
            vo_error_seen: false,
            tls_cert_error: false,
            host_down: false,
            reconnect_opened: false,
        }
    }
}

#[derive(Debug, Clone)]
struct TileRuntimeState {
    gen: u64,
    channel_id: Option<String>,
    status: String,
    label: String,
    is_problem: bool,
    rect: VideoRect,
    url: String,
    user_agent: String,
    referrer: String,
    extra_headers: Vec<(String, String)>,
    allow_insecure_tls: bool,
    reconnect_attempt: u32,
    last_http_status: Option<u16>,
    /// The tile's connection never reached its server: one failure for its breaker (Sprint 13).
    host_down: bool,
}

impl Default for TileRuntimeState {
    fn default() -> Self {
        Self {
            gen: 0,
            channel_id: None,
            status: "EMPTY".into(),
            label: String::new(),
            is_problem: false,
            rect: VideoRect {
                x: 0.0,
                y: 0.0,
                width: 320.0,
                height: 180.0,
            },
            url: String::new(),
            user_agent: String::new(),
            referrer: String::new(),
            extra_headers: Vec::new(),
            allow_insecure_tls: false,
            reconnect_attempt: 0,
            last_http_status: None,
            host_down: false,
        }
    }
}

/// The primary player's mpv event-loop thread and the flag that tells it to exit (P1-02).
///
/// The loop otherwise exits only on app shutdown or mpv's SHUTDOWN event, and it holds its own
/// `Arc<MpvInstance>`, so joining it without setting `stop` waits forever.
struct EventLoop {
    handle: JoinHandle<()>,
    stop: Arc<AtomicBool>,
}

/// Work that rebuilds the primary player. It runs on the restart executor thread, never on the
/// mpv event loop (which cannot tear itself down) or the watchdog (which must keep ticking) (P1-03).
enum PlayerCommand {
    /// Recreate the primary core with the current `vo_fallback_level` and reload the target,
    /// unless a newer playback generation has started.
    RestartWithVoLevel { gen: u64 },
    /// Load `target` into the primary player at `due` (a new play after the slot-release gap,
    /// a reconnect, or a busy-slot retry), unless a newer generation has started. Replaces the
    /// thread-plus-sleep each of those used to spawn (P1-12).
    Start { gen: u64, due: Instant, hwnd: isize, target: Box<PlayTarget>, settings: Box<PlaybackSettings> },
}

impl PlayerCommand {
    fn due(&self) -> Instant {
        match self {
            PlayerCommand::Start { due, .. } => *due,
            PlayerCommand::RestartWithVoLevel { .. } => Instant::now(),
        }
    }

    fn gen(&self) -> u64 {
        match self {
            PlayerCommand::Start { gen, .. } | PlayerCommand::RestartWithVoLevel { gen } => *gen,
        }
    }
}

/// Telemetry states in which the watchdog runs no startup, stall or frozen-frame checks.
/// "Behind live" while paused in timeshift (P4-09): grows with the clock, so the counter moves on
/// every second although stream data arrives unevenly, but stays within 2.5 s of what the buffer
/// holds (`measured`), and never goes back.
fn behind_live_while_paused(shown: f64, measured: f64, elapsed: Duration) -> f64 {
    const MAX_LEAD_SEC: f64 = 2.5;
    let by_clock = shown + elapsed.as_secs_f64().min(2.0);
    by_clock.min(measured + MAX_LEAD_SEC).max(measured)
}

/// What a failure while timeshift plays leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeshiftRecovery {
    /// Seek where playback is: mpv still has the buffer open, far behind live, and the buffer
    /// is still filling.
    SeekInPlace,
    /// Stop timeshift and play live again.
    BackToLive,
}

/// `file_open`: the watchdog saw the stall, and mpv still has the buffer's playlist open (an
/// end of file or a playback error closed it). `stalled_sec`: how long playback has not moved;
/// "behind live" grew by that much while it was stuck, so how far behind the viewer was is
/// `behind_live_sec - stalled_sec` (a stall at the live edge reads 20-30 s behind by the time
/// the watchdog sees it). `attempt` counts from 1.
fn timeshift_recovery(file_open: bool, buffer_open: bool, behind_live_sec: f64, stalled_sec: f64, attempt: u32) -> TimeshiftRecovery {
    let behind_when_stalled = behind_live_sec - stalled_sec.max(0.0);
    if file_open && buffer_open && behind_when_stalled > TIMESHIFT_EDGE_SEC && attempt <= TIMESHIFT_SEEK_RETRIES {
        TimeshiftRecovery::SeekInPlace
    } else {
        TimeshiftRecovery::BackToLive
    }
}

/// The final 404/410 message: a channel for live, a title for a movie or episode (P1-13; it said
/// "channel" for a movie until Sprint 13).
fn not_found_message(is_live: bool, http_status: u16) -> String {
    let what = if is_live { "channel" } else { "title" };
    format!("Server says this {what} does not exist (HTTP {http_status})")
}

/// The watchdog's startup limit passed and mpv has no demuxer open (`file-format` unset): nothing
/// came back from the server, which counts as a server that is not answering (Sprint 13).
fn startup_never_opened(reason: &str, file_format: Option<&str>) -> bool {
    reason == STARTUP_TIMEOUT_REASON && file_format.is_none_or(|f| f.trim().is_empty())
}

const STARTUP_TIMEOUT_REASON: &str = "Stream startup timed out";

/// `reconnect_opened`: a reconnect's stream is open, so its startup is watched (Sprint 13); while
/// it waits for its delay, it isn't.
fn watchdog_skips(state: &str, reconnect_opened: bool) -> bool {
    match state {
        "reconnecting" => !reconnect_opened,
        s => matches!(s, "idle" | "slot-wait" | "error" | "ended"),
    }
}

/// The state a metadata refresh (`video-params`, `audio-params`, `track-list`) should publish,
/// or `None` to leave telemetry alone. Only `FILE_LOADED`/`PLAYBACK_RESTART` move a stream into
/// `playing`; a track change after a stop or EOF must not (P1-07).
fn metadata_refresh_state(current: &str) -> Option<&str> {
    match current {
        "ended" => None,
        "paused" => Some("paused"),
        "playing" => Some("playing"),
        other => Some(other),
    }
}

/// What the watchdog does about a picture that is not advancing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrozenFrameAction {
    /// The VO never configured: rebuild the core on the next VO fallback level.
    VoFallback,
    /// Frames stopped while the VO is fine (or no fallback level is left): reconnect.
    Reconnect,
}

/// Classifies one watchdog sample of the picture (P1-08). `None` means nothing to act on: the
/// picture is advancing, or there is no video track at all (an audio-only stream never
/// configures a VO, and its `time-pos` stall check covers it).
fn frozen_frame_symptom(v_codec: &str, vo_ok: bool, vf_fps: f64, vo_level: u32) -> Option<FrozenFrameAction> {
    if v_codec.is_empty() {
        return None;
    }
    if vo_ok && vf_fps > 0.1 {
        return None;
    }
    Some(if !vo_ok && vo_level < 2 {
        FrozenFrameAction::VoFallback
    } else {
        FrozenFrameAction::Reconnect
    })
}

/// Problem kind for a busy-slot wait: when the provider reports every connection in use, say so
/// ("another device is using your plan") instead of the generic busy-slot text (P1-14).
fn busy_kind(provider_status: &str) -> &'static str {
    if provider_status == "connectionLimit" {
        "connectionLimit"
    } else {
        "busySlot"
    }
}

/// Whether an output reconfig (`VIDEO_RECONFIG`/`AUDIO_RECONFIG`) counts as playback progress.
/// Only once a stream is playing: during `loading` the reconfigs come from unloading the
/// previous file and would otherwise start the frozen-frame timer for a stream that never
/// loaded, stepping the VO fallback on a dead or slow channel.
fn reconfig_counts_as_progress(state: &str) -> bool {
    matches!(state, "playing" | "paused")
}

/// Owns the primary player, the Multi-View tiles and their watchdog.
///
/// Lock order (P1-04). When a thread needs more than one of these locks at once it takes them in
/// this order, and never takes an earlier one while holding a later one:
///
/// `state` → `telemetry` → `primary_mpv` → `multiview_mpvs` / `multiview_slots` → `event_thread`
/// / `multiview_loops`
///
/// The `timeshift_*`, `last_*`, `next_tile_start_at` and `active_audio_tile` locks are leaves:
/// read or write them in a statement of their own and take no other lock while holding one.
/// Prefer snapshotting what you need into locals and dropping the guard before taking the next
/// lock. Remember that in Rust 2021 a guard created in an `if let`/`while let`/`match` condition
/// lives until the end of the whole statement, body included.
/// Debug builds only: `ECHOSTREAM_DEBUG_ZAP_SYNC_WAIT=1` restores the pre-P3-23 zap (always
/// a synchronous video-window sync, always a full Multi-View stop, a synchronous unpause of the
/// previous stream), for before/after runs.
fn debug_zap_sync_wait() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| cfg!(debug_assertions) && std::env::var_os("ECHOSTREAM_DEBUG_ZAP_SYNC_WAIT").is_some())
}

pub struct PlayerManager {
    app: AppHandle,
    db: Arc<Database>,
    http: Client,
    live_share: Arc<LiveShare>,
    host_pool: Arc<VideoHostPool>,
    generation: Arc<AtomicU64>,
    vo_fallback_level: Arc<AtomicU32>,
    primary_mpv: Mutex<Option<Arc<MpvInstance>>>,
    event_thread: Mutex<Option<EventLoop>>,
    timeshift_feeder: Mutex<Option<TimeshiftFeeder>>,
    timeshift_buffer: Mutex<Option<Arc<TimeshiftBuffer>>>,
    timeshift_live_target: Mutex<Option<PlayTarget>>,
    multiview_mpvs: Mutex<[Option<Arc<MpvInstance>>; MAX_MULTIVIEW_TILES]>,
    multiview_slots: Mutex<[TileRuntimeState; MAX_MULTIVIEW_TILES]>,
    /// Each tile's event loop, so clearing a tile stops it and its core is destroyed (P1-05).
    multiview_loops: Mutex<[Option<EventLoop>; MAX_MULTIVIEW_TILES]>,
    next_tile_start_at: Mutex<Instant>,
    active_audio_tile: Mutex<usize>,
    state: Mutex<ActiveStreamState>,
    telemetry: Mutex<PlayerTelemetry>,
    last_time_pos_emit: Mutex<Option<Instant>>,
    logs: DiskPlaybackLog,
    last_audio_cfg: Mutex<(String, bool, bool)>,
    shutting_down: Arc<AtomicBool>,
    /// Sender side of the restart executor's queue (P1-03).
    commands: mpsc::Sender<PlayerCommand>,
    /// `gen + 1` of a VO-fallback restart that is queued or running, `0` when none, so several
    /// reports of the same failure step the fallback level only once.
    pending_vo_restart: AtomicU64,
}

/// Test hook (debug builds only): `ECHOSTREAM_DEBUG_AO` replaces the WASAPI audio output, and the
/// audio device setting with it. App tests set `null`, which keeps playback at real-time pace with
/// no sound device, so a test run neither depends on nor plays through the machine's audio output.
fn debug_audio_output() -> Option<String> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var("ECHOSTREAM_DEBUG_AO").ok().filter(|ao| !ao.trim().is_empty())
}

impl PlayerManager {
    pub fn new(
        app: AppHandle,
        db: Arc<Database>,
        http: Client,
        parent_hwnd: isize,
        live_share: Arc<LiveShare>,
    ) -> Arc<Self> {
        let host_pool = Arc::new(VideoHostPool::new(parent_hwnd));
        let log_path = crate::db::app_data_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("playback_log.txt");
        let init_audio_cfg = db
            .get_playback_settings()
            .map(|s| (s.audio_device, s.audio_exclusive, s.audio_passthrough))
            .unwrap_or_else(|_| ("auto".into(), false, false));
        let (commands, command_rx) = mpsc::channel();
        let mgr = Arc::new(Self {
            app,
            db,
            http,
            live_share,
            host_pool: Arc::clone(&host_pool),
            generation: Arc::new(AtomicU64::new(0)),
            vo_fallback_level: Arc::new(AtomicU32::new(0)),
            primary_mpv: Mutex::new(None),
            event_thread: Mutex::new(None),
            timeshift_feeder: Mutex::new(None),
            timeshift_buffer: Mutex::new(None),
            timeshift_live_target: Mutex::new(None),
            multiview_mpvs: Mutex::new(std::array::from_fn(|_| None)),
            multiview_slots: Mutex::new(std::array::from_fn(|_| TileRuntimeState::default())),
            multiview_loops: Mutex::new(std::array::from_fn(|_| None)),
            next_tile_start_at: Mutex::new(Instant::now()),
            active_audio_tile: Mutex::new(0),
            state: Mutex::new(ActiveStreamState::default()),
            telemetry: Mutex::new(PlayerTelemetry::default()),
            last_time_pos_emit: Mutex::new(None),
            logs: DiskPlaybackLog::open(log_path),
            last_audio_cfg: Mutex::new(init_audio_cfg),
            shutting_down: Arc::new(AtomicBool::new(false)),
            commands,
            pending_vo_restart: AtomicU64::new(0),
        });

        let weak_mgr: Weak<Self> = Arc::downgrade(&mgr);
        host_pool.set_pre_destroy_hook(move || {
            if let Some(m) = weak_mgr.upgrade() {
                m.shutdown_mpv_instances();
            }
        });

        Self::spawn_watchdog(Arc::clone(&mgr));
        Self::spawn_restart_executor(Arc::downgrade(&mgr), command_rx);
        mgr
    }

    /// The one thread that rebuilds the primary player (P1-03). Holds only a `Weak`, so it never
    /// keeps the manager alive, and exits on shutdown.
    fn spawn_restart_executor(mgr: Weak<Self>, rx: mpsc::Receiver<PlayerCommand>) {
        let _ = std::thread::Builder::new()
            .name("player-restart-executor".into())
            .spawn(move || {
                // Commands wait here until due; one thread serves every delayed start (P1-12).
                let mut pending: Vec<PlayerCommand> = Vec::new();
                loop {
                    let now = Instant::now();
                    let wait = pending
                        .iter()
                        .map(|c| c.due().saturating_duration_since(now))
                        .min()
                        .unwrap_or(Duration::from_millis(250))
                        .min(Duration::from_millis(250));
                    let next = rx.recv_timeout(wait);
                    let Some(m) = mgr.upgrade() else { break };
                    if m.shutting_down.load(Ordering::SeqCst) {
                        break;
                    }
                    match next {
                        Ok(cmd) => pending.push(cmd),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    let current = m.generation.load(Ordering::SeqCst);
                    pending.retain(|c| c.gen() == current);
                    while let Some(i) = pending
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.due() <= Instant::now())
                        .min_by_key(|(_, c)| c.due())
                        .map(|(i, _)| i)
                    {
                        match pending.swap_remove(i) {
                            PlayerCommand::RestartWithVoLevel { gen } => m.execute_vo_restart(gen),
                            PlayerCommand::Start { gen, hwnd, target, settings, .. } => {
                                m.execute_start(gen, hwnd, &target, &settings)
                            }
                        }
                    }
                }
            });
    }

    fn execute_start(self: &Arc<Self>, gen: u64, hwnd: isize, target: &PlayTarget, settings: &PlaybackSettings) {
        if self.generation.load(Ordering::SeqCst) != gen || self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        if let Err(e) = self.start_mpv_playback(gen, hwnd, target, settings) {
            self.push_log(&format!("Playback start error: {e}"));
            self.set_problem_telemetry("error", "", &e.to_string());
            self.emit_telemetry();
        }
    }

    /// Queues a start on the restart executor. Returns false once the executor has gone.
    fn queue_start(&self, gen: u64, delay: Duration, hwnd: isize, target: PlayTarget, settings: PlaybackSettings) -> bool {
        self.commands
            .send(PlayerCommand::Start {
                gen,
                due: Instant::now() + delay,
                hwnd,
                target: Box::new(target),
                settings: Box::new(settings),
            })
            .is_ok()
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        self.host_pool.set_fullscreen(fullscreen);
    }

    pub fn sync_video_bounds(&self) {
        self.host_pool.sync_primary_to_parent();
    }

    pub fn push_log(&self, line: &str) {
        self.logs.push(line);
    }

    /// Logs a failed background catalog/guide sync and tells the UI, which shows a toast.
    pub fn notify_sync_problem(&self, message: &str) {
        self.logs.push(message);
        let _ = self.app.emit("sync-problem", crate::security::log_scrub::scrub_sensitive(message));
    }

    pub fn get_logs(&self) -> Vec<String> {
        self.logs.lines()
    }

    /// Sprint 0 repro hook (P1-02): runs the VO-fallback restart exactly as the
    /// watchdog does, from a non-event thread. Debug builds only.
    pub fn debug_force_vo_fallback(self: &Arc<Self>) {
        if !cfg!(debug_assertions) {
            return;
        }
        self.push_log("Debug: forcing VO fallback from a non-event thread");
        self.trigger_vo_fallback_restart("Debug: forced VO fallback");
        self.push_log("Debug: forced VO fallback returned");
    }

    pub fn log_file_path(&self) -> String {
        self.logs.path().to_string_lossy().into_owned()
    }

    /// What the playback report needs from the player (P4-13): telemetry, the last HTTP status,
    /// the stream's URL and source, and the log.
    pub fn report_snapshot(&self) -> ReportSnapshot {
        let (http_status, url, source_id, is_live) = {
            let st = self.state.lock();
            let url = if st.active_url.is_empty() {
                st.target.as_ref().map(|t| t.url.clone()).unwrap_or_default()
            } else {
                st.active_url.clone()
            };
            (
                st.last_http_status,
                url,
                st.target.as_ref().and_then(|t| t.source_id.clone()),
                st.target.as_ref().map(|t| t.is_live),
            )
        };
        let mpv_opt = self.primary_mpv.lock().as_ref().map(Arc::clone);
        ReportSnapshot {
            telemetry: self.get_telemetry(),
            http_status,
            url,
            source_id,
            is_live,
            vo_fallback_level: self.vo_fallback_level.load(Ordering::SeqCst),
            mpv_version: mpv_opt.and_then(|m| m.get_property_string("mpv-version")).unwrap_or_default(),
            logs: self.get_logs(),
        }
    }

    pub fn current_channel_id(&self) -> Option<String> {
        self.state
            .lock()
            .target
            .as_ref()
            .and_then(|t| t.channel_id.clone())
    }

    pub fn normalize_hwdec(raw: &str) -> &str {
        match raw.trim() {
            "" | "auto" | "auto-safe" | "d3d11va" | "d3d11va-copy"
            | "d3d11va,d3d11va-copy,auto-safe,no" => "d3d11va-copy,auto-safe,no",
            other => other,
        }
    }

    /// Multi-View tiles get a fixed small buffer whatever the primary preset is: nine tiles on
    /// STEADY (128 MiB) or a custom 512 MiB would reserve gigabytes (P1-06).
    pub fn tile_buffer_params() -> (String, &'static str, &'static str) {
        (TILE_MAX_BYTES.into(), "6", "10")
    }

    fn stream_buffer_params(settings: &PlaybackSettings, is_multiview: bool) -> (String, &'static str, &'static str) {
        if is_multiview {
            Self::tile_buffer_params()
        } else {
            Self::buffer_preset_params(&settings.buffer_preset, settings.buffer_size_mb)
        }
    }

    pub fn buffer_preset_params(preset: &str, fallback_mb: u32) -> (String, &'static str, &'static str) {
        match preset.trim().to_ascii_uppercase().as_str() {
            "FAST" => ("32MiB".into(), "6", "10"),
            "STEADY" => ("128MiB".into(), "30", "45"),
            _ => (format!("{}MiB", fallback_mb.clamp(16, 512)), "15", "20"),
        }
    }

    pub fn get_telemetry(&self) -> PlayerTelemetry {
        self.telemetry.lock().clone()
    }

    fn emit_telemetry(&self) {
        let snap = self.telemetry.lock().clone();
        let _ = self.app.emit("player-telemetry", snap);
    }

    fn set_problem_telemetry(&self, state: &str, kind: &str, message: &str) {
        let mut tel = self.telemetry.lock();
        tel.state = state.into();
        Self::apply_problem_fields(&mut tel, kind, message);
    }

    fn apply_problem_fields(tel: &mut PlayerTelemetry, kind: &str, message: &str) {
        // Telemetry reaches the UI: no URL or credential in the message (P1-24).
        let scrubbed = crate::security::log_scrub::scrub_sensitive(message);
        let message = scrubbed.as_str();
        tel.problem_source_id.clear();
        if kind.is_empty() {
            tel.problem_kind.clear();
            tel.problem_hint.clear();
            tel.problem_hint_short.clear();
            tel.error_message = message.into();
        } else {
            tel.problem_kind = kind.into();
            tel.problem_hint = problem_hint_long(kind).into();
            tel.problem_hint_short = problem_hint_short(kind).into();
            tel.error_message = with_problem_hint(message, kind);
        }
    }

    fn clear_problem_fields(tel: &mut PlayerTelemetry) {
        tel.problem_source_id.clear();
        tel.error_message.clear();
        tel.problem_kind.clear();
        tel.problem_hint.clear();
        tel.problem_hint_short.clear();
    }

    fn load_channel_memory(&self) -> ChannelMemory {
        self.db
            .get_setting::<String>(CHANNEL_MEMORY_SETTINGS_KEY)
            .ok()
            .flatten()
            .map(|s| ChannelMemory::decode(&s))
            .unwrap_or_else(|| ChannelMemory::decode(""))
    }

    fn save_channel_memory(&self, mem: &ChannelMemory) {
        let _ = self.db.set_setting(CHANNEL_MEMORY_SETTINGS_KEY, &mem.encode());
    }

    fn current_memory_key(&self) -> Option<String> {
        let st = self.state.lock();
        st.target
            .as_ref()
            .and_then(|t| t.channel_ref.clone().or_else(|| t.channel_id.clone()))
    }

    fn create_configured_mpv(
        &self,
        wid_hwnd: isize,
        settings: &PlaybackSettings,
        muted: bool,
        observe_events: bool,
        is_multiview: bool,
    ) -> AppResult<Arc<MpvInstance>> {
        let mpv = MpvInstance::create_uninit()?;
        mpv.set_option_i64("wid", wid_hwnd as i64)?;

        if mpv.set_option_string("background", "color").is_ok() {
            let _ = mpv.set_option_string("background-color", "#04070d");
        } else {
            let _ = mpv.set_option_string("background", "#04070d");
        }

        let vo_level = self.vo_fallback_level.load(Ordering::SeqCst);
        match vo_level {
            0 if cfg!(debug_assertions)
                && std::env::var_os("ECHOSTREAM_DEBUG_BREAK_VO_LEVEL0").is_some() =>
            {
                // Test hook (debug builds only): a VO that does not exist, so level 0 fails to
                // initialize and the fallback path runs as it does on a broken GPU driver.
                mpv.set_option_string("vo", "echostream-debug-missing-vo")?;
            }
            0 => {
                mpv.set_option_string("vo", "gpu-next,gpu")?;
                let _ = mpv.set_option_string("gpu-api", "d3d11");
                let _ = mpv.set_option_string("d3d11-flip", "no");
                let hwdec_val = Self::normalize_hwdec(&settings.hwdec);
                let _ = mpv.set_option_string("hwdec", hwdec_val);
            }
            1 => {
                mpv.set_option_string("vo", "gpu")?;
                let _ = mpv.set_option_string("gpu-api", "d3d11");
                let _ = mpv.set_option_string("d3d11-flip", "no");
                let _ = mpv.set_option_string("hwdec", "no");
            }
            _ => {
                mpv.set_option_string("vo", "direct3d,gpu")?;
                let _ = mpv.set_option_string("hwdec", "no");
            }
        }

        let set_opt_warn = |name: &str, val: &str| {
            if let Err(e) = mpv.set_option_string(name, val) {
                self.push_log(&format!("mpv option {name}={val} warning: {e}"));
            }
        };

        set_opt_warn("force-window", "no");
        set_opt_warn("ytdl", "no");
        set_opt_warn("load-scripts", "no");
        // `load-scripts` only covers user scripts. The built-in ones each start a Lua VM and a
        // thread per core (about 7 MB and 5 threads per Multi-View tile) and their key bindings
        // are dead with input-default-bindings=no (P1-06).
        for builtin in BUILTIN_MPV_SCRIPTS {
            set_opt_warn(builtin, "no");
        }
        // Stream certificates are verified (P1-31). HTTPS in the bundled libmpv goes through
        // mpv's curl backend, which checks them against the Windows trust store. Each load turns
        // this off only for a source the user chose to trust anyway.
        set_opt_warn("tls-verify", "yes");
        // No reconnect_streamed: on live HLS it makes ffmpeg reconnect at the end of every
        // chunked segment (IPTVnator #1682). A dropped live stream is reconnected by the
        // player's own bounded reconnect instead (P1-12, P1-15).
        set_opt_warn(
            "stream-lavf-o",
            "reconnect=1,reconnect_on_network_error=1,reconnect_delay_max=5",
        );

        match debug_audio_output() {
            Some(ao) => set_opt_warn("ao", &ao),
            None => {
                set_opt_warn("ao", "wasapi");
                if settings.audio_device != "auto" && !settings.audio_device.trim().is_empty() {
                    set_opt_warn("audio-device", &settings.audio_device);
                }
            }
        }
        set_opt_warn(
            "audio-exclusive",
            if is_multiview {
                "no"
            } else if settings.audio_exclusive {
                "yes"
            } else {
                "no"
            },
        );
        if is_multiview {
            set_opt_warn("aid", if muted { "no" } else { "auto" });
        }
        if settings.audio_passthrough {
            set_opt_warn("audio-spdif", "ac3,eac3,dts,dts-hd,truehd");
        }
        set_opt_warn("deinterlace", &settings.deinterlace);
        set_opt_warn("keep-open", "no");
        set_opt_warn("idle", "yes");
        let timeout_sec = settings.network_timeout_sec.clamp(5, 60).to_string();
        set_opt_warn("network-timeout", &timeout_sec);
        set_opt_warn("cache", "yes");
        let (max_bytes, readahead_secs, cache_secs) = Self::stream_buffer_params(settings, is_multiview);
        set_opt_warn("demuxer-max-bytes", &max_bytes);
        set_opt_warn("demuxer-readahead-secs", readahead_secs);
        set_opt_warn("cache-secs", cache_secs);
        set_opt_warn("demuxer-max-back-bytes", if is_multiview { TILE_BACK_BUFFER } else { "16MiB" });
        let sub_font = if settings.sub_font.trim().is_empty() {
            "sans-serif"
        } else {
            settings.sub_font.trim()
        };
        set_opt_warn("sub-font", sub_font);
        let sub_font_size = settings.sub_font_size.clamp(24, 96).to_string();
        set_opt_warn("sub-font-size", &sub_font_size);
        let sub_color = if settings.sub_color.trim().is_empty() {
            "#FFFFFFFF"
        } else {
            settings.sub_color.trim()
        };
        set_opt_warn("sub-color", sub_color);
        if !settings.preferred_audio_lang.trim().is_empty() {
            set_opt_warn("alang", settings.preferred_audio_lang.trim());
        }
        if !settings.preferred_sub_lang.trim().is_empty() {
            set_opt_warn("slang", settings.preferred_sub_lang.trim());
        }
        set_opt_warn(
            "sid",
            if settings.subtitles_default_on { "auto" } else { "no" },
        );
        set_opt_warn("input-default-bindings", "no");
        set_opt_warn("input-vo-keyboard", "no");
        set_opt_warn("osc", "no");
        set_opt_warn("mute", if muted { "yes" } else { "no" });
        if settings.audio_delay_ms != 0 {
            let sec = (settings.audio_delay_ms as f64) / 1000.0;
            set_opt_warn("audio-delay", &format!("{sec:.3}"));
        }

        if is_multiview && cfg!(debug_assertions) {
            // Test hook (debug builds only): extra mpv options for tiles, "name=value;name=value".
            if let Ok(extra) = std::env::var("ECHOSTREAM_DEBUG_TILE_OPTS") {
                for (k, v) in extra.split(';').filter_map(|kv| kv.split_once('=')) {
                    set_opt_warn(k.trim(), v.trim());
                }
            }
        }
        let _ = mpv.request_log_messages("warn");
        mpv.initialize()?;
        Self::apply_aspect_mode(&mpv, &settings.aspect_mode);
        let read = |name: &str| mpv.get_property_string(name).unwrap_or_else(|| "?".into());
        self.push_log(&format!(
            "mpv buffers ({}): demuxer-max-bytes={} back-bytes={} readahead={}s cache={}s",
            if is_multiview { "tile" } else { "primary" },
            read("demuxer-max-bytes"),
            read("demuxer-max-back-bytes"),
            read("demuxer-readahead-secs"),
            read("cache-secs"),
        ));

        if observe_events {
            let _ = mpv.observe_property(1, "time-pos", MPV_FORMAT_DOUBLE);
            let _ = mpv.observe_property(2, "pause", MPV_FORMAT_FLAG);
            let _ = mpv.observe_property(3, "video-params", MPV_FORMAT_NONE);
            let _ = mpv.observe_property(4, "audio-params", MPV_FORMAT_NONE);
            let _ = mpv.observe_property(5, "track-list", MPV_FORMAT_NONE);
            let _ = mpv.observe_property(6, "duration", MPV_FORMAT_DOUBLE);
            let _ = mpv.observe_property(7, "vo-configured", MPV_FORMAT_FLAG);
            let _ = mpv.observe_property(8, "mute", MPV_FORMAT_FLAG);
            let _ = mpv.observe_property(9, "volume", MPV_FORMAT_DOUBLE);
            let _ = mpv.observe_property(10, "video-bitrate", MPV_FORMAT_INT64);
            let _ = mpv.observe_property(11, "frame-drop-count", MPV_FORMAT_INT64);
        }

        Ok(Arc::new(mpv))
    }

    fn apply_aspect_mode(mpv: &MpvInstance, mode: &str) {
        match mode {
            "stretch" => {
                let _ = mpv.set_property_string("keepaspect", "no");
                let _ = mpv.set_property_string("panscan", "0");
                let _ = mpv.set_property_string("video-aspect-override", "-1");
            }
            "zoom" => {
                let _ = mpv.set_property_string("keepaspect", "yes");
                let _ = mpv.set_property_string("panscan", "1.0");
                let _ = mpv.set_property_string("video-aspect-override", "-1");
            }
            "16:9" => {
                let _ = mpv.set_property_string("keepaspect", "yes");
                let _ = mpv.set_property_string("panscan", "0");
                let _ = mpv.set_property_string("video-aspect-override", "16:9");
            }
            "4:3" => {
                let _ = mpv.set_property_string("keepaspect", "yes");
                let _ = mpv.set_property_string("panscan", "0");
                let _ = mpv.set_property_string("video-aspect-override", "4:3");
            }
            _ => {
                let _ = mpv.set_property_string("keepaspect", "yes");
                let _ = mpv.set_property_string("panscan", "0");
                let _ = mpv.set_property_string("video-aspect-override", "-1");
            }
        }
    }

    fn stop_timeshift_internal(&self, clear_saved_target: bool) {
        if let Some(feeder) = self.timeshift_feeder.lock().take() {
            feeder.stop();
        }
        self.live_share.set_timeshift(None);
        if let Some(buf) = self.timeshift_buffer.lock().take() {
            buf.delete();
        }
        if clear_saved_target {
            *self.timeshift_live_target.lock() = None;
        }
        let mut tel = self.telemetry.lock();
        tel.timeshift_active = false;
        tel.timeshift_buffered_sec = 0.0;
        tel.timeshift_behind_live_sec = 0.0;
    }

    pub fn play_primary(self: &Arc<Self>, target: PlayTarget) -> AppResult<()> {
        // P3-23: entry to return, with where a zap's time goes.
        let perf = tracing::info_span!(
            "perf.zap_play",
            mv_stop_ms = tracing::field::Empty,
            sync_ms = tracing::field::Empty,
            sync = tracing::field::Empty,
            ts_ms = tracing::field::Empty,
            settings_ms = tracing::field::Empty,
            state_ms = tracing::field::Empty,
            stop_prev_ms = tracing::field::Empty,
            emit_ms = tracing::field::Empty,
            queue_ms = tracing::field::Empty
        );
        let ms = |t: Instant| (t.elapsed().as_secs_f64() * 1e6).round() / 1e3;
        self.push_log(&format!("play_primary: '{}' (live={})", target.title, target.is_live));
        let t_mv = Instant::now();
        self.stop_multiview();
        perf.record("mv_stop_ms", ms(t_mv));
        let t_ts = Instant::now();
        self.stop_timeshift_internal(true);
        perf.record("ts_ms", ms(t_ts));
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let t_settings = Instant::now();
        let settings_res = self.db.get_playback_settings();
        perf.record("settings_ms", ms(t_settings));
        let settings = match settings_res {
            Ok(s) => s,
            Err(e) => {
                self.push_log(&format!("play_primary failed reading playback settings: {e}"));
                return Err(e);
            }
        };
        let Some(hwnd) = self.host_pool.ensure_primary_hwnd() else {
            let err = AppError::Player("Could not create video host window".into());
            self.push_log(&format!("play_primary failed: {err}"));
            return Err(err);
        };
        self.host_pool.set_primary_visible(true);
        let t_sync = Instant::now();
        let how = if debug_zap_sync_wait() {
            self.host_pool.sync_primary_now();
            "wait"
        } else {
            self.host_pool.sync_primary_for_play()
        };
        perf.record("sync_ms", ms(t_sync));
        perf.record("sync", how);

        let t_state = Instant::now();
        let wait_ms = {
            let mut st = self.state.lock();
            let now = Instant::now();
            let had_prev = st.target.is_some();
            if had_prev {
                st.last_closed_at = Some(now);
            }
            // The 1.5 s release gap is the "Single-Connection Slot Release" setting, which was
            // shown in Settings but never read (P1-14).
            let single_conn = target.is_single_connection_source && settings.single_connection_release;
            let gap_ms = if single_conn && had_prev {
                CONNECTION_RELEASE_MS
            } else if single_conn {
                st.last_closed_at
                    .map(|closed| CONNECTION_RELEASE_MS.saturating_sub(now.duration_since(closed).as_millis() as u64))
                    .unwrap_or(0)
            } else {
                0
            };

            st.target = Some(target.clone());
            st.active_url = target.url.clone();
            st.started_at = Some(now);
            st.last_progress_at = None;
            st.seek_grace_until = None;
            st.last_time_pos = -1.0;
            st.reconnect_attempt = 0;
            st.slot_retry_count = 0;
            st.slot_wait_started_at = None;
            st.has_played_this_session = false;
            st.refused_with_free_slot_count = 0;
            st.audio_fallback_checked = false;
            st.no_audio_notice = false;
            st.progress_since = None;
            st.resume_pos = target.start_position_sec;
            st.known_duration = 0.0;
            st.frozen_since = None;
            st.last_http_status = None;
            st.vo_error_seen = false;
            st.tls_cert_error = false;
            st.host_down = false;
            gap_ms
        };
        perf.record("state_ms", ms(t_state));

        // Stop active stream immediately outside the mutex. P3-23: both are queued on the core
        // (mpv_command_async) rather than waited for: a synchronous property set waits until
        // the core is free, and while it is still opening the previous stream that took
        // 100-140 ms per zap. The core runs queued commands in order, before the next loadfile.
        let t_prev = Instant::now();
        let prev_mpv = self.primary_mpv.lock().as_ref().map(Arc::clone);
        if let Some(mpv) = prev_mpv {
            if debug_zap_sync_wait() {
                let _ = mpv.set_property_flag("pause", false);
            } else {
                let _ = mpv.command_async(0, &["set", "pause", "no"]);
            }
            let _ = mpv.command_async(0, &["stop"]);
        }
        perf.record("stop_prev_ms", ms(t_prev));
        let t_emit = Instant::now();

        {
            let mut tel = self.telemetry.lock();
            tel.state = if wait_ms > 0 { "slot-wait".into() } else { "loading".into() };
            tel.paused = false;
            tel.channel_id = target.channel_id.clone();
            tel.title = target.title.clone();
            Self::clear_problem_fields(&mut tel);
            tel.stream_info_lines.clear();
            tel.format_label = if target.url.contains(".m3u8") {
                "HLS".into()
            } else {
                "MPEG-TS".into()
            };
            if let Some(ref cu) = target.catchup {
                tel.is_catchup = true;
                tel.catchup_channel_id = Some(cu.channel_id.clone());
                tel.catchup_start_ms = cu.prog_start_sec * 1000;
                tel.catchup_stop_ms = cu.prog_stop_sec * 1000;
                tel.catchup_offset_sec = (cu.current_base_sec - cu.prog_start_sec).max(0) as f64;
            } else {
                tel.is_catchup = false;
                tel.catchup_channel_id = None;
                tel.catchup_start_ms = 0;
                tel.catchup_stop_ms = 0;
                tel.catchup_offset_sec = 0.0;
            }
            tel.is_recording_channel = target.is_recording_channel;
            tel.reconnect_attempt = 0;
            tel.can_retry = false;
            tel.timeshift_active = false;
            tel.timeshift_buffered_sec = 0.0;
            tel.timeshift_behind_live_sec = 0.0;
        }
        self.emit_telemetry();
        perf.record("emit_ms", ms(t_emit));

        let t_queue = Instant::now();
        let queued = self.queue_start(gen, Duration::from_millis(wait_ms), hwnd, target, settings);
        perf.record("queue_ms", ms(t_queue));
        if !queued {
            return Err(AppError::Player("Player is shutting down".into()));
        }
        Ok(())
    }

    /// Plays the current target again after an error (the Retry action, P1-12). A VOD resumes
    /// where it stopped.
    pub fn retry_primary(self: &Arc<Self>) -> AppResult<()> {
        let (target, resume) = {
            let st = self.state.lock();
            (st.target.clone(), st.resume_pos)
        };
        let Some(mut target) = target else {
            return Err(AppError::Invalid("Nothing to retry".into()));
        };
        if !target.is_live {
            target.start_position_sec = resume.or(target.start_position_sec);
        }
        // Pick up a "Trust anyway" made since the failed attempt (P1-31).
        if let Some(sid) = target.source_id.as_deref() {
            if let Ok(Some(src)) = self.db.get_source_by_id(sid) {
                target.allow_insecure_tls = src.allow_insecure_tls;
            }
        }
        self.play_primary(target)
    }

    fn start_mpv_playback(
        self: &Arc<Self>,
        gen: u64,
        hwnd: isize,
        target: &PlayTarget,
        settings: &PlaybackSettings,
    ) -> AppResult<()> {
        if !is_network_connected() {
            self.push_log("Windows reports network offline; attempting stream anyway");
        }

        self.host_pool.set_primary_visible(true);
        self.host_pool.sync_primary_now();

        // Read before taking primary_mpv: telemetry comes first in the lock order (P1-04).
        let muted = self.telemetry.lock().muted;
        let (mpv, spawned_new) = {
            let mut guard = self.primary_mpv.lock();
            if self.start_is_stale(gen) {
                return Ok(());
            }
            if let Some(ref existing) = *guard {
                (Arc::clone(existing), false)
            } else {
                let created = self.create_configured_mpv(hwnd, settings, muted, true, false)?;
                *guard = Some(Arc::clone(&created));
                (created, true)
            }
        };

        if spawned_new {
            let new_loop = Self::spawn_event_loop(Arc::clone(self), Arc::clone(&mpv), gen);
            let prev = self.event_thread.lock().replace(new_loop);
            if let Some(old) = prev {
                Self::retire_event_loop(old);
            }
        }

        let ua = if !target.user_agent.trim().is_empty() {
            target.user_agent.trim()
        } else {
            crate::USER_AGENT
        };
        let _ = mpv.set_property_string("user-agent", ua);
        let _ = mpv.set_property_string("referrer", target.referrer.trim());
        let _ = mpv.set_property_string("tls-verify", if target.allow_insecure_tls { "no" } else { "yes" });

        let header_list: Vec<String> = target
            .extra_headers
            .iter()
            .filter(|(k, _)| !k.trim().is_empty())
            .map(|(k, v)| format!("{}: {}", k.trim(), v.trim()))
            .collect();
        let _ = mpv.set_property_string_list("http-header-fields", &header_list);

        if let Some(start_sec) = target.start_position_sec {
            if start_sec > 5.0 {
                let _ = mpv.set_property_string("start", &format!("{start_sec:.1}"));
            } else {
                let _ = mpv.set_property_string("start", "none");
            }
        } else {
            let _ = mpv.set_property_string("start", "none");
        }

        // A reused core keeps the previous channel's aid/sid/aspect, so a remembered "audio
        // track 2" would silence a channel with one track. Reset to the defaults the core was
        // created with, then apply this channel's remembered preferences (P1-10).
        let _ = mpv.set_property_string("aid", "auto");
        let _ = mpv.set_property_string("sid", if settings.subtitles_default_on { "auto" } else { "no" });
        Self::apply_aspect_mode(&mpv, &settings.aspect_mode);

        // Apply per-channel remembered audio/subtitle/aspect preferences
        if let Some(mem_key) = target.channel_ref.as_deref().or(target.channel_id.as_deref()) {
            let mem = self.load_channel_memory();
            let audio_pref = mem.value(mem_key, "audio", "");
            if !audio_pref.is_empty() {
                let _ = mpv.set_property_string("aid", audio_pref);
            }
            let text_pref = mem.value(mem_key, "text", "");
            if !text_pref.is_empty() {
                let _ = mpv.set_property_string("sid", text_pref);
            }
            let shape_pref = mem.value(mem_key, "shape", "");
            if !shape_pref.is_empty() {
                Self::apply_aspect_mode(&mpv, shape_pref);
            }
        }

        let retry_count = self.state.lock().reconnect_attempt;
        let ts_url = target.fallback_ts_url.as_deref().unwrap_or(&target.url);
        let hls_url = target.fallback_hls_url.as_deref().unwrap_or(&target.url);
        let resolved_url = resolve_auto_format_url(
            &target.default_format,
            target.hls_audio_fallback,
            retry_count,
            ts_url,
            hls_url,
        );
        let effective_url = if resolved_url.is_empty() {
            target.url.clone()
        } else {
            resolved_url
        };

        {
            let mut st = self.state.lock();
            st.active_url = effective_url.clone();
            st.last_http_status = None;
            st.vo_error_seen = false;
            st.tls_cert_error = false;
            st.host_down = false;
        }
        {
            let mut tel = self.telemetry.lock();
            tel.format_label = if effective_url.contains(".m3u8") {
                "HLS".into()
            } else {
                "MPEG-TS".into()
            };
        }

        if self.start_is_stale(gen) {
            return Ok(());
        }
        self.end_slot_wait();
        // A reconnect's startup is timed from its open, not from when it was scheduled.
        let reconnecting = self.telemetry.lock().state == "reconnecting";
        {
            let mut st = self.state.lock();
            st.reconnect_opened = reconnecting;
            if reconnecting {
                st.started_at = Some(Instant::now());
            }
        }
        self.push_log(&format!("Opening stream: {effective_url}"));
        mpv.command_async(gen, &["loadfile", &effective_url, "replace"])?;
        let _ = mpv.set_property_flag("pause", false);
        Ok(())
    }

    /// Moves `slot-wait` to `loading` and restarts the startup timer, so the startup limit
    /// (20 s live, 45 s VOD) measures the real open rather than never running: the watchdog skips
    /// `slot-wait`, and nothing else replaced it until the first frame (P1-09).
    fn end_slot_wait(&self) {
        let was_waiting = {
            let mut tel = self.telemetry.lock();
            if tel.state == "slot-wait" {
                tel.state = "loading".into();
                true
            } else {
                false
            }
        };
        if was_waiting {
            self.state.lock().started_at = Some(Instant::now());
            self.emit_telemetry();
        }
    }

    /// True when a playback start must not proceed: the app is shutting down or a newer
    /// generation has started (a thread released late, e.g. during shutdown, must not open a stream).
    fn start_is_stale(&self, gen: u64) -> bool {
        self.shutting_down.load(Ordering::SeqCst) || self.generation.load(Ordering::SeqCst) != gen
    }

    /// Stops an event loop without blocking the caller. The loop sees `stop` within one
    /// `wait_event` timeout (0.25 s), returns, and drops its `Arc<MpvInstance>`, which destroys
    /// the core once no one else holds it. Called from the loop's own thread, the loop exits as
    /// soon as the current handler returns. Never joins here: the caller may be the watchdog or
    /// may hold player state (P1-02).
    fn retire_event_loop(old: EventLoop) {
        old.stop.store(true, Ordering::SeqCst);
        if old.handle.thread().id() == std::thread::current().id() {
            return;
        }
        let EventLoop { handle, .. } = old;
        let _ = std::thread::Builder::new()
            .name("mpv-loop-reaper".into())
            .spawn(move || {
                let _ = handle.join();
            });
    }

    fn spawn_event_loop(
        mgr: Arc<Self>,
        mpv: Arc<MpvInstance>,
        _initial_gen: u64,
    ) -> EventLoop {
        let stop = Arc::new(AtomicBool::new(false));
        let loop_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("mpv-primary-events".into())
            .spawn(move || loop {
                if mgr.shutting_down.load(Ordering::SeqCst) || loop_stop.load(Ordering::SeqCst) {
                    break;
                }
                let ev = mpv.wait_event(0.25);
                match ev.event_id {
                    MPV_EVENT_NONE => continue,
                    MPV_EVENT_SHUTDOWN => break,
                    MPV_EVENT_LOG_MESSAGE => {
                        if let Some(info) = parse_log_message(&ev) {
                            let line = format!("[{}:{}] {}", info.prefix, info.level, info.text.trim_end());
                            mgr.push_log(&line);

                            if let Some(code) = parse_http_status_from_mpv_log(&info.text) {
                                let mut st = mgr.state.lock();
                                st.last_http_status = Some(code);
                            }
                            if is_tls_cert_error(&info.text) {
                                mgr.state.lock().tls_cert_error = true;
                            }
                            if crate::player::resilience::is_host_down_log(&info.text)
                                || crate::player::resilience::is_timeout_log(&info.text)
                            {
                                let mut st = mgr.state.lock();
                                let played = st.last_progress_at.is_some();
                                if crate::player::resilience::is_host_down_evidence(&info.text, played) {
                                    st.host_down = true;
                                }
                            }

                            let lower = info.text.to_ascii_lowercase();
                            if lower.contains("vo/gpu")
                                || lower.contains("d3d11")
                                || lower.contains("error opening/initializing the selected video_out")
                                || lower.contains("could not initialize")
                            {
                                if info.level == "error" || info.level == "fatal" {
                                    let mut st = mgr.state.lock();
                                    st.vo_error_seen = true;
                                }
                                // Every VO in the list failed: step down now instead of waiting
                                // for the 10 s frozen-frame check. Safe from the event loop
                                // because the restart only queues on the executor (P1-03).
                                if info.level == "fatal"
                                    && lower.contains("error opening/initializing the selected video_out")
                                    && mgr.vo_fallback_level.load(Ordering::SeqCst) < 2
                                {
                                    mgr.trigger_vo_fallback_restart("Video output failed to initialize");
                                }
                            }
                        }
                    }
                    MPV_EVENT_PROPERTY_CHANGE => {
                        if let Some(prop) = parse_property_change(&ev) {
                            mgr.handle_property_change(&mpv, prop.name, prop.value);
                        }
                    }
                    MPV_EVENT_SEEK => {
                        let mut st = mgr.state.lock();
                        st.seek_grace_until = Some(Instant::now() + Duration::from_secs(SEEK_GRACE_SEC));
                    }
                    MPV_EVENT_FILE_LOADED
                    | MPV_EVENT_VIDEO_RECONFIG
                    | MPV_EVENT_AUDIO_RECONFIG
                    | MPV_EVENT_PLAYBACK_RESTART => {
                        // Only a load or a playback restart starts playback. Output reconfigs
                        // also fire while mpv unloads the previous or a finished file, so they
                        // must not turn `ended` (or `loading`, `error`...) into `playing`, and
                        // must not start the stall and frozen-frame timers for a stream that has
                        // not loaded yet (P1-07).
                        let starts_playback =
                            matches!(ev.event_id, MPV_EVENT_FILE_LOADED | MPV_EVENT_PLAYBACK_RESTART);
                        let cur_state = mgr.telemetry.lock().state.clone();
                        let publish_state = if starts_playback {
                            "playing".to_owned()
                        } else {
                            match metadata_refresh_state(&cur_state) {
                                Some(s) => s.to_owned(),
                                None => continue,
                            }
                        };
                        let counts_as_progress = starts_playback || reconfig_counts_as_progress(&cur_state);
                        if counts_as_progress {
                            let mut st = mgr.state.lock();
                            st.last_progress_at = Some(Instant::now());
                            st.frozen_since = None;
                        }
                        let vo_ok = mpv.get_property_flag("vo-configured").unwrap_or(false);
                        mgr.host_pool.set_primary_visible(true);
                        mgr.host_pool.sync_primary_to_parent();
                        mgr.host_pool.set_primary_rendering_active(vo_ok);

                        if !vo_ok && counts_as_progress {
                            let v_codec = mpv.get_property_string("video-codec").unwrap_or_default();
                            let a_codec = mpv.get_property_string("audio-codec-name").unwrap_or_default();
                            if !v_codec.is_empty() && !a_codec.is_empty() && mgr.vo_fallback_level.load(Ordering::SeqCst) < 2 {
                                mgr.state.lock().vo_error_seen = true;
                            }
                        }

                        mgr.refresh_telemetry_from_mpv(&mpv, &publish_state);
                    }
                    MPV_EVENT_END_FILE => {
                        if mgr.shutting_down.load(Ordering::SeqCst) {
                            break;
                        }
                        let end_info = parse_end_file(&ev);
                        let reason = end_info.map(|e| e.reason).unwrap_or(MPV_END_FILE_REASON_STOP);
                        match reason {
                            MPV_END_FILE_REASON_STOP | MPV_END_FILE_REASON_QUIT | MPV_END_FILE_REASON_REDIRECT => {
                                // Intentional stop/replace/redirect; never reconnect.
                                continue;
                            }
                            MPV_END_FILE_REASON_EOF | MPV_END_FILE_REASON_ERROR => {
                                let is_vod = {
                                    let st = mgr.state.lock();
                                    st.target.as_ref().map(|t| !t.is_live).unwrap_or(false)
                                };
                                let premature = is_vod && reason == MPV_END_FILE_REASON_EOF && {
                                    let st = mgr.state.lock();
                                    vod_eof_is_premature(st.last_time_pos, st.known_duration)
                                };
                                if premature {
                                    mgr.push_log("VOD stream ended before the end of the movie; treating it as a dropped connection");
                                    mgr.handle_stream_failure("Stream ended early", 0);
                                    continue;
                                }
                                if is_vod && reason == MPV_END_FILE_REASON_EOF {
                                    mgr.push_log("VOD playback reached end of file");
                                    {
                                        // Terminal: nothing is loaded any more, so no startup, stall
                                        // or frozen-frame timer may run (P1-07).
                                        let mut st = mgr.state.lock();
                                        st.started_at = None;
                                        st.last_progress_at = None;
                                        st.frozen_since = None;
                                        st.seek_grace_until = None;
                                    }
                                    {
                                        let mut tel = mgr.telemetry.lock();
                                        tel.state = "ended".into();
                                        tel.paused = false;
                                        Self::clear_problem_fields(&mut tel);
                                    }
                                    mgr.emit_telemetry();
                                    continue;
                                }
                                let err_code = end_info.map(|e| e.error).unwrap_or(0);
                                let reason_str = if reason == MPV_END_FILE_REASON_EOF {
                                    "Stream ended (EOF)"
                                } else {
                                    "Stream playback error"
                                };
                                mgr.handle_stream_failure(reason_str, err_code);
                            }
                            _ => continue,
                        }
                    }
                    _ => {}
                }
            })
            .expect("failed to spawn the mpv event-loop thread");
        EventLoop { handle, stop }
    }

    fn handle_property_change(&self, mpv: &MpvInstance, name: String, value: PropertyChangeValue) {
        match name.as_str() {
            "time-pos" => {
                if let PropertyChangeValue::Double(pos) = value {
                    let now = Instant::now();
                    let mut answered_url = None;
                    {
                        let mut st = self.state.lock();
                        if (pos - st.last_time_pos).abs() > 0.01 {
                            st.last_time_pos = pos;
                            st.last_progress_at = Some(now);
                            if st.progress_since.is_none() {
                                st.progress_since = Some(now);
                                answered_url = Some(st.active_url.clone());
                            }
                            if pos > 0.5 {
                                st.has_played_this_session = true;
                                st.resume_pos = Some(pos);
                            }
                        }
                    }
                    // The stream's server answered: clear its connection-failure record (P4-13).
                    if let Some(url) = answered_url {
                        crate::net::host_guard::record_for_url(&url, crate::net::host_guard::Outcome::Answered);
                    }
                    let base_offset_sec = {
                        let st = self.state.lock();
                        st.target
                            .as_ref()
                            .and_then(|t| t.catchup.as_ref())
                            .map(|cu| (cu.current_base_sec - cu.prog_start_sec).max(0) as f64)
                    };
                    {
                        let mut tel = self.telemetry.lock();
                        tel.time_pos = pos;
                        if let Some(base_off) = base_offset_sec {
                            tel.catchup_offset_sec = base_off + pos.max(0.0);
                        }
                    }
                    let should_emit = {
                        let mut last = self.last_time_pos_emit.lock();
                        match *last {
                            Some(t) if now.duration_since(t).as_millis() < TIME_POS_EMIT_THROTTLE_MS => false,
                            _ => {
                                *last = Some(now);
                                true
                            }
                        }
                    };
                    if should_emit {
                        self.emit_telemetry();
                    }
                }
            }
            "pause" => {
                if let PropertyChangeValue::Flag(paused) = value {
                    let mut tel = self.telemetry.lock();
                    tel.paused = paused;
                    if tel.state == "playing" || tel.state == "paused" {
                        tel.state = if paused { "paused".into() } else { "playing".into() };
                    }
                    drop(tel);
                    self.emit_telemetry();
                }
            }
            "mute" => {
                if let PropertyChangeValue::Flag(muted) = value {
                    self.telemetry.lock().muted = muted;
                    self.emit_telemetry();
                }
            }
            "volume" => {
                if let PropertyChangeValue::Double(vol) = value {
                    self.telemetry.lock().volume = vol.round() as i32;
                    self.emit_telemetry();
                }
            }
            "duration" => {
                if let PropertyChangeValue::Double(dur) = value {
                    self.telemetry.lock().duration = dur;
                    self.emit_telemetry();
                }
            }
            "vo-configured" => {
                if let PropertyChangeValue::Flag(configured) = value {
                    self.host_pool.set_primary_rendering_active(configured);
                    let active_vo = mpv.get_property_string("current-vo").unwrap_or_default();
                    let hwdec = mpv.get_property_string("hwdec-current").unwrap_or_default();
                    self.push_log(&format!(
                        "vo-configured={configured} (vo={active_vo}, hwdec={hwdec})"
                    ));
                    {
                        let mut tel = self.telemetry.lock();
                        tel.vo_configured = configured;
                        tel.active_vo = active_vo;
                    }
                    self.emit_telemetry();
                }
            }
            "video-bitrate" => {
                if let PropertyChangeValue::Int64(br) = value {
                    let mut tel = self.telemetry.lock();
                    tel.video_bitrate = br;
                    Self::update_stream_info_lines(&mut tel);
                    drop(tel);
                    self.emit_telemetry();
                }
            }
            "frame-drop-count" => {
                if let PropertyChangeValue::Int64(dropped) = value {
                    let mut tel = self.telemetry.lock();
                    tel.dropped_frames = dropped;
                    Self::update_stream_info_lines(&mut tel);
                    drop(tel);
                    self.emit_telemetry();
                }
            }
            "video-params" | "audio-params" | "track-list" => {
                let cur_state = self.telemetry.lock().state.clone();
                if let Some(target_state) = metadata_refresh_state(&cur_state) {
                    self.refresh_telemetry_from_mpv(mpv, target_state);
                }
            }
            _ => {}
        }
    }

    fn update_stream_info_lines(tel: &mut PlayerTelemetry) {
        let channels_num: i32 = match tel.audio_channels.as_str() {
            "5.1" => 6,
            "7.1" => 8,
            "Stereo" => 2,
            "Mono" => 1,
            other => other.parse::<i32>().unwrap_or(0),
        };
        tel.stream_info_lines = format_stream_info_lines(&StreamInfoInput {
            width: tel.width,
            height: tel.height,
            fps: tel.fps,
            video_codec: tel.video_codec.clone(),
            video_bitrate: tel.video_bitrate,
            audio_codec: tel.audio_codec.clone(),
            channels: channels_num,
            bandwidth: tel.bandwidth,
            dropped: tel.dropped_frames,
        });
    }

    fn refresh_telemetry_from_mpv(&self, mpv: &MpvInstance, state_name: &str) {
        let v_codec = mpv.get_property_string("video-codec").unwrap_or_default();
        let a_codec = mpv.get_property_string("audio-codec-name").unwrap_or_default();
        let width = mpv.get_property_i64("width").unwrap_or(0);
        let height = mpv.get_property_i64("height").unwrap_or(0);
        let fps = mpv
            .get_property_f64("estimated-vf-fps")
            .or_else(|| mpv.get_property_f64("container-fps"))
            .unwrap_or(0.0);
        let hwdec = mpv.get_property_string("hwdec-current").unwrap_or_default();
        let a_ch = mpv.get_property_string("audio-params/channel-count").unwrap_or_default();
        let time_pos = mpv.get_property_f64("time-pos").unwrap_or(0.0);
        let duration = mpv.get_property_f64("duration").unwrap_or(0.0);
        let paused = mpv.get_property_flag("pause").unwrap_or(false);
        let muted = mpv.get_property_flag("mute").unwrap_or(false);
        let volume = mpv
            .get_property_f64("volume")
            .map(|v| v.round() as i32)
            .unwrap_or(100);
        let video_bitrate = mpv.get_property_i64("video-bitrate").unwrap_or(0);
        let bandwidth = mpv.get_property_i64("cache-speed").unwrap_or(0);
        let dropped_frames = mpv.get_property_i64("frame-drop-count").unwrap_or(0);
        let vo_configured = mpv.get_property_flag("vo-configured").unwrap_or(false);
        let active_vo = mpv.get_property_string("current-vo").unwrap_or_default();

        let tracks = Self::read_tracks(mpv);

        // Read state before locking telemetry: state comes first in the lock order, and
        // toggle_pause takes state then telemetry (P1-04).
        let (catchup_base_off, no_audio_notice) = {
            let mut st = self.state.lock();
            if duration > 0.0 {
                st.known_duration = duration;
            }
            let off = st
                .target
                .as_ref()
                .and_then(|t| t.catchup.as_ref())
                .map(|cu| (cu.current_base_sec - cu.prog_start_sec).max(0) as f64);
            (off, st.no_audio_notice)
        };
        {
            let mut tel = self.telemetry.lock();
            tel.state = if paused && state_name == "playing" {
                "paused".into()
            } else {
                state_name.into()
            };
            if state_name == "playing" {
                if no_audio_notice {
                    Self::apply_problem_fields(&mut tel, "unplayable", NO_AUDIO_MESSAGE);
                } else {
                    Self::clear_problem_fields(&mut tel);
                }
            }
            tel.video_codec = v_codec;
            tel.audio_codec = a_codec;
            tel.width = width;
            tel.height = height;
            tel.fps = fps;
            tel.hwdec = hwdec;
            tel.audio_channels = match a_ch.as_str() {
                "6" => "5.1".into(),
                "8" => "7.1".into(),
                "2" => "Stereo".into(),
                "1" => "Mono".into(),
                other => other.into(),
            };
            tel.time_pos = time_pos;
            if let Some(base_off) = catchup_base_off {
                tel.catchup_offset_sec = base_off + time_pos.max(0.0);
            }
            tel.duration = duration;
            tel.paused = paused;
            tel.muted = muted;
            tel.volume = volume;
            tel.tracks = tracks;
            tel.video_bitrate = video_bitrate;
            tel.bandwidth = bandwidth;
            tel.dropped_frames = dropped_frames;
            tel.vo_configured = vo_configured;
            tel.active_vo = active_vo;
            Self::update_stream_info_lines(&mut tel);
        }
        self.emit_telemetry();
    }

    fn read_tracks(mpv: &MpvInstance) -> Vec<TrackInfo> {
        let count = mpv
            .get_property_i64("track-list/count")
            .unwrap_or(0)
            .clamp(0, 32) as usize;
        let mut out = Vec::new();
        for i in 0..count {
            let kind = mpv
                .get_property_string(&format!("track-list/{i}/type"))
                .unwrap_or_default();
            if kind != "audio" && kind != "sub" {
                continue;
            }
            let id = mpv
                .get_property_i64(&format!("track-list/{i}/id"))
                .unwrap_or(0);
            let title = mpv
                .get_property_string(&format!("track-list/{i}/title"))
                .unwrap_or_default();
            let lang = mpv
                .get_property_string(&format!("track-list/{i}/lang"))
                .unwrap_or_default();
            let codec = mpv
                .get_property_string(&format!("track-list/{i}/codec"))
                .unwrap_or_default();
            let selected = mpv
                .get_property_flag(&format!("track-list/{i}/selected"))
                .unwrap_or(false);
            out.push(TrackInfo {
                id,
                kind,
                title,
                lang,
                codec,
                selected,
            });
        }
        out
    }

    fn spawn_watchdog(mgr: Arc<Self>) {
        let _ = std::thread::Builder::new().name("player-watchdog".into()).spawn(move || {
            // When "behind live" was last published while paused in timeshift (P4-09).
            let mut paused_tick: Option<Instant> = None;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                if mgr.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                let mpv_opt = mgr.primary_mpv.lock().as_ref().map(Arc::clone);
                let Some(mpv) = mpv_opt else {
                    continue;
                };

                let (cur_state, paused, v_codec, a_codec, tel_vo_configured) = {
                    let tel = mgr.telemetry.lock();
                    (
                        tel.state.clone(),
                        tel.paused,
                        tel.video_codec.clone(),
                        tel.audio_codec.clone(),
                        tel.vo_configured,
                    )
                };
                let reconnect_opened = mgr.state.lock().reconnect_opened;
                if watchdog_skips(&cur_state, reconnect_opened) {
                    continue;
                }

                // Own statement: the timeshift_buffer guard must not live on while telemetry is
                // locked below (leaf lock, P1-04).
                let timeshift_buf = mgr.timeshift_buffer.lock().as_ref().map(Arc::clone);
                if let Some(buf) = timeshift_buf {
                    let dur_sec = (buf.duration_ms() as f64) / 1000.0;
                    let edge_sec = (buf.live_edge_ms() as f64) / 1000.0;
                    let now = Instant::now();
                    let paused = {
                        let mut tel = mgr.telemetry.lock();
                        let paused = tel.timeshift_active && tel.paused;
                        if tel.timeshift_active {
                            tel.timeshift_buffered_sec = dur_sec;
                            let measured = (edge_sec - tel.time_pos).max(0.0);
                            tel.timeshift_behind_live_sec = match paused_tick {
                                Some(prev) if paused => behind_live_while_paused(tel.timeshift_behind_live_sec, measured, now - prev),
                                _ => measured,
                            };
                        }
                        paused
                    };
                    paused_tick = paused.then_some(now);
                    // Paused, mpv reports nothing and "behind live" would stand still (P4-09).
                    if paused {
                        mgr.emit_telemetry();
                    }
                }

                let mut trigger_reconnect: Option<&'static str> = None;
                let mut trigger_vo_fallback = false;
                let mut trigger_hls_fallback: Option<(PlayTarget, String)> = None;
                let mut trigger_no_audio = false;
                let mut reset_reconnect_telemetry = false;

                {
                    let mut st = mgr.state.lock();
                    let now = Instant::now();
                    let is_live = st.target.as_ref().map_or(false, |t| t.is_live);
                    let in_seek_grace = st.seek_grace_until.map_or(false, |until| now < until);

                    if let Some(started) = st.started_at {
                        // 30 s of uninterrupted progress since the latest (re)start restores the
                        // full reconnect budget (P1-12).
                        let progressing = st.last_progress_at.map_or(false, |p| now.duration_since(p).as_secs() < 3);
                        if progressing
                            && st.progress_since.map_or(false, |p| now.duration_since(p).as_secs() >= HEALTHY_RESET_SEC)
                            && (st.reconnect_attempt > 0 || st.slot_retry_count > 0)
                        {
                            st.reconnect_attempt = 0;
                            st.slot_retry_count = 0;
                            st.slot_wait_started_at = None;
                            reset_reconnect_telemetry = true;
                        }

                        // 4 s silent-audio check (P1-11): switch from MPEG-TS to the HLS
                        // alternative once per channel; if HLS has no audio either, say so and keep
                        // the picture playing instead of switching again.
                        if !st.audio_fallback_checked
                            && st.last_progress_at.is_some()
                            && now.duration_since(started).as_secs() >= AUDIO_CHECK_DELAY_SEC
                        {
                            st.audio_fallback_checked = true;
                            if !v_codec.is_empty() && a_codec.is_empty() {
                                if let Some(ref t) = st.target {
                                    match silent_audio_action(
                                        t.hls_audio_fallback,
                                        t.fallback_hls_url.as_deref(),
                                        &st.active_url,
                                    ) {
                                        SilentAudioAction::SwitchToHls(url) => {
                                            trigger_hls_fallback = Some((t.clone(), url));
                                        }
                                        SilentAudioAction::ReportNoAudio => {
                                            st.no_audio_notice = true;
                                            trigger_no_audio = true;
                                        }
                                        SilentAudioAction::Ignore => {}
                                    }
                                }
                            }
                        }

                        // Frozen-frame / missing-VO check after 3s
                        if !paused && !in_seek_grace && now.duration_since(started).as_secs() >= 3 {
                            let vf_fps = mpv.get_property_f64("estimated-vf-fps").unwrap_or(0.0);
                            let vo_ok = mpv.get_property_flag("vo-configured").unwrap_or(tel_vo_configured);
                            let symptom = frozen_frame_symptom(
                                &v_codec,
                                vo_ok,
                                vf_fps,
                                mgr.vo_fallback_level.load(Ordering::SeqCst),
                            );
                            match symptom {
                                Some(action) if st.last_progress_at.is_some() => {
                                    let since = *st.frozen_since.get_or_insert(now);
                                    if now.duration_since(since).as_secs() >= FROZEN_FRAME_WATCHDOG_SEC {
                                        st.frozen_since = None;
                                        match action {
                                            FrozenFrameAction::VoFallback => trigger_vo_fallback = true,
                                            FrozenFrameAction::Reconnect => {
                                                trigger_reconnect = Some("Video frame frozen")
                                            }
                                        }
                                    }
                                }
                                _ => st.frozen_since = None,
                            }
                        }
                    }

                    if !paused && !in_seek_grace && trigger_reconnect.is_none() && !trigger_vo_fallback {
                        if let Some(last_prog) = st.last_progress_at {
                            let stall_limit = if is_live {
                                STALL_LIVE_WATCHDOG_SEC
                            } else {
                                STALL_VOD_WATCHDOG_SEC
                            };
                            if now.duration_since(last_prog).as_secs() >= stall_limit {
                                trigger_reconnect = Some("Stream stalled");
                            }
                        } else if let Some(started) = st.started_at {
                            let startup_limit = if is_live {
                                STARTUP_LIVE_WATCHDOG_SEC
                            } else {
                                STARTUP_VOD_WATCHDOG_SEC
                            };
                            if now.duration_since(started).as_secs() >= startup_limit {
                                trigger_reconnect = Some(STARTUP_TIMEOUT_REASON);
                            }
                        }
                    }
                }

                if let Some((mut t, hls_url)) = trigger_hls_fallback {
                    mgr.push_log("No decodable audio on MPEG-TS; switching this channel to HLS (once)");
                    if let Some(ref cid) = t.channel_id {
                        let _ = mgr.db.set_channel_hls_fallback(cid, true);
                    }
                    t.url = hls_url;
                    t.hls_audio_fallback = true;
                    t.default_format = "m3u8".into();
                    let _ = mgr.play_primary(t);
                    continue;
                }

                if reset_reconnect_telemetry {
                    mgr.telemetry.lock().reconnect_attempt = 0;
                    mgr.emit_telemetry();
                }

                if trigger_no_audio {
                    mgr.push_log("No decodable audio on the HLS stream either; not switching again");
                    {
                        let mut tel = mgr.telemetry.lock();
                        Self::apply_problem_fields(&mut tel, "unplayable", NO_AUDIO_MESSAGE);
                    }
                    mgr.emit_telemetry();
                }

                if trigger_vo_fallback {
                    mgr.trigger_vo_fallback_restart("Video output failed to initialize");
                    continue;
                }

                if let Some(reason) = trigger_reconnect {
                    // A startup that never opened its stream: the server took the connection and
                    // sent nothing back. mpv's own timeout doesn't cover that wait, so this is the
                    // only sign of a hung server: one failure for its breaker (Sprint 13).
                    if startup_never_opened(reason, mpv.get_property_string("file-format").as_deref()) {
                        mgr.push_log("Nothing came back from the server; counting it as not answering");
                        mgr.state.lock().host_down = true;
                    }
                    mgr.handle_playback_stall(reason);
                    continue;
                }
            }
        });
    }

    /// Steps the VO fallback level and queues the restart on the executor. Safe to call from any
    /// thread, including the mpv event loop and the watchdog: it never blocks (P1-03).
    fn trigger_vo_fallback_restart(self: &Arc<Self>, reason: &str) {
        let gen = self.generation.load(Ordering::SeqCst);
        let marker = gen + 1;
        if self.pending_vo_restart.swap(marker, Ordering::SeqCst) == marker {
            self.push_log(&format!("{reason}; VO fallback restart already pending"));
            return;
        }
        let prev_level = self.vo_fallback_level.fetch_add(1, Ordering::SeqCst);
        let next_level = prev_level + 1;
        self.push_log(&format!("{reason}; stepping VO fallback to level {next_level}"));
        if self.commands.send(PlayerCommand::RestartWithVoLevel { gen }).is_err() {
            let _ = self.pending_vo_restart.compare_exchange(marker, 0, Ordering::SeqCst, Ordering::SeqCst);
        }
    }

    /// Runs on the restart executor: tears down the primary core (P1-02 pattern, no join) and
    /// starts the target again, so the new core is created with the new VO level.
    fn execute_vo_restart(self: &Arc<Self>, gen: u64) {
        self.restart_primary_with_vo_level(gen);
        let marker = gen + 1;
        let _ = self.pending_vo_restart.compare_exchange(marker, 0, Ordering::SeqCst, Ordering::SeqCst);
    }

    fn restart_primary_with_vo_level(self: &Arc<Self>, gen: u64) {
        if self.start_is_stale(gen) {
            return;
        }
        let target_opt = self.state.lock().target.clone();
        let Some(target) = target_opt else {
            return;
        };

        // Tear down primary_mpv outside lock so next start creates with new VO options
        let old_mpv = self.primary_mpv.lock().take();
        if let Some(m) = old_mpv {
            let _ = m.command_async(0, &["stop"]);
            m.wakeup();
        }
        let old_loop = self.event_thread.lock().take();
        if let Some(old) = old_loop {
            Self::retire_event_loop(old);
        }

        if self.start_is_stale(gen) {
            return;
        }
        // The new core cannot take timeshift up where it was: live plays, and timeshift stops
        // instead of running on behind it (found in Sprint 10).
        if self.telemetry.lock().timeshift_active {
            self.push_log("Timeshift stopped for the video output restart; playing live");
            self.stop_timeshift_internal(true);
            self.emit_telemetry();
        }
        if let Ok(settings) = self.db.get_playback_settings() {
            if let Some(hwnd) = self.host_pool.ensure_primary_hwnd() {
                let _ = self.start_mpv_playback(gen, hwnd, &target, &settings);
            }
        }
    }

    /// The watchdog saw no progress, or a frozen frame: mpv still has the stream open.
    fn handle_playback_stall(self: &Arc<Self>, reason: &str) {
        if self.telemetry.lock().timeshift_active {
            self.handle_timeshift_failure(reason, true);
        } else {
            self.handle_stream_failure(reason, 0);
        }
    }

    /// A failure while timeshift plays. mpv has the local buffer open, so the live reconnect
    /// must not load the channel behind timeshift's back: that left the feeder's connection
    /// open next to live's and the "Timeshift" badge on while live played (found in Sprint 10).
    /// Far behind live, with the buffer still filling, playback is sought where it was;
    /// otherwise timeshift stops and live plays again.
    fn handle_timeshift_failure(self: &Arc<Self>, reason: &str, file_open: bool) {
        let (vo_err, attempt, stalled_sec) = {
            let mut st = self.state.lock();
            // The buffer's own local server, not the provider's: no failure for a breaker.
            st.host_down = false;
            let moved = st.last_progress_at.or(st.started_at);
            (st.vo_error_seen, st.reconnect_attempt + 1, moved.map_or(0.0, |t| t.elapsed().as_secs_f64()))
        };
        if vo_err && self.vo_fallback_level.load(Ordering::SeqCst) < 2 {
            self.trigger_vo_fallback_restart(reason);
            return;
        }
        let (time_pos, behind) = {
            let tel = self.telemetry.lock();
            (tel.time_pos, tel.timeshift_behind_live_sec)
        };
        let buffer_open = self.timeshift_buffer.lock().as_ref().is_some_and(|b| !b.is_closed());
        let mpv = self.primary_mpv.lock().as_ref().map(Arc::clone);
        match (timeshift_recovery(file_open, buffer_open, behind, stalled_sec, attempt), mpv) {
            (TimeshiftRecovery::SeekInPlace, Some(mpv)) => {
                {
                    let mut st = self.state.lock();
                    let now = Instant::now();
                    st.reconnect_attempt = attempt;
                    st.started_at = Some(now);
                    st.last_progress_at = None;
                    st.progress_since = None;
                    st.frozen_since = None;
                    st.seek_grace_until = Some(now + Duration::from_secs(TIMESHIFT_SEEK_GRACE_SEC));
                }
                self.push_log(&format!(
                    "{reason} in timeshift, {behind:.0}s behind live; seeking to {time_pos:.1}s to restart playback there (attempt {attempt} of {TIMESHIFT_SEEK_RETRIES})"
                ));
                let _ = mpv.command_async(0, &["seek", &format!("{:.1}", time_pos.max(0.0)), "absolute"]);
            }
            _ => {
                self.push_log(&format!(
                    "{reason} in timeshift ({behind:.0}s behind live, {stalled_sec:.0}s without progress); stopping timeshift and returning to live"
                ));
                let saved = self.timeshift_live_target.lock().take();
                self.stop_timeshift_internal(true);
                match saved {
                    Some(target) => {
                        if let Err(e) = self.play_primary(target) {
                            self.push_log(&format!("Could not return to live: {e}"));
                            self.fail_retryable("streamDropped", reason);
                        }
                    }
                    None => {
                        self.emit_telemetry();
                        self.schedule_reconnect(reason);
                    }
                }
            }
        }
    }

    fn handle_stream_failure(self: &Arc<Self>, reason: &str, _err_code: i32) {
        if self.telemetry.lock().timeshift_active {
            self.handle_timeshift_failure(reason, false);
            return;
        }
        let gen = self.generation.load(Ordering::SeqCst);
        let (target_opt, http_status, vo_err, has_played, refused_count, slot_retry, slot_elapsed, tls_cert_error) = {
            let mut st = self.state.lock();
            // The connection never reached the server: one failure for its breaker (P4-13).
            if std::mem::take(&mut st.host_down) {
                let url = if st.active_url.is_empty() {
                    st.target.as_ref().map(|t| t.url.clone()).unwrap_or_default()
                } else {
                    st.active_url.clone()
                };
                crate::net::host_guard::record_for_url(&url, crate::net::host_guard::Outcome::HostDown);
            }
            let Some(t) = st.target.clone() else {
                return;
            };
            let now = Instant::now();
            let elapsed = st
                .slot_wait_started_at
                .map(|s| now.duration_since(s).as_secs())
                .unwrap_or(0);
            (
                Some(t),
                st.last_http_status.unwrap_or(0),
                st.vo_error_seen,
                st.has_played_this_session,
                st.refused_with_free_slot_count,
                st.slot_retry_count,
                elapsed,
                st.tls_cert_error,
            )
        };

        let Some(target) = target_opt else {
            return;
        };

        // VO fallback if D3D11/VO error occurred
        if vo_err && self.vo_fallback_level.load(Ordering::SeqCst) < 2 {
            self.trigger_vo_fallback_restart(reason);
            return;
        }

        // Untrusted certificate: retrying cannot help. The UI offers "Trust anyway" for the
        // source (P1-31).
        if tls_cert_error {
            self.push_log(&format!("{reason} (certificate not trusted); not retrying"));
            self.set_problem_telemetry("error", "certUntrusted", "This server's certificate is not trusted");
            {
                let mut tel = self.telemetry.lock();
                tel.problem_source_id = target.source_id.clone().unwrap_or_default();
            }
            self.emit_telemetry();
            return;
        }

        // HTTP 406 fast-fail
        if http_status == 406 {
            self.push_log(&format!("{reason} (HTTP 406 channel refused)"));
            self.set_problem_telemetry("error", "channelRefused", "Server refused channel (HTTP 406)");
            self.emit_telemetry();
            return;
        }

        // HTTP 404/410: the channel does not exist (any more). Retrying cannot help, and a
        // live reconnect loop would hammer the server for ever (P1-13).
        if matches!(http_status, 404 | 410) {
            // P4-21: a movie with copies in other sources moves to the next one instead.
            if !target.is_live && !target.fallback_sources.is_empty() {
                self.fall_back_to_next_source(gen, &target, http_status, has_played, reason);
                return;
            }
            self.push_log(&format!("{reason} (HTTP {http_status}); not retrying"));
            self.set_problem_telemetry("error", "channelRefused", &not_found_message(target.is_live, http_status));
            self.emit_telemetry();
            return;
        }

        // HTTP 401/403/429 provider connection check & busy-slot retry
        if matches!(http_status, 401 | 403 | 429) {
            if let Some(ref source_id) = target.source_id {
                if let Ok(Some(SourceCredentials::Xtream(creds))) =
                    vault::load_source_credentials(source_id)
                {
                    let mgr = Arc::clone(self);
                    let target_clone = target.clone();
                    let reason_owned = reason.to_string();
                    tauri::async_runtime::spawn(async move {
                        let (provider_status, detail) = check_provider_status(
                            &mgr.http,
                            &creds,
                            &target_clone.user_agent,
                            &target_clone.referrer,
                        )
                        .await;
                        if mgr.generation.load(Ordering::SeqCst) != gen
                            || mgr.shutting_down.load(Ordering::SeqCst)
                        {
                            return;
                        }
                        let mut next_refused = refused_count;
                        if provider_status == "free" {
                            next_refused += 1;
                        }
                        let in_own_window = has_played && slot_elapsed < 480;
                        let decision = decide_busy_slot_retry(
                            http_status,
                            provider_status,
                            in_own_window,
                            has_played,
                            next_refused,
                            slot_retry,
                            slot_elapsed,
                        );

                        match decision {
                            SlotRetryDecision::FastFail(kind) => {
                                mgr.push_log(&format!(
                                    "Provider status={provider_status} ({detail}); fast-fail={kind}"
                                ));
                                mgr.set_problem_telemetry("error", kind, &reason_owned);
                                mgr.emit_telemetry();
                            }
                            SlotRetryDecision::Exhausted => {
                                mgr.push_log("Busy-slot retries exhausted");
                                mgr.fail_retryable(busy_kind(provider_status), &reason_owned);
                            }
                            SlotRetryDecision::RetryAfterSec {
                                delay_sec,
                                is_reconnecting,
                            } => {
                                // Busy-slot waits spend the same reconnect budget (P1-12).
                                let attempt = {
                                    let mut st = mgr.state.lock();
                                    st.reconnect_attempt += 1;
                                    st.reconnect_attempt
                                };
                                if attempt > RECONNECT_MAX_ATTEMPTS {
                                    mgr.push_log("Busy-slot retries exhausted (reconnect budget spent)");
                                    mgr.fail_retryable(busy_kind(provider_status), &reason_owned);
                                    return;
                                }
                                {
                                    let mut st = mgr.state.lock();
                                    st.slot_retry_count += 1;
                                    if st.slot_wait_started_at.is_none() {
                                        st.slot_wait_started_at = Some(Instant::now());
                                    }
                                    st.refused_with_free_slot_count = next_refused;
                                    st.last_progress_at = None;
                                    st.started_at = Some(Instant::now());
                                }
                                let tel_state = if is_reconnecting {
                                    "reconnecting"
                                } else {
                                    "slot-wait"
                                };
                                mgr.push_log(&format!(
                                    "Busy slot (HTTP {http_status}, status={provider_status}); retrying in {delay_sec}s"
                                ));
                                mgr.set_problem_telemetry(
                                    tel_state,
                                    busy_kind(provider_status),
                                    &format!("{reason_owned} — retrying in {delay_sec}s (attempt {attempt} of {RECONNECT_MAX_ATTEMPTS})"),
                                );
                                mgr.telemetry.lock().reconnect_attempt = attempt;
                                mgr.emit_telemetry();

                                if let (Ok(settings), Some(hwnd)) =
                                    (mgr.db.get_playback_settings(), mgr.host_pool.ensure_primary_hwnd())
                                {
                                    mgr.queue_start(gen, Duration::from_secs(delay_sec), hwnd, target_clone, settings);
                                }
                            }
                        }
                    });
                    return;
                }
            }
        }

        let auto_reconnect = self
            .db
            .get_playback_settings()
            .map(|s| s.auto_reconnect)
            .unwrap_or(true);
        if should_reconnect(has_played, auto_reconnect) {
            self.schedule_reconnect(reason);
        } else {
            let kind = if !is_network_connected() {
                "networkOffline"
            } else {
                "streamDropped"
            };
            let why = if has_played { "auto-reconnect is off" } else { "the stream never started" };
            self.push_log(&format!("{reason}; not reconnecting ({why})"));
            self.fail_retryable(kind, reason);
        }
    }

    /// P4-21: the movie's server says it doesn't exist; plays the next copy from another source,
    /// from where this one was (its start position if it never played). Each copy is tried once:
    /// the next one carries only the copies after it, so a title whose copies all fail ends in the
    /// usual error after one attempt each. Runs off the event loop's thread, and only if nothing
    /// else was played meanwhile.
    fn fall_back_to_next_source(self: &Arc<Self>, gen: u64, failed: &PlayTarget, http_status: u16, has_played: bool, reason: &str) {
        let mut rest = failed.fallback_sources.clone();
        let next = rest.remove(0);
        let mut target = next.target;
        target.fallback_sources = rest;
        let resume = self.state.lock().resume_pos;
        target.start_position_sec = if has_played { resume.or(failed.start_position_sec) } else { failed.start_position_sec };
        let from = failed.source_id.clone().unwrap_or_default();
        let remaining = target.fallback_sources.len();
        self.push_log(&format!(
            "{reason} (HTTP {http_status}) from source {from}; playing the same movie from source {} ({remaining} more to try)",
            next.source_id
        ));
        {
            let mut tel = self.telemetry.lock();
            tel.state = "loading".into();
            Self::apply_problem_fields(&mut tel, "", "");
        }
        self.emit_telemetry();
        let _ = self.app.emit(
            "vod-source-fallback",
            VodSourceFallback {
                from_source_id: from,
                to_source_id: next.source_id.clone(),
                to_vod_id: next.vod_id.clone(),
                http_status,
                remaining,
            },
        );
        let mgr = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("vod-source-fallback".into()).spawn(move || {
            if mgr.start_is_stale(gen) {
                return;
            }
            if let Err(e) = mgr.play_primary(target) {
                mgr.push_log(&format!("Fallback source failed to start: {e}"));
                mgr.set_problem_telemetry("error", "channelRefused", &format!("The fallback source could not start: {e}"));
                mgr.emit_telemetry();
            }
        });
        if spawned.is_err() {
            self.set_problem_telemetry("error", "channelRefused", &not_found_message(false, http_status));
            self.emit_telemetry();
        }
    }

    /// Terminal error that the Retry action can recover from (P1-12).
    fn fail_retryable(&self, kind: &str, message: &str) {
        {
            let mut st = self.state.lock();
            st.started_at = None;
            st.last_progress_at = None;
            st.frozen_since = None;
        }
        self.set_problem_telemetry("error", kind, message);
        {
            let mut tel = self.telemetry.lock();
            tel.reconnect_attempt = 0;
            tel.can_retry = true;
        }
        self.emit_telemetry();
    }

    /// Schedules the next reconnect attempt on the restart executor: at most
    /// `RECONNECT_MAX_ATTEMPTS`, 2-30 s apart. A VOD reloads at its last position, a live
    /// channel at the live edge (P1-12).
    fn schedule_reconnect(self: &Arc<Self>, reason: &str) {
        let gen = self.generation.load(Ordering::SeqCst);
        let kind = if !is_network_connected() {
            "networkOffline"
        } else {
            "streamDropped"
        };
        let (target, attempt, delay_sec, held) = {
            let mut st = self.state.lock();
            let Some(mut t) = st.target.clone() else {
                return;
            };
            st.reconnect_attempt += 1;
            let attempt = st.reconnect_attempt;
            let Some(delay) = reconnect_delay_sec(attempt) else {
                drop(st);
                self.push_log(&format!("{reason}; gave up after {RECONNECT_MAX_ATTEMPTS} reconnect attempts"));
                self.fail_retryable(
                    kind,
                    &format!("{reason}; could not reconnect after {RECONNECT_MAX_ATTEMPTS} attempts"),
                );
                return;
            };
            st.last_progress_at = None;
            st.progress_since = None;
            st.frozen_since = None;
            st.started_at = Some(Instant::now());
            st.reconnect_opened = false;
            if !t.is_live {
                t.start_position_sec = st.resume_pos.or(t.start_position_sec);
            }
            // While the server's breaker is open, wait it out: the attempt after it is the trial
            // (P4-13). Without this, attempts 1-4 all land inside the 30 s it stays open.
            let host_url = if st.active_url.is_empty() { t.url.clone() } else { st.active_url.clone() };
            let held = crate::net::host_guard::open_for_url(&host_url).map(|w| w.as_secs_f64().ceil() as u64);
            let delay = held.map_or(delay, |w| delay.max(w));
            (t, attempt, delay, held.is_some_and(|w| w >= delay))
        };
        if held {
            self.push_log(&format!("The server is not answering; waiting {delay_sec}s before trying it again"));
        }

        self.push_log(&format!(
            "{reason}; reconnect attempt {attempt} of {RECONNECT_MAX_ATTEMPTS} in {delay_sec}s{}",
            match target.start_position_sec {
                Some(p) if !target.is_live => format!(" (resume at {p:.1}s)"),
                _ => String::new(),
            }
        ));
        self.set_problem_telemetry(
            "reconnecting",
            kind,
            &format!("{reason} — reconnecting in {delay_sec}s (attempt {attempt} of {RECONNECT_MAX_ATTEMPTS})"),
        );
        self.telemetry.lock().reconnect_attempt = attempt;
        self.emit_telemetry();

        let (Ok(settings), Some(hwnd)) = (self.db.get_playback_settings(), self.host_pool.ensure_primary_hwnd()) else {
            self.fail_retryable(kind, reason);
            return;
        };
        self.queue_start(gen, Duration::from_secs(delay_sec), hwnd, target, settings);
    }

    /// Whether the primary player is on this URL or file path (P1-20: a recording file it has open
    /// cannot be deleted on Windows).
    pub fn primary_is_on(&self, url: &str) -> bool {
        let st = self.state.lock();
        st.active_url == url || st.target.as_ref().is_some_and(|t| t.url == url)
    }

    /// What the primary player plays, or failed on, and its position: for a handoff to an
    /// external player (P4-10). Not during timeshift, whose stream is a local buffer.
    pub fn handoff_target(&self) -> AppResult<(PlayTarget, f64)> {
        let tel = self.get_telemetry();
        if tel.timeshift_active {
            return Err(AppError::Invalid("Return to live before opening an external player".into()));
        }
        let target = self.state.lock().target.clone();
        let target = target.ok_or_else(|| AppError::Invalid("Nothing is playing".into()))?;
        Ok((target, tel.time_pos))
    }

    pub fn stop_primary(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.stop_timeshift_internal(true);
        {
            let mut st = self.state.lock();
            st.target = None;
            st.active_url.clear();
            st.last_closed_at = Some(Instant::now());
            st.last_progress_at = None;
            st.started_at = None;
            st.seek_grace_until = None;
            st.frozen_since = None;
        }
        let mpv_opt = self.primary_mpv.lock().as_ref().map(Arc::clone);
        if let Some(mpv) = mpv_opt {
            let _ = mpv.command_async(0, &["stop"]);
        }
        self.host_pool.set_primary_rendering_active(false);
        self.host_pool.set_primary_visible(false);
        let mut tel = self.telemetry.lock();
        let muted = tel.muted;
        let volume = tel.volume;
        *tel = PlayerTelemetry::default();
        tel.muted = muted;
        tel.volume = volume;
        drop(tel);
        self.emit_telemetry();
    }

    pub fn start_live_timeshift(self: &Arc<Self>, pause_immediately: bool) -> AppResult<()> {
        if self.telemetry.lock().timeshift_active {
            if pause_immediately {
                if let Some(mpv) = self.primary_mpv.lock().as_ref().map(Arc::clone) {
                    let _ = mpv.set_property_string("pause", "yes");
                    self.refresh_telemetry_from_mpv(&mpv, "paused");
                }
            }
            return Ok(());
        }

        let target = self
            .state
            .lock()
            .target
            .clone()
            .ok_or_else(|| AppError::Invalid("No active stream for timeshift".into()))?;
        if !target.is_live || target.catchup.is_some() {
            return Err(AppError::Invalid(
                "Timeshift is only available on live streams".into(),
            ));
        }
        // Before live stops: too little free space leaves live playing and says why (P4-09).
        let ts_dir = crate::db::app_data_dir()?.join("timeshift");
        let budget = TimeshiftBuffer::disk_budget(&ts_dir).map_err(|why| {
            self.push_log(&format!("Timeshift could not start: {why}"));
            AppError::Invalid(format!("Pausing live TV isn't available: {why}"))
        })?;

        *self.timeshift_live_target.lock() = Some(target.clone());
        self.stop_timeshift_internal(false);

        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(mpv) = self.primary_mpv.lock().as_ref().map(Arc::clone) {
            let _ = mpv.command_async(0, &["stop"]);
        }

        let buf = Arc::new(TimeshiftBuffer::with_budget(ts_dir, budget)?);
        self.live_share.set_timeshift(Some(Arc::clone(&buf)));

        let stream_url = {
            let active = self.state.lock().active_url.clone();
            if active.is_empty() {
                target.url.clone()
            } else {
                active
            }
        };
        let feeder = TimeshiftFeeder::start(
            Arc::clone(&buf),
            stream_url,
            target.user_agent.clone(),
            target.referrer.clone(),
            target.extra_headers.clone(),
            None,
        );
        *self.timeshift_feeder.lock() = Some(feeder);
        *self.timeshift_buffer.lock() = Some(Arc::clone(&buf));

        {
            let mut tel = self.telemetry.lock();
            tel.timeshift_active = true;
            tel.paused = pause_immediately;
            tel.state = if pause_immediately {
                "paused".into()
            } else {
                "loading".into()
            };
            tel.format_label = "HLS (Timeshift)".into();
        }
        self.emit_telemetry();

        for _ in 0..80 {
            if self.shutting_down.load(Ordering::SeqCst)
                || self.generation.load(Ordering::SeqCst) != gen
                || buf.is_closed()
            {
                break;
            }
            if !buf.segments_now().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        if self.generation.load(Ordering::SeqCst) != gen || self.shutting_down.load(Ordering::SeqCst) {
            return Ok(());
        }
        if buf.segments_now().is_empty() {
            // Nothing to play from (an fMP4 or encrypted HLS stream, or no data): back to live,
            // saying why, instead of loading an empty playlist (P4-07).
            let why = buf
                .failure()
                .unwrap_or_else(|| "nothing that could be buffered arrived from the stream".to_string());
            self.push_log(&format!("Timeshift could not start: {why}"));
            self.timeshift_back_to_live()?;
            return Err(AppError::Invalid(format!("Pausing live TV isn't available for this channel: {why}")));
        }

        let ts_url = self.live_share.timeshift_url();
        {
            let mut st = self.state.lock();
            st.active_url = ts_url.clone();
            st.started_at = Some(Instant::now());
            st.last_progress_at = None;
            st.frozen_since = None;
            st.last_http_status = None;
            st.tls_cert_error = false;
            st.host_down = false;
        }

        let mpv_opt = self.primary_mpv.lock().as_ref().map(Arc::clone);
        if let Some(mpv) = mpv_opt {
            let _ = mpv.set_property_string("start", "none");
            let _ = mpv.set_property_string("pause", if pause_immediately { "yes" } else { "no" });
            mpv.command_async(gen, &["loadfile", &ts_url, "replace"])?;
        }
        Ok(())
    }

    pub fn timeshift_back_to_live(self: &Arc<Self>) -> AppResult<()> {
        let saved = self.timeshift_live_target.lock().take();
        self.stop_timeshift_internal(true);
        if let Some(target) = saved {
            self.play_primary(target)?;
        }
        Ok(())
    }

    pub fn toggle_pause(self: &Arc<Self>) -> AppResult<bool> {
        let is_live_non_ts = {
            let st = self.state.lock();
            let tel = self.telemetry.lock();
            st.target
                .as_ref()
                .map(|t| t.is_live && t.catchup.is_none())
                .unwrap_or(false)
                && !tel.timeshift_active
        };
        if is_live_non_ts {
            self.start_live_timeshift(true)?;
            return Ok(true);
        }

        let mpv_opt = self.primary_mpv.lock().as_ref().map(Arc::clone);
        let Some(mpv) = mpv_opt else {
            return Ok(false);
        };
        let cur = mpv.get_property_flag("pause").unwrap_or(false);
        let next = !cur;
        mpv.set_property_string("pause", if next { "yes" } else { "no" })?;
        self.refresh_telemetry_from_mpv(&mpv, if next { "paused" } else { "playing" });
        Ok(next)
    }

    pub fn toggle_mute(&self) -> AppResult<bool> {
        let mpv_opt = self.primary_mpv.lock().as_ref().map(Arc::clone);
        let mut tel = self.telemetry.lock();
        let next = !tel.muted;
        tel.muted = next;
        drop(tel);
        if let Some(mpv) = mpv_opt {
            mpv.set_property_string("mute", if next { "yes" } else { "no" })?;
        }
        self.emit_telemetry();
        Ok(next)
    }

    pub fn set_volume(&self, vol: i32) -> AppResult<()> {
        let clamped = vol.clamp(0, 150);
        {
            let mut tel = self.telemetry.lock();
            tel.volume = clamped;
        }
        let mpv_opt = self.primary_mpv.lock().as_ref().map(Arc::clone);
        if let Some(mpv) = mpv_opt {
            mpv.set_property_string("volume", &clamped.to_string())?;
        }
        self.emit_telemetry();
        Ok(())
    }

    fn seek_catchup(&self, mpv: &MpvInstance, is_relative: bool, val_sec: f64) -> AppResult<bool> {
        let mpv_pos = mpv
            .get_property_f64("time-pos")
            .unwrap_or_else(|| self.telemetry.lock().time_pos)
            .max(0.0);
        let mut st = self.state.lock();
        let Some(ref mut target) = st.target else {
            return Ok(false);
        };
        let Some(ref mut cu) = target.catchup else {
            return Ok(false);
        };
        let prog_dur_sec = (cu.prog_stop_sec - cu.prog_start_sec).max(0) as f64;
        let base_offset_sec = (cu.current_base_sec - cu.prog_start_sec).max(0) as f64;
        let cur_offset_sec = base_offset_sec + mpv_pos;
        let target_offset_sec = if is_relative {
            (cur_offset_sec + val_sec).clamp(0.0, prog_dur_sec)
        } else {
            val_sec.clamp(0.0, prog_dur_sec)
        };
        // P4-01: forward seeks round up to the archive's step (a whole minute for `xc`), so they
        // never start before the requested time; backward seeks round down.
        let prog_start_ms = cu.prog_start_sec * 1000;
        let new_start_sec = align_catchup_target_abs_ms(
            prog_start_ms + target_offset_ms_round(target_offset_sec),
            prog_start_ms + target_offset_ms_round(cur_offset_sec),
            cu.catchup_type == "xc",
            prog_start_ms,
            cu.prog_stop_sec * 1000,
        ) / 1000;
        let new_url = if cu.catchup_type == "xc" {
            build_xtream_catchup_url_variant(
                &cu.xtream_server,
                &cu.xtream_user,
                &cu.xtream_pass,
                &cu.stream_id,
                new_start_sec,
                cu.prog_stop_sec,
                cu.server_offset_sec,
                cu.xtream_variant,
            )
        } else {
            build_m3u_catchup_url_with_offset(
                &cu.catchup_type,
                &cu.live_url,
                &cu.catchup_source,
                new_start_sec,
                cu.prog_stop_sec,
                chrono::Utc::now().timestamp(),
                cu.server_offset_sec,
            )
        };
        if new_url.is_empty() {
            return Ok(false);
        }
        cu.current_base_sec = new_start_sec;
        let new_offset_sec = (new_start_sec - cu.prog_start_sec).max(0) as f64;
        st.active_url = new_url.clone();
        st.seek_grace_until = Some(Instant::now() + Duration::from_secs(SEEK_GRACE_SEC));
        st.last_progress_at = Some(Instant::now());
        st.last_time_pos = 0.0;
        drop(st);

        {
            let mut tel = self.telemetry.lock();
            tel.catchup_offset_sec = new_offset_sec;
            tel.time_pos = 0.0;
        }
        self.emit_telemetry();

        let gen = self.generation.load(Ordering::SeqCst);
        self.push_log(&format!("Catch-up seek -> offset {new_offset_sec:.0}s: {new_url}"));
        mpv.command_async(gen, &["loadfile", &new_url, "replace"])?;
        Ok(true)
    }

    pub fn seek_relative(&self, delta_sec: f64) -> AppResult<()> {
        let mpv_opt = self.primary_mpv.lock().as_ref().map(Arc::clone);
        if let Some(mpv) = mpv_opt {
            if self.seek_catchup(&mpv, true, delta_sec)? {
                return Ok(());
            }
            self.state.lock().seek_grace_until =
                Some(Instant::now() + Duration::from_secs(SEEK_GRACE_SEC));
            mpv.command_async(0, &["seek", &format!("{delta_sec:.1}"), "relative"])?;
        }
        Ok(())
    }

    /// Test hook for debug builds: a property of the main player as text, set first if `value`.
    pub fn debug_mpv_property(&self, name: &str, value: Option<&str>) -> Option<String> {
        let mpv = self.primary_mpv.lock().as_ref().map(Arc::clone)?;
        if let Some(v) = value {
            let _ = mpv.set_property_string(name, v);
        }
        mpv.get_property_string(name)
    }

    pub fn seek_absolute(&self, pos_sec: f64) -> AppResult<()> {
        let mpv_opt = self.primary_mpv.lock().as_ref().map(Arc::clone);
        if let Some(mpv) = mpv_opt {
            if self.seek_catchup(&mpv, false, pos_sec)? {
                return Ok(());
            }
            self.state.lock().seek_grace_until =
                Some(Instant::now() + Duration::from_secs(SEEK_GRACE_SEC));
            mpv.command_async(0, &["seek", &format!("{:.1}", pos_sec.max(0.0)), "absolute"])?;
        }
        Ok(())
    }

    pub fn select_track(&self, kind: &str, id: i64) -> AppResult<()> {
        let Some(mpv) = self.primary_mpv.lock().as_ref().map(Arc::clone) else {
            return Ok(());
        };
        let prop = if kind == "sub" { "sid" } else { "aid" };
        let val = if id <= 0 { "no".to_string() } else { id.to_string() };
        mpv.set_property_string(prop, &val)?;

        if let Some(mem_key) = self.current_memory_key() {
            let mut mem = self.load_channel_memory();
            let field = if kind == "sub" { "text" } else { "audio" };
            mem.remember(&mem_key, field, &val);
            self.save_channel_memory(&mem);
        }

        self.refresh_telemetry_from_mpv(&mpv, "playing");
        Ok(())
    }

    fn apply_mpv_runtime_settings(
        mpv: &MpvInstance,
        settings: &PlaybackSettings,
        is_multiview: bool,
        reload_ao: bool,
    ) {
        let hwdec_val = Self::normalize_hwdec(&settings.hwdec);
        let _ = mpv.set_property_string("hwdec", hwdec_val);
        let _ = mpv.set_property_string("deinterlace", &settings.deinterlace);
        let sec = (settings.audio_delay_ms as f64) / 1000.0;
        let _ = mpv.set_property_string("audio-delay", &format!("{sec:.3}"));
        let _ = mpv.set_property_string("alang", settings.preferred_audio_lang.trim());
        let _ = mpv.set_property_string("slang", settings.preferred_sub_lang.trim());

        let timeout_sec = settings.network_timeout_sec.clamp(5, 60).to_string();
        let _ = mpv.set_property_string("network-timeout", &timeout_sec);

        let (max_bytes, readahead_secs, cache_secs) = Self::stream_buffer_params(settings, is_multiview);
        let _ = mpv.set_property_string("demuxer-max-bytes", &max_bytes);
        let _ = mpv.set_property_string("demuxer-readahead-secs", readahead_secs);
        let _ = mpv.set_property_string("cache-secs", cache_secs);

        let sub_font = if settings.sub_font.trim().is_empty() {
            "sans-serif"
        } else {
            settings.sub_font.trim()
        };
        let _ = mpv.set_property_string("sub-font", sub_font);
        let sub_font_size = settings.sub_font_size.clamp(24, 96).to_string();
        let _ = mpv.set_property_string("sub-font-size", &sub_font_size);
        let sub_color = if settings.sub_color.trim().is_empty() {
            "#FFFFFFFF"
        } else {
            settings.sub_color.trim()
        };
        let _ = mpv.set_property_string("sub-color", sub_color);

        let audio_dev = if settings.audio_device.trim().is_empty() {
            "auto"
        } else {
            settings.audio_device.trim()
        };
        let _ = mpv.set_property_string("audio-device", audio_dev);

        if !is_multiview {
            let _ = mpv.set_property_string(
                "audio-exclusive",
                if settings.audio_exclusive { "yes" } else { "no" },
            );
            let _ = mpv.set_property_string(
                "audio-spdif",
                if settings.audio_passthrough {
                    "ac3,eac3,dts,dts-hd,truehd"
                } else {
                    ""
                },
            );
            if reload_ao {
                let _ = mpv.command_async(0, &["ao-reload"]);
            }
        }
    }

    pub fn apply_live_settings(&self, settings: &PlaybackSettings) {
        let reload_ao = {
            let new_cfg = (
                settings.audio_device.clone(),
                settings.audio_exclusive,
                settings.audio_passthrough,
            );
            let mut last = self.last_audio_cfg.lock();
            let changed = *last != new_cfg;
            *last = new_cfg;
            changed
        };

        let mpv_opt = self.primary_mpv.lock().as_ref().map(Arc::clone);
        if let Some(mpv) = mpv_opt {
            Self::apply_aspect_mode(&mpv, &settings.aspect_mode);
            Self::apply_mpv_runtime_settings(&mpv, settings, false, reload_ao);

            if let Some(mem_key) = self.current_memory_key() {
                let mut mem = self.load_channel_memory();
                mem.remember(&mem_key, "shape", &settings.aspect_mode);
                self.save_channel_memory(&mem);
            }
        }

        let tile_mpvs: Vec<Arc<MpvInstance>> = {
            let tiles = self.multiview_mpvs.lock();
            tiles.iter().filter_map(|t| t.as_ref().map(Arc::clone)).collect()
        };
        for tile_mpv in tile_mpvs {
            Self::apply_aspect_mode(&tile_mpv, &settings.aspect_mode);
            Self::apply_mpv_runtime_settings(&tile_mpv, settings, true, false);
        }
    }

    pub fn parse_audio_device_list_json(raw: &str) -> Vec<AudioDeviceInfo> {
        #[derive(Deserialize)]
        struct RawDevice {
            name: String,
            #[serde(default)]
            description: String,
        }

        let mut out = vec![AudioDeviceInfo {
            name: "auto".into(),
            description: "Autoselect (System Default)".into(),
        }];

        let Ok(parsed) = serde_json::from_str::<Vec<RawDevice>>(raw) else {
            return out;
        };

        let mut wasapi_devs = Vec::new();
        let mut other_devs = Vec::new();
        for dev in parsed {
            let name = dev.name.trim().to_string();
            if name.is_empty() || name == "auto" {
                continue;
            }
            let description = if dev.description.trim().is_empty() {
                name.clone()
            } else {
                dev.description.trim().to_string()
            };
            let info = AudioDeviceInfo { name, description };
            if info.name.starts_with("wasapi/") {
                wasapi_devs.push(info);
            } else {
                other_devs.push(info);
            }
        }

        if !wasapi_devs.is_empty() {
            out.extend(wasapi_devs);
        } else {
            out.extend(other_devs);
        }
        out
    }

    pub fn list_audio_devices(&self) -> Vec<AudioDeviceInfo> {
        let raw = if let Some(mpv) = self.primary_mpv.lock().as_ref().map(Arc::clone) {
            mpv.get_property_string("audio-device-list").unwrap_or_default()
        } else {
            match MpvInstance::create_uninit() {
                Ok(mpv) => {
                    let _ = mpv.set_option_string("vo", "null");
                    let _ = mpv.set_option_string("ao", "wasapi");
                    if mpv.initialize().is_ok() {
                        mpv.get_property_string("audio-device-list")
                            .unwrap_or_default()
                    } else {
                        String::new()
                    }
                }
                Err(_) => String::new(),
            }
        };
        Self::parse_audio_device_list_json(&raw)
    }

    // --- Ghost-Free 9-Tile Multi-View ---
    pub fn get_multiview_statuses(&self) -> Vec<MultiViewSlotStatusInfo> {
        let slots = self.multiview_slots.lock();
        slots
            .iter()
            .enumerate()
            .map(|(index, s)| MultiViewSlotStatusInfo {
                index,
                channel_id: s.channel_id.clone(),
                status: s.status.clone(),
                label: s.label.clone(),
                is_problem: s.is_problem,
                video_visible: self.host_pool.tile_visible(index),
            })
            .collect()
    }

    fn emit_multiview_status(&self) {
        let statuses = self.get_multiview_statuses();
        let _ = self.app.emit("multiview-status", statuses);
    }

    pub fn set_multiview_tile(
        self: &Arc<Self>,
        index: usize,
        rect: VideoRect,
        channel_id: String,
        url: String,
        user_agent: String,
        referrer: String,
        extra_headers: Vec<(String, String)>,
        allow_insecure_tls: bool,
        locked_blocked: bool,
    ) -> AppResult<()> {
        if index >= MAX_MULTIVIEW_TILES {
            return Ok(());
        }
        self.stop_primary();

        if locked_blocked {
            self.destroy_tile(index);
            self.host_pool.hide_tile(index);
            {
                let mut slots = self.multiview_slots.lock();
                let s = &mut slots[index];
                s.gen = s.gen.wrapping_add(1);
                s.channel_id = Some(channel_id);
                s.status = "LOCKED".into();
                s.label = "Locked".into();
                s.is_problem = false;
                s.rect = rect;
                s.url.clear();
                s.reconnect_attempt = 0;
                s.last_http_status = None;
                s.host_down = false;
            }
            self.emit_multiview_status();
            return Ok(());
        }

        let my_gen = {
            let mut slots = self.multiview_slots.lock();
            let s = &mut slots[index];
            s.gen = s.gen.wrapping_add(1);
            s.channel_id = Some(channel_id);
            s.status = "TUNING".into();
            s.label = "Tuning...".into();
            s.is_problem = false;
            s.rect = rect;
            s.url = url.clone();
            s.user_agent = user_agent.clone();
            s.referrer = referrer.clone();
            s.extra_headers = extra_headers.clone();
            s.allow_insecure_tls = allow_insecure_tls;
            s.reconnect_attempt = 0;
            s.last_http_status = None;
            s.host_down = false;
            s.gen
        };
        self.emit_multiview_status();

        let wait_dur = {
            let mut next = self.next_tile_start_at.lock();
            let now = Instant::now();
            let start_at = if *next > now { *next } else { now };
            *next = start_at + Duration::from_millis(1000);
            start_at.saturating_duration_since(now)
        };

        let mgr = Arc::clone(self);
        std::thread::spawn(move || {
            if !wait_dur.is_zero() {
                std::thread::sleep(wait_dur);
            }
            if mgr.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            let still_valid = {
                let slots = mgr.multiview_slots.lock();
                slots[index].gen == my_gen && slots[index].status == "TUNING"
            };
            if !still_valid {
                return;
            }
            if let Err(e) = mgr.start_tile_mpv(
                index,
                my_gen,
                rect,
                &url,
                &user_agent,
                &referrer,
                &extra_headers,
                allow_insecure_tls,
            ) {
                mgr.push_log(&format!("Multi-View tile {index} start error: {e}"));
                let mut slots = mgr.multiview_slots.lock();
                if slots[index].gen == my_gen {
                    slots[index].status = "FAILED".into();
                    slots[index].label = "Failed".into();
                    slots[index].is_problem = true;
                }
                drop(slots);
                mgr.emit_multiview_status();
            }
        });

        Ok(())
    }

    fn start_tile_mpv(
        self: &Arc<Self>,
        index: usize,
        my_gen: u64,
        rect: VideoRect,
        url: &str,
        user_agent: &str,
        referrer: &str,
        extra_headers: &[(String, String)],
        allow_insecure_tls: bool,
    ) -> AppResult<()> {
        let settings = self.db.get_playback_settings()?;
        let Some(hwnd) = self.host_pool.ensure_tile_hwnd(index, rect) else {
            return Err(AppError::Player("Could not create Multi-View tile HWND".into()));
        };
        // The window is shown now: tell the page, so it opens the tile's cutout (P3-09).
        self.emit_multiview_status();
        let active_audio = *self.active_audio_tile.lock();
        let muted = index != active_audio;

        // The core and its event loop go in together under the tiles lock, so `destroy_tile`
        // always finds both or neither (P1-05).
        let mpv = {
            let mut tiles = self.multiview_mpvs.lock();
            if let Some(ref existing) = tiles[index] {
                Arc::clone(existing)
            } else {
                let created = self.create_configured_mpv(hwnd, &settings, muted, false, true)?;
                tiles[index] = Some(Arc::clone(&created));
                let lp = Self::spawn_tile_event_loop(Arc::clone(self), index, Arc::clone(&created));
                if let Some(old) = self.multiview_loops.lock()[index].replace(lp) {
                    Self::retire_event_loop(old);
                }
                created
            }
        };
        // Cleared or re-tuned while the core was being created: don't start a stream on it.
        if self.multiview_slots.lock()[index].gen != my_gen {
            return Ok(());
        }

        let ua = if !user_agent.trim().is_empty() {
            user_agent.trim()
        } else {
            crate::USER_AGENT
        };
        let _ = mpv.set_property_string("user-agent", ua);
        let _ = mpv.set_property_string("referrer", referrer.trim());
        let _ = mpv.set_property_string("tls-verify", if allow_insecure_tls { "no" } else { "yes" });
        let header_list: Vec<String> = extra_headers
            .iter()
            .filter(|(k, _)| !k.trim().is_empty())
            .map(|(k, v)| format!("{}: {}", k.trim(), v.trim()))
            .collect();
        let _ = mpv.set_property_string_list("http-header-fields", &header_list);
        let _ = mpv.set_property_string("aid", if muted { "no" } else { "auto" });
        let _ = mpv.set_property_string("mute", if muted { "yes" } else { "no" });
        self.host_pool.set_tile_rendering_active(index, true);
        mpv.command_async(my_gen, &["loadfile", url, "replace"])?;
        Ok(())
    }

    /// A tile's event loop. It holds its own `Arc<MpvInstance>`, so the core is destroyed only
    /// when the loop exits: `destroy_tile` sets `stop` (P1-05).
    fn spawn_tile_event_loop(mgr: Arc<Self>, index: usize, mpv: Arc<MpvInstance>) -> EventLoop {
        let stop = Arc::new(AtomicBool::new(false));
        let loop_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name(format!("mpv-tile-{index}-events"))
            .spawn(move || {
                Self::run_tile_event_loop(&mgr, index, &mpv, &loop_stop);
                if cfg!(debug_assertions) {
                    mgr.push_log(&format!("Multi-View tile {index} event loop exited"));
                }
            })
            .expect("spawn tile event loop");
        EventLoop { handle, stop }
    }

    fn run_tile_event_loop(mgr: &Arc<Self>, index: usize, mpv: &Arc<MpvInstance>, stop: &AtomicBool) {
        loop {
            if mgr.shutting_down.load(Ordering::SeqCst) || stop.load(Ordering::SeqCst) {
                break;
            }
            let ev = mpv.wait_event(0.25);
            match ev.event_id {
                MPV_EVENT_NONE => continue,
                MPV_EVENT_SHUTDOWN => break,
                MPV_EVENT_LOG_MESSAGE => {
                    if let Some(info) = parse_log_message(&ev) {
                        if let Some(code) = parse_http_status_from_mpv_log(&info.text) {
                            let mut slots = mgr.multiview_slots.lock();
                            slots[index].last_http_status = Some(code);
                        }
                        if crate::player::resilience::is_host_down_log(&info.text)
                            || crate::player::resilience::is_timeout_log(&info.text)
                        {
                            let mut slots = mgr.multiview_slots.lock();
                            let played = slots[index].status == "PLAYING";
                            if crate::player::resilience::is_host_down_evidence(&info.text, played) {
                                slots[index].host_down = true;
                            }
                        }
                    }
                }
                MPV_EVENT_FILE_LOADED
                | MPV_EVENT_VIDEO_RECONFIG
                | MPV_EVENT_PLAYBACK_RESTART => {
                    mgr.host_pool.set_tile_rendering_active(index, true);
                    let changed = {
                        let mut slots = mgr.multiview_slots.lock();
                        let s = &mut slots[index];
                        if s.channel_id.is_some() && s.status != "LOCKED" && s.status != "PLAYING" {
                            // The server answered: its breaker closes (Sprint 13, as for the
                            // main player in P4-13).
                            crate::net::host_guard::record_for_url(&s.url, crate::net::host_guard::Outcome::Answered);
                            s.status = "PLAYING".into();
                            s.label.clear();
                            s.is_problem = false;
                            s.reconnect_attempt = 0;
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        mgr.emit_multiview_status();
                    }
                }
                MPV_EVENT_END_FILE => {
                    if mgr.shutting_down.load(Ordering::SeqCst) {
                        break;
                    }
                    let end_info = parse_end_file(&ev);
                    let reason = end_info.map(|e| e.reason).unwrap_or(MPV_END_FILE_REASON_STOP);
                    if matches!(
                        reason,
                        MPV_END_FILE_REASON_STOP
                            | MPV_END_FILE_REASON_QUIT
                            | MPV_END_FILE_REASON_REDIRECT
                    ) {
                        continue;
                    }

                    let retry_info = {
                        let mut slots = mgr.multiview_slots.lock();
                        let s = &mut slots[index];
                        if std::mem::take(&mut s.host_down) && !s.url.is_empty() {
                            crate::net::host_guard::record_for_url(&s.url, crate::net::host_guard::Outcome::HostDown);
                        }
                        if s.channel_id.is_none() || s.status == "EMPTY" || s.status == "LOCKED" {
                            None
                        } else {
                            let code = s.last_http_status.unwrap_or(0);
                            if matches!(code, 401 | 403 | 406) {
                                s.status = "REFUSED".into();
                                s.label = format!("Refused (HTTP {code})");
                                s.is_problem = true;
                                Some((s.gen, 0u64, String::new(), true))
                            } else if s.reconnect_attempt < 4 {
                                s.reconnect_attempt += 1;
                                let delay_sec = if code == 429 {
                                    15
                                } else {
                                    match s.reconnect_attempt {
                                        1 => 3,
                                        2 => 6,
                                        3 => 10,
                                        _ => 15,
                                    }
                                };
                                // While the server's breaker is open, wait it out, as the main
                                // player does (P4-13); the tiles retried inside it until Sprint 13.
                                let held = crate::net::host_guard::open_for_url(&s.url).map(|w| w.as_secs_f64().ceil() as u64);
                                let delay_sec = held.map_or(delay_sec, |w| delay_sec.max(w));
                                s.status = "RECONNECTING".into();
                                s.label = if code == 429 {
                                    "Rate limited; retrying...".into()
                                } else {
                                    "Reconnecting...".into()
                                };
                                s.is_problem = true;
                                s.last_http_status = None;
                                Some((s.gen, delay_sec, s.url.clone(), false))
                            } else {
                                s.status = "FAILED".into();
                                s.label = "Stream failed".into();
                                s.is_problem = true;
                                Some((s.gen, 0u64, String::new(), true))
                            }
                        }
                    };
                    mgr.emit_multiview_status();

                    if let Some((my_gen, delay_sec, url, terminal)) = retry_info {
                        if !terminal && !url.is_empty() {
                            let mgr_retry = Arc::clone(mgr);
                            // Weak: a tile cleared during the wait is destroyed now, not after it.
                            let mpv_retry = Arc::downgrade(mpv);
                            std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_secs(delay_sec));
                                if mgr_retry.shutting_down.load(Ordering::SeqCst) {
                                    return;
                                }
                                let still_valid = {
                                    let slots = mgr_retry.multiview_slots.lock();
                                    slots[index].gen == my_gen && slots[index].status == "RECONNECTING"
                                };
                                if still_valid {
                                    if let Some(m) = mpv_retry.upgrade() {
                                        let _ = m.command_async(my_gen, &["loadfile", &url, "replace"]);
                                    }
                                }
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Stops a tile and destroys its core off the caller's thread (P1-05). A reaper thread joins
    /// the tile's event loop and then drops the last reference, so `mpv_terminate_destroy` runs
    /// there: never on the command thread (nine tiles would stall `stop_multiview`) or the loop.
    fn destroy_tile(self: &Arc<Self>, index: usize) {
        let mpv = self.multiview_mpvs.lock()[index].take();
        let lp = self.multiview_loops.lock()[index].take();
        if mpv.is_none() && lp.is_none() {
            return;
        }
        if let Some(ref lp) = lp {
            lp.stop.store(true, Ordering::SeqCst);
        }
        if let Some(ref m) = mpv {
            let _ = m.command_async(0, &["stop"]);
            m.wakeup();
        }
        let mgr = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name(format!("mpv-tile-{index}-reaper"))
            .spawn(move || {
                if let Some(lp) = lp {
                    let _ = lp.handle.join();
                }
                if let Some(mpv) = mpv {
                    let refs = Arc::strong_count(&mpv);
                    drop(mpv);
                    if cfg!(debug_assertions) {
                        mgr.push_log(&format!(
                            "Multi-View tile {index} destroyed (references before the final release: {refs})"
                        ));
                    }
                }
            });
    }

    pub fn clear_multiview_tile(self: &Arc<Self>, index: usize) {
        if index >= MAX_MULTIVIEW_TILES {
            return;
        }
        self.destroy_tile(index);
        self.host_pool.hide_tile(index);
        {
            let mut slots = self.multiview_slots.lock();
            let next_gen = slots[index].gen.wrapping_add(1);
            slots[index] = TileRuntimeState::default();
            slots[index].gen = next_gen;
        }
        self.emit_multiview_status();
    }

    pub fn set_multiview_layout(self: &Arc<Self>, count: usize, rects: &[Option<VideoRect>]) {
        let clamped = count.min(MAX_MULTIVIEW_TILES);
        for i in clamped..MAX_MULTIVIEW_TILES {
            self.clear_multiview_tile(i);
        }
        self.host_pool.hide_tiles_from(clamped);
        let mut slots = self.multiview_slots.lock();
        for (i, rect_opt) in rects.iter().take(clamped).enumerate() {
            match rect_opt {
                Some(rect) => {
                    slots[i].rect = *rect;
                    if slots[i].channel_id.is_some() && slots[i].status != "LOCKED" {
                        self.host_pool.update_tile_rect_if_visible(i, *rect);
                    }
                }
                None => {
                    self.host_pool.hide_tile(i);
                }
            }
        }
    }

    pub fn update_multiview_rects(&self, rects: &[Option<VideoRect>]) {
        let mut slots = self.multiview_slots.lock();
        for (i, r_opt) in rects.iter().take(MAX_MULTIVIEW_TILES).enumerate() {
            match r_opt {
                Some(rect) => {
                    slots[i].rect = *rect;
                    if slots[i].channel_id.is_some() && slots[i].status != "LOCKED" {
                        self.host_pool.update_tile_rect_if_visible(i, *rect);
                    }
                }
                None => {
                    self.host_pool.hide_tile(i);
                }
            }
        }
    }

    pub fn swap_multiview_tiles(self: &Arc<Self>, a: usize, b: usize) -> AppResult<()> {
        if a >= MAX_MULTIVIEW_TILES || b >= MAX_MULTIVIEW_TILES || a == b {
            return Ok(());
        }
        let (slot_a, slot_b) = {
            let slots = self.multiview_slots.lock();
            (slots[a].clone(), slots[b].clone())
        };
        let rect_a = slot_a.rect;
        let rect_b = slot_b.rect;

        let active_audio = *self.active_audio_tile.lock();
        if active_audio == a {
            self.set_multiview_audio_tile(b);
        } else if active_audio == b {
            self.set_multiview_audio_tile(a);
        }

        match slot_b.channel_id {
            Some(cid) => {
                let locked = slot_b.status == "LOCKED";
                self.set_multiview_tile(
                    a,
                    rect_a,
                    cid,
                    slot_b.url,
                    slot_b.user_agent,
                    slot_b.referrer,
                    slot_b.extra_headers,
                    slot_b.allow_insecure_tls,
                    locked,
                )?;
            }
            None => self.clear_multiview_tile(a),
        }

        match slot_a.channel_id {
            Some(cid) => {
                let locked = slot_a.status == "LOCKED";
                self.set_multiview_tile(
                    b,
                    rect_b,
                    cid,
                    slot_a.url,
                    slot_a.user_agent,
                    slot_a.referrer,
                    slot_a.extra_headers,
                    slot_a.allow_insecure_tls,
                    locked,
                )?;
            }
            None => self.clear_multiview_tile(b),
        }

        Ok(())
    }

    pub fn set_multiview_audio_tile(&self, index: usize) {
        if index >= MAX_MULTIVIEW_TILES {
            return;
        }
        *self.active_audio_tile.lock() = index;
        let tiles = self.multiview_mpvs.lock();
        for (i, slot) in tiles.iter().enumerate() {
            if let Some(ref mpv) = slot {
                let _ = mpv.set_property_string("aid", if i == index { "auto" } else { "no" });
                let _ = mpv.set_property_string("mute", if i == index { "no" } else { "yes" });
            }
        }
    }

    /// Debug test hook: where the video windows are (`debug_video_windows`).
    pub fn debug_host_snapshot(&self) -> crate::player::win32_host::HostSnapshot {
        self.host_pool.debug_snapshot()
    }

    /// Any tile with a core, a channel, a status or a shown window.
    fn multiview_active(&self) -> bool {
        self.multiview_mpvs.lock().iter().any(Option::is_some)
            || self.multiview_slots.lock().iter().any(|s| s.channel_id.is_some() || s.status != "EMPTY")
            || (0..MAX_MULTIVIEW_TILES).any(|i| self.host_pool.tile_visible(i))
    }

    pub fn stop_multiview(self: &Arc<Self>) {
        // P3-23: every zap stops Multi-View; with nothing running there is nothing to hide, so
        // skip the synchronous UI-thread round trip and the event.
        if !self.multiview_active() && !debug_zap_sync_wait() {
            return;
        }
        for i in 0..MAX_MULTIVIEW_TILES {
            self.host_pool.set_tile_rendering_active(i, false);
            self.destroy_tile(i);
        }
        {
            let mut slots = self.multiview_slots.lock();
            for s in slots.iter_mut() {
                let next_gen = s.gen.wrapping_add(1);
                *s = TileRuntimeState::default();
                s.gen = next_gen;
            }
        }
        self.host_pool.hide_all_tiles();
        self.emit_multiview_status();
        // P3-09: the page keeps no tile it did not see stop (leaving the view, or a minimize
        // that the backend handles on its own); it restores from the saved state.
        let _ = self.app.emit("multiview-stopped", ());
    }

    pub fn shutdown_mpv_instances(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);

        let primary = self.primary_mpv.lock().take();
        if let Some(mpv) = primary {
            let _ = mpv.command_async(0, &["stop"]);
            mpv.wakeup();
            drop(mpv);
        }

        let multiview_taken: Vec<Arc<MpvInstance>> = {
            let mut tiles = self.multiview_mpvs.lock();
            tiles.iter_mut().filter_map(|slot| slot.take()).collect()
        };
        for mpv in multiview_taken {
            let _ = mpv.command_async(0, &["stop"]);
            mpv.wakeup();
            drop(mpv);
        }
        let tile_loops: Vec<EventLoop> = self.multiview_loops.lock().iter_mut().filter_map(Option::take).collect();
        for lp in tile_loops {
            Self::retire_event_loop(lp);
        }

        let old_loop = self.event_thread.lock().take();
        if let Some(old) = old_loop {
            old.stop.store(true, Ordering::SeqCst);
            if old.handle.thread().id() != std::thread::current().id() {
                let _ = old.handle.join();
            }
        }
    }

    /// The thread-agnostic half of shutting down (P1-21): stops timeshift and every mpv core and
    /// reaps their event loops. Safe on any thread; the video windows are left to
    /// `destroy_host_windows`, which must run on the UI thread.
    pub fn shutdown_cores(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.stop_timeshift_internal(true);
        self.shutdown_mpv_instances();
    }

    /// UI thread only: `DestroyWindow` must run on the thread that created the window.
    pub fn destroy_host_windows(&self) {
        self.host_pool.destroy_all_host_windows();
    }

    /// UI thread only: hides the video windows (unowned popups) when the main window is hidden.
    pub fn hide_host_windows(&self) {
        self.host_pool.hide_all_host_windows();
    }

    pub fn flush_logs(&self) {
        self.logs.flush();
    }
}

fn target_offset_ms_round(sec: f64) -> i64 {
    (sec * 1000.0).round() as i64
}

#[cfg(test)]
mod tests {
    /// P4-09: paused, "behind live" moves with the clock, within 2.5 s of the buffer, never back.
    #[test]
    fn behind_live_while_paused_follows_the_clock_within_the_buffer() {
        use super::behind_live_while_paused as step;
        let sec = |s: f64| Duration::from_secs_f64(s);
        // Data arrives unevenly (0.8 s, then 1.2 s of stream per second): the counter moves 1 s a second.
        assert_eq!(step(10.0, 10.8, sec(1.0)), 11.0);
        assert_eq!(step(11.0, 12.0, sec(1.0)), 12.0);
        // The stream stalls: the counter stops 2.5 s past what the buffer holds.
        assert_eq!(step(12.0, 12.0, sec(1.0)), 13.0);
        assert_eq!(step(14.0, 12.0, sec(1.0)), 14.5);
        assert_eq!(step(14.5, 12.0, sec(1.0)), 14.5);
        // A burst catches up: the counter jumps to the buffer.
        assert_eq!(step(14.5, 20.0, sec(1.0)), 20.0);
        // A late tick advances at most 2 s.
        assert_eq!(step(20.0, 30.0, sec(5.0)), 30.0);
        assert_eq!(step(20.0, 21.0, sec(5.0)), 22.0);
    }

    use super::*;

    fn mib(v: &str) -> u64 {
        v.trim_end_matches("MiB").parse().unwrap()
    }

    #[test]
    fn tile_buffers_stay_capped_whatever_the_primary_preset() {
        for preset in ["FAST", "STEADY", "BALANCED", "CUSTOM", ""] {
            for custom_mb in [16, 64, 512] {
                let settings = PlaybackSettings { buffer_preset: preset.into(), buffer_size_mb: custom_mb, ..Default::default() };
                let (tile, _, _) = PlayerManager::stream_buffer_params(&settings, true);
                assert!(mib(&tile) <= 32, "{preset}/{custom_mb}: tile {tile}");
                let (primary, _, _) = PlayerManager::stream_buffer_params(&settings, false);
                assert_eq!(primary, PlayerManager::buffer_preset_params(preset, custom_mb).0, "primary keeps its preset");
            }
        }
        assert!(mib(TILE_BACK_BUFFER) <= 8);
        assert_eq!(PlayerManager::stream_buffer_params(&PlaybackSettings { buffer_preset: "STEADY".into(), ..Default::default() }, false).0, "128MiB");
    }

    #[test]
    fn silent_audio_switches_to_hls_once_then_reports() {
        let ts = "http://h/live/u/p/1.ts";
        let hls = "http://h/live/u/p/1.m3u8";
        assert_eq!(silent_audio_action(false, Some(hls), ts), SilentAudioAction::SwitchToHls(hls.into()));
        // after the switch the target carries the flag, so a silent HLS stream is reported, not re-switched
        assert_eq!(silent_audio_action(true, Some(hls), hls), SilentAudioAction::ReportNoAudio);
        // re-tuning a channel with the persisted flag starts on HLS; silent there too -> report
        assert_eq!(silent_audio_action(true, Some(hls), hls), SilentAudioAction::ReportNoAudio);
        // no alternative (plain M3U) or already on it without the flag: leave it
        assert_eq!(silent_audio_action(false, None, ts), SilentAudioAction::Ignore);
        assert_eq!(silent_audio_action(false, Some(""), ts), SilentAudioAction::Ignore);
        assert_eq!(silent_audio_action(false, Some(hls), hls), SilentAudioAction::Ignore);
    }

    #[test]
    fn normalize_hwdec_defaults_to_d3d11va_copy() {
        for raw in [
            "",
            "auto",
            "auto-safe",
            "d3d11va",
            "d3d11va-copy",
            "d3d11va,d3d11va-copy,auto-safe,no",
        ] {
            assert_eq!(
                PlayerManager::normalize_hwdec(raw),
                "d3d11va-copy,auto-safe,no"
            );
        }
        assert_eq!(PlayerManager::normalize_hwdec("no"), "no");
        assert_eq!(PlayerManager::normalize_hwdec("dxva2"), "dxva2");
    }

    #[test]
    fn buffer_preset_params_matches_presets() {
        assert_eq!(
            PlayerManager::buffer_preset_params("FAST", 64),
            ("32MiB".to_string(), "6", "10")
        );
        assert_eq!(
            PlayerManager::buffer_preset_params("fast", 64),
            ("32MiB".to_string(), "6", "10")
        );
        assert_eq!(
            PlayerManager::buffer_preset_params("STEADY", 64),
            ("128MiB".to_string(), "30", "45")
        );
        assert_eq!(
            PlayerManager::buffer_preset_params("BALANCED", 64),
            ("64MiB".to_string(), "15", "20")
        );
        assert_eq!(
            PlayerManager::buffer_preset_params("unknown", 8),
            ("16MiB".to_string(), "15", "20")
        );
        assert_eq!(
            PlayerManager::buffer_preset_params("unknown", 999),
            ("512MiB".to_string(), "15", "20")
        );
    }

    #[test]
    fn parse_audio_device_list_json_puts_auto_first_and_extracts_wasapi() {
        let raw = r#"[
            {"name":"auto","description":"Autoselect device"},
            {"name":"wasapi/{1111-2222}","description":"Speakers (Realtek Audio)"},
            {"name":"openal/default","description":"OpenAL Default"},
            {"name":"wasapi/{3333-4444}","description":"Headphones (USB DAC)"}
        ]"#;
        let devs = PlayerManager::parse_audio_device_list_json(raw);
        assert_eq!(devs.len(), 3);
        assert_eq!(devs[0].name, "auto");
        assert_eq!(devs[0].description, "Autoselect (System Default)");
        assert_eq!(devs[1].name, "wasapi/{1111-2222}");
        assert_eq!(devs[1].description, "Speakers (Realtek Audio)");
        assert_eq!(devs[2].name, "wasapi/{3333-4444}");

        let fallback = PlayerManager::parse_audio_device_list_json("not-json");
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].name, "auto");
    }

    #[test]
    fn live_mpv_audio_device_list_if_available() {
        if let Ok(mpv) = MpvInstance::create_uninit() {
            let _ = mpv.set_option_string("vo", "null");
            let _ = mpv.set_option_string("ao", "wasapi");
            if mpv.initialize().is_ok() {
                let raw = mpv.get_property_string("audio-device-list").unwrap_or_default();
                let devs = PlayerManager::parse_audio_device_list_json(&raw);
                assert!(!devs.is_empty());
                assert_eq!(devs[0].name, "auto");
            }
        }
    }

    #[test]
    fn playback_settings_default_hwdec_and_mpv_options_compatible() {
        let defaults = PlaybackSettings::default();
        assert_eq!(defaults.hwdec, "d3d11va-copy,auto-safe,no");
        if let Ok(mpv) = MpvInstance::create_uninit() {
            mpv.set_option_string("vo", "null").unwrap();
            mpv.set_option_string("hwdec", PlayerManager::normalize_hwdec(&defaults.hwdec))
                .unwrap();
            mpv.set_option_string("force-window", "no").unwrap();
            mpv.set_option_string("idle", "yes").unwrap();
            mpv.initialize().unwrap();
        }
    }

    /// Sprint 10: a failure in timeshift seeks in place only where that can help; everything
    /// else returns to live with timeshift stopped.
    #[test]
    fn a_timeshift_failure_seeks_in_place_only_far_behind_live_with_the_buffer_filling() {
        use TimeshiftRecovery::*;
        assert_eq!(timeshift_recovery(true, true, 600.0, 0.0, 1), SeekInPlace);
        assert_eq!(timeshift_recovery(true, true, 600.0, 20.0, TIMESHIFT_SEEK_RETRIES), SeekInPlace);
        assert_eq!(timeshift_recovery(true, true, 600.0, 0.0, TIMESHIFT_SEEK_RETRIES + 1), BackToLive, "retries spent");
        assert_eq!(timeshift_recovery(true, true, 5.0, 0.0, 1), BackToLive, "at the live edge the stream stalled: live it is");
        // The app test's case: 7 s behind when the picture stopped, 26 s by the time the 20 s
        // startup watchdog saw it.
        assert_eq!(timeshift_recovery(true, true, 26.0, 19.0, 1), BackToLive, "behind live grew while stuck");
        assert_eq!(timeshift_recovery(true, true, 62.0, 10.0, 1), SeekInPlace, "a frozen picture over moving audio");
        assert_eq!(timeshift_recovery(true, false, 600.0, 0.0, 1), BackToLive, "the buffer ended or failed");
        assert_eq!(timeshift_recovery(false, true, 600.0, 0.0, 1), BackToLive, "mpv closed the file (end of file, error)");
    }

    #[test]
    fn the_not_found_message_names_a_channel_or_a_title() {
        assert_eq!(not_found_message(true, 404), "Server says this channel does not exist (HTTP 404)");
        assert_eq!(not_found_message(false, 410), "Server says this title does not exist (HTTP 410)");
    }

    #[test]
    fn watchdog_skips_terminal_and_waiting_states() {
        for state in ["idle", "slot-wait", "error", "reconnecting", "ended"] {
            assert!(watchdog_skips(state, false), "{state} must be skipped");
        }
        for state in ["loading", "playing", "paused"] {
            assert!(!watchdog_skips(state, false), "{state} must be watched");
        }
        // A reconnect that has opened its stream is watched like a first open (Sprint 13).
        assert!(!watchdog_skips("reconnecting", true));
    }

    #[test]
    fn a_startup_timeout_with_no_stream_open_counts_against_the_server() {
        assert!(startup_never_opened(STARTUP_TIMEOUT_REASON, None));
        assert!(startup_never_opened(STARTUP_TIMEOUT_REASON, Some("")));
        // The stream opened: the server answered, so the slow start is something else.
        assert!(!startup_never_opened(STARTUP_TIMEOUT_REASON, Some("hls")));
        assert!(!startup_never_opened("Stream stalled", None));
        for state in ["idle", "slot-wait", "error", "ended"] {
            assert!(watchdog_skips(state, true), "{state} stays skipped");
        }
    }

    #[test]
    fn audio_only_streams_never_trip_the_frozen_frame_check() {
        // No video track: whatever the VO and frame rate say, there is nothing to judge.
        for (vo_ok, fps, level) in [(false, 0.0, 0), (true, 0.0, 0), (false, 0.0, 2), (true, 25.0, 1)] {
            assert_eq!(frozen_frame_symptom("", vo_ok, fps, level), None);
        }
    }

    #[test]
    fn frozen_frame_symptom_classifies_video_streams() {
        assert_eq!(frozen_frame_symptom("h264", true, 25.0, 0), None);
        assert_eq!(frozen_frame_symptom("h264", false, 0.0, 0), Some(FrozenFrameAction::VoFallback));
        assert_eq!(frozen_frame_symptom("h264", false, 25.0, 1), Some(FrozenFrameAction::VoFallback));
        assert_eq!(frozen_frame_symptom("h264", false, 0.0, 2), Some(FrozenFrameAction::Reconnect));
        assert_eq!(frozen_frame_symptom("h264", true, 0.0, 0), Some(FrozenFrameAction::Reconnect));
        assert_eq!(frozen_frame_symptom("h264", true, 0.1, 0), Some(FrozenFrameAction::Reconnect));
    }

    #[test]
    fn reconfigs_count_as_progress_only_once_playing() {
        assert!(reconfig_counts_as_progress("playing"));
        assert!(reconfig_counts_as_progress("paused"));
        for state in ["loading", "slot-wait", "reconnecting", "ended", "error", "idle"] {
            assert!(!reconfig_counts_as_progress(state), "{state}");
        }
    }

    #[test]
    fn metadata_refresh_never_revives_an_ended_or_waiting_stream() {
        assert_eq!(metadata_refresh_state("ended"), None);
        assert_eq!(metadata_refresh_state("playing"), Some("playing"));
        assert_eq!(metadata_refresh_state("paused"), Some("paused"));
        for state in ["loading", "reconnecting", "slot-wait", "error", "idle"] {
            assert_eq!(metadata_refresh_state(state), Some(state));
        }
    }
}
