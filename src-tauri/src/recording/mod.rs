pub mod disk_writer;
pub mod live_share;
pub mod recorder;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::db::sqlite::Database;
use crate::error::AppResult;
use crate::recording::live_share::LiveShare;
use crate::recording::recorder::{
    RecordingControl,
    free_space_bytes, record_stream_to_file, GAP_TOLERANCE_MS, MIN_START_FREE_BYTES,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingItem {
    pub id: String,
    pub channel_id: String,
    pub source_id: String,
    pub channel_name: String,
    pub title: String,
    pub start_utc_ms: i64,
    pub stop_utc_ms: i64,
    pub state: String,
    pub file_path: String,
    pub bytes_written: u64,
    pub note: String,
    pub position_ms: i64,
    /// Never sent over IPC (P1-23): an Xtream stream URL carries the account's password. Stored
    /// encrypted in `recordings.stream_url_enc`.
    #[serde(skip_serializing, default)]
    pub stream_url: String,
    /// Whether a stream address is stored for this recording (what the UI may know).
    #[serde(default)]
    pub has_stream: bool,
    pub user_agent: String,
    pub referrer: String,
    /// The padding already applied to `start_utc_ms` / `stop_utc_ms`, kept so it can be changed
    /// later (P4-06).
    #[serde(default = "default_pre_pad")]
    pub pre_pad_sec: i64,
    #[serde(default = "default_post_pad")]
    pub post_pad_sec: i64,
    /// `once`, `daily` or `weekly`: when a repeating recording starts (or its window is
    /// missed), the next one is scheduled (P4-06).
    #[serde(default = "default_repeat")]
    pub repeat_rule: String,
}

pub const DEFAULT_PRE_PAD_SEC: i64 = 60;
pub const DEFAULT_POST_PAD_SEC: i64 = 120;
/// The most padding allowed on either side.
pub const MAX_PAD_SEC: i64 = 3_600;
pub const REPEAT_RULES: [&str; 3] = ["once", "daily", "weekly"];

fn default_pre_pad() -> i64 {
    DEFAULT_PRE_PAD_SEC
}
fn default_post_pad() -> i64 {
    DEFAULT_POST_PAD_SEC
}
fn default_repeat() -> String {
    "once".into()
}

/// How long until a repeating recording comes round again, or `None` for `once`.
pub fn repeat_period_ms(rule: &str) -> Option<i64> {
    match rule {
        "daily" => Some(86_400_000),
        "weekly" => Some(7 * 86_400_000),
        _ => None,
    }
}

/// The next occurrence of a repeating recording: the same channel, title, padding and rule, a
/// whole number of periods later and still ahead of `now`. Its id is the series id (the part
/// before any `@`) and its start, so making it twice gives the same row (P4-06).
pub fn next_occurrence(item: &RecordingItem, now: i64) -> Option<RecordingItem> {
    let period = repeat_period_ms(&item.repeat_rule)?;
    let mut start = item.start_utc_ms + period;
    let mut stop = item.stop_utc_ms + period;
    while stop <= now {
        start += period;
        stop += period;
    }
    let series = item.id.split('@').next().unwrap_or(&item.id);
    Some(RecordingItem {
        id: format!("{series}@{start}"),
        start_utc_ms: start,
        stop_utc_ms: stop,
        state: "scheduled".into(),
        file_path: String::new(),
        bytes_written: 0,
        note: String::new(),
        position_ms: 0,
        ..item.clone()
    })
}

/// What a running recording has done so far, sent once a second as `recording-progress`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingProgress {
    pub id: String,
    pub bytes_written: u64,
    pub elapsed_ms: i64,
    pub started_at_ms: i64,
}

struct ActiveJob {
    channel_id: String,
    stop_flag: Arc<AtomicBool>,
    /// Bytes received so far (P4-06).
    bytes: Arc<AtomicU64>,
    started_at_ms: i64,
    /// Turns true once the job has flushed its file and written its final state (P1-20).
    done: tokio::sync::watch::Receiver<bool>,
}

/// What `DvrManager::shutdown` did (P1-20).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DvrShutdownReport {
    pub jobs: usize,
    pub finished: usize,
    pub elapsed_ms: u64,
}

