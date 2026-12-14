//! Background auto-refresh (P2-06), replacing the renderer's serial refresh loop and the
//! start-up VOD warm-up.
//!
//! One task checks every minute, the first catalogue pass 20 s after launch and the first VOD
//! pass at 60 s. Each stale source runs in its own task, at most [`AUTO_REFRESH_CONCURRENCY`] at
//! once (IPTVnator's `playlist-auto-update.ts` uses 3), through the single-flight jobs of P2-05,
//! so a source that never answers holds one slot and delays no other source. A source whose
//! refresh failed is not tried again for [`RETRY_BACKOFF`]. Each commit emits
//! `catalog-updated` (see `JobManager::catalog_updated`), which the renderer reloads on.
//!
//! The same loop runs the daily retention job (P2-18): first checked five minutes after launch,
//! then every minute, and run when the last run stored in the settings is a day old.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tokio::sync::Semaphore;

use crate::commands::{self, AppState};
use crate::error::AppError;
use crate::models::{SourceCredentials, SourceSummary, SourceType};

pub const AUTO_REFRESH_CONCURRENCY: usize = 3;
const CATALOG_FIRST: Duration = Duration::from_secs(20);
const VOD_FIRST: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_secs(60);
pub const RETRY_BACKOFF: Duration = Duration::from_secs(15 * 60);
const MAINTENANCE_FIRST: Duration = Duration::from_secs(5 * 60);
const MAINTENANCE_EVERY_MS: i64 = 86_400_000;
const MAINTENANCE_LAST_KEY: &str = "maintenance_last_ms";

/// When the first retention check runs. Debug builds read `ECHOSTREAM_DEBUG_MAINTENANCE_AFTER_S`
/// (app tests).
fn maintenance_first() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(s) = std::env::var("ECHOSTREAM_DEBUG_MAINTENANCE_AFTER_S").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_secs(s);
    }
    MAINTENANCE_FIRST
}

#[derive(Default)]
struct Book {
    /// "catalog:<id>" / "vod:<id>": queued or running, so a slow source is not queued again.
    busy: HashSet<String>,
    /// Not before: set when a refresh or VOD sync failed.
    retry_at: HashMap<String, Instant>,
}

pub fn spawn(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let sem = Arc::new(Semaphore::new(AUTO_REFRESH_CONCURRENCY));
        let book = Arc::new(Mutex::new(Book::default()));
        let start = tokio::time::Instant::now();
        let mut next_catalog = start + CATALOG_FIRST;
        let mut next_vod = start + VOD_FIRST;
        let mut next_maintenance = start + maintenance_first();
        let maintenance = Arc::new(Maintenance::default());
        let mut first = true;
        loop {
            tokio::time::sleep_until(next_catalog.min(next_vod).min(next_maintenance)).await;
            let state = app.state::<AppState>();
            if state.jobs.is_closing() {
                return;
            }
            let now = tokio::time::Instant::now();
            if now >= next_catalog {
                catalog_pass(&app, &sem, &book, first).await;
                first = false;
                next_catalog = now + TICK;
            }
            if now >= next_vod {
                vod_pass(&app, &sem, &book).await;
                next_vod = now + TICK;
            }
            if now >= next_maintenance {
                maintenance_pass(&app, &maintenance);
                next_maintenance = now + TICK;
            }
        }
    });
}

#[derive(Default)]
struct Maintenance {
    running: AtomicBool,
    /// Not before: set when a run failed.
    retry_at: Mutex<Option<Instant>>,
}

