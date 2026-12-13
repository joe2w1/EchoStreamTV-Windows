//! Zap bookkeeping off the writer's critical path (P2-02).
//!
//! A channel change used to write `prev_channel_id`, `last_channel_id` and the recents row before
//! the player was told to start, so a zap waited for the single SQLite writer: behind a catalogue
//! replace or a guide import that is seconds. `note_zap` now only updates memory; a worker thread
//! coalesces the changes per key and writes them in one transaction at most every 500 ms, and the
//! app teardown (P1-21) flushes what is left. Readers of these values (`get_settings_bundle`,
//! `list_recent_channel_ids`) overlay the unwritten changes, so nothing reads a stale value while
//! a write is pending.
//!
//! Watch-progress changes (`save_vod_resume`, `delete_watch_progress`) take the same route
//! (P2-10): a catalogue replace is one long write transaction, and a resume save used to wait
//! behind it for its whole length. Readers apply the unwritten changes on top of the stored rows
//! while holding the bookkeeper's lock ([`ZapBookkeeper::read_progress`]), so they never see a
//! row older than one the app has already accepted.

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::db::sqlite::{Database, WatchProgressOp};

/// Longest time a zap waits in memory before it is written.
pub const FLUSH_EVERY: Duration = Duration::from_millis(500);

#[derive(Debug, Default, Clone, PartialEq)]
struct Batch {
    last: Option<String>,
    prev: Option<String>,
    /// One entry per channel with its latest zap time, in first-zap order.
    recents: Vec<(String, i64)>,
    /// Watch-progress changes, oldest first; written in this order.
    progress: Vec<WatchProgressOp>,
}

impl Batch {
    fn is_empty(&self) -> bool {
        self.last.is_none() && self.prev.is_none() && self.recents.is_empty() && self.progress.is_empty()
    }

    fn add_recent(&mut self, channel_id: &str, at_ms: i64) {
        match self.recents.iter_mut().find(|(c, _)| c == channel_id) {
            Some(e) => e.1 = e.1.max(at_ms),
            None => self.recents.push((channel_id.to_string(), at_ms)),
        }
    }

    /// Puts an older batch that failed to write back underneath this one: newer values win.
    fn absorb_older(&mut self, older: Batch) {
        if self.last.is_none() {
            self.last = older.last;
        }
        if self.prev.is_none() {
            self.prev = older.prev;
        }
        for (c, t) in older.recents {
            self.add_recent(&c, t);
        }
        let newer = std::mem::replace(&mut self.progress, older.progress);
        self.progress.extend(newer);
    }
}

struct State {
    /// The last channel as the app sees it, written or not.
    known_last: Option<String>,
    pending: Batch,
    /// When the oldest unwritten change in `pending` arrived.
    pending_since: Option<Instant>,
    /// The batch being written right now, still visible to readers until it commits.
    in_flight: Option<Batch>,
    stopped: bool,
    writes: u64,
}

struct Inner {
    db: Arc<Database>,
    state: Mutex<State>,
    wake: Condvar,
}

