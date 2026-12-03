use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::db::sqlite::Database;
use crate::error::{AppError, AppResult};
use crate::models::PlaybackSettings;
use crate::player::mpv_ffi::{
    MpvInstance, MPV_EVENT_END_FILE, MPV_EVENT_FILE_LOADED, MPV_EVENT_NONE,
    MPV_EVENT_PLAYBACK_RESTART, MPV_EVENT_SHUTDOWN,
};
use crate::player::win32_host::{is_network_connected, VideoHostPool, VideoRect};
use crate::security::log_scrub::scrub_sensitive;

const CONNECTION_RELEASE_MS: u64 = 1500;
const STARTUP_WATCHDOG_SEC: u64 = 20;
const STALL_WATCHDOG_SEC: u64 = 15;
const HEALTHY_RESET_SEC: u64 = 60;
const AUDIO_CHECK_DELAY_SEC: u64 = 4;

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
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlayTarget {
    pub channel_id: Option<String>,
    pub title: String,
    pub url: String,
    pub fallback_hls_url: Option<String>,
    pub user_agent: String,
    pub referrer: String,
    pub is_single_connection_source: bool,
    pub is_live: bool,
    pub start_position_sec: Option<f64>,
}

struct ActiveStreamState {
    target: Option<PlayTarget>,
    last_closed_at: Option<Instant>,
    last_progress_at: Option<Instant>,
    started_at: Option<Instant>,
    last_time_pos: f64,
    reconnect_attempt: u32,
    audio_fallback_checked: bool,
}

pub struct PlayerManager {
    app: AppHandle,
    db: Arc<Database>,
    host_pool: Arc<VideoHostPool>,
    generation: Arc<AtomicU64>,
    primary_mpv: Mutex<Option<Arc<MpvInstance>>>,
    multiview_mpvs: Mutex<[Option<Arc<MpvInstance>>; 4]>,
    active_audio_tile: Mutex<usize>,
    state: Mutex<ActiveStreamState>,
    telemetry: Mutex<PlayerTelemetry>,
    logs: Mutex<Vec<String>>,
    shutting_down: Arc<AtomicBool>,
}

impl PlayerManager {
    pub fn new(app: AppHandle, db: Arc<Database>, parent_hwnd: isize) -> Arc<Self> {
        let mgr = Arc::new(Self {
            app,
            db,
            host_pool: Arc::new(VideoHostPool::new(parent_hwnd)),
            generation: Arc::new(AtomicU64::new(0)),
            primary_mpv: Mutex::new(None),
            multiview_mpvs: Mutex::new([None, None, None, None]),
            active_audio_tile: Mutex::new(0),
            state: Mutex::new(ActiveStreamState {
                target: None,
                last_closed_at: None,
                last_progress_at: None,
                started_at: None,
                last_time_pos: -1.0,
                reconnect_attempt: 0,
                audio_fallback_checked: false,
            }),
            telemetry: Mutex::new(PlayerTelemetry::default()),
            logs: Mutex::new(Vec::new()),
            shutting_down: Arc::new(AtomicBool::new(false)),
        });

        Self::spawn_watchdog(Arc::clone(&mgr));
        mgr
    }

    pub fn sync_video_bounds(&self) {
        self.host_pool.sync_primary_to_parent();
    }

    pub fn push_log(&self, line: &str) {
        let scrubbed = scrub_sensitive(line);
        let mut guard = self.logs.lock().unwrap();
        if guard.len() >= 250 {
            guard.remove(0);
        }
        guard.push(scrubbed);
    }

    pub fn get_logs(&self) -> Vec<String> {
        self.logs.lock().unwrap().clone()
    }

    pub fn get_telemetry(&self) -> PlayerTelemetry {
        self.telemetry.lock().unwrap().clone()
    }

    fn emit_telemetry(&self) {
        let snap = self.telemetry.lock().unwrap().clone();
        let _ = self.app.emit("player-telemetry", snap);
    }

