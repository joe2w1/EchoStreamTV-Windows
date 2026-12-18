//! Movie, episode and catch-up downloads (P4-11), after IPTVnator's download manager
//! (`docs/architecture/download-manager.md`).
//!
//! A persisted queue in the `downloads` table, worked first in, first out with at most one
//! transfer per source (providers limit connections per account). Each transfer resolves its
//! URL again from the source (credentials are never stored with the download), writes a
//! `<id>.part` file in the downloads folder and, once the file is whole, moves it to its title's
//! name without replacing any file. A dropped connection reconnects on P1-12's budget (six
//! attempts, 2-30 s apart, reset after 30 s of data) and resumes from the partial's end.
//! At launch a download that was running or queued when the app closed is paused, so nothing
//! downloads until the user asks.

pub mod transfer;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::db::sqlite::Database;
use crate::error::{AppError, AppResult};
use transfer::{Outcome, Progress, Resolved};

/// P1-12's reconnect budget.
pub const RECONNECT_DELAYS_SEC: [u64; 6] = [2, 4, 8, 16, 30, 30];
pub const HEALTHY_RESET: Duration = Duration::from_secs(30);
/// Restarts from zero in a row (the server's file changed) before the download fails.
const MAX_RESTARTS: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadItem {
    pub id: String,
    pub source_id: String,
    /// "movie", "episode" or "catchup".
    pub kind: String,
    /// The resume key: `movie:<source>:<vod>`, `episode:<source>:<episode>`, or
    /// `catchup:<channel>:<start ms>`.
    pub item_key: String,
    /// The VOD or episode id, or the channel id for catch-up.
    pub ref_id: String,
    pub series_id: String,
    pub ext: String,
    pub title: String,
    pub subtitle: String,
    pub poster_url: String,
    pub start_utc_ms: i64,
    pub stop_utc_ms: i64,
    /// The file's name once finished; before that, the name it is meant to get.
    pub file_path: String,
    /// queued, downloading, paused, completed, failed, canceled.
    pub status: String,
    pub bytes_done: u64,
    pub total_bytes: u64,
    #[serde(skip)]
    pub validator: String,
    pub error: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub completed_at_ms: i64,
    /// An episode's season and number, for its resume entry when it plays offline.
    #[serde(default)]
    pub season: i64,
    #[serde(default)]
    pub episode_num: i64,
    /// Whether a completed download's file is there (filled in when listed).
    #[serde(default)]
    pub file_present: bool,
}

/// Turns a download into the URL and headers to fetch, checking the source and its locks.
/// Blocking: may read the vault and, for catch-up, ask the server which archive form it uses.
pub trait Resolve: Send + Sync {
    fn resolve(&self, item: &DownloadItem) -> AppResult<Resolved>;
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub id: String,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub bytes_per_sec: u64,
    pub note: String,
}

struct Ctl {
    id: String,
    source_id: String,
    /// 0 running, 1 pause, 2 cancel, 3 app closing.
    stop: tokio::sync::watch::Sender<u8>,
    bytes: AtomicU64,
    total: AtomicU64,
    note: Mutex<String>,
}

const STOP_PAUSE: u8 = 1;
const STOP_CANCEL: u8 = 2;
const STOP_SHUTDOWN: u8 = 3;

impl Progress for Ctl {
    fn set_bytes(&self, bytes: u64) {
        self.bytes.store(bytes, Ordering::Relaxed);
    }
    fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
    }
    fn stopping(&self) -> bool {
        *self.stop.borrow() != 0
    }
    fn stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let mut rx = self.stop.subscribe();
        Box::pin(async move {
            let _ = rx.wait_for(|v| *v != 0).await;
        })
    }
}