pub struct ZapBookkeeper {
    inner: Arc<Inner>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ZapBookkeeper {
    /// Reads the stored last channel once and starts the writer thread.
    pub fn start(db: Arc<Database>) -> Arc<Self> {
        let known_last = db.get_setting::<String>("last_channel_id").ok().flatten();
        let inner = Arc::new(Inner {
            db,
            state: Mutex::new(State {
                known_last,
                pending: Batch::default(),
                pending_since: None,
                in_flight: None,
                stopped: false,
                writes: 0,
            }),
            wake: Condvar::new(),
        });
        let worker_inner = Arc::clone(&inner);
        let worker = std::thread::Builder::new()
            .name("zap-bookkeeping".into())
            .spawn(move || worker_inner.run())
            .ok();
        Arc::new(Self { inner, worker: Mutex::new(worker) })
    }

    /// Records a channel change in memory; never touches the database.
    pub fn note_zap(&self, channel_id: &str, at_ms: i64) {
        let mut st = self.inner.state.lock();
        if st.known_last.as_deref() != Some(channel_id) {
            if let Some(prev) = st.known_last.take() {
                st.pending.prev = Some(prev);
            }
            st.known_last = Some(channel_id.to_string());
            st.pending.last = Some(channel_id.to_string());
        }
        st.pending.add_recent(channel_id, at_ms);
        if st.pending_since.is_none() {
            st.pending_since = Some(Instant::now());
        }
        let stopped = st.stopped;
        drop(st);
        if stopped {
            // After the teardown flush there is no worker: write at once.
            self.inner.write_pending();
        } else {
            self.inner.wake.notify_one();
        }
    }

    /// Replaces stored last/prev values with unwritten ones, if any.
    pub fn overlay_last_prev(&self, last: &mut Option<String>, prev: &mut Option<String>) {
        let st = self.inner.state.lock();
        for b in [st.in_flight.as_ref(), Some(&st.pending)].into_iter().flatten() {
            if b.last.is_some() {
                *last = b.last.clone();
            }
            if b.prev.is_some() {
                *prev = b.prev.clone();
            }
        }
    }

    /// Puts unwritten recents (always the newest) in front of the stored list.
    pub fn merge_recents(&self, stored: Vec<String>, limit: usize) -> Vec<String> {
        let st = self.inner.state.lock();
        let mut fresh: Vec<(String, i64)> = Vec::new();
        for b in [st.in_flight.as_ref(), Some(&st.pending)].into_iter().flatten() {
            for (c, t) in &b.recents {
                match fresh.iter_mut().find(|(fc, _)| fc == c) {
                    Some(e) => e.1 = e.1.max(*t),
                    None => fresh.push((c.clone(), *t)),
                }
            }
        }
        drop(st);
        if fresh.is_empty() {
            return stored;
        }
        fresh.sort_by(|a, b| b.1.cmp(&a.1));
        let mut out: Vec<String> = fresh.into_iter().map(|(c, _)| c).collect();
        for id in stored {
            if !out.contains(&id) {
                out.push(id);
            }
        }
        out.truncate(limit);
        out
    }

    /// Records a watch-progress change in memory; the worker writes it.
    pub fn note_progress(&self, op: WatchProgressOp) {
        let mut st = self.inner.state.lock();
        st.pending.progress.push(op);
        if st.pending_since.is_none() {
            st.pending_since = Some(Instant::now());
        }
        let stopped = st.stopped;
        drop(st);
        if stopped {
            self.inner.write_pending();
        } else {
            self.inner.wake.notify_one();
        }
    }

    /// Calls `f` with the unwritten watch-progress changes (oldest first) while holding the
    /// bookkeeper's lock. A batch can commit while `f` reads the stored rows, but it is not
    /// cleared from the list until `f` returns, so `f` may apply a change twice (harmless: the
    /// changes are idempotent in order) but never misses one or applies an old one over a newer
    /// stored row.
    pub fn read_progress<R>(&self, f: impl FnOnce(&[WatchProgressOp]) -> R) -> R {
        let st = self.inner.state.lock();
        let ops: Vec<WatchProgressOp> = st
            .in_flight
            .iter()
            .flat_map(|b| b.progress.iter())
            .chain(st.pending.progress.iter())
            .cloned()
            .collect();
        f(&ops)
    }

    /// Stops the worker and writes whatever is left. Called by the app teardown; returns true
    /// when nothing is left unwritten.
    pub fn flush(&self) -> bool {
        self.inner.state.lock().stopped = true;
        self.inner.wake.notify_all();
        let worker = self.worker.lock().take(); // not held across the join
        if let Some(h) = worker {
            let _ = h.join();
        }
        self.inner.write_pending()
    }

    /// Number of write transactions so far (tests and the teardown log).
    pub fn writes(&self) -> u64 {
        self.inner.state.lock().writes
    }
}

impl Inner {
    fn run(&self) {
        loop {
            {
                let mut st = self.state.lock();
                loop {
                    if st.stopped {
                        return; // `flush` writes the rest
                    }
                    match st.pending_since {
                        None => self.wake.wait(&mut st),
                        Some(since) => {
                            let due = since + FLUSH_EVERY;
                            let now = Instant::now();
                            if now >= due {
                                break;
                            }
                            self.wake.wait_for(&mut st, due - now);
                        }
                    }
                }
            }
            self.write_pending();
        }
    }