    fn create_configured_mpv(
        &self,
        wid_hwnd: isize,
        settings: &PlaybackSettings,
        muted: bool,
    ) -> AppResult<Arc<MpvInstance>> {
        let mpv = MpvInstance::create_uninit()?;
        mpv.set_option_string("wid", &wid_hwnd.to_string())?;
        mpv.set_option_string("vo", "gpu")?;
        mpv.set_option_string("gpu-api", "d3d11")?;
        mpv.set_option_string("hwdec", &settings.hwdec)?;
        mpv.set_option_string("ao", "wasapi")?;
        if settings.audio_device != "auto" && !settings.audio_device.trim().is_empty() {
            let _ = mpv.set_option_string("audio-device", &settings.audio_device);
        }
        mpv.set_option_string(
            "audio-exclusive",
            if settings.audio_exclusive { "yes" } else { "no" },
        )?;
        if settings.audio_passthrough {
            let _ = mpv.set_option_string("audio-spdif", "ac3,eac3,dts,dts-hd,truehd");
        }
        mpv.set_option_string("deinterlace", &settings.deinterlace)?;
        mpv.set_option_string("keep-open", "no")?;
        mpv.set_option_string("idle", "yes")?;
        mpv.set_option_string("network-timeout", "15")?;
        mpv.set_option_string("cache", "yes")?;
        mpv.set_option_string("demuxer-max-bytes", "64MiB")?;
        mpv.set_option_string("input-default-bindings", "no")?;
        mpv.set_option_string("input-vo-keyboard", "no")?;
        mpv.set_option_string("osc", "no")?;
        mpv.set_option_string("mute", if muted { "yes" } else { "no" })?;
        if settings.audio_delay_ms != 0 {
            let sec = (settings.audio_delay_ms as f64) / 1000.0;
            let _ = mpv.set_option_string("audio-delay", &format!("{sec:.3}"));
        }

        mpv.initialize()?;
        let _ = mpv.observe_property_string(1, "time-pos");
        let _ = mpv.observe_property_string(2, "pause");

        Ok(Arc::new(mpv))
    }

    pub fn play_primary(self: &Arc<Self>, target: PlayTarget) -> AppResult<()> {
        self.stop_multiview();
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let settings = self.db.get_playback_settings()?;
        let Some(hwnd) = self.host_pool.ensure_primary_hwnd() else {
            return Err(AppError::Player("Could not create video host window".into()));
        };
        self.host_pool.set_primary_visible(true);
        self.host_pool.sync_primary_to_parent();

        // Check single-connection release gap
        let wait_ms = {
            let mut st = self.state.lock().unwrap();
            let had_prev = st.target.is_some();
            if had_prev {
                st.last_closed_at = Some(Instant::now());
            }
            st.target = Some(target.clone());
            st.started_at = Some(Instant::now());
            st.last_progress_at = None;
            st.last_time_pos = -1.0;
            st.reconnect_attempt = 0;
            st.audio_fallback_checked = false;

            if (target.is_single_connection_source || settings.single_connection_release) && had_prev {
                CONNECTION_RELEASE_MS
            } else {
                0
            }
        };

        // Stop active stream immediately before waiting for slot release
        if let Some(mpv) = self.primary_mpv.lock().unwrap().as_ref() {
            let _ = mpv.command(&["stop"]);
        }

        {
            let mut tel = self.telemetry.lock().unwrap();
            tel.state = if wait_ms > 0 { "slot-wait".into() } else { "loading".into() };
            tel.channel_id = target.channel_id.clone();
            tel.title = target.title.clone();
            tel.error_message.clear();
            tel.format_label = if target.url.contains(".m3u8") {
                "HLS".into()
            } else {
                "MPEG-TS".into()
            };
        }
        self.emit_telemetry();

        let mgr = Arc::clone(self);
        std::thread::spawn(move || {
            if wait_ms > 0 {
                std::thread::sleep(Duration::from_millis(wait_ms));
            }
            if mgr.generation.load(Ordering::SeqCst) != gen || mgr.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            if let Err(e) = mgr.start_mpv_playback(gen, hwnd, &target, &settings) {
                mgr.push_log(&format!("Playback start error: {e}"));
                let mut tel = mgr.telemetry.lock().unwrap();
                tel.state = "error".into();
                tel.error_message = e.to_string();
                drop(tel);
                mgr.emit_telemetry();
            }
        });

        Ok(())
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

        let mpv = {
            let mut guard = self.primary_mpv.lock().unwrap();
            if let Some(ref existing) = *guard {
                Arc::clone(existing)
            } else {
                let muted = self.telemetry.lock().unwrap().muted;
                let created = self.create_configured_mpv(hwnd, settings, muted)?;
                *guard = Some(Arc::clone(&created));
                Self::spawn_event_loop(Arc::clone(self), Arc::clone(&created), gen);
                created
            }
        };

        if !target.user_agent.trim().is_empty() {
            let _ = mpv.set_property_string("user-agent", target.user_agent.trim());
        } else {
            let _ = mpv.set_property_string("user-agent", "EchoStreamTV/1.7.0");
        }
        if !target.referrer.trim().is_empty() {
            let _ = mpv.set_property_string("referrer", target.referrer.trim());
        }

        if let Some(start_sec) = target.start_position_sec {
            if start_sec > 5.0 {
                let _ = mpv.set_property_string("start", &format!("{start_sec:.1}"));
            } else {
                let _ = mpv.set_property_string("start", "none");
            }
        } else {
            let _ = mpv.set_property_string("start", "none");
        }

        self.push_log(&format!("Opening stream: {}", target.url));
        mpv.command(&["loadfile", &target.url, "replace"])?;
        Ok(())
    }