pub struct DownloadManager {
    db: Arc<Database>,
    dir: PathBuf,
    resolver: OnceLock<Arc<dyn Resolve>>,
    app: OnceLock<AppHandle>,
    /// The diagnostic log (Settings › Playback › Diagnostic Logs). Titles and reasons only:
    /// never a URL, which can hold credentials.
    log_sink: OnceLock<LogSink>,
    active: Mutex<HashMap<String, Arc<Ctl>>>,
    tasks: Mutex<HashMap<String, tauri::async_runtime::JoinHandle<()>>>,
    pump_lock: tokio::sync::Mutex<()>,
    closing: AtomicBool,
    progress_running: AtomicBool,
    /// Downloads queued in this session after passing the parental locks: their transfers
    /// resolve with `parental::with_download_grant`, so a session relock before their turn
    /// doesn't fail them (Sprint 13). Dropped once one ends (finished, failed, canceled,
    /// removed); a paused one keeps it.
    authorized: Mutex<HashSet<String>>,
}

pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl DownloadManager {
    pub fn new(db: Arc<Database>, dir: PathBuf) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&dir);
        Arc::new(Self {
            db,
            dir,
            resolver: OnceLock::new(),
            app: OnceLock::new(),
            log_sink: OnceLock::new(),
            active: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()),
            pump_lock: tokio::sync::Mutex::new(()),
            closing: AtomicBool::new(false),
            progress_running: AtomicBool::new(false),
            authorized: Mutex::new(HashSet::new()),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Wires the resolver and the event target; pauses what the last run left running.
    pub fn start(self: &Arc<Self>, app: AppHandle, resolver: Arc<dyn Resolve>, log_sink: LogSink) {
        let _ = self.app.set(app);
        let _ = self.resolver.set(resolver);
        let _ = self.log_sink.set(log_sink);
        match self.db.pause_interrupted_downloads() {
            Ok(n) if n > 0 => self.log(&format!("{n} paused that were running or queued when the app closed")),
            Ok(_) => {}
            Err(e) => self.log(&format!("could not pause interrupted downloads: {e}")),
        }
    }

    pub fn part_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.part"))
    }

    fn changed(&self) {
        if let Some(app) = self.app.get() {
            let _ = app.emit("downloads-changed", ());
        }
    }

    pub fn list(&self) -> AppResult<Vec<DownloadItem>> {
        let mut items = self.db.list_downloads()?;
        let active = self.active.lock();
        for it in &mut items {
            if let Some(c) = active.get(&it.id) {
                it.bytes_done = c.bytes.load(Ordering::Relaxed).max(it.bytes_done);
                let t = c.total.load(Ordering::Relaxed);
                if t > 0 {
                    it.total_bytes = t;
                }
            }
            it.file_present = it.status == "completed" && Path::new(&it.file_path).is_file();
        }
        Ok(items)
    }

    /// Adds a download to the queue, or returns the one already there for the same title. The
    /// caller has just checked the title's locks (`enqueue_download` resolves it first): the
    /// download is `authorized` for this session.
    pub fn enqueue(self: &Arc<Self>, mut item: DownloadItem) -> AppResult<(DownloadItem, bool)> {
        if let Some(existing) = self.db.find_download_for_item(&item.item_key)? {
            let gone = existing.status == "completed" && !Path::new(&existing.file_path).is_file();
            if !gone {
                self.authorized.lock().insert(existing.id.clone());
                return Ok((existing, true));
            }
            self.db.delete_download(&existing.id)?;
        }
        item.id = uuid::Uuid::new_v4().simple().to_string();
        item.ext = transfer::clean_ext(&item.ext);
        let name = transfer::file_name_for(&item.title, &item.ext);
        item.file_path = self.dir.join(name).to_string_lossy().into_owned();
        item.status = "queued".into();
        item.created_at_ms = now_ms();
        item.updated_at_ms = item.created_at_ms;
        self.db.insert_download(&item)?;
        self.authorized.lock().insert(item.id.clone());
        self.changed();
        self.pump();
        Ok((item, false))
    }

    pub fn pause(self: &Arc<Self>, id: &str) -> AppResult<()> {
        if let Some(c) = self.active.lock().get(id) {
            c.stop.send_replace(STOP_PAUSE);
            return Ok(());
        }
        if self.db.claim_download(id, &["queued"], "paused", "")? {
            self.changed();
        }
        Ok(())
    }

    /// Queues a paused or failed download again; it continues from its partial.
    pub fn resume(self: &Arc<Self>, id: &str) -> AppResult<()> {
        if self.db.claim_download(id, &["paused", "failed"], "queued", "")? {
            self.changed();
            self.pump();
        }
        Ok(())
    }

    /// Stops a download and deletes its partial; the row stays as canceled.
    pub async fn cancel(self: &Arc<Self>, id: &str) -> AppResult<()> {
        let running = self.active.lock().get(id).cloned();
        if let Some(c) = running {
            c.stop.send_replace(STOP_CANCEL);
            self.wait_for_task(id, Duration::from_secs(10)).await;
            return Ok(());
        }
        if self.db.claim_download(id, &["queued", "paused", "failed"], "canceled", "")? {
            let _ = std::fs::remove_file(self.part_path(id));
            self.changed();
        }
        Ok(())
    }

    /// Deletes the row, its partial and, when asked, its finished file (only one in the
    /// downloads folder).
    pub async fn remove(self: &Arc<Self>, id: &str, delete_file: bool) -> AppResult<()> {
        if self.active.lock().contains_key(id) {
            self.cancel(id).await?;
        }
        let Some(item) = self.db.get_download(id)? else { return Ok(()) };
        let _ = std::fs::remove_file(self.part_path(id));
        if delete_file && item.status == "completed" {
            let path = PathBuf::from(&item.file_path);
            if self.in_dir(&path) && path.is_file() {
                std::fs::remove_file(&path).map_err(|e| AppError::Invalid(format!("Could not delete the file: {e}")))?;
            }
        }
        self.db.delete_download(id)?;
        self.authorized.lock().remove(id);
        self.changed();
        Ok(())
    }

    fn in_dir(&self, path: &Path) -> bool {
        let (Ok(dir), Some(parent)) = (std::fs::canonicalize(&self.dir), path.parent()) else { return false };
        std::fs::canonicalize(parent).is_ok_and(|p| p == dir)
    }

    async fn wait_for_task(&self, id: &str, limit: Duration) {
        let handle = self.tasks.lock().remove(id);
        if let Some(h) = handle {
            let _ = tokio::time::timeout(limit, h).await;
        }
    }

    /// Stops every transfer when the app closes; each flushes its partial and is left paused.
    /// Waits for them at most `limit`.
    pub async fn shutdown(&self, limit: Duration) -> usize {
        self.closing.store(true, Ordering::SeqCst);
        let ids: Vec<String> = {
            let active = self.active.lock();
            for c in active.values() {
                c.stop.send_replace(STOP_SHUTDOWN);
            }
            active.keys().cloned().collect()
        };
        let handles: Vec<_> = {
            let mut tasks = self.tasks.lock();
            ids.iter().filter_map(|id| tasks.remove(id)).collect()
        };
        let n = handles.len();
        let deadline = tokio::time::Instant::now() + limit;
        for h in handles {
            let _ = tokio::time::timeout_at(deadline, h).await;
        }
        n
    }

    /// Starts queued downloads, first in first out, one per source.
    pub fn pump(self: &Arc<Self>) {
        if self.closing.load(Ordering::SeqCst) || self.resolver.get().is_none() {
            return;
        }
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let _g = me.pump_lock.lock().await;
            let db = Arc::clone(&me.db);
            let rows = match tokio::task::spawn_blocking(move || db.list_downloads()).await {
                Ok(Ok(r)) => r,
                _ => return,
            };
            let mut busy: HashSet<String> = me.active.lock().values().map(|c| c.source_id.clone()).collect();
            for item in rows.into_iter().filter(|r| r.status == "queued") {
                if busy.contains(&item.source_id) || me.closing.load(Ordering::SeqCst) {
                    continue;
                }
                let db = Arc::clone(&me.db);
                let id = item.id.clone();
                let claimed = tokio::task::spawn_blocking(move || db.claim_download(&id, &["queued"], "downloading", ""))
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or(false);
                if !claimed {
                    continue;
                }
                busy.insert(item.source_id.clone());
                let (stop, _) = tokio::sync::watch::channel(0u8);
                let ctl = Arc::new(Ctl {
                    id: item.id.clone(),
                    source_id: item.source_id.clone(),
                    stop,
                    bytes: AtomicU64::new(item.bytes_done),
                    total: AtomicU64::new(item.total_bytes),
                    note: Mutex::new(String::new()),
                });
                me.active.lock().insert(item.id.clone(), Arc::clone(&ctl));
                let worker = Arc::clone(&me);
                let id = item.id.clone();
                let handle = tauri::async_runtime::spawn(async move {
                    worker.run(item, ctl).await;
                });
                me.tasks.lock().insert(id, handle);
            }
            me.changed();
            me.ensure_progress_events();
        });
    }

    fn ensure_progress_events(self: &Arc<Self>) {
        if self.progress_running.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let mut last: HashMap<String, (u64, Instant)> = HashMap::new();
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let ctls: Vec<Arc<Ctl>> = me.active.lock().values().cloned().collect();
                if ctls.is_empty() {
                    me.progress_running.store(false, Ordering::SeqCst);
                    // A transfer may have started between the check and the store.
                    if !me.active.lock().is_empty() && !me.progress_running.swap(true, Ordering::SeqCst) {
                        continue;
                    }
                    return;
                }
                let now = Instant::now();
                let list: Vec<DownloadProgress> = ctls
                    .iter()
                    .map(|c| {
                        let b = c.bytes.load(Ordering::Relaxed);
                        let rate = match last.get(&c.id) {
                            Some((pb, pt)) if b >= *pb => ((b - pb) as f64 / now.duration_since(*pt).as_secs_f64().max(0.001)) as u64,
                            _ => 0,
                        };
                        last.insert(c.id.clone(), (b, now));
                        DownloadProgress {
                            id: c.id.clone(),
                            bytes_done: b,
                            total_bytes: c.total.load(Ordering::Relaxed),
                            bytes_per_sec: rate,
                            note: c.note.lock().clone(),
                        }
                    })
                    .collect();
                if let Some(app) = me.app.get() {
                    let _ = app.emit("download-progress", list);
                }
            }
        });
    }

    fn log(&self, msg: &str) {
        tracing::info!("Downloads: {msg}");
        if let Some(sink) = self.log_sink.get() {
            sink(&format!("Downloads: {msg}"));
        }
    }

    /// One download from start to its end state.
    async fn run(self: Arc<Self>, item: DownloadItem, ctl: Arc<Ctl>) {
        let id = item.id.clone();
        let part = self.part_path(&id);
        let mut validator = item.validator.clone();
        let mut attempt = 0usize;
        let mut restarts = 0u32;
        let resolver = Arc::clone(self.resolver.get().expect("pump runs after start"));
        let t0 = Instant::now();
        let start_bytes = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        self.log(&format!("{} started{}", item.title, if start_bytes > 0 { format!(", resuming at {}", transfer::human(start_bytes)) } else { String::new() }));
        let (status, error) = loop {
            if ctl.stopping() {
                break self.stop_state(&ctl, &part);
            }
            let it = item.clone();
            let r = Arc::clone(&resolver);
            let granted = self.authorized.lock().contains(&id);
            let resolved = match tokio::task::spawn_blocking(move || {
                if granted {
                    crate::security::parental::with_download_grant(|| r.resolve(&it))
                } else {
                    r.resolve(&it)
                }
            })
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => break ("failed".to_string(), e.to_string()),
                Err(e) => break ("failed".to_string(), e.to_string()),
            };
            let db = Arc::clone(&self.db);
            let flush_id = id.clone();
            let mut opened_total = None;
            let mut opened_validator = None;
            let outcome = transfer::transfer_once(
                &resolved,
                &part,
                &validator,
                ctl.as_ref(),
                |o| {
                    opened_total = o.total;
                    opened_validator = o.validator.clone();
                },
                move |bytes| {
                    let _ = db.set_download_progress(&flush_id, bytes, None);
                },
            )
            .await;
            if let Some(v) = opened_validator {
                if v != validator {
                    validator = v;
                    let _ = self.db.set_download_validator(&id, &validator);
                }
            }
            if let Some(t) = opened_total {
                let _ = self.db.set_download_progress(&id, ctl.bytes.load(Ordering::Relaxed), Some(t));
            }
            match outcome {
                Outcome::Complete { bytes } => {
                    let wanted = PathBuf::from(&item.file_path);
                    let p = part.clone();
                    match tokio::task::spawn_blocking(move || transfer::finalize(&p, &wanted)).await {
                        Ok(Ok(path)) => {
                            let _ = self.db.complete_download(&id, &path.to_string_lossy(), bytes);
                            self.log(&format!("{} finished: {} in {:.1} s", item.title, transfer::human(bytes), t0.elapsed().as_secs_f64()));
                            break ("completed".into(), String::new());
                        }
                        Ok(Err(e)) => break ("failed".into(), format!("Could not finish the file: {e}")),
                        Err(e) => break ("failed".into(), e.to_string()),
                    }
                }
                Outcome::Stopped => break self.stop_state(&ctl, &part),
                Outcome::LowSpace => break ("paused".into(), "Paused: less than 1 GB is free on the drive".into()),
                Outcome::Fatal(e) => break ("failed".into(), capitalize(&e)),
                Outcome::Restart(why) => {
                    restarts += 1;
                    validator.clear();
                    let _ = self.db.set_download_validator(&id, "");
                    let _ = self.db.set_download_progress(&id, 0, None);
                    ctl.set_bytes(0);
                    self.log(&format!("{}: starting over ({why})", item.title));
                    if restarts >= MAX_RESTARTS {
                        break ("failed".into(), format!("Stopped after {MAX_RESTARTS} restarts: {why}"));
                    }
                }
                Outcome::Retry { reason, streamed } => {
                    if streamed >= HEALTHY_RESET {
                        attempt = 0;
                    }
                    if attempt >= RECONNECT_DELAYS_SEC.len() {
                        break ("failed".into(), format!("Gave up after {} reconnects: {reason}", RECONNECT_DELAYS_SEC.len()));
                    }
                    let delay = RECONNECT_DELAYS_SEC[attempt];
                    attempt += 1;
                    let note = format!("Reconnecting in {delay} s (attempt {attempt} of {}): {reason}", RECONNECT_DELAYS_SEC.len());
                    self.log(&format!("{}: {note}, at {}", item.title, transfer::human(ctl.bytes.load(Ordering::Relaxed))));
                    *ctl.note.lock() = note.clone();
                    let _ = self.db.set_download_status(&id, "downloading", &note);
                    self.changed();
                    tokio::select! {
                        _ = ctl.stopped() => {}
                        _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
                    }
                    ctl.note.lock().clear();
                }
            }
        };
        let bytes = std::fs::metadata(&part).map(|m| m.len()).unwrap_or_else(|_| ctl.bytes.load(Ordering::Relaxed));
        if status != "paused" {
            self.authorized.lock().remove(&id);
        }
        if status != "completed" {
            let _ = self.db.set_download_progress(&id, if status == "canceled" { 0 } else { bytes }, None);
            let _ = self.db.set_download_status(&id, &status, &error);
            self.log(&format!("{}: {status}{}{}", item.title, if error.is_empty() { "" } else { ": " }, error));
        }
        self.active.lock().remove(&id);
        self.tasks.lock().remove(&id);
        self.changed();
        if !self.closing.load(Ordering::SeqCst) {
            self.pump();
        }
    }

    fn stop_state(&self, ctl: &Ctl, part: &Path) -> (String, String) {
        match *ctl.stop.borrow() {
            STOP_CANCEL => {
                let _ = std::fs::remove_file(part);
                ("canceled".into(), String::new())
            }
            STOP_SHUTDOWN => ("paused".into(), "Paused when the app closed".into()),
            _ => ("paused".into(), String::new()),
        }
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}