    /// Writes the pending batch in one transaction. On failure the batch goes back under any
    /// newer changes and is retried on the next round.
    fn write_pending(&self) -> bool {
        let batch = {
            let mut st = self.state.lock();
            if st.pending.is_empty() {
                st.pending_since = None;
                return true;
            }
            let b = std::mem::take(&mut st.pending);
            st.pending_since = None;
            st.in_flight = Some(b.clone());
            b
        };
        let res = self.db.apply_zap_bookkeeping(
            batch.last.as_deref(),
            batch.prev.as_deref(),
            &batch.recents,
            &batch.progress,
        );
        let mut st = self.state.lock();
        st.in_flight = None;
        match res {
            Ok(()) => {
                st.writes += 1;
                true
            }
            Err(e) => {
                eprintln!("zap bookkeeping write failed, will retry: {e}");
                st.pending.absorb_older(batch);
                if st.pending_since.is_none() {
                    st.pending_since = Some(Instant::now());
                }
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::VodResumeEntry;

    fn stored(db: &Database) -> (Option<String>, Option<String>, Vec<String>) {
        (
            db.get_setting::<String>("last_channel_id").unwrap(),
            db.get_setting::<String>("prev_channel_id").unwrap(),
            db.list_recent_channel_ids(10).unwrap(),
        )
    }

    #[test]
    fn zaps_are_coalesced_into_one_write_and_readers_see_them_first() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.set_setting("last_channel_id", &"s:old").unwrap();
        let book = ZapBookkeeper::start(Arc::clone(&db));

        book.note_zap("s:a", 1_000);
        book.note_zap("s:b", 2_000);
        book.note_zap("s:c", 3_000);
        book.note_zap("s:c", 3_500); // same channel again: prev stays s:b

        // Nothing written yet, but the overlay shows the new values.
        assert_eq!(stored(&db).0.as_deref(), Some("s:old"));
        let (mut last, mut prev) = (Some("s:old".to_string()), None);
        book.overlay_last_prev(&mut last, &mut prev);
        assert_eq!((last.as_deref(), prev.as_deref()), (Some("s:c"), Some("s:b")));
        assert_eq!(book.merge_recents(vec!["s:x".into()], 10), vec!["s:c", "s:b", "s:a", "s:x"]);

        assert!(book.flush());
        assert_eq!(book.writes(), 1, "four zaps, one transaction");
        let (last, prev, recents) = stored(&db);
        assert_eq!((last.as_deref(), prev.as_deref()), (Some("s:c"), Some("s:b")));
        assert_eq!(recents, vec!["s:c", "s:b", "s:a"]);
    }

    #[test]
    fn the_worker_writes_within_the_flush_interval() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let book = ZapBookkeeper::start(Arc::clone(&db));
        let t0 = Instant::now();
        book.note_zap("s:1", 10);
        while stored(&db).0.is_none() && t0.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let waited = t0.elapsed();
        assert_eq!(stored(&db).0.as_deref(), Some("s:1"));
        assert!(waited >= FLUSH_EVERY - Duration::from_millis(50), "written after {waited:?}");
        assert!(waited < FLUSH_EVERY + Duration::from_millis(900), "written after {waited:?}");
        assert_eq!(stored(&db).1, None, "no previous channel on the first zap");
        book.flush();
    }

    #[test]
    fn a_zap_after_the_teardown_flush_is_written_at_once() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let book = ZapBookkeeper::start(Arc::clone(&db));
        assert!(book.flush());
        book.note_zap("s:late", 5);
        assert_eq!(stored(&db).0.as_deref(), Some("s:late"));
    }