    fn spawn_event_loop(mgr: Arc<Self>, mpv: Arc<MpvInstance>, _initial_gen: u64) {
        std::thread::spawn(move || loop {
            if mgr.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            let ev = mpv.wait_event(0.25);
            match ev.event_id {
                MPV_EVENT_NONE => continue,
                MPV_EVENT_SHUTDOWN => break,
                MPV_EVENT_FILE_LOADED | MPV_EVENT_PLAYBACK_RESTART => {
                    {
                        let mut st = mgr.state.lock().unwrap();
                        st.last_progress_at = Some(Instant::now());
                    }
                    mgr.refresh_telemetry_from_mpv(&mpv, "playing");
                }
                MPV_EVENT_END_FILE => {
                    if mgr.shutting_down.load(Ordering::SeqCst) {
                        break;
                    }
                    let should_recover = {
                        let st = mgr.state.lock().unwrap();
                        st.target.as_ref().map_or(false, |t| t.is_live)
                    };
                    if should_recover {
                        mgr.schedule_reconnect("Stream ended unexpectedly");
                    } else {
                        let mut tel = mgr.telemetry.lock().unwrap();
                        tel.state = "idle".into();
                        drop(tel);
                        mgr.emit_telemetry();
                    }
                }
                _ => {}
            }
        });
    }

    fn refresh_telemetry_from_mpv(&self, mpv: &MpvInstance, state_name: &str) {
        let v_codec = mpv.get_property_string("video-codec").unwrap_or_default();
        let a_codec = mpv.get_property_string("audio-codec-name").unwrap_or_default();
        let width = mpv
            .get_property_string("width")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let height = mpv
            .get_property_string("height")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let fps = mpv
            .get_property_string("container-fps")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let hwdec = mpv.get_property_string("hwdec-current").unwrap_or_default();
        let a_ch = mpv.get_property_string("audio-params/channel-count").unwrap_or_default();
        let time_pos = mpv
            .get_property_string("time-pos")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let duration = mpv
            .get_property_string("duration")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let paused = mpv.get_property_string("pause").as_deref() == Some("yes");
        let muted = mpv.get_property_string("mute").as_deref() == Some("yes");
        let volume = mpv
            .get_property_string("volume")
            .and_then(|s| s.parse::<f64>().ok())
            .map(|v| v.round() as i32)
            .unwrap_or(100);

        let tracks = Self::read_tracks(mpv);

        {
            let mut tel = self.telemetry.lock().unwrap();
            tel.state = state_name.into();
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
            tel.duration = duration;
            tel.paused = paused;
            tel.muted = muted;
            tel.volume = volume;
            tel.tracks = tracks;
        }
        self.emit_telemetry();
    }

