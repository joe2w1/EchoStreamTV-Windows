pub mod live_share;
pub mod recorder;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::db::sqlite::Database;
use crate::error::AppResult;
use crate::recording::live_share::LiveShare;
use crate::recording::recorder::{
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
}

struct ActiveJob {
    channel_id: String,
    stop_flag: Arc<AtomicBool>,
}

pub struct DvrManager {
    db: Arc<Database>,
    recordings_dir: PathBuf,
    live_share: Arc<LiveShare>,
    active: Arc<Mutex<HashMap<String, ActiveJob>>>,
}

impl DvrManager {
    pub fn new(db: Arc<Database>, recordings_dir: PathBuf, live_share: Arc<LiveShare>) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&recordings_dir);
        Arc::new(Self {
            db,
            recordings_dir,
            live_share,
            active: Arc::new(Mutex::new(HashMap::new())),
        })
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

    pub fn spawn_scheduler(self: &Arc<Self>) -> tauri::async_runtime::JoinHandle<()> {
        let mgr = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(10));
            loop {
                ticker.tick().await;
                mgr.tick_scheduler().await;
            }
        })
    }

    async fn tick_scheduler(self: &Arc<Self>) {
        let Ok(items) = self.db.list_recordings() else {
            return;
        };
        let now = now_ms();

        for mut item in items {
            if item.state != "scheduled" {
                continue;
            }
            if item.stop_utc_ms <= now {
                item.state = "failed".to_string();
                item.note = "missed scheduled window".to_string();
                let _ = self.db.upsert_recording(&item);
                continue;
            }
            if item.start_utc_ms <= now && now < item.stop_utc_ms {
                let already_active = self.active.lock().contains_key(&item.id);
                if !already_active {
                    self.start_recording_job(item);
                }
            }
        }
    }

    pub fn start_recording_job(self: &Arc<Self>, mut item: RecordingItem) {
        if free_space_bytes(&self.recordings_dir) < MIN_START_FREE_BYTES {
            item.state = "failed".to_string();
            item.note = "not enough free disk space (need at least 400 MB)".to_string();
            let _ = self.db.upsert_recording(&item);
            return;
        }

        if item.file_path.trim().is_empty() {
            let fname = safe_recording_filename(&item.title, &item.channel_name, item.start_utc_ms);
            item.file_path = self.recordings_dir.join(fname).to_string_lossy().into_owned();
        }
        item.state = "recording".to_string();
        let _ = self.db.upsert_recording(&item);

        let stop_flag = Arc::new(AtomicBool::new(false));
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
                },
            );
        }

        let mgr = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let rec_id = item.id.clone();
            let file_path = PathBuf::from(&item.file_path);
            let db_progress = Arc::clone(&mgr.db);
            let rec_id_progress = rec_id.clone();
            let mut last_db_sync = 0u64;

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
                stop_flag,
                Arc::clone(&mgr.live_share),
                |total_bytes| {
                    if total_bytes.saturating_sub(last_db_sync) >= 512 * 1024 {
                        last_db_sync = total_bytes;
                        let _ = db_progress.update_recording_progress(
                            &rec_id_progress,
                            "recording",
                            total_bytes,
                            "",
                        );
                    }
                },
            )
            .await;

            mgr.active.lock().remove(&rec_id);

            let final_state = if res.bytes == 0 {
                "failed"
            } else if res.stopped_early || res.gap_ms > GAP_TOLERANCE_MS {
                "partial"
            } else {
                "done"
            };

            let _ = mgr.db.update_recording_progress(
                &rec_id,
                final_state,
                res.bytes,
                &res.note,
            );
        });
    }

    pub async fn stop_recording(&self, id: &str) -> AppResult<()> {
        let was_active = {
            let g = self.active.lock();
            if let Some(job) = g.get(id) {
                job.stop_flag.store(true, Ordering::Relaxed);
                true
            } else {
                false
            }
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

    pub async fn delete_recording(&self, id: &str) -> AppResult<()> {
        self.stop_recording(id).await?;
        if let Some(item) = self.db.get_recording(id)? {
            if !item.file_path.trim().is_empty() {
                let p = PathBuf::from(&item.file_path);
                if p.exists() {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
        self.db.delete_recording(id)?;
        Ok(())
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn safe_recording_filename(title: &str, channel_name: &str, start_utc_ms: i64) -> String {
    let dt = DateTime::<Local>::from(
        UNIX_EPOCH + Duration::from_millis(start_utc_ms.max(0) as u64),
    );
    let stamp = dt.format("%Y-%m-%d %H%M").to_string();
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
    format!("{trimmed}.ts")
}