/// The scheduler looks at least this often (missed windows, a clock change).
const SCHEDULER_MAX_SLEEP_MS: i64 = 10_000;

pub struct DvrManager {
    db: Arc<Database>,
    recordings_dir: PathBuf,
    live_share: Arc<LiveShare>,
    active: Arc<Mutex<HashMap<String, ActiveJob>>>,
    /// Set by `shutdown`: no job starts after it (P1-20).
    shutting_down: AtomicBool,
    /// Wakes the scheduler when a schedule is added or changed (P4-06).
    wake: tokio::sync::Notify,
}

impl DvrManager {
    pub fn new(db: Arc<Database>, recordings_dir: PathBuf, live_share: Arc<LiveShare>) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&recordings_dir);
        Arc::new(Self {
            db,
            recordings_dir,
            live_share,
            active: Arc::new(Mutex::new(HashMap::new())),
            shutting_down: AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
        })
    }

    /// A schedule was added or changed: the scheduler looks again now (P4-06).
    pub fn schedule_changed(&self) {
        self.wake.notify_one();
    }

    /// Bytes received and time recorded so far for each running recording (P4-06).
    pub fn active_progress(&self) -> Vec<RecordingProgress> {
        let now = now_ms();
        self.active
            .lock()
            .iter()
            .map(|(id, job)| RecordingProgress {
                id: id.clone(),
                bytes_written: job.bytes.load(Ordering::Relaxed),
                elapsed_ms: (now - job.started_at_ms).max(0),
                started_at_ms: job.started_at_ms,
            })
            .collect()
    }

    /// Sends `recording-progress` once a second while any recording runs, and once with an empty
    /// list when the last one ends (P4-06).
    pub fn spawn_progress_events(self: &Arc<Self>, app: tauri::AppHandle) {
        use tauri::Emitter;
        let mgr = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut had_any = false;
            loop {
                ticker.tick().await;
                if mgr.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                let progress = mgr.active_progress();
                let any = !progress.is_empty();
                if any || had_any {
                    let _ = app.emit("recording-progress", progress);
                }
                had_any = any;
            }
        });
    }

    /// Schedules the next occurrence of a repeating recording, once (P4-06).
    fn schedule_next_occurrence(&self, item: &RecordingItem) {
        if let Some(next) = next_occurrence(item, now_ms()) {
            let _ = self.db.insert_recording_if_absent(&next);
        }
    }

    pub fn recordings_dir(&self) -> &PathBuf {
        &self.recordings_dir
    }

    pub fn live_share(&self) -> &Arc<LiveShare> {
        &self.live_share
    }

    pub fn active_share_url_for_channel(&self, channel_id: &str) -> Option<String> {
        let rec_id = {
            let g = self.active.lock();
            g.iter()
                .find(|(_, job)| job.channel_id == channel_id)
                .map(|(id, _)| id.clone())
        }?;
        if self.live_share.is_open(&rec_id) {
            Some(self.live_share.url(&rec_id))
        } else {
            None
        }
    }

    /// Rows left in `recording` by a crash or a killed process (P1-19). Each becomes `partial` if
    /// its file holds data, else `failed`, with bytesWritten set to the file's real size. If the
    /// recording's window is still open, a continuation row (`<id>-part2`, `-part3`, ...) is
    /// scheduled from now to the same end, and the scheduler's first tick starts it. Call before
    /// `spawn_scheduler`. Returns (rows reconciled, continuations scheduled).
    pub fn reconcile_interrupted(&self) -> (usize, usize) {
        let Ok(items) = self.db.list_recordings() else {
            return (0, 0);
        };
        let mut taken: std::collections::HashSet<String> = items.iter().map(|i| i.id.clone()).collect();
        let now = now_ms();
        let (mut reconciled, mut continued) = (0, 0);
        for item in items.iter().filter(|i| i.state == "recording") {
            let size = if item.file_path.trim().is_empty() {
                0
            } else {
                std::fs::metadata(&item.file_path).map(|m| m.len()).unwrap_or(0)
            };
            let state = if size > 0 { "partial" } else { "failed" };
            if self
                .db
                .update_recording_progress(&item.id, state, size, "app closed during recording")
                .is_ok()
            {
                reconciled += 1;
            }
            if now >= item.stop_utc_ms || item.stream_url.is_empty() {
                continue;
            }
            let (base, part) = split_part_suffix(&item.id);
            let mut next_part = part + 1;
            while taken.contains(&format!("{base}-part{next_part}")) {
                next_part += 1;
            }
            let mut next = item.clone();
            next.id = format!("{base}-part{next_part}");
            next.title = format!("{} (part {next_part})", strip_part_title(&item.title));
            next.start_utc_ms = now;
            next.state = "scheduled".into();
            next.file_path = String::new();
            next.bytes_written = 0;
            next.position_ms = 0;
            next.note = format!("continues an interrupted recording ({})", item.id);
            // The interrupted part already scheduled the next occurrence (P4-06).
            next.repeat_rule = "once".into();
            if self.db.upsert_recording(&next).is_ok() {
                taken.insert(next.id);
                continued += 1;
            }
        }
        (reconciled, continued)
    }

    pub fn spawn_scheduler(self: &Arc<Self>) -> tauri::async_runtime::JoinHandle<()> {
        let mgr = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            loop {
                // Wakes at the next start, so a recording starts on time (P4-06), and at least
                // every 10 s for windows that were missed.
                let next = mgr.tick_scheduler().await;
                let wait_ms = next.map(|t| (t - now_ms()).clamp(0, SCHEDULER_MAX_SLEEP_MS)).unwrap_or(SCHEDULER_MAX_SLEEP_MS);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(wait_ms as u64)) => {}
                    _ = mgr.wake.notified() => {}
                }
            }
        })
    }

    /// Starts what is due and settles missed windows; returns the next start still ahead.
    async fn tick_scheduler(self: &Arc<Self>) -> Option<i64> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return None;
        }
        let Ok(items) = self.db.list_recordings() else {
            return None;
        };
        let now = now_ms();
        let mut next_start: Option<i64> = None;

        for mut item in items {
            if item.state != "scheduled" {
                continue;
            }
            if item.stop_utc_ms <= now {
                item.state = "failed".to_string();
                item.note = "missed scheduled window".to_string();
                let _ = self.db.upsert_recording(&item);
                self.schedule_next_occurrence(&item);
                continue;
            }
            if item.start_utc_ms <= now && now < item.stop_utc_ms {
                let already_active = self.active.lock().contains_key(&item.id);
                if !already_active {
                    self.start_recording_job(item);
                }
            } else {
                next_start = Some(next_start.map_or(item.start_utc_ms, |n| n.min(item.start_utc_ms)));
            }
        }
        next_start
    }

    pub fn start_recording_job(self: &Arc<Self>, mut item: RecordingItem) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        if free_space_bytes(&self.recordings_dir) < MIN_START_FREE_BYTES {
            item.state = "failed".to_string();
            item.note = "not enough free disk space (need at least 400 MB)".to_string();
            let _ = self.db.upsert_recording(&item);
            self.schedule_next_occurrence(&item);
            return;
        }

        // A new recording gets a file of its own: a name with seconds and an id suffix, and
        // never one that exists (P4-04).
        if item.file_path.trim().is_empty()
            || (item.bytes_written == 0 && Path::new(&item.file_path).exists())
        {
            item.file_path = unused_recording_path(&self.recordings_dir, &item.title, &item.channel_name, item.start_utc_ms, &item.id)
                .to_string_lossy()
                .into_owned();
        }
        item.state = "recording".to_string();
        let _ = self.db.upsert_recording(&item);
        self.schedule_next_occurrence(&item);

        let ctl = RecordingControl::default();
        ctl.bytes.store(item.bytes_written, Ordering::Relaxed);
        let stop_flag = Arc::clone(&ctl.stop);
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        {
            let mut g = self.active.lock();
            if g.contains_key(&item.id) {
                return;
            }
            g.insert(
                item.id.clone(),
                ActiveJob {
                    channel_id: item.channel_id.clone(),
                    stop_flag: Arc::clone(&stop_flag),
                    bytes: Arc::clone(&ctl.bytes),
                    started_at_ms: now_ms(),
                    done: done_rx,
                },
            );
        }

        let mgr = Arc::clone(self);
        tauri::async_runtime::spawn(crate::perf::PollTimed::new("recorder", async move {
            let rec_id = item.id.clone();
            let file_path = PathBuf::from(&item.file_path);
            let db_progress = Arc::clone(&mgr.db);
            let rec_id_progress = rec_id.clone();

            // The stored URL may carry playlist headers as a pipe suffix (P1-32).
            let stream = crate::parsers::m3u::parse_pipe_headers(&item.stream_url);
            let res = record_stream_to_file(
                rec_id.clone(),
                stream.url,
                item.user_agent.clone(),
                item.referrer.clone(),
                stream.extra_headers,
                &file_path,
                item.stop_utc_ms,
                item.bytes_written,
                ctl,
                Arc::clone(&mgr.live_share),
                // On the recording's writer thread, every 5 s after a flush (P2-19).
                move |total_bytes| {
                    let _ = db_progress.update_recording_progress(&rec_id_progress, "recording", total_bytes, "");
                },
            )
            .await;

            let final_state = if res.bytes == 0 {
                "failed"
            } else if res.stopped_early || res.gap_ms > GAP_TOLERANCE_MS {
                "partial"
            } else {
                "done"
            };

            let db = Arc::clone(&mgr.db);
            let (id, note) = (rec_id.clone(), res.note.clone());
            let _ = tauri::async_runtime::spawn_blocking(move || {
                db.update_recording_progress(&id, final_state, res.bytes, &note)
            })
            .await;
            // Only now is the job finished: the file is flushed and closed and the final state
            // written, so a waiting stop/delete/shutdown can rely on both (P1-20).
            mgr.active.lock().remove(&rec_id);
            let _ = done_tx.send(true);
        }));
    }

    /// Asks an active job to stop and waits until it has finished (file closed, final state
    /// written). `None` if the job is not active; `Some(false)` if it did not finish in time.
    async fn stop_and_wait(&self, id: &str, timeout: Duration) -> Option<bool> {
        let mut done = {
            let g = self.active.lock();
            let job = g.get(id)?;
            job.stop_flag.store(true, Ordering::Relaxed);
            job.done.clone()
        };
        // A dropped sender (the task ended without signalling) also means it is gone.
        let finished = tokio::time::timeout(timeout, done.wait_for(|d| *d)).await;
        Some(!matches!(finished, Err(_)))
    }

    /// Stops every active job and waits up to `timeout` for all of them; a job that does not
    /// finish in time gets its final state written here. No job starts afterwards. Called by the
    /// app's teardown (P1-21).
    pub async fn shutdown(&self, timeout: Duration) -> DvrShutdownReport {
        let t0 = std::time::Instant::now();
        self.shutting_down.store(true, Ordering::SeqCst);
        let jobs: Vec<(String, tokio::sync::watch::Receiver<bool>)> = {
            let g = self.active.lock();
            g.iter()
                .map(|(id, job)| {
                    job.stop_flag.store(true, Ordering::Relaxed);
                    (id.clone(), job.done.clone())
                })
                .collect()
        };
        let deadline = tokio::time::Instant::now() + timeout;
        let mut finished = 0;
        for (id, mut done) in jobs.iter().cloned() {
            match tokio::time::timeout_at(deadline, done.wait_for(|d| *d)).await {
                Err(_) => {
                    if let Ok(Some(item)) = self.db.get_recording(&id) {
                        let state = if item.bytes_written > 0 { "partial" } else { "failed" };
                        let _ = self.db.update_recording_progress(
                            &id,
                            state,
                            item.bytes_written,
                            "app closed during recording",
                        );
                    }
                }
                Ok(_) => finished += 1,
            }
        }
        DvrShutdownReport {
            jobs: jobs.len(),
            finished,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        }
    }

    /// Returns once the job has finished: its file is closed and its final state written (P1-20).
    pub async fn stop_recording(&self, id: &str) -> AppResult<()> {
        let was_active = match self.stop_and_wait(id, Duration::from_secs(5)).await {
            Some(true) => true,
            Some(false) => {
                return Err(crate::error::AppError::Invalid(
                    "The recording did not stop within 5 seconds.".into(),
                ))
            }
            None => false,
        };

        if !was_active {
            if let Some(mut item) = self.db.get_recording(id)? {
                if item.state == "scheduled" {
                    item.state = "failed".to_string();
                    item.note = "stopped before start".to_string();
                    self.db.upsert_recording(&item)?;
                } else if item.state == "recording" {
                    let next_state = if item.bytes_written > 0 {
                        "partial"
                    } else {
                        "failed"
                    };
                    self.db
                        .update_recording_progress(id, next_state, item.bytes_written, "stopped")?;
                }
            }
        }
        Ok(())
    }

    /// Stops the job (waiting for it), deletes the file, then the row. If the file cannot be
    /// deleted the row is kept and an error returned, so no file is left without its entry
    /// (P1-20).
    pub async fn delete_recording(&self, id: &str) -> AppResult<()> {
        self.stop_recording(id).await?;
        if let Some(item) = self.db.get_recording(id)? {
            if !item.file_path.trim().is_empty() {
                remove_file_with_retry(&PathBuf::from(&item.file_path)).await?;
            }
        }
        self.db.delete_recording(id)?;
        Ok(())
    }
}