    #[test]
    fn a_failed_write_is_kept_under_newer_changes() {
        let mut newer = Batch {
            last: Some("c".into()),
            prev: None,
            recents: vec![("c".into(), 30)],
            progress: vec![WatchProgressOp::Delete("k2".into())],
        };
        let older = Batch {
            last: Some("b".into()),
            prev: Some("a".into()),
            recents: vec![("b".into(), 20), ("c".into(), 10)],
            progress: vec![WatchProgressOp::Delete("k1".into())],
        };
        newer.absorb_older(older);
        assert_eq!(newer.last.as_deref(), Some("c"));
        assert_eq!(newer.prev.as_deref(), Some("a"));
        assert_eq!(newer.recents, vec![("c".to_string(), 30), ("b".to_string(), 20)]);
        assert_eq!(
            newer.progress,
            vec![WatchProgressOp::Delete("k1".into()), WatchProgressOp::Delete("k2".into())],
            "older changes are written first"
        );
    }

    fn entry(key: &str, pos: f64, title: &str, series: &str) -> VodResumeEntry {
        VodResumeEntry {
            item_key: key.into(),
            source_id: "s1".into(),
            kind: if series.is_empty() { String::new() } else { "episode".into() },
            title: title.into(),
            series_id: series.into(),
            position_sec: pos,
            duration_sec: 3600.0,
            updated_at_ms: pos as i64,
            ..Default::default()
        }
    }

    #[test]
    fn the_in_memory_merge_matches_the_stored_upsert() {
        let db = Database::open_in_memory().unwrap();
        let ops = vec![
            WatchProgressOp::Save(entry("k", 10.0, "Title", "")),
            WatchProgressOp::Save(VodResumeEntry { season: 2, episode: 3, ..entry("k", 20.0, "", "ser") }),
            WatchProgressOp::Save(entry("k", 30.0, "", "")), // empty fields keep the stored ones
            WatchProgressOp::Delete("other".into()),
        ];
        let mut mem = None;
        for (i, op) in ops.iter().enumerate() {
            match op {
                WatchProgressOp::Save(e) => db.save_vod_resume(e).unwrap(),
                WatchProgressOp::Delete(k) => db.delete_watch_progress(k).unwrap(),
            }
            mem = crate::db::sqlite::apply_watch_progress_ops(mem, "k", &ops[i..=i]);
            assert_eq!(db.get_vod_resume("k").unwrap(), mem, "after op {i}");
        }
        assert_eq!(mem.as_ref().map(|e| (e.title.as_str(), e.series_id.as_str(), e.season)), Some(("Title", "ser", 2)));
        assert_eq!(mem.as_ref().map(|e| e.kind.as_str()), Some("movie"), "an empty kind is stored as movie");
    }

    #[test]
    fn progress_is_written_behind_and_readers_see_it_first() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.save_vod_resume(&entry("gone", 50.0, "Old", "")).unwrap();
        let book = ZapBookkeeper::start(Arc::clone(&db));
        book.note_progress(WatchProgressOp::Save(entry("k", 40.0, "Film", "")));
        book.note_progress(WatchProgressOp::Delete("gone".into()));
        assert!(db.get_vod_resume("k").unwrap().is_none(), "not written yet");
        let (k, gone) = book.read_progress(|ops| {
            (
                crate::db::sqlite::apply_watch_progress_ops(db.get_vod_resume("k").unwrap(), "k", ops),
                crate::db::sqlite::apply_watch_progress_ops(db.get_vod_resume("gone").unwrap(), "gone", ops),
            )
        });
        assert_eq!(k.map(|e| e.position_sec), Some(40.0));
        assert!(gone.is_none(), "a pending delete hides the stored row");
        assert!(book.flush());
        assert_eq!(db.get_vod_resume("k").unwrap().map(|e| e.position_sec), Some(40.0));
        assert!(db.get_vod_resume("gone").unwrap().is_none());
        assert_eq!(book.read_progress(|ops| ops.len()), 0);
    }
}