    fn read_tracks(mpv: &MpvInstance) -> Vec<TrackInfo> {
        let count = mpv
            .get_property_string("track-list/count")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let mut out = Vec::new();
        for i in 0..count.min(32) {
            let kind = mpv
                .get_property_string(&format!("track-list/{i}/type"))
                .unwrap_or_default();
            if kind != "audio" && kind != "sub" {
                continue;
            }
            let id = mpv
                .get_property_string(&format!("track-list/{i}/id"))
                .and_then(|s| s.parse::<i64>().ok())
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
                .get_property_string(&format!("track-list/{i}/selected"))
                .as_deref()
                == Some("yes");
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
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            if mgr.shutting_down.load(Ordering::SeqCst) {
                break;
            }
            let mpv_opt = mgr.primary_mpv.lock().unwrap().as_ref().map(Arc::clone);
            let Some(mpv) = mpv_opt else {
                continue;
            };

            let cur_state = mgr.telemetry.lock().unwrap().state.clone();
            if cur_state == "idle" || cur_state == "slot-wait" {
                continue;
            }

            let time_pos = mpv
                .get_property_string("time-pos")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(-1.0);
            let paused = mpv.get_property_string("pause").as_deref() == Some("yes");

            let mut trigger_reconnect: Option<&'static str> = None;
            let mut trigger_hls_fallback: Option<(PlayTarget, String)> = None;
            let mut should_emit = false;

            {
                let mut st = mgr.state.lock().unwrap();
                let now = Instant::now();
                if time_pos >= 0.0 && (time_pos - st.last_time_pos).abs() > 0.05 {
                    st.last_time_pos = time_pos;
                    st.last_progress_at = Some(now);
                    should_emit = true;

                    if let Some(started) = st.started_at {
                        if now.duration_since(started).as_secs() >= HEALTHY_RESET_SEC {
                            st.reconnect_attempt = 0;
                        }
                        // Check MPEG-TS -> HLS audio fallback after 4s of playback
                        if !st.audio_fallback_checked
                            && now.duration_since(started).as_secs() >= AUDIO_CHECK_DELAY_SEC
                        {
                            st.audio_fallback_checked = true;
                            let a_codec = mpv.get_property_string("audio-codec-name").unwrap_or_default();
                            let v_codec = mpv.get_property_string("video-codec").unwrap_or_default();
                            if !v_codec.is_empty() && a_codec.is_empty() {
                                if let Some(ref t) = st.target {
                                    if let Some(ref hls_url) = t.fallback_hls_url {
                                        if t.url != *hls_url {
                                            trigger_hls_fallback = Some((t.clone(), hls_url.clone()));
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else if !paused {
                    if let Some(last_prog) = st.last_progress_at {
                        if st.target.as_ref().map_or(false, |t| t.is_live)
                            && now.duration_since(last_prog).as_secs() >= STALL_WATCHDOG_SEC
                        {
                            trigger_reconnect = Some("Stream stalled");
                        }
                    } else if let Some(started) = st.started_at {
                        if st.target.as_ref().map_or(false, |t| t.is_live)
                            && now.duration_since(started).as_secs() >= STARTUP_WATCHDOG_SEC
                        {
                            trigger_reconnect = Some("Stream startup timed out");
                        }
                    }
                }
            }

            if let Some((mut t, hls_url)) = trigger_hls_fallback {
                mgr.push_log("No decodable audio on MPEG-TS; switching channel to HLS fallback");
                if let Some(ref cid) = t.channel_id {
                    let _ = mgr.db.set_channel_hls_fallback(cid, true);
                }
                t.url = hls_url;
                let _ = mgr.play_primary(t);
                continue;
            }

            if let Some(reason) = trigger_reconnect {
                mgr.schedule_reconnect(reason);
                continue;
            }

            if should_emit {
                mgr.refresh_telemetry_from_mpv(&mpv, "playing");
            }
        });
    }

    fn schedule_reconnect(self: &Arc<Self>, reason: &str) {
        let gen = self.generation.load(Ordering::SeqCst);
        let (target_opt, delay_sec) = {
            let mut st = self.state.lock().unwrap();
            let Some(t) = st.target.clone() else {
                return;
            };
            st.reconnect_attempt += 1;
            let delay = match st.reconnect_attempt {
                1 => 3,
                2 => 6,
                3 => 12,
                _ => 20,
            };
            st.last_progress_at = None;
            st.started_at = Some(Instant::now());
            (Some(t), delay)
        };

        let Some(target) = target_opt else {
            return;
        };

        self.push_log(&format!("{reason}; reconnecting in {delay_sec}s"));
        {
            let mut tel = self.telemetry.lock().unwrap();
            tel.state = "reconnecting".into();
            tel.error_message = format!("{reason} — retrying in {delay_sec}s");
        }
        self.emit_telemetry();

        let mgr = Arc::clone(self);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(delay_sec));
            if mgr.generation.load(Ordering::SeqCst) != gen || mgr.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            if let Ok(settings) = mgr.db.get_playback_settings() {
                if let Some(hwnd) = mgr.host_pool.ensure_primary_hwnd() {
                    let _ = mgr.start_mpv_playback(gen, hwnd, &target, &settings);
                }
            }
        });
    }

    pub fn stop_primary(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        {
            let mut st = self.state.lock().unwrap();
            st.target = None;
            st.last_closed_at = Some(Instant::now());
            st.last_progress_at = None;
            st.started_at = None;
        }
        if let Some(mpv) = self.primary_mpv.lock().unwrap().as_ref() {
            let _ = mpv.command(&["stop"]);
        }
        self.host_pool.set_primary_visible(false);
        let mut tel = self.telemetry.lock().unwrap();
        *tel = PlayerTelemetry::default();
        drop(tel);
        self.emit_telemetry();
    }

    pub fn toggle_pause(&self) -> AppResult<bool> {
        let mpv_opt = self.primary_mpv.lock().unwrap().as_ref().map(Arc::clone);
        let Some(mpv) = mpv_opt else {
            return Ok(false);
        };
        let cur = mpv.get_property_string("pause").as_deref() == Some("yes");
        let next = !cur;
        mpv.set_property_string("pause", if next { "yes" } else { "no" })?;
        self.refresh_telemetry_from_mpv(&mpv, if next { "paused" } else { "playing" });
        Ok(next)
    }

    pub fn toggle_mute(&self) -> AppResult<bool> {
        let mpv_opt = self.primary_mpv.lock().unwrap().as_ref().map(Arc::clone);
        let mut tel = self.telemetry.lock().unwrap();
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
            let mut tel = self.telemetry.lock().unwrap();
            tel.volume = clamped;
        }
        if let Some(mpv) = self.primary_mpv.lock().unwrap().as_ref() {
            mpv.set_property_string("volume", &clamped.to_string())?;
        }
        self.emit_telemetry();
        Ok(())
    }

    pub fn seek_relative(&self, delta_sec: f64) -> AppResult<()> {
        if let Some(mpv) = self.primary_mpv.lock().unwrap().as_ref() {
            mpv.command(&["seek", &format!("{delta_sec:.1}"), "relative"])?;
        }
        Ok(())
    }

    pub fn seek_absolute(&self, pos_sec: f64) -> AppResult<()> {
        if let Some(mpv) = self.primary_mpv.lock().unwrap().as_ref() {
            mpv.command(&["seek", &format!("{:.1}", pos_sec.max(0.0)), "absolute"])?;
        }
        Ok(())
    }

    pub fn select_track(&self, kind: &str, id: i64) -> AppResult<()> {
        let Some(mpv) = self.primary_mpv.lock().unwrap().as_ref().map(Arc::clone) else {
            return Ok(());
        };
        let prop = if kind == "sub" { "sid" } else { "aid" };
        let val = if id <= 0 { "no".to_string() } else { id.to_string() };
        mpv.set_property_string(prop, &val)?;
        self.refresh_telemetry_from_mpv(&mpv, "playing");
        Ok(())
    }

    pub fn apply_live_settings(&self, settings: &PlaybackSettings) {
        if let Some(mpv) = self.primary_mpv.lock().unwrap().as_ref() {
            let _ = mpv.set_property_string("hwdec", &settings.hwdec);
            let _ = mpv.set_property_string("deinterlace", &settings.deinterlace);
            let sec = (settings.audio_delay_ms as f64) / 1000.0;
            let _ = mpv.set_property_string("audio-delay", &format!("{sec:.3}"));
        }
    }

    // --- Multi-View (capped at 4 concurrent GPU decoders) ---
    pub fn set_multiview_tile(
        &self,
        index: usize,
        rect: VideoRect,
        url: &str,
        user_agent: &str,
        referrer: &str,
    ) -> AppResult<()> {
        if index >= 4 {
            return Ok(());
        }
        self.stop_primary();
        let settings = self.db.get_playback_settings()?;
        let Some(hwnd) = self.host_pool.ensure_tile_hwnd(index, rect) else {
            return Err(AppError::Player("Could not create Multi-View tile HWND".into()));
        };
        let active_audio = *self.active_audio_tile.lock().unwrap();
        let muted = index != active_audio;

        let mut tiles = self.multiview_mpvs.lock().unwrap();
        let mpv = if let Some(ref existing) = tiles[index] {
            Arc::clone(existing)
        } else {
            let created = self.create_configured_mpv(hwnd, &settings, muted)?;
            tiles[index] = Some(Arc::clone(&created));
            created
        };

        if !user_agent.trim().is_empty() {
            let _ = mpv.set_property_string("user-agent", user_agent.trim());
        }
        if !referrer.trim().is_empty() {
            let _ = mpv.set_property_string("referrer", referrer.trim());
        }
        let _ = mpv.set_property_string("mute", if muted { "yes" } else { "no" });
        mpv.command(&["loadfile", url, "replace"])?;
        Ok(())
    }

    pub fn update_multiview_rects(&self, rects: &[VideoRect]) {
        for (i, rect) in rects.iter().take(4).enumerate() {
            let _ = self.host_pool.ensure_tile_hwnd(i, *rect);
        }
    }

    pub fn set_multiview_audio_tile(&self, index: usize) {
        if index >= 4 {
            return;
        }
        *self.active_audio_tile.lock().unwrap() = index;
        let tiles = self.multiview_mpvs.lock().unwrap();
        for (i, slot) in tiles.iter().enumerate() {
            if let Some(ref mpv) = slot {
                let _ = mpv.set_property_string("mute", if i == index { "no" } else { "yes" });
            }
        }
    }

    pub fn stop_multiview(&self) {
        let mut tiles = self.multiview_mpvs.lock().unwrap();
        for slot in tiles.iter_mut() {
            if let Some(mpv) = slot.take() {
                let _ = mpv.command(&["stop"]);
                mpv.wakeup();
            }
        }
        self.host_pool.hide_all_tiles();
    }

    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.stop_primary();
        self.stop_multiview();
        if let Some(mpv) = self.primary_mpv.lock().unwrap().take() {
            mpv.wakeup();
        }
    }
}