/// Deletes a file, retrying up to 5 × 200 ms while another process has it open (Windows error 32,
/// for example a player still reading it). A missing file counts as deleted.
async fn remove_file_with_retry(p: &std::path::Path) -> AppResult<()> {
    const SHARING_VIOLATION: i32 = 32;
    let mut attempt = 0;
    loop {
        match std::fs::remove_file(p) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) && attempt < 5 => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => {
                return Err(crate::error::AppError::Invalid(format!(
                    "The recording file could not be deleted ({}). Close any player using it and try again.",
                    if e.raw_os_error() == Some(SHARING_VIOLATION) { "it is open in another program".to_string() } else { e.to_string() }
                )))
            }
        }
    }
}

/// `rec-part3` -> (`rec`, 3); `rec` -> (`rec`, 1).
fn split_part_suffix(id: &str) -> (&str, u32) {
    if let Some(pos) = id.rfind("-part") {
        if let Ok(n) = id[pos + 5..].parse::<u32>() {
            return (&id[..pos], n);
        }
    }
    (id, 1)
}

/// `News (part 2)` -> `News`.
fn strip_part_title(title: &str) -> &str {
    if let Some(pos) = title.rfind(" (part ") {
        let tail = &title[pos + 7..];
        if tail.ends_with(')') && tail[..tail.len() - 1].parse::<u32>().is_ok() {
            return &title[..pos];
        }
    }
    title
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Six letters and digits derived from a recording's id, so two recordings of the same title in
/// the same second still get different files (P4-04).
fn recording_id_suffix(id: &str) -> String {
    // FNV-1a: stable across runs and builds, unlike `DefaultHasher`.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    (0..6).map(|i| ALPHABET[((h >> (i * 10)) % 36) as usize] as char).collect()
}

/// A path in `dir` for a new recording that no file has yet: `safe_recording_filename`, then
/// with `-2`, `-3`, ... before the extension.
pub fn unused_recording_path(dir: &Path, title: &str, channel_name: &str, start_utc_ms: i64, id: &str) -> PathBuf {
    let name = safe_recording_filename(title, channel_name, start_utc_ms, id);
    let first = dir.join(&name);
    if !first.exists() {
        return first;
    }
    let stem = name.trim_end_matches(".ts");
    (2..)
        .map(|n| dir.join(format!("{stem}-{n}.ts")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

pub fn safe_recording_filename(title: &str, channel_name: &str, start_utc_ms: i64, id: &str) -> String {
    let dt = DateTime::<Local>::from(
        UNIX_EPOCH + Duration::from_millis(start_utc_ms.max(0) as u64),
    );
    let stamp = dt.format("%Y-%m-%d %H%M%S").to_string();
    let raw = format!("{stamp} {} - {}", title.trim(), channel_name.trim());
    let mut safe: String = raw
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control()
            {
                ' '
            } else {
                c
            }
        })
        .collect();
    safe = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    if safe.chars().count() > 120 {
        safe = safe.chars().take(120).collect();
    }
    let trimmed = safe.trim_end_matches(['.', ' ']);
    format!("{trimmed} [{}].ts", recording_id_suffix(id))
}


#[cfg(test)]
mod reconcile_tests {
    use super::*;

    /// P4-06: the next occurrence keeps the series, padding and rule, lands a whole number of
    /// periods on and ahead of now, and has the same id however often it is made.
    #[test]
    fn a_repeating_recording_comes_round_again_ahead_of_now() {
        let day = 86_400_000i64;
        let mut item = rec("rec_ab12", "Late News", "recording", "C:/r/a.ts", 1_000 * day, 1_000 * day + 1_800_000);
        item.repeat_rule = "daily".into();
        item.pre_pad_sec = 90;
        let next = next_occurrence(&item, 1_000 * day + 60_000).unwrap();
        assert_eq!((next.id.clone(), next.start_utc_ms, next.stop_utc_ms), (format!("rec_ab12@{}", 1_001 * day), 1_001 * day, 1_001 * day + 1_800_000));
        assert_eq!((next.state.as_str(), next.file_path.as_str(), next.bytes_written, next.pre_pad_sec, next.repeat_rule.as_str()), ("scheduled", "", 0, 90, "daily"));
        assert_eq!(next_occurrence(&item, 1_000 * day + 60_000).unwrap().id, next.id, "the same id each time");
        // Its own next keeps the series id; missed days are skipped.
        let later = next_occurrence(&next, 1_005 * day).unwrap();
        assert_eq!((later.id.clone(), later.start_utc_ms), (format!("rec_ab12@{}", 1_005 * day), 1_005 * day));
        item.repeat_rule = "weekly".into();
        assert_eq!(next_occurrence(&item, 0).unwrap().start_utc_ms, 1_007 * day);
        item.repeat_rule = "once".into();
        assert!(next_occurrence(&item, 0).is_none());
    }

    fn rec(id: &str, title: &str, state: &str, file: &str, start: i64, stop: i64) -> RecordingItem {
        RecordingItem {
            id: id.into(),
            channel_id: "s1:1".into(),
            source_id: "s1".into(),
            channel_name: "News 24".into(),
            title: title.into(),
            start_utc_ms: start,
            stop_utc_ms: stop,
            state: state.into(),
            file_path: file.into(),
            bytes_written: 1,
            note: String::new(),
            position_ms: 0,
            stream_url: "http://tv.test/live/a.ts".into(),
            has_stream: true,
            user_agent: String::new(),
            referrer: String::new(),
            pre_pad_sec: DEFAULT_PRE_PAD_SEC,
            post_pad_sec: DEFAULT_POST_PAD_SEC,
            repeat_rule: "once".into(),
        }
    }

    #[test]
    fn interrupted_rows_are_settled_and_open_windows_continue() {
        let dir = std::env::temp_dir().join(format!("echo-p119-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let with_data = dir.join("with-data.ts");
        std::fs::write(&with_data, vec![0u8; 4096]).unwrap();
        let empty = dir.join("empty.ts");
        std::fs::write(&empty, b"").unwrap();

        let db = Arc::new(Database::open_in_memory().unwrap());
        let now = now_ms();
        // Open window, file has data: partial + continuation.
        db.upsert_recording(&rec("r1", "Match", "recording", with_data.to_str().unwrap(), now - 60_000, now + 600_000)).unwrap();
        // Open window, empty file, already a part 2: failed + part 3 (part 3 already taken -> part 4).
        db.upsert_recording(&rec("r2-part2", "Talk (part 2)", "recording", empty.to_str().unwrap(), now - 60_000, now + 600_000)).unwrap();
        db.upsert_recording(&rec("r2-part3", "Talk (part 3)", "done", "", now - 60_000, now + 600_000)).unwrap();
        // Window over, no file: failed, no continuation.
        db.upsert_recording(&rec("r3", "Old", "recording", "", now - 600_000, now - 60_000)).unwrap();
        // Untouched states.
        db.upsert_recording(&rec("r4", "Done", "done", "", now - 600_000, now - 60_000)).unwrap();

        let dvr = DvrManager::new(Arc::clone(&db), dir.clone(), LiveShare::new());
        assert_eq!(dvr.reconcile_interrupted(), (3, 2));

        let all = db.list_recordings().unwrap();
        let get = |id: &str| all.iter().find(|r| r.id == id).cloned();
        let r1 = get("r1").unwrap();
        assert_eq!((r1.state.as_str(), r1.bytes_written), ("partial", 4096));
        assert_eq!(r1.note, "app closed during recording");
        assert_eq!(get("r2-part2").unwrap().state, "failed");
        assert_eq!(get("r3").unwrap().state, "failed");
        assert_eq!(get("r4").unwrap().state, "done");
        assert!(all.iter().all(|r| r.state != "recording"));

        let c1 = get("r1-part2").expect("continuation of r1");
        assert_eq!((c1.state.as_str(), c1.title.as_str()), ("scheduled", "Match (part 2)"));
        assert_eq!(c1.stop_utc_ms, r1.stop_utc_ms);
        assert!(c1.start_utc_ms >= now && c1.file_path.is_empty() && c1.stream_url == r1.stream_url);
        let c2 = get("r2-part4").expect("continuation of r2-part2 skips the taken part 3");
        assert_eq!(c2.title, "Talk (part 4)");
        assert!(get("r3-part2").is_none());

        // A second run finds nothing left to do.
        assert_eq!(dvr.reconcile_interrupted(), (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn part_suffixes_parse() {
        assert_eq!(split_part_suffix("rec_1-part3"), ("rec_1", 3));
        assert_eq!(split_part_suffix("rec_1"), ("rec_1", 1));
        assert_eq!(split_part_suffix("rec-partx"), ("rec-partx", 1));
        assert_eq!(strip_part_title("News (part 2)"), "News");
        assert_eq!(strip_part_title("News (part two)"), "News (part two)");
    }

    #[test]
    fn recording_names_have_seconds_and_an_id_suffix_and_never_reuse_a_file() {
        let start = 1_795_636_845_000; // 45 s past a minute
        let a = safe_recording_filename("News", "BBC One", start, "rec_a");
        let b = safe_recording_filename("News", "BBC One", start, "rec_b");
        assert_ne!(a, b, "same title, channel and second, different recordings");
        assert_eq!(a, safe_recording_filename("News", "BBC One", start, "rec_a"), "stable for one id");
        let stamp = DateTime::<Local>::from(UNIX_EPOCH + Duration::from_millis(start as u64)).format("%Y-%m-%d %H%M%S").to_string();
        assert!(a.starts_with(&format!("{stamp} News - BBC One [")) && a.ends_with("].ts"), "{a}");
        let suffix = &a[a.len() - 10..a.len() - 4];
        assert!(suffix.len() == 6 && suffix.chars().all(|c| c.is_ascii_alphanumeric()), "{a}");
        assert!(!safe_recording_filename("a/b:c*?", "x|y", start, "rec_c").contains(['/', ':', '*', '?', '|']));

        let dir = std::env::temp_dir().join(format!("echo-p404-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = unused_recording_path(&dir, "News", "BBC One", start, "rec_a");
        assert_eq!(first, dir.join(&a));
        std::fs::write(&first, b"earlier").unwrap();
        let second = unused_recording_path(&dir, "News", "BBC One", start, "rec_a");
        assert_eq!(second, dir.join(a.replace("].ts", "]-2.ts")));
        // A new recording never opens an existing file: the writer refuses rather than appends.
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let err = rt.block_on(disk_writer::RecordingWriter::open(first.clone(), 0, 0, |_| {}));
        assert_eq!(err.err().map(|e| e.kind()), Some(std::io::ErrorKind::AlreadyExists));
        assert_eq!(std::fs::read(&first).unwrap(), b"earlier");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