/// Starts the retention job in its own task if a day has passed since its last run.
fn maintenance_pass(app: &AppHandle, m: &Arc<Maintenance>) {
    if m.retry_at.lock().is_some_and(|t| Instant::now() < t) || m.running.swap(true, Ordering::SeqCst) {
        return;
    }
    let (app, m) = (app.clone(), Arc::clone(m));
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let db = Arc::clone(&state.db);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let t0 = Instant::now();
        let res = commands::run_blocking(move || {
            let last: i64 = db.get_setting(MAINTENANCE_LAST_KEY)?.unwrap_or(0);
            if now_ms - last < MAINTENANCE_EVERY_MS {
                return Ok(None);
            }
            let r = db.run_retention(now_ms, commands::VOD_DETAILS_CACHE_TTL_MS)?;
            db.set_setting(MAINTENANCE_LAST_KEY, &now_ms)?;
            Ok(Some(r))
        })
        .await;
        match res {
            Ok(Some(r)) => state.player.push_log(&format!(
                "Daily maintenance in {} ms: removed {} old guide programmes, {} expired VOD details, {} past reminders, {} old recents; search index merged in {} steps; longest writer transaction: delete {} ms, merge {} ms",
                t0.elapsed().as_millis(),
                r.guide_rows,
                r.vod_details,
                r.reminders,
                r.recents,
                r.merge_steps,
                r.longest_delete_ms,
                r.longest_merge_ms
            )),
            Ok(None) => {}
            Err(e) => {
                *m.retry_at.lock() = Some(Instant::now() + RETRY_BACKOFF);
                state.player.push_log(&format!(
                    "Daily maintenance failed after {} ms: {}; next try in {} min",
                    t0.elapsed().as_millis(),
                    e,
                    RETRY_BACKOFF.as_secs() / 60
                ));
            }
        }
        m.running.store(false, Ordering::SeqCst);
    });
}

/// Whether a source's catalogue is due: never synced or empty on the first pass after launch,
/// or older than `auto_refresh_hours` (0 turns that off).
pub fn catalog_due(src: &SourceSummary, first_pass: bool, hours: u32, now_ms: i64) -> bool {
    if !src.is_active {
        return false;
    }
    if first_pass && (src.last_sync_ms == 0 || (src.channel_count == 0 && src.vod_count == 0)) {
        return true;
    }
    hours > 0 && now_ms - src.last_sync_ms > i64::from(hours) * 3_600_000
}

/// Marks `key` busy unless it is busy already or backing off after a failure.
fn claim(book: &Mutex<Book>, key: &str) -> bool {
    let mut b = book.lock();
    if b.retry_at.get(key).is_some_and(|t| Instant::now() < *t) {
        return false;
    }
    b.busy.insert(key.to_string())
}

fn release(book: &Mutex<Book>, key: &str, failed: bool) {
    let mut b = book.lock();
    b.busy.remove(key);
    if failed {
        b.retry_at.insert(key.to_string(), Instant::now() + RETRY_BACKOFF);
    } else {
        b.retry_at.remove(key);
    }
}

async fn catalog_pass(app: &AppHandle, sem: &Arc<Semaphore>, book: &Arc<Mutex<Book>>, first: bool) {
    let state = app.state::<AppState>();
    let db = Arc::clone(&state.db);
    let listed = commands::run_blocking(move || Ok((db.list_sources()?, db.get_display_settings()?))).await;
    let Ok((sources, display)) = listed else { return };
    let now_ms = chrono::Utc::now().timestamp_millis();
    for src in sources {
        if !catalog_due(&src, first, display.auto_refresh_hours, now_ms) {
            continue;
        }
        let key = format!("catalog:{}", src.id);
        if !claim(book, &key) {
            continue;
        }
        let (app, sem, book) = (app.clone(), Arc::clone(sem), Arc::clone(book));
        tauri::async_runtime::spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else { return };
            let state = app.state::<AppState>();
            let t0 = Instant::now();
            state.player.push_log(&format!("Auto-refresh starting for '{}'", src.name));
            let res = commands::refresh_source_catalog_inner(&state, &src.id).await;
            let ms = t0.elapsed().as_millis();
            match &res {
                Ok(s) => state.player.push_log(&format!(
                    "Auto-refresh done for '{}' in {} ms: {} channels",
                    src.name, ms, s.channel_count
                )),
                Err(AppError::Cancelled) => state.player.push_log(&format!(
                    "Auto-refresh cancelled for '{}' after {} ms",
                    src.name, ms
                )),
                Err(e) => state.player.push_log(&format!(
                    "Auto-refresh failed for '{}' after {} ms: {}; next try in {} min",
                    src.name,
                    ms,
                    e,
                    RETRY_BACKOFF.as_secs() / 60
                )),
            }
            release(&book, &key, res.is_err() && !matches!(res, Err(AppError::Cancelled)));
        });
    }
}

async fn vod_pass(app: &AppHandle, sem: &Arc<Semaphore>, book: &Arc<Mutex<Book>>) {
    let state = app.state::<AppState>();
    let db = Arc::clone(&state.db);
    let Ok(sources) = commands::run_blocking(move || db.list_sources()).await else { return };
    let now_ms = chrono::Utc::now().timestamp_millis();
    for src in sources {
        if !src.is_active || src.source_type != SourceType::Xtream {
            continue;
        }
        let mut stale = Vec::new();
        for is_series in [false, true] {
            let db = Arc::clone(&state.db);
            let sid = src.id.clone();
            let synced = commands::run_blocking(move || db.get_xtream_vod_cache_synced_at(&sid, is_series))
                .await
                .ok()
                .flatten();
            if synced.map_or(true, |ts| now_ms - ts >= commands::VOD_CACHE_TTL_MS) {
                stale.push(is_series);
            }
        }
        if stale.is_empty() {
            continue;
        }
        let key = format!("vod:{}", src.id);
        if !claim(book, &key) {
            continue;
        }
        let (app, sem, book) = (app.clone(), Arc::clone(sem), Arc::clone(book));
        tauri::async_runtime::spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else { return };
            let state = app.state::<AppState>();
            let xc = match state.get_credentials_async(&src.id).await {
                Ok(SourceCredentials::Xtream(xc)) => xc,
                _ => {
                    release(&book, &key, true);
                    return;
                }
            };
            let mut failed = false;
            for is_series in stale {
                let label = if is_series { "Series" } else { "Movies" };
                let res = commands::sync_vod_single(
                    &state.jobs,
                    &state.http,
                    Arc::clone(&state.db),
                    &state.player,
                    &src.id,
                    &src.name,
                    &xc,
                    &src.user_agent,
                    &src.referrer,
                    is_series,
                    chrono::Utc::now().timestamp_millis(),
                )
                .await;
                match res {
                    Ok(commands::VodSyncRun::Synced(cats, titles)) => state.player.push_log(&format!(
                        "Auto VOD {} sync for '{}': {} categories, {} titles",
                        label, src.name, cats, titles
                    )),
                    Ok(commands::VodSyncRun::Joined(o)) => {
                        state.player.push_log(&format!(
                            "Auto VOD {} sync for '{}': joined a running sync ({:?})",
                            label, src.name, o.state
                        ));
                        if o.state == crate::jobs::JobState::Cancelled {
                            break;
                        }
                    }
                    Err(AppError::Cancelled) => {
                        state.player.push_log(&format!(
                            "Auto VOD {} sync cancelled for '{}'; kept the previous list",
                            label, src.name
                        ));
                        break; // a cancel stops this source's remaining VOD sync
                    }
                    Err(e) => {
                        failed = true;
                        state.player.push_log(&format!("Auto VOD {} sync failed for '{}': {}", label, src.name, e));
                    }
                }
            }
            release(&book, &key, failed);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(active: bool, last_sync_ms: i64, ch: usize, vod: usize) -> SourceSummary {
        let mut s = crate::db::sqlite::dedup_test_source("s1");
        s.is_active = active;
        s.last_sync_ms = last_sync_ms;
        s.channel_count = ch;
        s.vod_count = vod;
        s
    }

    #[test]
    fn due_rules_match_the_old_renderer_loop() {
        let now = 100 * 3_600_000;
        // Never synced or empty: due on the first pass only.
        assert!(catalog_due(&src(true, 0, 10, 0), true, 6, now));
        assert!(catalog_due(&src(true, now - 1000, 0, 0), true, 6, now));
        assert!(!catalog_due(&src(true, now - 1000, 0, 0), false, 6, now));
        // Older than the setting.
        assert!(catalog_due(&src(true, now - 7 * 3_600_000, 10, 0), false, 6, now));
        assert!(!catalog_due(&src(true, now - 5 * 3_600_000, 10, 0), false, 6, now));
        // Off, or inactive.
        assert!(!catalog_due(&src(true, now - 70 * 3_600_000, 10, 0), false, 0, now));
        assert!(!catalog_due(&src(false, 0, 0, 0), true, 6, now));
    }

    #[test]
    fn a_busy_or_failed_source_is_not_claimed_again() {
        let book = Mutex::new(Book::default());
        assert!(claim(&book, "catalog:a"));
        assert!(!claim(&book, "catalog:a"), "still running");
        assert!(claim(&book, "catalog:b"), "other sources go ahead");
        release(&book, "catalog:a", true);
        assert!(!claim(&book, "catalog:a"), "backing off after a failure");
        release(&book, "catalog:b", false);
        assert!(claim(&book, "catalog:b"));
    }
}
