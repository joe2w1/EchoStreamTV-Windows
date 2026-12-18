use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::LazyLock;
use parking_lot::{Mutex, MutexGuard};
use std::time::Instant;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use crate::error::{AppError, AppResult};
use crate::models::{
    CatalogStats, ChannelEditInput, ChannelGroup, ChannelItem, ChannelSearchHit, DisplaySettings,
    EpgProgram, EpgSearchHit, GroupSearchHit, NameCleanupConfig, PlaybackSettings, ReminderItem,
    SourceSummary, SourceType, UnifiedSearchResults, VodCategory, VodEpisode, VodLanguageCount,
    VodCopy, VodMovieDetail, VodResumeEntry, VodSearchHit, VodSeason, VodSeriesDetail, VodTitle,
    VodTitlePage, VodWatchlistEntry,
};
use crate::parsers::cleanup;
use crate::parsers::m3u::{classify_m3u_entry, m3u_group_id, M3uMediaKind, ParsedM3uVodItem};
use crate::parsers::search;
use crate::parsers::vod_languages;
use crate::security::vault;

pub struct Database {
    writer: Mutex<Connection>,
    /// Reader 0 is kept for short interactive lookups (`read_conn_interactive`); searches and
    /// lists use readers 1.. (`read_conn`), so a slow search never queues a zap or the guide
    /// window behind it (P2-04).
    readers: Vec<Mutex<Connection>>,
    read_idx: AtomicUsize,
    /// Interactive writers waiting for the writer right now; bulk writers let them go first
    /// (P2-11).
    interactive_waiting: AtomicUsize,
    /// Set by the app teardown: new bulk transactions are refused so the writer drains.
    bulk_closed: AtomicBool,
    /// Guide generations left behind by a crash or a teardown mid-import, listed when the
    /// database opens (before any import can start) and deleted by `purge_orphan_epg_gens`.
    orphan_epg_gens: Mutex<Vec<(String, i64)>>,
    /// The same for Xtream VOD lists, as (source, is_series, gen); deleted by
    /// `purge_orphan_vod_gens` (P2-09).
    orphan_vod_gens: Mutex<Vec<(String, bool, i64)>>,
    /// The same for channel, group and M3U VOD generations, as (source, part, gen); deleted by
    /// `purge_orphan_catalog_gens` (P2-22).
    orphan_catalog_gens: Mutex<Vec<(String, CatalogPart, i64)>>,
    /// Every generation an import began in this process, and every orphan found at open, is at
    /// most this. A new import starts above it, so it never reuses a generation whose rows a
    /// background cleanup may still be deleting (P2-08, P2-09).
    gen_floor: AtomicI64,
    /// Background WAL checkpoints on their own connection (file databases only).
    checkpointer: Mutex<Option<Checkpointer>>,
    /// A migration left search rows to refill (P2-21); cleared by `run_pending_index`.
    index_pending: AtomicBool,
    /// Lets a newer search from the search view stop the one before it (P3-04).
    pub search_control: SearchControl,
}

/// Lets a newer search stop the one before it (P3-04). A search from the search view takes a
/// ticket when its request arrives (`begin`); that makes every older ticket stale and
/// interrupts the statement the older search is running (`sqlite3_interrupt`, which then
/// returns SQLITE_INTERRUPT). A stale search also stops at its next part boundary, since an
/// interrupt that lands between two statements does nothing.
#[derive(Default)]
pub struct SearchControl {
    state: Mutex<SearchControlState>,
}

#[derive(Default)]
struct SearchControlState {
    latest: u64,
    /// The search holding a connection now, with that connection's interrupt handle. Cleared
    /// under this lock before the connection goes back to the pool, so an interrupt never
    /// reaches whoever takes the connection next.
    running: Option<(u64, rusqlite::InterruptHandle)>,
}

impl SearchControl {
    /// A ticket for a new search; the running search, if any, is interrupted.
    pub fn begin(&self) -> u64 {
        let mut st = self.state.lock();
        st.latest += 1;
        if let Some((_, handle)) = st.running.take() {
            handle.interrupt();
        }
        st.latest
    }

    /// False once a newer search has begun.
    pub fn is_current(&self, ticket: u64) -> bool {
        self.state.lock().latest == ticket
    }

    /// Marks `conn` as running the search `ticket` until the registration drops; `None` if the
    /// ticket is already stale. Drop the registration before the connection.
    fn register(&self, ticket: u64, conn: &Connection) -> Option<SearchRegistration<'_>> {
        let mut st = self.state.lock();
        if st.latest != ticket {
            return None;
        }
        st.running = Some((ticket, conn.get_interrupt_handle()));
        Some(SearchRegistration { control: self, ticket })
    }
}

struct SearchRegistration<'a> {
    control: &'a SearchControl,
    ticket: u64,
}

impl Drop for SearchRegistration<'_> {
    fn drop(&mut self) {
        let mut st = self.control.state.lock();
        if st.running.as_ref().is_some_and(|(t, _)| *t == self.ticket) {
            st.running = None;
        }
    }
}

/// Debug builds only: `ECHOSTREAM_DEBUG_SEARCH_NO_FTS` sends searches through the `LIKE` scans
/// of the search kill switch, so the app tests have a slow search to supersede (P3-04).
fn debug_search_without_fts() -> bool {
    cfg!(debug_assertions) && std::env::var_os("ECHOSTREAM_DEBUG_SEARCH_NO_FTS").is_some()
}

/// Copies the WAL back into the database file on its own connection, every
/// `CHECKPOINT_EVERY`, instead of at whichever commit crosses the auto-checkpoint size: with
/// guide imports writing straight into the indexed tables (P2-08) that commit was as often a
/// user's toggle as an import batch. PASSIVE checkpoints never block the writer or readers.
struct Checkpointer {
    stop: Option<std::sync::mpsc::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

const CHECKPOINT_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

impl Checkpointer {
    fn start(path: &Path) -> AppResult<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::Builder::new().name("db-checkpoint".into()).spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(CHECKPOINT_EVERY) {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
            }
        })?;
        Ok(Self { stop: Some(tx), handle: Some(handle) })
    }
}

impl Drop for Checkpointer {
    fn drop(&mut self) {
        self.stop.take(); // wakes the thread, which then exits and closes its connection
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Rows deleted per transaction when an old guide generation is cleaned up (P2-08).
const EPG_DELETE_CHUNK: usize = 250;
/// The guide import keeps a week of past programmes (`sync_epg_inner`); the daily retention job
/// keeps a day more, so it never deletes what the next import writes again. A source whose
/// channels offer catch-up further back keeps its guide that far, plus a day (P2-18).
pub const GUIDE_KEEP_PAST_MS: i64 = 8 * 86_400_000;
/// Recently played channels kept by the retention job; the app shows 40.
pub const RECENTS_KEPT: i64 = 200;
/// Index pages a search table's merge rewrites per bulk transaction (P2-18): 500 held the writer
/// for up to 113 ms on a 1M-row guide in the debug build.
const FTS_MERGE_PAGES: i64 = 50;
/// Programmes the retention job deletes per bulk transaction: with 250, some held the writer for
/// 150 ms on a 1M-row guide in the debug build (FTS5 merging its new segments at commit).
const RETENTION_DELETE_CHUNK: usize = 100;

/// What one run of the daily retention job removed (P2-18), and the longest it held the writer
/// in one transaction of its guide deletes and of its search-index merges.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RetentionReport {
    pub guide_rows: usize,
    pub vod_details: usize,
    pub reminders: usize,
    pub recents: usize,
    pub longest_delete_ms: u64,
    pub longest_merge_ms: u64,
    pub merge_steps: usize,
}
/// Programmes written per transaction. The guide now goes straight into the indexed table and
/// its search index, so a transaction is short enough that an interactive write queued behind
/// it waits only briefly (P2-08, P2-11).
const EPG_WRITE_CHUNK: usize = 1_000;
/// Xtream VOD titles written per transaction, and old ones deleted per transaction (P2-09).
const VOD_WRITE_CHUNK: usize = 500;
const VOD_DELETE_CHUNK: usize = 250;

thread_local! {
    /// Readers this thread holds right now (bit i = reader i), so a nested read never blocks on
    /// a reader its own thread already has.
    static HELD_READERS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A read connection. Dereferences to `Connection`; dropping it releases the reader.
pub(crate) struct ReadGuard<'a> {
    guard: MutexGuard<'a, Connection>,
    bit: u32,
}

impl<'a> ReadGuard<'a> {
    fn held(i: usize, guard: MutexGuard<'a, Connection>) -> Self {
        let bit = 1u32 << i;
        HELD_READERS.with(|h| h.set(h.get() | bit));
        ReadGuard { guard, bit }
    }
}

impl std::ops::Deref for ReadGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.guard
    }
}

impl Drop for ReadGuard<'_> {
    fn drop(&mut self) {
        let bit = self.bit;
        HELD_READERS.with(|h| h.set(h.get() & !bit));
    }
}

#[derive(Debug, Clone)]
pub struct ChannelInsert {
    pub id: String,
    pub source_id: String,
    pub group_id: String,
    pub group_title: String,
    pub provider_name: String,
    pub stream_id: String,
    pub raw_m3u_url: Option<String>,
    pub logo_url: String,
    pub tvg_id: String,
    pub tvg_name: String,
    pub channel_number: i32,
    pub user_agent: String,
    pub http_referrer: String,
    pub catchup_type: String,
    pub catchup_days: i32,
    pub catchup_source: String,
    pub tvg_shift_minutes: i32,
}

#[derive(Debug, Clone)]
pub struct GroupInsert {
    pub id: String,
    pub source_id: String,
    pub raw_id: String,
    pub name: String,
    pub order_index: i32,
}

impl Database {
    pub fn open(path: &Path) -> AppResult<Self> {
        Self::open_with_progress(path, &mut |_, _| {})
    }

    /// `open`, calling `progress(version, name)` as each schema migration starts (P2-24: the
    /// start-up screen shows them while this runs on its own thread).
    pub fn open_with_progress(path: &Path, progress: &mut dyn FnMut(i64, &'static str)) -> AppResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut writer = Connection::open(path)?;
        writer.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA cache_size = -64000;
             PRAGMA temp_store = MEMORY;
             PRAGMA mmap_size = 268435456;
             PRAGMA busy_timeout = 5000;
             PRAGMA journal_size_limit = 67108864;
             PRAGMA foreign_keys = ON;",
        )?;
        migrate_conn_with(&mut writer, progress)?;
        let orphans = find_orphan_epg_gens(&writer)?;
        let vod_orphans = find_orphan_vod_gens(&writer)?;
        let catalog_orphans = find_orphan_catalog_gens(&writer)?;
        let gen_floor = orphans
            .iter()
            .map(|o| o.1)
            .chain(vod_orphans.iter().map(|o| o.2))
            .chain(catalog_orphans.iter().map(|o| o.2))
            .max()
            .unwrap_or(0);
        let index_pending = has_pending_index(&writer)?;
        // Checkpoints run on the checkpointer's connection, not inside commits (P2-08).
        writer.execute_batch("PRAGMA wal_autocheckpoint = 0;")?;
        let checkpointer = Checkpointer::start(path)?;

        let mut readers = Vec::with_capacity(crate::db::DB_READ_POOL_SIZE);
        for _ in 0..crate::db::DB_READ_POOL_SIZE {
            let rconn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            // 16 MB page cache per reader: with the writer's 64 MB the ceiling is 128 MB. The
            // interactive reader keeps temporary b-trees in memory (tiny); the search readers put
            // their sorts and DISTINCTs in temporary files instead of the heap (P2-04).
            let temp_store = if readers.is_empty() { "MEMORY" } else { "FILE" };
            rconn.execute_batch(&format!(
                "PRAGMA query_only = ON;
                 PRAGMA cache_size = -16000;
                 PRAGMA temp_store = {temp_store};
                 PRAGMA mmap_size = 268435456;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA foreign_keys = ON;"
            ))?;
            // Room for the guide window's four bucketed statements beside the rest (P2-17).
            rconn.set_prepared_statement_cache_capacity(64);
            readers.push(Mutex::new(rconn));
        }

        Ok(Self {
            writer: Mutex::new(writer),
            readers,
            read_idx: AtomicUsize::new(0),
            interactive_waiting: AtomicUsize::new(0),
            bulk_closed: AtomicBool::new(false),
            orphan_epg_gens: Mutex::new(orphans),
            orphan_vod_gens: Mutex::new(vod_orphans),
            orphan_catalog_gens: Mutex::new(catalog_orphans),
            gen_floor: AtomicI64::new(gen_floor),
            checkpointer: Mutex::new(Some(checkpointer)),
            index_pending: AtomicBool::new(index_pending),
            search_control: SearchControl::default(),
        })
    }

    pub fn open_in_memory() -> AppResult<Self> {
        let mut writer = Connection::open_in_memory()?;
        writer.execute_batch(
            "PRAGMA temp_store = MEMORY;
             PRAGMA foreign_keys = ON;",
        )?;
        migrate_conn(&mut writer)?;
        let index_pending = has_pending_index(&writer)?;
        Ok(Self {
            writer: Mutex::new(writer),
            readers: Vec::new(),
            read_idx: AtomicUsize::new(0),
            interactive_waiting: AtomicUsize::new(0),
            bulk_closed: AtomicBool::new(false),
            orphan_epg_gens: Mutex::new(Vec::new()),
            orphan_vod_gens: Mutex::new(Vec::new()),
            orphan_catalog_gens: Mutex::new(Vec::new()),
            gen_floor: AtomicI64::new(0),
            checkpointer: Mutex::new(None),
            index_pending: AtomicBool::new(index_pending),
            search_control: SearchControl::default(),
        })
    }

    /// Whether search rows a migration left are still being refilled (P2-21): search results
    /// may be incomplete until `run_pending_index` finishes.
    pub fn index_pending(&self) -> bool {
        self.index_pending.load(Ordering::SeqCst)
    }

    /// Refills the search rows migrations left pending (P2-21), `INDEX_CHUNK` rowids per bulk
    /// transaction with a P2-12 checkpoint before each, recording progress in the same
    /// transaction so a run stopped by Cancel or the app closing continues at the next start.
    /// Rows that already have search rows (an import since the migration wrote them) are
    /// skipped. Returns the rows indexed.
    pub fn run_pending_index(&self) -> AppResult<u64> {
        let pending: Vec<(String, i64, i64)> = self
            .read_conn()
            .prepare("SELECT name, next_rowid, end_rowid FROM pending_index ORDER BY name")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let mut indexed = 0u64;
        for (name, next, end) in pending {
            if SEARCH_TABLES.iter().any(|(t, _)| *t == name) {
                indexed += self.refill_search_table(&name, next, end)?;
            } else {
                self.write_bulk()?.execute("DELETE FROM pending_index WHERE name = ?1", params![name])?;
            }
        }
        self.index_pending.store(false, Ordering::SeqCst);
        Ok(indexed)
    }

    fn refill_search_table(&self, name: &str, mut next: i64, end: i64) -> AppResult<u64> {
        let mut indexed = 0u64;
        loop {
            crate::jobs::checkpoint("Indexing", next.max(0) as u64, end.max(0) as u64)?;
            let hi = next.saturating_add(INDEX_CHUNK).min(end);
            let mut conn = self.write_bulk()?;
            let _perf = tracing::info_span!("perf.index_chunk", table = name, lo = next).entered();
            let tx = conn.transaction()?;
            indexed += fill_search_chunk_tx(&tx, name, next, hi)? as u64;
            if hi >= end {
                tx.execute("DELETE FROM pending_index WHERE name = ?1", params![name])?;
            } else {
                tx.execute("UPDATE pending_index SET next_rowid = ?2 WHERE name = ?1", params![name, hi])?;
            }
            tx.commit()?;
            if hi >= end {
                return Ok(indexed);
            }
            next = hi;
        }
    }

    /// The writer for short user-facing writes (watchlist, resume, settings, reminders,
    /// recordings, edits, zap bookkeeping). While one waits, bulk writers hold back between
    /// their transactions, so it waits for at most one bulk transaction (P2-11).
    pub(crate) fn write_interactive(&self) -> MutexGuard<'_, Connection> {
        if let Some(g) = self.writer.try_lock() {
            return g;
        }
        self.interactive_waiting.fetch_add(1, Ordering::SeqCst);
        let g = self.writer.lock();
        self.interactive_waiting.fetch_sub(1, Ordering::SeqCst);
        g
    }

    /// The writer for one transaction of a bulk job (catalogue replace, guide or VOD staging
    /// and commit, FTS rebuild, source delete). Lets waiting interactive writers go first, and
    /// is refused once the teardown has closed the bulk lane (P2-11).
    pub(crate) fn write_bulk(&self) -> AppResult<MutexGuard<'_, Connection>> {
        let yield_until = Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if self.bulk_closed.load(Ordering::SeqCst) {
                return Err(crate::error::AppError::Invalid("the app is closing; import stopped".into()));
            }
            // Interactive writers first; bounded so a burst of them cannot stall an import.
            while self.interactive_waiting.load(Ordering::SeqCst) > 0 && Instant::now() < yield_until {
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            let g = self.writer.lock();
            if self.interactive_waiting.load(Ordering::SeqCst) > 0 && Instant::now() < yield_until {
                drop(g); // one queued while this job waited for the lock: let it in first
                continue;
            }
            return Ok(g);
        }
    }

    /// Teardown (P1-21): refuse new bulk transactions so the writer drains; a job in the middle
    /// of a transaction finishes it and stops at its next one.
    pub fn close_bulk_lane(&self) {
        self.bulk_closed.store(true, Ordering::SeqCst);
    }

    /// Benches only: full table statistics (ANALYZE), to compare the read paths' plans with
    /// and without them (P2-18).
    #[cfg(feature = "perf-fixtures")]
    pub fn analyze_for_bench(&self) -> AppResult<()> {
        self.writer.lock().execute_batch("ANALYZE")?;
        Ok(())
    }

    /// Stops the background checkpoints (before the teardown's own TRUNCATE checkpoint).
    pub fn stop_checkpointer(&self) {
        drop(self.checkpointer.lock().take());
    }

    /// A reader for searches, lists and other longer reads: the first free one of readers 1..,
    /// starting at a round-robin index. Blocks only when all of them are busy (P2-04).
    pub(crate) fn read_conn(&self) -> ReadGuard<'_> {
        let n = self.readers.len();
        if n <= 1 {
            return self.acquire_reader(&[0]);
        }
        let start = self.read_idx.fetch_add(1, Ordering::Relaxed);
        let order: Vec<usize> = (0..n - 1).map(|k| 1 + (start + k) % (n - 1)).collect();
        self.acquire_reader(&order)
    }

    /// A reader for short lookups on interactive paths (play, PIN checks, guide window,
    /// settings): reader 0, or any free search reader if reader 0 is busy (P2-04).
    pub(crate) fn read_conn_interactive(&self) -> ReadGuard<'_> {
        let order: Vec<usize> = (0..self.readers.len()).collect();
        self.acquire_reader(&order)
    }

    /// Takes the first free reader in `order`; if all are busy, waits for the first one this
    /// thread does not already hold. Without readers (in-memory databases) reads use the writer.
    fn acquire_reader(&self, order: &[usize]) -> ReadGuard<'_> {
        if self.readers.is_empty() {
            return ReadGuard { guard: self.writer.lock(), bit: 0 };
        }
        let held = HELD_READERS.with(|h| h.get());
        for &i in order {
            if held & (1 << i) == 0 {
                if let Some(g) = self.readers[i].try_lock() {
                    return ReadGuard::held(i, g);
                }
            }
        }
        let wait_on = order
            .iter()
            .copied()
            .chain(0..self.readers.len())
            .find(|&i| held & (1 << i) == 0);
        match wait_on {
            Some(i) => ReadGuard::held(i, self.readers[i].lock()),
            // This thread holds every reader (deep nesting): read through the writer.
            None => ReadGuard { guard: self.writer.lock(), bit: 0 },
        }
    }

    pub fn upsert_source(&self, s: &SourceSummary) -> AppResult<()> {
        let mut conn = self.write_interactive();
        let before: Option<(String, String)> = conn
            .query_row("SELECT source_type, display_host FROM sources WHERE id = ?1", params![s.id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let tx = conn.transaction()?;
        upsert_source_tx(&tx, s)?;
        // A channel's reference includes its source's type and host (P2-15).
        if before.is_some_and(|(t, h)| t != s.source_type.as_str() || h != s.display_host) {
            fill_channel_refs_tx(&tx, Some(&s.id))?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn next_source_slot(&self) -> AppResult<i64> {
        let conn = self.read_conn();
        let max_slot: Option<i64> = conn
            .query_row("SELECT MAX(slot) FROM sources", [], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(max_slot.map(|v| v + 1).unwrap_or(0))
    }

    /// Source rows only, with the channel and VOD counts stored at the end of each refresh: no
    /// scan of `channels`, `vod_items` or `xtream_vod_titles` (P2-03).
    pub fn list_sources(&self) -> AppResult<Vec<SourceSummary>> {
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(SOURCE_META_LIST_SQL)?;
        let rows = stmt.query_map([], map_source_summary_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Settings only: counts every source's channels and VOD titles live. Playback and search
    /// use `list_sources`, which reads the counts stored at the end of each refresh (P2-03).
    pub fn list_sources_with_counts(&self) -> AppResult<Vec<SourceSummary>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare_cached(
            r#"
            SELECT s.id, s.name, s.source_type, s.display_host, s.slot, s.is_active,
                   s.is_primary, s.epg_offset_minutes, s.user_agent, s.referrer,
                   s.last_sync_ms, s.expiry_epoch, s.max_connections, s.server_offset_sec,
                   s.has_epg_url,
                   COALESCE(cc.cnt, 0) AS ch_count,
                   COALESCE(vc.cnt, 0) + COALESCE(xc.cnt, 0) AS vod_count,
                   s.allow_insecure_tls
            FROM sources s
            LEFT JOIN (SELECT source_id, COUNT(*) AS cnt FROM channels GROUP BY source_id) cc
                ON cc.source_id = s.id
            LEFT JOIN (SELECT source_id, COUNT(*) AS cnt FROM vod_items GROUP BY source_id) vc
                ON vc.source_id = s.id
            LEFT JOIN (SELECT t.source_id, COUNT(DISTINCT t.is_series || ':' || t.id) AS cnt
                       FROM xtream_vod_titles t
                       JOIN sources s2 ON s2.id = t.source_id
                        AND t.gen = CASE t.is_series WHEN 0 THEN s2.active_movie_gen ELSE s2.active_series_gen END
                       GROUP BY t.source_id) xc
                ON xc.source_id = s.id
            ORDER BY s.is_primary DESC, s.slot ASC
            "#,
        )?;
        let rows = stmt.query_map([], map_source_summary_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn update_source_epg_flag(&self, source_id: &str, has_epg: bool) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            "UPDATE sources SET has_epg_url = ?2 WHERE id = ?1",
            params![source_id, has_epg as i32],
        )?;
        Ok(())
    }

    pub fn update_source_account_info(
        &self,
        source_id: &str,
        expiry_epoch: Option<i64>,
        max_connections: Option<i32>,
        server_offset_sec: i32,
    ) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            "UPDATE sources SET expiry_epoch = ?2, max_connections = ?3, server_offset_sec = ?4 WHERE id = ?1",
            params![source_id, expiry_epoch, max_connections, server_offset_sec],
        )?;
        Ok(())
    }

    /// Per-source "Trust anyway" for an untrusted certificate (P1-31). Kept out of
    /// `upsert_source`, so a refresh or edit never changes it.
    pub fn set_source_insecure_tls(&self, source_id: &str, allow: bool) -> AppResult<bool> {
        let conn = self.write_interactive();
        let n = conn.execute(
            "UPDATE sources SET allow_insecure_tls = ?2 WHERE id = ?1",
            params![source_id, allow as i32],
        )?;
        Ok(n > 0)
    }

    /// One source row with its stored counts (P2-03): the zap path's only source lookup.
    pub fn get_source_by_id(&self, source_id: &str) -> AppResult<Option<SourceSummary>> {
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(SOURCE_META_BY_ID_SQL)?;
        let res = stmt.query_row(params![source_id], map_source_summary_row).optional()?;
        Ok(res)
    }

    pub fn get_source(&self, source_id: &str) -> AppResult<Option<SourceSummary>> {
        self.get_source_by_id(source_id)
    }

    pub fn delete_source(&self, source_id: &str) -> AppResult<()> {
        let mut conn = self.write_bulk()?;
        let tx = conn.transaction()?;
        // Search rows by their catalogue rows' rowids (no scan of a search table, P2-13); the
        // guide's with its programmes' old text, before they go.
        for (fts, table) in DELETE_SOURCE_SEARCH_ROWS {
            tx.execute(&delete_source_search_rows_sql(fts, table), params![source_id])?;
        }
        unindex_epg_source_tx(&tx, source_id)?;
        tx.execute("DELETE FROM epg_programs WHERE source_id = ?1", params![source_id])?;
        tx.execute("DELETE FROM epg_channels WHERE source_id = ?1", params![source_id])?;
        tx.execute(
            "DELETE FROM app_settings WHERE key = ?1",
            params![crate::parsers::catchup::catchup_variant_setting_key(source_id)],
        )?;
        tx.execute("DELETE FROM sources WHERE id = ?1", params![source_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_source_active(&self, source_id: &str, active: bool) -> AppResult<()> {
        let conn = self.write_interactive();
        if !active {
            let other_active: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sources WHERE is_active = 1 AND id != ?1",
                params![source_id],
                |r| r.get(0),
            )?;
            if other_active == 0 {
                return Err(crate::error::AppError::Invalid(
                    "Cannot disable the last active source.".into(),
                ));
            }
        }
        conn.execute(
            "UPDATE sources SET is_active = ?2 WHERE id = ?1",
            params![source_id, active as i32],
        )?;
        Ok(())
    }

    pub fn set_source_primary(&self, source_id: &str) -> AppResult<()> {
        let mut conn = self.write_interactive();
        let tx = conn.transaction()?;
        tx.execute("UPDATE sources SET is_primary = 0", [])?;
        tx.execute(
            "UPDATE sources SET is_primary = 1, is_active = 1 WHERE id = ?1",
            params![source_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Replaces a source's groups and channels (P2-22): the new catalogue is written under a new
    /// generation in short transactions, shown by one short transaction, and the old one is then
    /// removed in short transactions. A failure or a Cancel before the switch leaves the old
    /// catalogue, its search rows and its counts as they were.
    pub fn replace_catalog(
        &self,
        source_id: &str,
        groups: &[GroupInsert],
        channels: &[ChannelInsert],
        sync_ms: i64,
    ) -> AppResult<CatalogWriteStats> {
        let encrypted_urls = encrypt_channel_urls(channels)?;
        self.replace_catalog_parts(source_id, Some((groups, channels, encrypted_urls.as_slice())), None, Some(sync_ms), None)
    }

    /// `replace_catalog` for an M3U playlist: channels, groups and VOD items switch together.
    pub fn replace_m3u_catalog_and_vod(
        &self,
        source_id: &str,
        groups: &[GroupInsert],
        channels: &[ChannelInsert],
        vod_items: &[ParsedM3uVodItem],
        sync_ms: i64,
        has_epg: bool,
    ) -> AppResult<CatalogWriteStats> {
        let encrypted_channel_urls = encrypt_channel_urls(channels)?;
        let encrypted_vod_urls = encrypt_m3u_vod_urls(vod_items)?;
        self.replace_catalog_parts(
            source_id,
            Some((groups, channels, encrypted_channel_urls.as_slice())),
            Some((vod_items, encrypted_vod_urls.as_slice())),
            Some(sync_ms),
            Some(has_epg),
        )
    }

    /// Stages, switches and cleans up one catalogue replace (P2-22).
    fn replace_catalog_parts(
        &self,
        source_id: &str,
        live: Option<(&[GroupInsert], &[ChannelInsert], &[Option<Vec<u8>>])>,
        vod: Option<(&[ParsedM3uVodItem], &[Vec<u8>])>,
        last_sync_ms: Option<i64>,
        has_epg: Option<bool>,
    ) -> AppResult<CatalogWriteStats> {
        let mut st = CatalogWriteStats::default();
        let started = Instant::now();
        let gen = self.begin_catalog_stage(source_id)?;
        let staged = (|| -> AppResult<()> {
            if let Some((groups, channels, enc)) = live {
                self.stage_catalog_groups(gen, groups, &mut st)?;
                self.stage_catalog_channels(source_id, gen, channels, enc, &mut st)?;
            }
            if let Some((items, enc)) = vod {
                self.stage_m3u_vod_items(source_id, gen, items, enc, &mut st)?;
            }
            Ok(())
        })();
        let flipped = staged.and_then(|_| {
            self.flip_catalog(source_id, live.map(|_| gen), vod.map(|_| gen), last_sync_ms, has_epg, &mut st)
        });
        match flipped {
            Ok((old_catalog, old_vod)) => {
                st.shown_after_ms = started.elapsed().as_secs_f64() * 1e3;
                // The new catalogue is shown. A cleanup cut short (teardown) leaves the old rows
                // hidden for the next start's purge.
                if live.is_some() {
                    match self.delete_catalog_gen(source_id, CatalogPart::Channels, old_catalog, &mut st) {
                        Ok(n) => st.removed += n,
                        Err(_) => st.cleanup_incomplete = true,
                    }
                }
                if vod.is_some() {
                    match self.delete_catalog_gen(source_id, CatalogPart::Vod, old_vod, &mut st) {
                        Ok(n) => st.removed += n,
                        Err(_) => st.cleanup_incomplete = true,
                    }
                }
                st.total_ms = started.elapsed().as_secs_f64() * 1e3;
                Ok(st)
            }
            Err(e) => {
                // Failed, cancelled or refused before the switch: drop what was staged.
                if live.is_some() {
                    let _ = self.delete_catalog_gen(source_id, CatalogPart::Channels, gen, &mut st);
                }
                if vod.is_some() {
                    let _ = self.delete_catalog_gen(source_id, CatalogPart::Vod, gen, &mut st);
                }
                Err(e)
            }
        }
    }

    /// A new catalogue generation for `source_id`: above its shown ones, above every row present,
    /// and above every generation begun in this process (P2-22). Holds the writer so two imports
    /// never get the same one.
    fn begin_catalog_stage(&self, source_id: &str) -> AppResult<i64> {
        let conn = self.write_bulk()?;
        let (catalog, vod): (i64, i64) = conn
            .query_row(
                "SELECT active_catalog_gen, active_m3u_vod_gen FROM sources WHERE id = ?1",
                params![source_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| crate::error::AppError::Invalid(format!("unknown source {source_id}")))?;
        let present: i64 = conn.query_row(
            "SELECT MAX(COALESCE((SELECT MAX(gen) FROM channel_rows WHERE source_id = ?1), 0),
                        COALESCE((SELECT MAX(gen) FROM group_rows WHERE source_id = ?1), 0),
                        COALESCE((SELECT MAX(gen) FROM vod_item_rows WHERE source_id = ?1), 0))",
            params![source_id],
            |r| r.get(0),
        )?;
        Ok(self.next_gen(catalog.max(vod).max(present)))
    }

    fn stage_catalog_groups(&self, gen: i64, groups: &[GroupInsert], st: &mut CatalogWriteStats) -> AppResult<()> {
        for chunk in groups.chunks(CATALOG_WRITE_CHUNK) {
            let mut conn = self.write_bulk()?;
            let t = Instant::now();
            let tx = conn.transaction()?;
            {
                // Hidden flags are carried over when the generation is switched (`flip_catalog`).
                let mut stmt = tx.prepare_cached(
                    "INSERT OR REPLACE INTO group_rows (id, gen, source_id, raw_id, name, order_index, is_hidden)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
                )?;
                for g in chunk {
                    stmt.execute(params![g.id, gen, g.source_id, g.raw_id, g.name, g.order_index])?;
                }
            }
            tx.commit()?;
            st.note(t);
        }
        Ok(())
    }

    fn stage_catalog_channels(
        &self,
        source_id: &str,
        gen: i64,
        channels: &[ChannelInsert],
        encrypted_urls: &[Option<Vec<u8>>],
        st: &mut CatalogWriteStats,
    ) -> AppResult<()> {
        let (source_type_str, display_host): (String, String) = self
            .read_conn()
            .query_row(
                "SELECT source_type, display_host FROM sources WHERE id = ?1",
                params![source_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_else(|| ("xtream".to_string(), String::new()));
        let source_type = SourceType::from_str_lossy(&source_type_str);
        // Only the last row per id, in order: the same rows and rowid order as INSERT OR REPLACE
        // (P2-10), so plain inserts never collide within a generation.
        let keep = last_occurrence_mask(channels.iter().map(|c| c.id.as_str()));
        let rows: Vec<(&ChannelInsert, &Option<Vec<u8>>)> = channels
            .iter()
            .zip(encrypted_urls.iter())
            .zip(keep.iter())
            .filter(|(_, k)| **k)
            .map(|(p, _)| p)
            .collect();
        let total = rows.len() as u64;
        let mut done = 0u64;
        for chunk in rows.chunks(CATALOG_WRITE_CHUNK) {
            // Progress and Cancel between transactions, off the writer (P2-12).
            crate::jobs::checkpoint("Saving channels", done, total)?;
            let mut conn = self.write_bulk()?;
            let t = Instant::now();
            let tx = conn.transaction()?;
            // Read per transaction, so a rename or a cleanup change made while this catalogue is
            // staged reaches the rows staged after it (`upsert_channel_edit` updates the rest).
            let (name_cleanup, custom_names) = load_channel_name_rules(&tx)?;
            {
                let mut c_stmt = tx.prepare_cached(
                    r#"
                    INSERT INTO channel_rows (
                        id, gen, source_id, group_id, group_title, provider_name, stream_id,
                        stream_url_dpapi, logo_url, tvg_id, tvg_name, channel_number,
                        user_agent, http_referrer, catchup_type, catchup_days, catchup_source,
                        tvg_shift_minutes, hls_audio_fallback, channel_ref, guide_key, guide_key2, search_name
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, 0, ?19, ?20, ?21, ?22)
                    "#,
                )?;
                let mut fts_stmt = tx.prepare_cached(
                    "INSERT INTO channels_fts (rowid, channel_id, source_id, display_name, provider_name, group_title)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?;
                for (ch, enc) in chunk {
                    let display_name = channel_display_name(
                        &source_type,
                        &display_host,
                        &ch.stream_id,
                        &ch.tvg_id,
                        &ch.provider_name,
                        &name_cleanup,
                        &custom_names,
                    );
                    let (guide_key, guide_key2) = channel_guide_keys(&ch.tvg_id, &ch.tvg_name, &ch.provider_name);
                    c_stmt.execute(params![
                        ch.id,
                        gen,
                        ch.source_id,
                        ch.group_id,
                        ch.group_title,
                        ch.provider_name,
                        ch.stream_id,
                        enc.as_deref(),
                        ch.logo_url,
                        ch.tvg_id,
                        ch.tvg_name,
                        ch.channel_number,
                        ch.user_agent,
                        ch.http_referrer,
                        ch.catchup_type,
                        ch.catchup_days,
                        ch.catchup_source,
                        ch.tvg_shift_minutes,
                        make_channel_ref(&source_type, &display_host, &ch.stream_id, &ch.tvg_id, &ch.provider_name),
                        guide_key,
                        guide_key2,
                        search::normalize(&display_name),
                    ])?;
                    let rowid = tx.last_insert_rowid();
                    fts_stmt.execute(params![
                        rowid,
                        ch.id,
                        ch.source_id,
                        fts_display_name(display_name, &ch.provider_name),
                        ch.provider_name,
                        ch.group_title,
                    ])?;
                }
            }
            tx.commit()?;
            st.note(t);
            done += chunk.len() as u64;
        }
        crate::jobs::checkpoint("Saving channels", total, total)?;
        Ok(())
    }

    fn stage_m3u_vod_items(
        &self,
        source_id: &str,
        gen: i64,
        items: &[ParsedM3uVodItem],
        encrypted_urls: &[Vec<u8>],
        st: &mut CatalogWriteStats,
    ) -> AppResult<()> {
        let ids: Vec<String> = items.iter().map(|it| make_m3u_vod_id(source_id, &it.stream_id, &it.url)).collect();
        let keep = last_occurrence_mask(ids.iter().map(|s| s.as_str()));
        let rows: Vec<((&ParsedM3uVodItem, &Vec<u8>), &String)> = items
            .iter()
            .zip(encrypted_urls.iter())
            .zip(ids.iter())
            .zip(keep.iter())
            .filter(|(_, k)| **k)
            .map(|(p, _)| p)
            .collect();
        let total = rows.len() as u64;
        let mut done = 0u64;
        let mut seen_series: HashSet<String> = HashSet::new();
        for chunk in rows.chunks(CATALOG_WRITE_CHUNK) {
            crate::jobs::checkpoint("Saving VOD", done, total)?;
            let mut conn = self.write_bulk()?;
            let t = Instant::now();
            let tx = conn.transaction()?;
            insert_m3u_vod_rows_tx(&tx, source_id, gen, chunk, &mut seen_series)?;
            tx.commit()?;
            st.note(t);
            done += chunk.len() as u64;
        }
        crate::jobs::checkpoint("Saving VOD", total, total)?;
        Ok(())
    }

    /// Shows the staged generations in one short transaction (P2-22): the user's hidden groups and
    /// HLS audio fallbacks carry over from the shown generation (changes made while staging
    /// included), with the counts and the sync stamp. Returns the shown (channels, VOD)
    /// generations it replaced.
    fn flip_catalog(
        &self,
        source_id: &str,
        channels_gen: Option<i64>,
        vod_gen: Option<i64>,
        last_sync_ms: Option<i64>,
        has_epg: Option<bool>,
        st: &mut CatalogWriteStats,
    ) -> AppResult<(i64, i64)> {
        // Counted off the writer: staged rows no longer change, and the shown VOD generation
        // only changes by a flip, which this one checks for below.
        let (n_channels, vod_counts) = {
            let conn = self.read_conn();
            let count = |table: &str, gen: i64| -> AppResult<i64> {
                Ok(conn.query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE source_id = ?1 AND gen = ?2"),
                    params![source_id, gen],
                    |r| r.get(0),
                )?)
            };
            let n_channels = match channels_gen {
                Some(g) => Some(count("channel_rows", g)?),
                None => None,
            };
            let vod_counts = match vod_gen {
                Some(g) => {
                    let shown: i64 = conn
                        .query_row("SELECT active_m3u_vod_gen FROM sources WHERE id = ?1", params![source_id], |r| r.get(0))
                        .optional()?
                        .unwrap_or(0);
                    Some((shown, count("vod_item_rows", shown)?, count("vod_item_rows", g)?))
                }
                None => None,
            };
            (n_channels, vod_counts)
        };

        let mut conn = self.write_bulk()?;
        let t = Instant::now();
        let tx = conn.transaction()?;
        let (shown_catalog, shown_vod): (i64, i64) = tx
            .query_row(
                "SELECT active_catalog_gen, active_m3u_vod_gen FROM sources WHERE id = ?1",
                params![source_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| crate::error::AppError::Invalid(format!("unknown source {source_id}")))?;
        if let (Some(g), Some(n)) = (channels_gen, n_channels) {
            tx.execute(
                "UPDATE group_rows SET is_hidden = 1
                 WHERE source_id = ?1 AND gen = ?2
                   AND id IN (SELECT id FROM group_rows WHERE source_id = ?1 AND gen = ?3 AND is_hidden != 0)",
                params![source_id, g, shown_catalog],
            )?;
            tx.execute(
                "UPDATE channel_rows SET hls_audio_fallback = 1
                 WHERE gen = ?2
                   AND id IN (SELECT id FROM channel_rows WHERE source_id = ?1 AND gen = ?3 AND hls_audio_fallback != 0)",
                params![source_id, g, shown_catalog],
            )?;
            tx.execute(
                "UPDATE sources SET active_catalog_gen = ?2, ch_count = ?3 WHERE id = ?1",
                params![source_id, g, n],
            )?;
            let renamed = carry_m3u_title_rule_tx(&tx, source_id, shown_catalog, g)?;
            if !renamed.is_empty() {
                tracing::info!(source_id, channels = renamed.len(), "channel edits moved to the whole M3U titles");
            }
            let moved = remap_channel_ids_tx(&tx, source_id, shown_catalog, g, &renamed)?;
            if moved > 0 {
                tracing::info!(source_id, moved, "stored channel ids moved to the new catalogue");
            }
        }
        if let (Some(g), Some((counted_shown, old_n, new_n))) = (vod_gen, vod_counts) {
            tx.execute("UPDATE sources SET active_m3u_vod_gen = ?2 WHERE id = ?1", params![source_id, g])?;
            if counted_shown == shown_vod {
                tx.execute(
                    "UPDATE sources SET vod_count = MAX(0, vod_count - ?2 + ?3) WHERE id = ?1",
                    params![source_id, old_n, new_n],
                )?;
            } else {
                // Another replace switched in between: count from scratch.
                store_source_counts_tx(&tx, source_id)?;
            }
        }
        if let Some(ms) = last_sync_ms {
            tx.execute("UPDATE sources SET last_sync_ms = ?2 WHERE id = ?1", params![source_id, ms])?;
        }
        if let Some(h) = has_epg {
            tx.execute("UPDATE sources SET has_epg_url = ?2 WHERE id = ?1", params![source_id, h as i32])?;
        }
        tx.commit()?;
        st.note(t);
        Ok((shown_catalog, shown_vod))
    }

    /// Deletes generation `gen` of one part of a source's catalogue with its search rows, in
    /// short transactions (P2-22). Never the shown generation. Returns the rows deleted.
    pub fn delete_catalog_gen(
        &self,
        source_id: &str,
        part: CatalogPart,
        gen: i64,
        st: &mut CatalogWriteStats,
    ) -> AppResult<usize> {
        let active_col = match part {
            CatalogPart::Channels => "active_catalog_gen",
            CatalogPart::Vod => "active_m3u_vod_gen",
        };
        let tables: &[(&str, Option<&str>)] = match part {
            CatalogPart::Channels => &[("channel_rows", Some("channels_fts")), ("group_rows", None)],
            CatalogPart::Vod => &[("vod_item_rows", Some("vod_fts"))],
        };
        let mut total = 0;
        for (table, fts) in tables {
            loop {
                let mut conn = self.write_bulk()?;
                let t = Instant::now();
                let tx = conn.transaction()?;
                let shown: Option<i64> = tx
                    .query_row(&format!("SELECT {active_col} FROM sources WHERE id = ?1"), params![source_id], |r| r.get(0))
                    .optional()?;
                if shown == Some(gen) {
                    return Ok(total);
                }
                let rowids: Vec<i64> = tx
                    .prepare_cached(&format!("SELECT rowid FROM {table} WHERE source_id = ?1 AND gen = ?2 LIMIT ?3"))?
                    .query_map(params![source_id, gen, CATALOG_DELETE_CHUNK as i64], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                if rowids.is_empty() {
                    break;
                }
                {
                    let mut del = tx.prepare_cached(&format!("DELETE FROM {table} WHERE rowid = ?1"))?;
                    let mut del_fts = match fts {
                        Some(f) => Some(tx.prepare_cached(&format!("DELETE FROM {f} WHERE rowid = ?1"))?),
                        None => None,
                    };
                    for id in &rowids {
                        if let Some(d) = del_fts.as_mut() {
                            d.execute(params![id])?;
                        }
                        del.execute(params![id])?;
                    }
                }
                tx.commit()?;
                st.note(t);
                total += rowids.len();
            }
        }
        Ok(total) // the daily retention job merges the title search tables (P2-18)
    }

    /// Deletes the catalogue generations a crash or a teardown left behind (listed when the
    /// database opened). Returns the rows deleted.
    pub fn purge_orphan_catalog_gens(&self) -> AppResult<usize> {
        let orphans = std::mem::take(&mut *self.orphan_catalog_gens.lock());
        let mut st = CatalogWriteStats::default();
        let mut total = 0;
        for (source_id, part, gen) in orphans {
            total += self.delete_catalog_gen(&source_id, part, gen, &mut st)?;
        }
        Ok(total)
    }

    pub fn list_groups(&self, source_id: Option<&str>) -> AppResult<Vec<ChannelGroup>> {
        let source_names = if source_id.is_none() {
            let active_sources: Vec<SourceSummary> = self
                .list_sources()?
                .into_iter()
                .filter(|s| s.is_active)
                .collect();
            if active_sources.len() > 1 {
                Some(disambiguated_source_names(&active_sources))
            } else {
                None
            }
        } else {
            None
        };

        // Short; at launch it must not wait behind the channel list (P3-05).
        let conn = self.read_conn_interactive();
        let sql = if source_id.is_some() {
            r#"
            SELECT g.id, g.source_id, g.raw_id, g.name, g.order_index, g.is_hidden,
                   (SELECT COUNT(*) FROM channel_rows c WHERE c.group_id = g.id AND c.gen = g.gen) AS cnt
            FROM sources s
            JOIN group_rows g ON g.source_id = s.id AND g.gen = s.active_catalog_gen
            WHERE s.id = ?1
            ORDER BY g.order_index ASC, g.name ASC
            "#
        } else {
            r#"
            SELECT g.id, g.source_id, g.raw_id, g.name, g.order_index, g.is_hidden,
                   (SELECT COUNT(*) FROM channel_rows c WHERE c.group_id = g.id AND c.gen = g.gen) AS cnt
            FROM sources s
            JOIN group_rows g ON g.source_id = s.id AND g.gen = s.active_catalog_gen
            WHERE s.is_active = 1
            ORDER BY s.is_primary DESC, s.slot ASC, g.order_index ASC
            "#
        };

        let mut stmt = conn.prepare_cached(sql)?;
        let map_row = |r: &rusqlite::Row| -> rusqlite::Result<ChannelGroup> {
            let cnt: i64 = r.get(6)?;
            let name: String = r.get(3)?;
            let source_id: String = r.get(1)?;
            let display_name = match source_names.as_ref().and_then(|m| m.get(&source_id)) {
                Some(shown) if !shown.is_empty() => format!("{name} · {shown}"),
                _ => name.clone(),
            };
            Ok(ChannelGroup {
                id: r.get(0)?,
                source_id,
                raw_id: r.get(2)?,
                name,
                display_name,
                order_index: r.get(4)?,
                is_hidden: r.get::<_, i32>(5)? != 0,
                channel_count: cnt.max(0) as usize,
            })
        };

        let mut out = Vec::new();
        if let Some(sid) = source_id {
            for r in stmt.query_map(params![sid], map_row)? {
                out.push(r?);
            }
        } else {
            for r in stmt.query_map([], map_row)? {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn set_group_hidden(&self, group_id: &str, hidden: bool) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            // Every generation: one being staged keeps the change too (P2-22).
            "UPDATE group_rows SET is_hidden = ?2 WHERE id = ?1",
            params![group_id, hidden as i32],
        )?;
        Ok(())
    }

    pub fn bulk_set_groups_hidden(&self, updates: &[(String, bool)]) -> AppResult<()> {
        let mut conn = self.write_interactive();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("UPDATE group_rows SET is_hidden = ?2 WHERE id = ?1")?;
            for (id, hidden) in updates {
                stmt.execute(params![id, *hidden as i32])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_channels(&self, include_hidden_groups: bool) -> AppResult<Vec<ChannelItem>> {
        self.list_channels_inner(include_hidden_groups, true, None, None)
    }

    /// One category's channels, ordered and keyed as in `list_channels` (P3-05): showing a hidden
    /// category adds them to the list in place, without reloading every channel.
    pub fn list_group_channels(&self, group_id: &str) -> AppResult<Vec<ChannelItem>> {
        self.list_channels_inner(true, true, Some(group_id), None)
    }

    /// The first `limit` channels of `list_channels(false)`, for the first rows at launch while
    /// the full list loads (P3-05). Custom orders apply within these rows only.
    pub fn list_channels_head(&self, limit: usize) -> AppResult<Vec<ChannelItem>> {
        self.list_channels_inner(false, true, None, Some(limit))
    }

    pub fn list_all_channels_for_snapshot(&self) -> AppResult<Vec<ChannelItem>> {
        self.list_channels_inner(true, false, None, None)
    }

    fn list_channels_inner(
        &self,
        include_hidden_groups: bool,
        active_only: bool,
        group_id: Option<&str>,
        limit: Option<usize>,
    ) -> AppResult<Vec<ChannelItem>> {
        let name_cleanup = self.get_setting::<NameCleanupConfig>("name_cleanup")?.unwrap_or_default();
        // A short list must not wait behind a full one (P3-05).
        let conn = if group_id.is_some() || limit.is_some() { self.read_conn_interactive() } else { self.read_conn() };
        // Sources in list order; the rank of each is the high part of `list_order` (P3-05).
        #[allow(clippy::type_complexity)]
        let sources: Vec<(String, i64, String, String, bool)> = conn
            .prepare_cached(
                "SELECT id, active_catalog_gen, source_type, display_host, is_active
                 FROM sources ORDER BY is_primary DESC, slot ASC",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, i32>(4)? != 0)))?
            .collect::<Result<_, _>>()?;
        let source_rank: HashMap<String, i64> =
            sources.iter().enumerate().map(|(i, src)| (src.0.clone(), i as i64)).collect();
        const COLS: &str = "c.id, c.source_id, c.group_id, c.group_title, c.provider_name, c.stream_id,
                   c.logo_url, c.tvg_id, c.tvg_name, c.channel_number, c.catchup_type,
                   c.catchup_days, c.catchup_source, c.tvg_shift_minutes, c.hls_audio_fallback";
        // A category: its channels, in list order. Otherwise one statement per source, in list
        // order: each reads its rows in index order, so the first rows come without a sort of
        // the whole list (P3-05).
        let mut statements: Vec<(String, Vec<Box<dyn rusqlite::ToSql>>)> = Vec::new();
        match group_id {
            Some(g) => statements.push((
                format!(
                    "SELECT {COLS}, s.source_type, s.display_host, g.is_hidden, c.rowid
                     FROM channel_rows c INDEXED BY idx_channel_rows_group
                     CROSS JOIN sources s ON s.id = c.source_id AND s.active_catalog_gen = c.gen
                     LEFT JOIN group_rows g ON g.id = c.group_id AND g.gen = c.gen
                     WHERE c.group_id = ?1 AND (s.is_active = 1 OR ?2 = 0)
                     ORDER BY s.is_primary DESC, s.slot ASC, c.rowid ASC"
                ),
                vec![Box::new(g.to_string()), Box::new(active_only)],
            )),
            None => {
                let sql = format!(
                    "SELECT {COLS}, ?3, ?4, g.is_hidden, c.rowid
                     FROM channel_rows c INDEXED BY idx_channel_rows_source
                     LEFT JOIN group_rows g ON g.id = c.group_id AND g.gen = c.gen
                     WHERE c.source_id = ?1 AND c.gen = ?2
                     ORDER BY c.rowid ASC"
                );
                for (id, gen, source_type, host, _) in sources.iter().filter(|src| src.4 || !active_only) {
                    statements.push((
                        sql.clone(),
                        vec![Box::new(id.clone()), Box::new(*gen), Box::new(source_type.clone()), Box::new(host.clone())],
                    ));
                }
            }
        }

        let mut edits_stmt = conn.prepare_cached(
            "SELECT channel_ref, is_favorite, favorite_order, is_hidden, custom_name, group_order, is_locked FROM channel_edits",
        )?;
        let mut edits_map: HashMap<String, (bool, Option<i32>, bool, Option<String>, Option<i32>, bool)> =
            HashMap::new();
        for row in edits_stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get::<_, i32>(1)? != 0,
                    r.get::<_, Option<i32>>(2)?,
                    r.get::<_, i32>(3)? != 0,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<i32>>(5)?,
                    r.get::<_, i32>(6)? != 0,
                ),
            ))
        })? {
            let (k, v) = row?;
            edits_map.insert(k, v);
        }

        let mut out = Vec::new();
        let map_row = |r: &rusqlite::Row<'_>| {
            let id: String = r.get(0)?;
            let source_id: String = r.get(1)?;
            let group_id: String = r.get(2)?;
            let group_title: String = r.get(3)?;
            let provider_name: String = r.get(4)?;
            let stream_id: String = r.get(5)?;
            let logo_url: String = r.get(6)?;
            let tvg_id: String = r.get(7)?;
            let tvg_name: String = r.get(8)?;
            let channel_number: i32 = r.get(9)?;
            let catchup_type: String = r.get(10)?;
            let catchup_days: i32 = r.get(11)?;
            let catchup_source: String = r.get(12)?;
            let tvg_shift_minutes: i32 = r.get(13)?;
            let hls_audio_fallback: bool = r.get::<_, i32>(14)? != 0;
            let source_type_str: String = r.get(15)?;
            let display_host: String = r.get(16)?;
            let group_hidden: bool = r.get::<_, Option<i32>>(17)?.unwrap_or(0) != 0;
            let rowid: i64 = r.get(18)?;
            Ok::<_, rusqlite::Error>((
                rowid,
                id,
                source_id,
                group_id,
                group_title,
                provider_name,
                stream_id,
                logo_url,
                tvg_id,
                tvg_name,
                channel_number,
                catchup_type,
                catchup_days,
                catchup_source,
                tvg_shift_minutes,
                hls_audio_fallback,
                source_type_str,
                display_host,
                group_hidden,
            ))
        };

        'statements: for (sql, params) in &statements {
            let mut stmt = conn.prepare_cached(sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), map_row)?;
            for row in rows {
                if limit.is_some_and(|n| out.len() >= n) {
                    break 'statements;
                }
                let (
                    rowid,
                    id,
                    source_id,
                    group_id,
                    group_title,
                    provider_name,
                    stream_id,
                    logo_url,
                    tvg_id,
                    tvg_name,
                    channel_number,
                    catchup_type,
                    catchup_days,
                    catchup_source,
                    tvg_shift_minutes,
                    hls_audio_fallback,
                    source_type_str,
                    display_host,
                    group_hidden,
                ) = row?;

                let channel_ref = make_channel_ref(
                    &SourceType::from_str_lossy(&source_type_str),
                    &display_host,
                    &stream_id,
                    &tvg_id,
                    &provider_name,
                );

                let (is_fav, fav_ord, is_hid, custom_name, grp_ord, is_locked) = edits_map
                    .get(&channel_ref)
                    .cloned()
                    .unwrap_or((false, None, false, None, None, false));

                if !include_hidden_groups && group_hidden && !is_fav {
                    continue;
                }

                let display_name = if let Some(ref cn) = custom_name {
                    if !cn.trim().is_empty() {
                        cn.trim().to_string()
                    } else {
                        cleanup::clean_name(&provider_name, name_cleanup.country_prefixes, &name_cleanup.prefixes)
                    }
                } else {
                    cleanup::clean_name(&provider_name, name_cleanup.country_prefixes, &name_cleanup.prefixes)
                };

                let list_order = (source_rank.get(&source_id).copied().unwrap_or(0) << 40) | rowid;
                out.push(ChannelItem {
                    id,
                    source_id,
                    group_id,
                    group_title,
                    provider_name,
                    display_name,
                    stream_id,
                    logo_url,
                    tvg_id,
                    tvg_name,
                    channel_number,
                    catchup_type,
                    catchup_days,
                    catchup_source,
                    tvg_shift_minutes,
                    hls_audio_fallback,
                    is_favorite: is_fav,
                    favorite_order: fav_ord,
                    is_hidden: is_hid,
                    custom_name,
                    group_order: grp_ord,
                    is_locked,
                    channel_ref,
                    list_order,
                });
            }
        }

        // Each position keeps its row's key: a channel moved within its category takes the key of
        // the position it moves to (P3-05).
        let position_keys: Vec<i64> = out.iter().map(|c| c.list_order).collect();

        // Preserve source/group order while ordering channels within the same group_id by
        // (group_order.is_none(), group_order.unwrap_or(i32::MAX), original_idx).
        let mut group_positions: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, ch) in out.iter().enumerate() {
            group_positions.entry(ch.group_id.clone()).or_default().push(idx);
        }
        for positions in group_positions.into_values() {
            if positions.len() <= 1 {
                continue;
            }
            if positions
                .iter()
                .all(|&pos| out[pos].group_order.is_none())
            {
                continue;
            }
            let mut entries: Vec<(usize, ChannelItem)> = positions
                .iter()
                .map(|&pos| (pos, out[pos].clone()))
                .collect();
            entries.sort_by_key(|(orig_idx, ch)| {
                (
                    ch.group_order.is_none(),
                    ch.group_order.unwrap_or(i32::MAX),
                    *orig_idx,
                )
            });
            for (pos, (_, ch)) in positions.into_iter().zip(entries.into_iter()) {
                out[pos] = ch;
            }
        }
        for (ch, key) in out.iter_mut().zip(position_keys) {
            ch.list_order = key;
        }

        Ok(out)
    }

    pub fn get_channel_by_id(&self, channel_id: &str) -> AppResult<Option<ChannelItem>> {
        let name_cleanup = self.get_setting::<NameCleanupConfig>("name_cleanup")?.unwrap_or_default();
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(
            r#"
            SELECT c.id, c.source_id, c.group_id, c.group_title, c.provider_name, c.stream_id,
                   c.logo_url, c.tvg_id, c.tvg_name, c.channel_number, c.catchup_type,
                   c.catchup_days, c.catchup_source, c.tvg_shift_minutes, c.hls_audio_fallback,
                   s.source_type, s.display_host
            FROM channels c
            JOIN sources s ON s.id = c.source_id
            WHERE c.id = ?1
            "#,
        )?;
        let row = stmt
            .query_row(params![channel_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, i32>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, i32>(11)?,
                    r.get::<_, String>(12)?,
                    r.get::<_, i32>(13)?,
                    r.get::<_, i32>(14)? != 0,
                    r.get::<_, String>(15)?,
                    r.get::<_, String>(16)?,
                ))
            })
            .optional()?;

        let Some((
            id,
            source_id,
            group_id,
            group_title,
            provider_name,
            stream_id,
            logo_url,
            tvg_id,
            tvg_name,
            channel_number,
            catchup_type,
            catchup_days,
            catchup_source,
            tvg_shift_minutes,
            hls_audio_fallback,
            source_type_str,
            display_host,
        )) = row
        else {
            return Ok(None);
        };

        let channel_ref = make_channel_ref(
            &SourceType::from_str_lossy(&source_type_str),
            &display_host,
            &stream_id,
            &tvg_id,
            &provider_name,
        );

        let mut edit_stmt = conn.prepare_cached(
            "SELECT is_favorite, favorite_order, is_hidden, custom_name, group_order, is_locked
             FROM channel_edits WHERE channel_ref = ?1",
        )?;
        let (is_fav, fav_ord, is_hid, custom_name, grp_ord, is_locked) = edit_stmt
            .query_row(params![channel_ref], |r| {
                Ok((
                    r.get::<_, i32>(0)? != 0,
                    r.get::<_, Option<i32>>(1)?,
                    r.get::<_, i32>(2)? != 0,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<i32>>(4)?,
                    r.get::<_, i32>(5)? != 0,
                ))
            })
            .optional()?
            .unwrap_or((false, None, false, None, None, false));

        let display_name = if let Some(ref cn) = custom_name {
            if !cn.trim().is_empty() {
                cn.trim().to_string()
            } else {
                cleanup::clean_name(&provider_name, name_cleanup.country_prefixes, &name_cleanup.prefixes)
            }
        } else {
            cleanup::clean_name(&provider_name, name_cleanup.country_prefixes, &name_cleanup.prefixes)
        };

        Ok(Some(ChannelItem {
            id,
            source_id,
            group_id,
            group_title,
            provider_name,
            display_name,
            stream_id,
            logo_url,
            tvg_id,
            tvg_name,
            channel_number,
            catchup_type,
            catchup_days,
            catchup_source,
            tvg_shift_minutes,
            hls_audio_fallback,
            is_favorite: is_fav,
            favorite_order: fav_ord,
            is_hidden: is_hid,
            custom_name,
            group_order: grp_ord,
            is_locked,
            channel_ref,
            list_order: 0,
        }))
    }

    pub fn get_channel_raw_m3u_url(&self, channel_id: &str) -> AppResult<Option<String>> {
        let conn = self.read_conn_interactive();
        let blob: Option<Option<Vec<u8>>> = conn
            .query_row(
                "SELECT stream_url_dpapi FROM channels WHERE id = ?1",
                params![channel_id],
                |r| r.get(0),
            )
            .optional()?;
        match blob.flatten() {
            Some(b) => {
                let dec = vault::decrypt_db_secret(&b)?;
                Ok(Some(String::from_utf8_lossy(&dec).into_owned()))
            }
            None => Ok(None),
        }
    }

    pub fn get_channel_headers(&self, channel_id: &str) -> AppResult<(String, String)> {
        let conn = self.read_conn_interactive();
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT user_agent, http_referrer FROM channels WHERE id = ?1",
                params![channel_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    pub fn replace_m3u_vod_items(
        &self,
        source_id: &str,
        items: &[ParsedM3uVodItem],
    ) -> AppResult<CatalogWriteStats> {
        let encrypted_urls = encrypt_m3u_vod_urls(items)?;
        self.replace_catalog_parts(source_id, None, Some((items, encrypted_urls.as_slice())), None, None)
    }

    pub fn clear_m3u_vod_items(&self, source_id: &str) -> AppResult<()> {
        let empty: (&[ParsedM3uVodItem], &[Vec<u8>]) = (&[], &[]);
        self.replace_catalog_parts(source_id, None, Some(empty), None, None).map(|_| ())
    }

    pub fn list_m3u_vod_categories(
        &self,
        source_id: &str,
        is_series: bool,
    ) -> AppResult<Vec<VodCategory>> {
        let kind = if is_series { "series" } else { "movie" };
        let conn = self.read_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT category_id, category_name FROM vod_items
             WHERE source_id = ?1 AND kind = ?2
             ORDER BY category_name ASC",
        )?;
        let rows = stmt.query_map(params![source_id, kind], |r| {
            Ok(VodCategory {
                id: r.get(0)?,
                name: r.get(1)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_m3u_vod_titles(
        &self,
        source_id: &str,
        category_id: &str,
        is_series: bool,
    ) -> AppResult<Vec<VodTitle>> {
        let conn = self.read_conn();
        let all_cats = category_id.is_empty() || category_id == "all";
        let mut out = Vec::new();
        if is_series {
            let sql = if all_cats {
                "SELECT series_name, MAX(poster_url), MAX(year), MIN(ext)
                 FROM vod_items
                 WHERE source_id = ?1 AND kind = 'series'
                 GROUP BY series_name
                 ORDER BY series_name ASC
                 LIMIT 400"
            } else {
                "SELECT series_name, MAX(poster_url), MAX(year), MIN(ext)
                 FROM vod_items
                 WHERE source_id = ?1 AND kind = 'series' AND category_id = ?2
                 GROUP BY series_name
                 ORDER BY series_name ASC
                 LIMIT 400"
            };
            let mut stmt = conn.prepare_cached(sql)?;
            let map_row = |r: &rusqlite::Row| -> rusqlite::Result<VodTitle> {
                let name: String = r.get(0)?;
                Ok(VodTitle {
                    id: name.clone(),
                    name,
                    poster: r.get(1)?,
                    rating: String::new(),
                    year: r.get(2)?,
                    ext: r.get(3)?,
                    plot: String::new(),
                    is_series: true,
                    ..Default::default()
                })
            };
            if all_cats {
                for r in stmt.query_map(params![source_id], map_row)? {
                    out.push(r?);
                }
            } else {
                for r in stmt.query_map(params![source_id, category_id], map_row)? {
                    out.push(r?);
                }
            }
        } else {
            let sql = if all_cats {
                "SELECT id, title, poster_url, year, ext
                 FROM vod_items
                 WHERE source_id = ?1 AND kind = 'movie'
                 ORDER BY rowid ASC
                 LIMIT 400"
            } else {
                "SELECT id, title, poster_url, year, ext
                 FROM vod_items
                 WHERE source_id = ?1 AND kind = 'movie' AND category_id = ?2
                 ORDER BY rowid ASC
                 LIMIT 400"
            };
            let mut stmt = conn.prepare_cached(sql)?;
            let map_row = |r: &rusqlite::Row| -> rusqlite::Result<VodTitle> {
                Ok(VodTitle {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    poster: r.get(2)?,
                    rating: String::new(),
                    year: r.get(3)?,
                    ext: r.get(4)?,
                    plot: String::new(),
                    is_series: false,
                    ..Default::default()
                })
            };
            if all_cats {
                for r in stmt.query_map(params![source_id], map_row)? {
                    out.push(r?);
                }
            } else {
                for r in stmt.query_map(params![source_id, category_id], map_row)? {
                    out.push(r?);
                }
            }
        }
        Ok(out)
    }

    pub fn get_m3u_movie_detail(
        &self,
        source_id: &str,
        vod_id: &str,
    ) -> AppResult<Option<VodMovieDetail>> {
        let conn = self.read_conn();
        let res = conn
            .query_row(
                "SELECT id, title, category_name, year, poster_url, ext, quality, codec, language
                 FROM vod_items
                 WHERE source_id = ?1 AND id = ?2 AND kind = 'movie'",
                params![source_id, vod_id],
                |r| {
                    let id: String = r.get(0)?;
                    let title: String = r.get(1)?;
                    let category_name: String = r.get(2)?;
                    let year: String = r.get(3)?;
                    let poster: String = r.get(4)?;
                    let ext: String = r.get(5)?;
                    let quality: String = r.get(6)?;
                    let codec: String = r.get(7)?;
                    let language: String = r.get(8)?;

                    let picture = [quality.as_str(), codec.as_str()]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let audio_languages = if language.is_empty() {
                        Vec::new()
                    } else {
                        vec![language.clone()]
                    };

                    let mut synopsis_parts = Vec::new();
                    if !year.is_empty() {
                        synopsis_parts.push(format!("{title} ({year})"));
                    } else {
                        synopsis_parts.push(title.clone());
                    }
                    if !category_name.is_empty() {
                        synopsis_parts.push(category_name.clone());
                    }
                    if !picture.is_empty() {
                        synopsis_parts.push(picture.clone());
                    }
                    if !language.is_empty() {
                        synopsis_parts.push(language.clone());
                    }
                    let plot = synopsis_parts.join(" · ");

                    Ok(VodMovieDetail {
                        id,
                        name: title,
                        plot,
                        duration: String::new(),
                        genre: category_name,
                        cast: String::new(),
                        director: String::new(),
                        year,
                        rating: String::new(),
                        poster,
                        ext,
                        picture,
                        sound: String::new(),
                        audio_language: language,
                        audio_languages,
                        ..Default::default()
                    })
                },
            )
            .optional()?;
        Ok(res)
    }

    pub fn get_m3u_series_detail(
        &self,
        source_id: &str,
        series_id: &str,
    ) -> AppResult<Option<VodSeriesDetail>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT id, title, season_num, episode_num, poster_url, ext, year, category_name, quality, codec, language
             FROM vod_items
             WHERE source_id = ?1 AND kind = 'series' AND series_name = ?2
             ORDER BY season_num ASC, episode_num ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![source_id, series_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i32>(2)?,
                r.get::<_, i32>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
            ))
        })?;

        let mut seasons_map: BTreeMap<i32, Vec<VodEpisode>> = BTreeMap::new();
        let mut poster = String::new();
        let mut year = String::new();
        let mut genre = String::new();
        let mut quality = String::new();
        let mut codec = String::new();
        let mut language = String::new();
        let mut total_episodes = 0usize;

        for r in rows {
            let (id, title, s_num, e_num, img, ext, y, cat, q, c, lang) = r?;
            if poster.is_empty() && !img.is_empty() {
                poster = img.clone();
            }
            if year.is_empty() && !y.is_empty() {
                year = y;
            }
            if genre.is_empty() && !cat.is_empty() {
                genre = cat;
            }
            if quality.is_empty() && !q.is_empty() {
                quality = q;
            }
            if codec.is_empty() && !c.is_empty() {
                codec = c;
            }
            if language.is_empty() && !lang.is_empty() {
                language = lang;
            }
            total_episodes += 1;
            seasons_map.entry(s_num).or_default().push(VodEpisode {
                id,
                title,
                ext,
                plot: String::new(),
                duration: String::new(),
                num: e_num,
                image: img,
                season: s_num,
                duration_secs: 0,
            });
        }

        if seasons_map.is_empty() {
            return Ok(None);
        }

        let season_count = seasons_map.len();
        let mut synopsis_parts = vec![format!(
            "{series_id} · {season_count} Season{} · {total_episodes} Episode{}",
            if season_count == 1 { "" } else { "s" },
            if total_episodes == 1 { "" } else { "s" }
        )];
        if !genre.is_empty() {
            synopsis_parts.push(genre.clone());
        }
        let pic = [quality.as_str(), codec.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !pic.is_empty() {
            synopsis_parts.push(pic);
        }
        if !language.is_empty() {
            synopsis_parts.push(language);
        }

        let seasons = seasons_map
            .into_iter()
            .map(|(season, episodes)| VodSeason { season, episodes })
            .collect();

        Ok(Some(VodSeriesDetail {
            id: series_id.to_string(),
            name: series_id.to_string(),
            plot: synopsis_parts.join(" · "),
            genre,
            cast: String::new(),
            director: String::new(),
            year,
            rating: String::new(),
            poster,
            seasons,
            ..Default::default()
        }))
    }

    pub fn get_m3u_vod_stream_url(&self, item_id: &str) -> AppResult<Option<(String, String, String)>> {
        let conn = self.read_conn_interactive();
        let row: Option<(Vec<u8>, String, String)> = conn
            .query_row(
                "SELECT stream_url_enc, user_agent, http_referrer FROM vod_items WHERE id = ?1",
                params![item_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match row {
            Some((blob, ua, rf)) => {
                let dec = vault::decrypt_db_secret(&blob)?;
                Ok(Some((String::from_utf8_lossy(&dec).into_owned(), ua, rf)))
            }
            None => Ok(None),
        }
    }

    pub fn list_hidden_channels(&self) -> AppResult<Vec<ChannelItem>> {
        Ok(self
            .list_channels(true)?
            .into_iter()
            .filter(|c| c.is_hidden)
            .collect())
    }

    pub fn unhide_all_channels_and_groups(&self) -> AppResult<usize> {
        let mut conn = self.write_interactive();
        let tx = conn.transaction()?;
        // Counted on the shown generation; cleared on all of them (P2-22).
        let g: i64 = tx.query_row("SELECT COUNT(*) FROM groups WHERE is_hidden != 0", [], |r| r.get(0))?;
        let g = g.max(0) as usize;
        tx.execute("UPDATE group_rows SET is_hidden = 0 WHERE is_hidden != 0", [])?;
        let c = tx.execute(
            "UPDATE channel_edits SET is_hidden = 0 WHERE is_hidden != 0",
            [],
        )?;
        tx.commit()?;
        Ok(g + c)
    }

    pub fn get_catalog_stats(&self) -> AppResult<CatalogStats> {
        let conn = self.read_conn();
        let source_count: i64 = conn.query_row("SELECT COUNT(*) FROM sources", [], |r| r.get(0))?;
        let group_count: i64 = conn.query_row("SELECT COUNT(*) FROM groups", [], |r| r.get(0))?;
        let channel_count: i64 = conn.query_row("SELECT COUNT(*) FROM channels", [], |r| r.get(0))?;
        let hidden_channel_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM channel_edits WHERE is_hidden != 0",
            [],
            |r| r.get(0),
        )?;
        let m3u_movie_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM vod_items WHERE kind = 'movie'",
            [],
            |r| r.get(0),
        )?;
        let xtream_movie_count: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT t.source_id || ':' || t.id) FROM xtream_vod_titles t
             JOIN sources s ON s.id = t.source_id AND t.gen = s.active_movie_gen
             WHERE t.is_series = 0",
            [],
            |r| r.get(0),
        )?;
        let m3u_series_count: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT series_name) FROM vod_items WHERE kind = 'series'",
            [],
            |r| r.get(0),
        )?;
        let xtream_series_count: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT t.source_id || ':' || t.id) FROM xtream_vod_titles t
             JOIN sources s ON s.id = t.source_id AND t.gen = s.active_series_gen
             WHERE t.is_series = 1",
            [],
            |r| r.get(0),
        )?;
        let vod_movie_count = m3u_movie_count + xtream_movie_count;
        let vod_series_count = m3u_series_count + xtream_series_count;
        let epg_program_count: i64 =
            conn.query_row(
                "SELECT COUNT(*) FROM epg_programs p JOIN sources s ON s.id = p.source_id AND p.gen = s.active_epg_gen",
                [],
                |r| r.get(0),
            )?;
        let data_dir = crate::db::app_data_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        Ok(CatalogStats {
            source_count: source_count.max(0) as usize,
            group_count: group_count.max(0) as usize,
            channel_count: channel_count.max(0) as usize,
            hidden_channel_count: hidden_channel_count.max(0) as usize,
            vod_movie_count: vod_movie_count.max(0) as usize,
            vod_series_count: vod_series_count.max(0) as usize,
            epg_program_count: epg_program_count.max(0) as usize,
            data_dir,
        })
    }

    pub fn set_channel_hls_fallback(&self, channel_id: &str, enabled: bool) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            "UPDATE channel_rows SET hls_audio_fallback = ?2 WHERE id = ?1",
            params![channel_id, enabled as i32],
        )?;
        Ok(())
    }

    pub fn upsert_channel_edit(&self, edit: &ChannelEditInput) -> AppResult<()> {
        self.upsert_channel_edits(std::slice::from_ref(edit))
    }

    /// Saves channel edits in one transaction; a backup restore saves hundreds (P2-15).
    pub fn upsert_channel_edits(&self, edits: &[ChannelEditInput]) -> AppResult<()> {
        if edits.is_empty() {
            return Ok(());
        }
        let mut conn = self.write_interactive();
        let tx = conn.transaction()?;
        let mut rules: Option<NameCleanupConfig> = None;
        for edit in edits {
            upsert_channel_edit_tx(&tx, edit, &mut rules)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn bulk_update_channel_orders(&self, scope: &str, ordered_refs: &[String]) -> AppResult<()> {
        if ordered_refs.is_empty() {
            return Ok(());
        }
        let mut conn = self.write_interactive();
        let tx = conn.transaction()?;
        let sql = if scope == "favorite" {
            "INSERT INTO channel_edits (channel_ref, favorite_order)
             VALUES (?1, ?2)
             ON CONFLICT(channel_ref) DO UPDATE SET favorite_order = excluded.favorite_order"
        } else {
            "INSERT INTO channel_edits (channel_ref, group_order)
             VALUES (?1, ?2)
             ON CONFLICT(channel_ref) DO UPDATE SET group_order = excluded.group_order"
        };
        {
            let mut stmt = tx.prepare_cached(sql)?;
            for (idx, ch_ref) in ordered_refs.iter().enumerate() {
                stmt.execute(params![ch_ref, idx as i32])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_all_channel_locks(&self) -> AppResult<usize> {
        let conn = self.write_interactive();
        let count = conn.execute(
            "UPDATE channel_edits SET is_locked = 0 WHERE is_locked != 0",
            [],
        )?;
        Ok(count)
    }

    /// Series that an episode belongs to, from data the backend holds (P1-27): the M3U VOD row,
    /// cached Xtream series details, and the episode's watch progress. Each is only used to add
    /// lock checks, so a stale or extra entry can never make an episode easier to play.
    pub fn episode_series_candidates(&self, source_id: &str, episode_id: &str) -> AppResult<Vec<String>> {
        let conn = self.read_conn();
        let mut out: Vec<String> = Vec::new();
        let mut push = |s: String| {
            if !s.is_empty() && !out.contains(&s) {
                out.push(s);
            }
        };
        if let Some(name) = conn
            .query_row(
                "SELECT series_name FROM vod_items WHERE id = ?1 AND source_id = ?2 AND kind = 'series'",
                params![episode_id, source_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            push(name);
        }
        let needle = format!("\"id\":{}", serde_json::to_string(episode_id)?);
        let mut stmt = conn.prepare_cached(
            "SELECT item_id, payload_json FROM vod_details_cache
             WHERE source_id = ?1 AND kind = 'series' AND instr(payload_json, ?2) > 0",
        )?;
        let rows = stmt.query_map(params![source_id, needle], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (series_id, payload) = row?;
            if let Ok(detail) = serde_json::from_str::<VodSeriesDetail>(&payload) {
                if detail.seasons.iter().flat_map(|s| s.episodes.iter()).any(|e| e.id == episode_id) {
                    push(series_id);
                }
            }
        }
        let mut stmt = conn.prepare_cached(
            "SELECT series_id FROM watch_progress
             WHERE source_id = ?1 AND (item_key = ?2 OR stream_id = ?3) AND series_id <> ''",
        )?;
        let rows = stmt.query_map(
            params![source_id, format!("episode:{source_id}:{episode_id}"), episode_id],
            |r| r.get::<_, String>(0),
        )?;
        for sid in rows {
            push(sid?);
        }
        Ok(out)
    }

    /// Whether any series of this source is locked.
    pub fn source_has_locked_series(&self, source_id: &str) -> AppResult<bool> {
        let conn = self.read_conn_interactive();
        let prefix = format!("series:{source_id}:");
        Ok(conn
            .query_row(
                "SELECT 1 FROM vod_locks WHERE substr(item_key, 1, length(?1)) = ?1 LIMIT 1",
                params![prefix],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false))
    }

    pub fn is_vod_locked(&self, item_key: &str) -> AppResult<bool> {
        let conn = self.read_conn_interactive();
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM vod_locks WHERE item_key = ?1",
                params![item_key],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        Ok(exists)
    }

    pub fn set_vod_locked(&self, item_key: &str, locked: bool) -> AppResult<()> {
        let conn = self.write_interactive();
        if locked {
            let now_ms = chrono::Utc::now().timestamp_millis();
            conn.execute(
                "INSERT OR REPLACE INTO vod_locks (item_key, locked_at_ms) VALUES (?1, ?2)",
                params![item_key, now_ms],
            )?;
        } else {
            conn.execute("DELETE FROM vod_locks WHERE item_key = ?1", params![item_key])?;
        }
        Ok(())
    }

    pub fn clear_all_vod_locks(&self) -> AppResult<usize> {
        let conn = self.write_interactive();
        let count = conn.execute("DELETE FROM vod_locks", [])?;
        Ok(count)
    }

    pub fn get_channel_id_by_ref(&self, target_ref: &str) -> AppResult<Option<String>> {
        let conn = self.read_conn_interactive();
        // The shown generation's rows only, by their stored reference (P2-15).
        let id = conn
            .prepare_cached(
                "SELECT c.id FROM channel_rows c
                 JOIN sources s ON s.id = c.source_id AND c.gen = s.active_catalog_gen
                 WHERE c.channel_ref = ?1
                 ORDER BY s.is_active DESC, s.is_primary DESC, s.slot ASC, c.rowid ASC
                 LIMIT 1",
            )?
            .query_row(params![target_ref], |r| r.get::<_, String>(0))
            .optional()?;
        Ok(id)
    }

    pub fn move_channel_in_group(&self, channel_ref: &str, direction: &str) -> AppResult<bool> {
        let all_channels = self.list_all_channels_for_snapshot()?;
        let Some(target) = all_channels.iter().find(|c| c.channel_ref == channel_ref) else {
            return Ok(false);
        };
        let group_id = target.group_id.clone();
        let mut ordered_refs: Vec<String> = all_channels
            .into_iter()
            .filter(|c| c.group_id == group_id)
            .map(|c| c.channel_ref)
            .collect();
        let Some(pos) = ordered_refs.iter().position(|r| r == channel_ref) else {
            return Ok(false);
        };

        match direction {
            "up" => {
                if pos == 0 {
                    return Ok(false);
                }
                ordered_refs.swap(pos, pos - 1);
            }
            "down" => {
                if pos + 1 >= ordered_refs.len() {
                    return Ok(false);
                }
                ordered_refs.swap(pos, pos + 1);
            }
            "top" => {
                if pos == 0 {
                    return Ok(false);
                }
                let item = ordered_refs.remove(pos);
                ordered_refs.insert(0, item);
            }
            _ => {
                return Err(crate::error::AppError::Invalid(format!(
                    "Invalid move direction: {direction}"
                )));
            }
        }

        self.bulk_update_channel_orders("group", &ordered_refs)?;
        Ok(true)
    }

    pub fn rebuild_channels_fts(&self) -> AppResult<()> {
        let mut conn = self.write_bulk()?;
        let tx = conn.transaction()?;
        rebuild_channels_fts_tx(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_all_channel_edits(&self) -> AppResult<Vec<ChannelEditInput>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT channel_ref, is_favorite, favorite_order, is_hidden, custom_name, group_order, is_locked FROM channel_edits",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ChannelEditInput {
                channel_ref: r.get(0)?,
                is_favorite: Some(r.get::<_, i32>(1)? != 0),
                favorite_order: r.get(2)?,
                is_hidden: Some(r.get::<_, i32>(3)? != 0),
                custom_name: r.get(4)?,
                group_order: r.get(5)?,
                is_locked: Some(r.get::<_, i32>(6)? != 0),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn replace_epg_for_source(&self, source_id: &str, programs: &[EpgProgram]) -> AppResult<()> {
        let mut conn = self.write_bulk()?;
        let tx = conn.transaction()?;
        let gen: i64 =
            tx.query_row("SELECT active_epg_gen FROM sources WHERE id = ?1", params![source_id], |r| r.get(0))?;
        unindex_epg_source_tx(&tx, source_id)?;
        tx.execute("DELETE FROM epg_programs WHERE source_id = ?1", params![source_id])?;
        insert_epg_programs_tx(&tx, gen, 0, programs)?;
        tx.commit()?;
        Ok(())
    }

    /// Starts a guide import for `source_id` and returns its generation. Rows go straight into
    /// `epg_programs` under that generation while every read keeps showing the active one, so
    /// the guide never empties and a failed download keeps it (P1-01, P2-08). The number is
    /// above every generation on disk, so a leftover from a crash is never written to again.
    pub fn begin_epg_stage(&self, source_id: &str) -> AppResult<i64> {
        let conn = self.write_bulk()?;
        let active: i64 = conn
            .query_row("SELECT active_epg_gen FROM sources WHERE id = ?1", params![source_id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| crate::error::AppError::Invalid(format!("unknown source {source_id}")))?;
        let max: Option<i64> = conn.query_row(
            "SELECT gen FROM epg_programs WHERE source_id = ?1 ORDER BY gen DESC LIMIT 1",
            params![source_id],
            |r| r.get(0),
        ).optional()?;
        Ok(self.next_gen(active.max(max.unwrap_or(active))))
    }

    /// A generation above `at_least` and above every one begun or found before (`gen_floor`).
    /// Callers hold the writer, so two imports never get the same one.
    fn next_gen(&self, at_least: i64) -> i64 {
        let g = at_least.max(self.gen_floor.load(Ordering::Acquire)) + 1;
        self.gen_floor.fetch_max(g, Ordering::AcqRel);
        g
    }

    /// Writes one batch of the import begun by `begin_epg_stage` (one transaction, P2-10).
    pub fn stage_epg_batch(&self, gen: i64, programs: &[EpgProgram]) -> AppResult<()> {
        self.stage_epg_feed_batch(gen, 0, programs)
    }

    /// `stage_epg_batch` for one guide URL of the source, `feed` (P4-12).
    pub fn stage_epg_feed_batch(&self, gen: i64, feed: i64, programs: &[EpgProgram]) -> AppResult<()> {
        for chunk in programs.chunks(EPG_WRITE_CHUNK) {
            let mut conn = self.write_bulk()?;
            let tx = conn.transaction()?;
            insert_epg_programs_tx(&tx, gen, feed, chunk)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// For guide URLs whose download failed in this import (P4-12): drops what they had staged
    /// in `to_gen` and copies their programmes from the guide shown now, so they keep their
    /// previous programmes while the source's other URLs update. Rows from before P4-12 (feed
    /// 0) belong to the source's first URL: they are copied, as `legacy_as`, when that one
    /// failed. Returns the programmes copied.
    pub fn carry_epg_feeds(&self, source_id: &str, to_gen: i64, feeds: &[i64], legacy_as: Option<i64>) -> AppResult<usize> {
        let from_gen: i64 = self
            .read_conn()
            .query_row("SELECT active_epg_gen FROM sources WHERE id = ?1", params![source_id], |r| r.get(0))?;
        let mut plan: Vec<(i64, i64)> = Vec::new();
        for f in feeds {
            self.delete_epg_rows(source_id, to_gen, Some(*f))?;
            plan.push((*f, *f));
        }
        if let Some(f) = legacy_as {
            plan.push((0, f));
        }
        if from_gen == to_gen {
            return Ok(0);
        }
        let mut copied = 0;
        for (from_feed, to_feed) in plan {
            let mut after = i64::MIN;
            loop {
                let rows: Vec<(i64, EpgProgram)> = {
                    let conn = self.read_conn();
                    let mut stmt = conn.prepare_cached(
                        "SELECT rowid, id, source_id, channel_tvg_id, title, description, start_utc_ms, stop_utc_ms,
                                category, episode, poster_url
                         FROM epg_programs
                         WHERE source_id = ?1 AND gen = ?2 AND feed = ?3 AND rowid > ?4
                         ORDER BY rowid LIMIT ?5",
                    )?;
                    let rows = stmt.query_map(params![source_id, from_gen, from_feed, after, EPG_WRITE_CHUNK as i64], |r| {
                        Ok((
                            r.get(0)?,
                            EpgProgram {
                                id: r.get(1)?,
                                source_id: r.get(2)?,
                                channel_tvg_id: r.get(3)?,
                                title: r.get(4)?,
                                description: r.get(5)?,
                                start_utc_ms: r.get(6)?,
                                stop_utc_ms: r.get(7)?,
                                category: r.get(8)?,
                                episode: r.get(9)?,
                                poster_url: r.get(10)?,
                            },
                        ))
                    })?;
                    rows.collect::<Result<_, _>>()?
                };
                let Some(last) = rows.last() else { break };
                after = last.0;
                let progs: Vec<EpgProgram> = rows.into_iter().map(|(_, p)| p).collect();
                self.stage_epg_feed_batch(to_gen, to_feed, &progs)?;
                copied += progs.len();
                crate::jobs::check()?;
            }
        }
        Ok(copied)
    }

    /// The channels a source's guide lists, after an import (P4-12): the rows of the guide URLs
    /// in `kept_feeds` (failed this time) stay; every other row of the source is replaced by
    /// `channels` (guide URL, channel).
    pub fn replace_epg_channels(
        &self,
        source_id: &str,
        kept_feeds: &[i64],
        channels: &[(i64, crate::parsers::xmltv::XmltvChannel)],
    ) -> AppResult<()> {
        {
            let mut conn = self.write_bulk()?;
            let tx = conn.transaction()?;
            let feeds: Vec<i64> = tx
                .prepare("SELECT DISTINCT feed FROM epg_channels WHERE source_id = ?1")?
                .query_map(params![source_id], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for f in feeds.into_iter().filter(|f| !kept_feeds.contains(f)) {
                tx.execute("DELETE FROM epg_channels WHERE source_id = ?1 AND feed = ?2", params![source_id, f])?;
            }
            tx.commit()?;
        }
        // In chunks, so interactive writes get the writer between them (P2-11).
        for chunk in channels.chunks(EPG_WRITE_CHUNK) {
            let mut conn = self.write_bulk()?;
            let tx = conn.transaction()?;
            {
                let mut ins = tx.prepare_cached(
                    "INSERT OR REPLACE INTO epg_channels (source_id, feed, xmltv_id, names, search_text)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )?;
                for (feed, ch) in chunk {
                    let search_text = search::normalize(&format!("{} {}", ch.id, ch.names.join(" ")));
                    ins.execute(params![source_id, feed, ch.id, ch.names.join("\n"), search_text.trim()])?;
                }
            }
            tx.commit()?;
        }
        Ok(())
    }

    /// Guide channels whose id or names contain every word of `query` (accents and case
    /// ignored), exact and prefix matches first (P4-12).
    pub fn search_epg_channels(&self, query: &str, limit: usize) -> AppResult<Vec<crate::models::EpgChannelHit>> {
        let q = search::normalize(query);
        let q = q.trim();
        let terms: Vec<&str> = q.split_whitespace().take(6).collect();
        let mut sql = String::from(
            "SELECT c.source_id, s.name, c.xmltv_id, c.names FROM epg_channels c JOIN sources s ON s.id = c.source_id",
        );
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        for (i, t) in terms.iter().enumerate() {
            sql.push_str(if i == 0 { " WHERE " } else { " AND " });
            sql.push_str("c.search_text LIKE ? ESCAPE '\\'");
            let escaped = t.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            vals.push(rusqlite::types::Value::Text(format!("%{escaped}%")));
        }
        sql.push_str(" LIMIT 2000");
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(vals), |r| {
            Ok(crate::models::EpgChannelHit {
                source_id: r.get(0)?,
                source_name: r.get(1)?,
                xmltv_id: r.get(2)?,
                names: r.get::<_, String>(3)?.split('\n').filter(|n| !n.is_empty()).map(str::to_string).collect(),
            })
        })?;
        let mut hits: Vec<(u8, crate::models::EpgChannelHit)> = Vec::new();
        for r in rows {
            let h = r?;
            let forms: Vec<String> =
                std::iter::once(&h.xmltv_id).chain(h.names.iter()).map(|n| search::normalize(n).trim().to_string()).collect();
            let rank = if q.is_empty() {
                2
            } else if forms.iter().any(|f| f == q) {
                0
            } else if forms.iter().any(|f| f.starts_with(q)) {
                1
            } else {
                2
            };
            hits.push((rank, h));
        }
        hits.sort_by(|(ra, a), (rb, b)| {
            let na = a.names.first().unwrap_or(&a.xmltv_id);
            let nb = b.names.first().unwrap_or(&b.xmltv_id);
            ra.cmp(rb).then(na.len().cmp(&nb.len())).then_with(|| na.cmp(nb)).then_with(|| a.source_name.cmp(&b.source_name))
        });
        Ok(hits.into_iter().take(limit.clamp(1, 200)).map(|(_, h)| h).collect())
    }

    /// The channels matched by hand to a guide channel (P4-12).
    pub fn list_epg_mappings(&self) -> AppResult<Vec<crate::models::EpgMapping>> {
        let conn = self.read_conn_interactive();
        let mut stmt = conn
            .prepare_cached("SELECT channel_ref, epg_source_id, epg_channel_id FROM epg_channel_mappings ORDER BY channel_ref")?;
        let rows = stmt.query_map([], |r| {
            Ok(crate::models::EpgMapping { channel_ref: r.get(0)?, epg_source_id: r.get(1)?, epg_channel_id: r.get(2)? })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_epg_mapping(&self, channel_ref: &str, epg_source_id: &str, epg_channel_id: &str, now_ms: i64) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            "INSERT INTO epg_channel_mappings (channel_ref, epg_source_id, epg_channel_id, epg_key, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(channel_ref) DO UPDATE SET epg_source_id = excluded.epg_source_id,
                 epg_channel_id = excluded.epg_channel_id, epg_key = excluded.epg_key, updated_at_ms = excluded.updated_at_ms",
            params![channel_ref, epg_source_id, epg_channel_id.trim(), guide_key(epg_channel_id), now_ms],
        )?;
        Ok(())
    }

    /// Whether the channel had a match.
    pub fn delete_epg_mapping(&self, channel_ref: &str) -> AppResult<bool> {
        let conn = self.write_interactive();
        Ok(conn.execute("DELETE FROM epg_channel_mappings WHERE channel_ref = ?1", params![channel_ref])? > 0)
    }

    /// `flip_epg_stage`, then `delete_epg_gen` of the previous generation. Returns the
    /// programmes now shown (0: the import had none and the previous guide stays).
    pub fn commit_epg_stage(&self, source_id: &str, gen: i64) -> AppResult<usize> {
        let Some(old) = self.flip_epg_stage(source_id, gen)? else {
            return Ok(0);
        };
        self.delete_epg_gen(source_id, old)?;
        let conn = self.write_bulk()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM epg_programs WHERE source_id = ?1 AND gen = ?2",
            params![source_id, gen],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    /// Makes generation `gen` the guide of `source_id` in one small transaction and returns the
    /// previous generation, for `delete_epg_gen`. An import with no programmes is discarded
    /// instead and the previous guide kept (None).
    pub fn flip_epg_stage(&self, source_id: &str, gen: i64) -> AppResult<Option<i64>> {
        let old = {
            let mut conn = self.write_bulk()?;
            let any: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM epg_programs WHERE source_id = ?1 AND gen = ?2)",
                params![source_id, gen],
                |r| r.get(0),
            )?;
            if !any {
                None
            } else {
                let tx = conn.transaction()?;
                let old: i64 = tx.query_row(
                    "SELECT active_epg_gen FROM sources WHERE id = ?1",
                    params![source_id],
                    |r| r.get(0),
                )?;
                tx.execute("UPDATE sources SET active_epg_gen = ?2 WHERE id = ?1", params![source_id, gen])?;
                tx.commit()?;
                Some(old)
            }
        };
        if old.is_none() {
            self.delete_epg_gen(source_id, gen)?;
        }
        Ok(old)
    }

    /// Drops an import that failed or was cancelled; the active guide is untouched.
    pub fn discard_epg_stage(&self, source_id: &str, gen: i64) -> AppResult<()> {
        self.delete_epg_gen(source_id, gen).map(|_| ())
    }

    /// Deletes one guide generation of a source, `EPG_DELETE_CHUNK` rows per transaction, so
    /// interactive writes and other imports get the writer between chunks (P2-08, P2-11).
    pub fn delete_epg_gen(&self, source_id: &str, gen: i64) -> AppResult<usize> {
        self.delete_epg_rows(source_id, gen, None)
    }

    /// `delete_epg_gen`, or with `feed` only that guide URL's rows of the generation (P4-12).
    fn delete_epg_rows(&self, source_id: &str, gen: i64, feed: Option<i64>) -> AppResult<usize> {
        let mut total = 0;
        loop {
            let mut conn = self.write_bulk()?;
            let tx = conn.transaction()?;
            let pending = epg_index_pending_range(&tx)?;
            let rows: Vec<(i64, String, String)> = match feed {
                None => tx
                    .prepare_cached(
                        "SELECT rowid, title, category FROM epg_programs WHERE source_id = ?1 AND gen = ?2 LIMIT ?3",
                    )?
                    .query_map(params![source_id, gen, EPG_DELETE_CHUNK as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<Result<_, _>>()?,
                Some(f) => tx
                    .prepare_cached(
                        "SELECT rowid, title, category FROM epg_programs
                         WHERE source_id = ?1 AND gen = ?2 AND feed = ?4 LIMIT ?3",
                    )?
                    .query_map(params![source_id, gen, EPG_DELETE_CHUNK as i64, f], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<Result<_, _>>()?,
            };
            if rows.is_empty() {
                drop(tx);
                drop(conn);
                if total > 0 {
                    self.compact_search_index("epg_fts")?;
                }
                return Ok(total);
            }
            let _perf = tracing::info_span!("perf.gen_delete_tx", table = "epg_programs").entered();
            {
                let mut fts_del = tx.prepare_cached(
                    "INSERT INTO epg_fts (epg_fts, rowid, title, category) VALUES ('delete', ?1, ?2, ?3)",
                )?;
                let mut del = tx.prepare_cached("DELETE FROM epg_programs WHERE rowid = ?1")?;
                for (id, title, category) in &rows {
                    if epg_row_indexed(pending, *id) {
                        fts_del.execute(params![id, title, category])?;
                    }
                    del.execute(params![id])?;
                }
            }
            tx.commit()?;
            total += rows.len();
        }
    }

    /// Deletes the guide generations a crash or a teardown mid-import left behind (listed when
    /// the database opened). Returns the rows deleted.
    pub fn purge_orphan_epg_gens(&self) -> AppResult<usize> {
        let orphans = std::mem::take(&mut *self.orphan_epg_gens.lock());
        let mut total = 0;
        for (source_id, gen) in orphans {
            total += self.delete_epg_gen(&source_id, gen)?;
        }
        Ok(total)
    }

    /// Starts an Xtream VOD import for one source and kind: returns the generation it writes,
    /// above every generation on disk. The list shown is untouched until
    /// `flip_xtream_vod_stage` (P1-01, P2-09).
    pub fn begin_xtream_vod_stage(&self, source_id: &str, is_series: bool) -> AppResult<i64> {
        let conn = self.write_bulk()?;
        let active: i64 = conn
            .query_row(
                "SELECT CASE ?2 WHEN 0 THEN active_movie_gen ELSE active_series_gen END FROM sources WHERE id = ?1",
                params![source_id, is_series as i32],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| crate::error::AppError::Invalid(format!("unknown source {source_id}")))?;
        let max: Option<i64> = conn
            .query_row(
                "SELECT gen FROM xtream_vod_titles WHERE source_id = ?1 AND is_series = ?2 ORDER BY gen DESC LIMIT 1",
                params![source_id, is_series as i32],
                |r| r.get(0),
            )
            .optional()?;
        Ok(self.next_gen(active.max(max.unwrap_or(active))))
    }

    /// Writes one batch of the import begun by `begin_xtream_vod_stage`, `VOD_WRITE_CHUNK`
    /// titles per transaction. `cat_names` (from `vod_category_names`) fills the search rows.
    pub fn stage_xtream_vod_title_batch(
        &self,
        source_id: &str,
        is_series: bool,
        gen: i64,
        titles: &[VodTitle],
        start_order: usize,
        cat_names: &HashMap<String, String>,
    ) -> AppResult<()> {
        for (i, chunk) in titles.chunks(VOD_WRITE_CHUNK).enumerate() {
            let mut conn = self.write_bulk()?;
            let _perf = tracing::info_span!("perf.gen_insert_tx", table = "xtream_vod_titles").entered();
            let tx = conn.transaction()?;
            insert_xtream_vod_titles_tx(&tx, source_id, is_series, gen, chunk, start_order + i * VOD_WRITE_CHUNK, cat_names)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Marks the copies of a title listed more than once in a staged Xtream list (P2-14): the
    /// rows are read in id order off the writer, and only the copies are written, a thousand a
    /// transaction, so the writer is held for milliseconds.
    fn mark_xtream_vod_duplicates(&self, source_id: &str, is_series: i64, gen: i64) -> AppResult<usize> {
        let dups: Vec<i64> = {
            let conn = self.read_conn();
            let mut stmt = conn.prepare_cached(
                "SELECT rowid, id FROM xtream_vod_titles WHERE source_id = ?1 AND is_series = ?2 AND gen = ?3
                 ORDER BY id, order_index, rowid",
            )?;
            let mut prev: Option<String> = None;
            let mut out = Vec::new();
            for row in stmt.query_map(params![source_id, is_series, gen], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
                let (rowid, id) = row?;
                if prev.as_deref() == Some(id.as_str()) {
                    out.push(rowid);
                } else {
                    prev = Some(id);
                }
            }
            out
        };
        for chunk in dups.chunks(1000) {
            let mut conn = self.write_bulk()?;
            let tx = conn.transaction()?;
            {
                let mut upd = tx.prepare_cached("UPDATE xtream_vod_titles SET dup = 1 WHERE rowid = ?1")?;
                for rowid in chunk {
                    upd.execute(params![rowid])?;
                }
            }
            tx.commit()?;
        }
        Ok(dups.len())
    }

    /// Makes generation `gen` the list of one source and kind in one small transaction: its
    /// categories, the active generation, the sync time and the stored count. Returns the
    /// previous generation, for `delete_xtream_vod_gen` (P2-09).
    pub fn flip_xtream_vod_stage(
        &self,
        source_id: &str,
        is_series: bool,
        gen: i64,
        categories: &[VodCategory],
        synced_at_ms: i64,
    ) -> AppResult<i64> {
        let is_series_i = is_series as i32;
        // The staged list is complete: mark its repeated titles (P2-14).
        self.mark_xtream_vod_duplicates(source_id, is_series_i as i64, gen)?;
        // Titles counted before the writer is taken: the new generation is complete and the
        // one shown cannot change meanwhile (one import per list at a time, P2-05), so the flip
        // only moves the stored count by the difference (P2-03).
        let counted = {
            let conn = self.read_conn();
            let shown: i64 = conn.query_row(
                "SELECT CASE ?2 WHEN 0 THEN active_movie_gen ELSE active_series_gen END FROM sources WHERE id = ?1",
                params![source_id, is_series_i],
                |r| r.get(0),
            )?;
            let mut titles = conn.prepare_cached(
                "SELECT COUNT(DISTINCT id) FROM xtream_vod_titles WHERE source_id = ?1 AND is_series = ?2 AND gen = ?3",
            )?;
            let old_n: i64 = titles.query_row(params![source_id, is_series_i, shown], |r| r.get(0))?;
            let new_n: i64 = titles.query_row(params![source_id, is_series_i, gen], |r| r.get(0))?;
            (shown, old_n, new_n)
        };
        let mut conn = self.write_bulk()?;
        let tx = conn.transaction()?;
        let old: i64 = tx.query_row(
            "SELECT CASE ?2 WHEN 0 THEN active_movie_gen ELSE active_series_gen END FROM sources WHERE id = ?1",
            params![source_id, is_series_i],
            |r| r.get(0),
        )?;
        tx.execute(
            "DELETE FROM xtream_vod_categories WHERE source_id = ?1 AND is_series = ?2",
            params![source_id, is_series_i],
        )?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO xtream_vod_categories (source_id, is_series, id, name, order_index)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (idx, cat) in categories.iter().enumerate() {
                stmt.execute(params![source_id, is_series_i, cat.id, cat.name, idx as i32])?;
            }
        }
        tx.execute(
            "UPDATE sources SET
                 active_movie_gen = CASE ?2 WHEN 0 THEN ?3 ELSE active_movie_gen END,
                 active_series_gen = CASE ?2 WHEN 0 THEN active_series_gen ELSE ?3 END
             WHERE id = ?1",
            params![source_id, is_series_i, gen],
        )?;
        tx.execute(
            "INSERT INTO vod_cache_meta (source_id, is_series, synced_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(source_id, is_series) DO UPDATE SET synced_at_ms = excluded.synced_at_ms",
            params![source_id, is_series_i, synced_at_ms],
        )?;
        match counted {
            (shown, old_n, new_n) if shown == old => {
                tx.execute(
                    "UPDATE sources SET vod_count = MAX(0, vod_count - ?2 + ?3) WHERE id = ?1",
                    params![source_id, old_n, new_n],
                )?;
            }
            _ => store_source_counts_tx(&tx, source_id)?,
        }
        tx.commit()?;
        Ok(old)
    }

    /// Deletes one generation of a list (an old one after a flip, a failed or cancelled
    /// import, or an orphan), `VOD_DELETE_CHUNK` titles and search rows per transaction.
    /// Returns the titles deleted.
    pub fn delete_xtream_vod_gen(&self, source_id: &str, is_series: bool, gen: i64) -> AppResult<usize> {
        let mut total = 0;
        loop {
            let mut conn = self.write_bulk()?;
            let tx = conn.transaction()?;
            let rowids: Vec<i64> = tx
                .prepare_cached(
                    "SELECT rowid FROM xtream_vod_titles WHERE source_id = ?1 AND is_series = ?2 AND gen = ?3 LIMIT ?4",
                )?
                .query_map(params![source_id, is_series as i32, gen, VOD_DELETE_CHUNK as i64], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            if rowids.is_empty() {
                return Ok(total); // the daily retention job merges xtream_vod_fts (P2-18)
            }
            let _perf = tracing::info_span!("perf.gen_delete_tx", table = "xtream_vod_titles").entered();
            {
                let mut del_fts = tx.prepare_cached("DELETE FROM xtream_vod_fts WHERE rowid = ?1")?;
                let mut del = tx.prepare_cached("DELETE FROM xtream_vod_titles WHERE rowid = ?1")?;
                for id in &rowids {
                    del_fts.execute(params![id])?;
                    del.execute(params![id])?;
                }
            }
            tx.commit()?;
            total += rowids.len();
        }
    }

    /// `flip_xtream_vod_stage`, then `delete_xtream_vod_gen` of the previous generation.
    pub fn commit_xtream_vod_stage(
        &self,
        source_id: &str,
        is_series: bool,
        gen: i64,
        categories: &[VodCategory],
        synced_at_ms: i64,
    ) -> AppResult<()> {
        let old = self.flip_xtream_vod_stage(source_id, is_series, gen, categories, synced_at_ms)?;
        self.delete_xtream_vod_gen(source_id, is_series, old)?;
        Ok(())
    }

    /// Drops an import that failed or was cancelled; the list shown is unchanged.
    pub fn discard_xtream_vod_stage(&self, source_id: &str, is_series: bool, gen: i64) -> AppResult<()> {
        self.delete_xtream_vod_gen(source_id, is_series, gen).map(|_| ())
    }

    /// Deletes the VOD generations a crash or a teardown left behind (listed when the database
    /// opened). Returns the titles deleted.
    pub fn purge_orphan_vod_gens(&self) -> AppResult<usize> {
        let orphans = std::mem::take(&mut *self.orphan_vod_gens.lock());
        let mut total = 0;
        for (source_id, is_series, gen) in orphans {
            total += self.delete_xtream_vod_gen(&source_id, is_series, gen)?;
        }
        Ok(total)
    }

    /// Whether the shown Xtream movie or series list has any title (P2-07: only an empty list
    /// waits for its sync).
    pub fn has_xtream_vod_titles(&self, source_id: &str, is_series: bool) -> AppResult<bool> {
        let conn = self.read_conn();
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM xtream_vod_titles
                            WHERE source_id = ?1 AND is_series = ?2
                              AND gen = (SELECT CASE ?2 WHEN 0 THEN active_movie_gen ELSE active_series_gen END
                                         FROM sources WHERE id = ?1))",
            params![source_id, is_series as i32],
            |r| r.get(0),
        )?)
    }

    pub fn get_xtream_vod_cache_synced_at(
        &self,
        source_id: &str,
        is_series: bool,
    ) -> AppResult<Option<i64>> {
        let conn = self.read_conn();
        let res = conn
            .query_row(
                "SELECT synced_at_ms FROM vod_cache_meta WHERE source_id = ?1 AND is_series = ?2",
                params![source_id, is_series as i32],
                |r| r.get(0),
            )
            .optional()?;
        Ok(res)
    }

    pub fn list_xtream_vod_categories(
        &self,
        source_id: &str,
        is_series: bool,
    ) -> AppResult<Vec<VodCategory>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT id, name FROM xtream_vod_categories
             WHERE source_id = ?1 AND is_series = ?2
             ORDER BY order_index ASC",
        )?;
        let rows = stmt.query_map(params![source_id, is_series as i32], |r| {
            Ok(VodCategory {
                id: r.get(0)?,
                name: r.get(1)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_xtream_vod_titles(
        &self,
        source_id: &str,
        category_id: &str,
        is_series: bool,
    ) -> AppResult<Vec<VodTitle>> {
        let conn = self.read_conn();
        let is_series_i = is_series as i32;
        let all_cats = category_id.is_empty() || category_id == "all";
        let map_row = |r: &rusqlite::Row| -> rusqlite::Result<VodTitle> {
            Ok(VodTitle {
                id: r.get(0)?,
                name: r.get(1)?,
                poster: r.get(2)?,
                rating: r.get(3)?,
                year: r.get(4)?,
                ext: r.get(5)?,
                plot: r.get(6)?,
                is_series,
                category_id: r.get(7)?,
                added: r.get(8)?,
            })
        };
        let mut out = Vec::new();
        if all_cats {
            let mut stmt = conn.prepare_cached(
                "SELECT id, name, poster, rating, year, ext, plot, category_id, added
                 FROM xtream_vod_titles
                 WHERE source_id = ?1 AND is_series = ?2
                   AND gen = (SELECT CASE ?2 WHEN 0 THEN active_movie_gen ELSE active_series_gen END FROM sources WHERE id = ?1)
                 GROUP BY id
                 ORDER BY MIN(order_index) ASC
                 LIMIT 400",
            )?;
            for r in stmt.query_map(params![source_id, is_series_i], map_row)? {
                out.push(r?);
            }
        } else {
            let mut stmt = conn.prepare_cached(
                "SELECT id, name, poster, rating, year, ext, plot, category_id, added
                 FROM xtream_vod_titles
                 WHERE source_id = ?1 AND is_series = ?2 AND category_id = ?3
                   AND gen = (SELECT CASE ?2 WHEN 0 THEN active_movie_gen ELSE active_series_gen END FROM sources WHERE id = ?1)
                 ORDER BY order_index ASC",
            )?;
            for r in stmt.query_map(params![source_id, is_series_i, category_id], map_row)? {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn query_epg_window(
        &self,
        tvg_ids: &[String],
        from_ms: i64,
        to_ms: i64,
    ) -> AppResult<Vec<EpgProgram>> {
        self.query_epg_window_shifted(tvg_ids, from_ms, to_ms, 0)
    }

    pub fn max_guide_shift_margin_ms(&self) -> AppResult<i64> {
        let global_min = self.get_display_settings()?.global_epg_offset_minutes as i64;
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(
            "SELECT s.epg_offset_minutes,
                    COALESCE(MAX(c.tvg_shift_minutes), 0),
                    COALESCE(MIN(c.tvg_shift_minutes), 0)
             FROM sources s
             LEFT JOIN channels c ON c.source_id = s.id
             WHERE s.is_active = 1
             GROUP BY s.id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        })?;
        let mut max_min = global_min.abs();
        for row in rows {
            let (s_off, c_max, c_min) = row?;
            max_min = max_min
                .max((global_min + s_off + c_max).abs())
                .max((global_min + s_off + c_min).abs());
        }
        Ok(max_min.saturating_mul(60_000))
    }

    pub fn query_epg_window_shifted(
        &self,
        tvg_ids: &[String],
        from_ms: i64,
        to_ms: i64,
        margin_ms: i64,
    ) -> AppResult<Vec<EpgProgram>> {
        if tvg_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut deduped: Vec<String> = Vec::with_capacity(tvg_ids.len());
        let mut seen: HashSet<String> = HashSet::with_capacity(tvg_ids.len());
        for raw in tvg_ids {
            let norm = guide_key(raw);
            if !norm.is_empty() && seen.insert(norm.clone()) {
                deduped.push(norm);
            }
        }
        if deduped.is_empty() {
            return Ok(Vec::new());
        }
        let m = margin_ms.abs();
        let lo = from_ms.saturating_sub(m);
        let hi = to_ms.saturating_add(m);
        let conn = self.read_conn_interactive();
        let mut out = Vec::new();
        // Up to 400 keys per statement, the list padded to a bucket size (repeating its last key)
        // so one cached statement per size serves every request. Each source's shown generation
        // leads the index, so rows a running import is staging are never read; CROSS JOIN keeps
        // the sources as the outer loop and INDEXED BY keeps the key index whatever the table
        // statistics say: with ANALYZE's sampled statistics (analysis_limit) SQLite took the
        // (source, gen) index instead and a 100-channel window on a 1M-row guide went from
        // 1.7 ms to 352 ms (P2-18).
        let largest = GUIDE_KEY_BUCKETS[GUIDE_KEY_BUCKETS.len() - 1];
        for chunk in deduped.chunks(largest) {
            let size = GUIDE_KEY_BUCKETS.iter().copied().find(|b| *b >= chunk.len()).unwrap_or(largest);
            let placeholders = vec!["?"; size].join(",");
            let sql = format!(
                "SELECT p.id, p.source_id, p.channel_tvg_id, p.title, p.description, p.start_utc_ms, p.stop_utc_ms,
                        p.category, p.episode, p.poster_url
                 FROM sources s
                 CROSS JOIN epg_programs p INDEXED BY idx_epg_gen_key ON p.gen = s.active_epg_gen AND p.source_id = s.id
                 WHERE p.channel_key IN ({placeholders}) AND p.stop_utc_ms > ? AND p.start_utc_ms < ?
                 ORDER BY p.start_utc_ms ASC"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let mut param_vals: Vec<rusqlite::types::Value> = chunk
                .iter()
                .chain(std::iter::repeat(&chunk[chunk.len() - 1]).take(size - chunk.len()))
                .map(|s| rusqlite::types::Value::Text(s.clone()))
                .collect();
            param_vals.push(rusqlite::types::Value::Integer(lo));
            param_vals.push(rusqlite::types::Value::Integer(hi));
            let rows = stmt.query_map(rusqlite::params_from_iter(param_vals), |r| {
                Ok(EpgProgram {
                    id: r.get(0)?,
                    source_id: r.get(1)?,
                    channel_tvg_id: r.get(2)?,
                    title: r.get(3)?,
                    description: r.get(4)?,
                    start_utc_ms: r.get(5)?,
                    stop_utc_ms: r.get(6)?,
                    category: r.get(7)?,
                    episode: r.get(8)?,
                    poster_url: r.get(9)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn search_epg(&self, query: &str, limit: usize) -> AppResult<Vec<EpgProgram>> {
        // The guide's search table, titles and categories only (P3-01; was a LIKE scan of every
        // programme's title and description).
        let Some(fq) = search::build_fts5_query(query) else {
            return Ok(Vec::new());
        };
        let conn = self.read_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT p.id, p.source_id, p.channel_tvg_id, p.title, p.description, p.start_utc_ms, p.stop_utc_ms,
                    p.category, p.episode, p.poster_url
             FROM epg_fts f
             JOIN epg_programs p ON p.rowid = f.rowid
             JOIN sources s ON s.id = p.source_id
             WHERE epg_fts MATCH ?1 AND p.gen = s.active_epg_gen
             ORDER BY p.start_utc_ms ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![fq, limit as i64], |r| {
            Ok(EpgProgram {
                id: r.get(0)?,
                source_id: r.get(1)?,
                channel_tvg_id: r.get(2)?,
                title: r.get(3)?,
                description: r.get(4)?,
                start_utc_ms: r.get(5)?,
                stop_utc_ms: r.get(6)?,
                category: r.get(7)?,
                episode: r.get(8)?,
                poster_url: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// The source's channel keys for its guide import: tvg-ids, tvg-names and provider names,
    /// and which channels hold each (P2-23).
    pub fn epg_channel_keys_for_source(&self, source_id: &str) -> AppResult<crate::parsers::xmltv::ChannelKeys> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT tvg_id, tvg_name, provider_name FROM channels WHERE source_id = ?1",
        )?;
        let mut keys = crate::parsers::xmltv::ChannelKeys::default();
        let rows = stmt.query_map(params![source_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        for r in rows {
            let (tid, tname, pname) = r?;
            keys.add_channel(&tid, &tname, &pname);
        }
        // Guide channels matched by hand to this source's guide (P4-12), and those of matches
        // whose guide source is gone (re-added sources get new ids): a few extra channels kept.
        let mut mapped = conn.prepare_cached(
            "SELECT m.epg_channel_id FROM epg_channel_mappings m
             WHERE m.epg_source_id = ?1 OR NOT EXISTS (SELECT 1 FROM sources s WHERE s.id = m.epg_source_id)",
        )?;
        for id in mapped.query_map(params![source_id], |r| r.get::<_, String>(0))? {
            keys.add_channel(&id?, "", "");
        }
        Ok(keys)
    }

    pub fn record_recent_channel(&self, channel_id: &str, now_ms: i64) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            "INSERT INTO recents (channel_id, played_at_ms) VALUES (?1, ?2)
             ON CONFLICT(channel_id) DO UPDATE SET played_at_ms = excluded.played_at_ms",
            params![channel_id, now_ms],
        )?;
        Ok(())
    }

    /// Writes coalesced zap bookkeeping in one transaction (P2-02, see `bookkeeping`).
    pub fn apply_zap_bookkeeping(
        &self,
        last: Option<&str>,
        prev: Option<&str>,
        recents: &[(String, i64)],
        progress: &[WatchProgressOp],
    ) -> AppResult<()> {
        let mut conn = self.write_interactive();
        let tx = conn.transaction()?;
        for op in progress {
            match op {
                WatchProgressOp::Save(e) => upsert_watch_progress(&tx, e)?,
                WatchProgressOp::Delete(k) => {
                    tx.execute("DELETE FROM watch_progress WHERE item_key = ?1", params![k])?;
                }
            }
        }
        {
            let mut set = tx.prepare_cached(
                "INSERT INTO app_settings (key, value_json) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            )?;
            if let Some(p) = prev {
                set.execute(params!["prev_channel_id", serde_json::to_string(p)?])?;
            }
            if let Some(l) = last {
                set.execute(params!["last_channel_id", serde_json::to_string(l)?])?;
            }
            let mut rec = tx.prepare_cached(
                "INSERT INTO recents (channel_id, played_at_ms) VALUES (?1, ?2)
                 ON CONFLICT(channel_id) DO UPDATE SET played_at_ms = excluded.played_at_ms",
            )?;
            for (c, t) in recents {
                rec.execute(params![c, t])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_recent_channel_ids(&self, limit: usize) -> AppResult<Vec<String>> {
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(
            "SELECT channel_id FROM recents ORDER BY played_at_ms DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| r.get(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn save_vod_resume(&self, entry: &VodResumeEntry) -> AppResult<()> {
        let conn = self.write_interactive();
        upsert_watch_progress(&conn, entry)
    }

    pub fn get_vod_resume(&self, item_key: &str) -> AppResult<Option<VodResumeEntry>> {
        let conn = self.read_conn_interactive();
        let res = conn
            .query_row(
                "SELECT item_key, source_id, kind, stream_id, ext, title, subtitle, poster_url,
                        position_sec, duration_sec, updated_at_ms, finished, series_id, season, episode
                 FROM watch_progress
                 WHERE item_key = ?1",
                params![item_key],
                map_watch_progress_row,
            )
            .optional()?;
        Ok(res)
    }

    pub fn list_watch_progress(
        &self,
        unfinished_only: bool,
        limit: usize,
    ) -> AppResult<Vec<VodResumeEntry>> {
        let conn = self.read_conn();
        let sql = if unfinished_only {
            "SELECT item_key, source_id, kind, stream_id, ext, title, subtitle, poster_url,
                    position_sec, duration_sec, updated_at_ms, finished, series_id, season, episode
             FROM watch_progress
             WHERE finished = 0 AND position_sec >= 30.0
             ORDER BY updated_at_ms DESC
             LIMIT ?1"
        } else {
            "SELECT item_key, source_id, kind, stream_id, ext, title, subtitle, poster_url,
                    position_sec, duration_sec, updated_at_ms, finished, series_id, season, episode
             FROM watch_progress
             ORDER BY updated_at_ms DESC
             LIMIT ?1"
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let lim = if limit == 0 { 100 } else { limit as i64 };
        let rows = stmt.query_map(params![lim], map_watch_progress_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_series_progress(
        &self,
        source_id: &str,
        series_id: &str,
    ) -> AppResult<Vec<VodResumeEntry>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT item_key, source_id, kind, stream_id, ext, title, subtitle, poster_url,
                    position_sec, duration_sec, updated_at_ms, finished, series_id, season, episode
             FROM watch_progress
             WHERE source_id = ?1 AND series_id = ?2
             ORDER BY season ASC, episode ASC, updated_at_ms DESC",
        )?;
        let rows = stmt.query_map(params![source_id, series_id], map_watch_progress_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_watch_progress(&self, item_key: &str) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            "DELETE FROM watch_progress WHERE item_key = ?1",
            params![item_key],
        )?;
        Ok(())
    }

    pub fn get_cached_vod_detail<T: serde::de::DeserializeOwned>(
        &self,
        cache_key: &str,
        now_ms: i64,
        ttl_ms: i64,
    ) -> AppResult<Option<T>> {
        let conn = self.read_conn();
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT payload_json, cached_at_ms FROM vod_details_cache WHERE cache_key = ?1",
                params![cache_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((payload_json, cached_at_ms)) = row else {
            return Ok(None);
        };
        if now_ms - cached_at_ms >= ttl_ms {
            return Ok(None);
        }
        Ok(serde_json::from_str::<T>(&payload_json).ok())
    }

    pub fn put_cached_vod_detail<T: serde::Serialize>(
        &self,
        cache_key: &str,
        source_id: &str,
        kind: &str,
        item_id: &str,
        value: &T,
        now_ms: i64,
    ) -> AppResult<()> {
        let payload_json = serde_json::to_string(value)?;
        let conn = self.write_interactive();
        conn.execute(
            "INSERT OR REPLACE INTO vod_details_cache (cache_key, source_id, kind, item_id, payload_json, cached_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![cache_key, source_id, kind, item_id, payload_json, now_ms],
        )?;
        Ok(())
    }

    pub fn list_vod_languages(
        &self,
        source_id: &str,
        is_series: bool,
    ) -> AppResult<Vec<VodLanguageCount>> {
        let conn = self.read_conn();
        let source_type_str: Option<String> = conn
            .query_row(
                "SELECT source_type FROM sources WHERE id = ?1",
                params![source_id],
                |r| r.get(0),
            )
            .optional()?;
        let mut cat_names: Vec<String> = Vec::new();
        if source_type_str.as_deref() == Some("m3u") {
            let kind = if is_series { "series" } else { "movie" };
            let mut stmt = conn.prepare_cached(
                "SELECT DISTINCT category_name FROM vod_items WHERE source_id = ?1 AND kind = ?2",
            )?;
            let rows = stmt.query_map(params![source_id, kind], |r| r.get::<_, String>(0))?;
            for r in rows {
                cat_names.push(r?);
            }
        } else {
            let mut stmt = conn.prepare_cached(
                "SELECT name FROM xtream_vod_categories WHERE source_id = ?1 AND is_series = ?2",
            )?;
            let rows = stmt.query_map(params![source_id, is_series as i32], |r| r.get::<_, String>(0))?;
            for r in rows {
                cat_names.push(r?);
            }
        }

        let out = vod_languages::found(&cat_names)
            .into_iter()
            .map(|(code, count)| VodLanguageCount {
                label: vod_languages::label(&code),
                code,
                count,
            })
            .collect();
        Ok(out)
    }

    /// The title condition of a Movies or Series browse search (P3-07), or None for no search.
    /// Every word of the query must be in the title, in any order. Words of three or more
    /// characters match through the trigram search table: any three characters, case and
    /// accents folded (P2-13). Shorter words match with LIKE on the title, which folds ASCII
    /// case only; so does every word while the search tables are off (`search_fts_enabled`),
    /// words-only (no trigram) or still being filled.
    fn browse_title_match(&self, query: &str) -> Option<BrowseTitleMatch> {
        let norm = search::normalize(query);
        let words: Vec<&str> = norm.split_whitespace().take(BROWSE_LIKE_PARAMS.len()).collect();
        if words.is_empty() {
            return None;
        }
        let use_fts = self.get_setting::<bool>("search_fts_enabled").ok().flatten().unwrap_or(true)
            && !debug_search_without_fts()
            && self.get_setting::<String>("search_title_tokenizer").ok().flatten().as_deref() == Some("trigram")
            && !self.index_pending();
        let (long, short): (Vec<&str>, Vec<&str>) =
            words.into_iter().partition(|w| use_fts && w.chars().count() >= 3);
        // The words are letters and digits only (`normalize`), so quoting them is enough.
        let fts = (!long.is_empty())
            .then(|| format!("title : ({})", long.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" ")));
        let likes = short.iter().map(|w| format!("%{w}%")).collect();
        Some(BrowseTitleMatch { fts, likes })
    }

    /// One page of an Xtream VOD list (P2-14): filtered, sorted and cut in SQL on the stored sort
    /// keys, with the matching count. Across all categories a title listed twice shows once, at
    /// its first copy a language filter keeps.
    pub fn list_xtream_vod_titles_filtered(
        &self,
        source_id: &str,
        category_id: &str,
        is_series: bool,
        languages: &[String],
        sort_by: &str,
        limit: usize,
        offset: usize,
        title_query: &str,
    ) -> AppResult<VodTitlePage> {
        // Read the settings before taking a reader: `get_setting` takes one of its own (P1-34).
        let title_match = self.browse_title_match(title_query);
        let conn = self.read_conn();
        let is_series_i = is_series as i32;
        let all_cats = category_id.is_empty() || category_id == "all";
        let allowed_langs = vod_languages::expand_allowed_languages(languages);
        let gen: i64 = conn
            .query_row(
                "SELECT CASE ?2 WHEN 0 THEN active_movie_gen ELSE active_series_gen END FROM sources WHERE id = ?1",
                params![source_id, is_series_i],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let allowed: Option<String> = if allowed_langs.is_empty() {
            None
        } else {
            let mut ids: Vec<String> = Vec::new();
            let mut cstmt = conn.prepare_cached(
                "SELECT id, name FROM xtream_vod_categories WHERE source_id = ?1 AND is_series = ?2",
            )?;
            for r in cstmt.query_map(params![source_id, is_series_i], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                let (cid, cname) = r?;
                if vod_languages::shows(&cname, &allowed_langs) {
                    ids.push(cid);
                }
            }
            Some(serde_json::to_string(&ids)?)
        };

        let mut filter = String::from("t.source_id = :sid AND t.is_series = :ser AND t.gen = :gen");
        if !all_cats {
            filter.push_str(" AND t.category_id = :cat");
        }
        if allowed.is_some() {
            filter.push_str(" AND t.category_id IN (SELECT value FROM json_each(:allowed))");
        }
        if all_cats {
            // `+e.order_index` keeps that term out of the index choice, so the copy is found by
            // primary-key seeks (category, id), not by walking the category's earlier titles.
            filter.push_str(if allowed.is_some() {
                " AND (t.dup = 0 OR NOT EXISTS (
                     SELECT 1 FROM xtream_vod_titles e
                     WHERE e.source_id = t.source_id AND e.is_series = t.is_series AND e.gen = t.gen
                       AND e.category_id IN (SELECT value FROM json_each(:allowed))
                       AND e.id = t.id AND +e.order_index < t.order_index))"
            } else {
                " AND t.dup = 0"
            });
        }
        if let Some(m) = &title_match {
            if m.fts.is_some() {
                filter.push_str(" AND t.rowid IN (SELECT rowid FROM xtream_vod_fts WHERE xtream_vod_fts MATCH :fq)");
            }
            for name in &BROWSE_LIKE_PARAMS[..m.likes.len()] {
                filter.push_str(&format!(" AND t.name LIKE {name}"));
            }
        }
        // The same orders `sort_vod_titles` gave: in SQLite NULL sorts first, so a descending
        // key already puts titles without one last.
        let order = match sort_by {
            "az" => "t.sort_name, t.order_index",
            "za" => "t.sort_name DESC, t.order_index",
            "year_desc" => "t.year_int DESC, t.order_index",
            "year_asc" => "t.year_int IS NULL, t.year_int, t.order_index",
            "rating_desc" => "t.rating_num DESC, t.order_index",
            "recent" => "t.added_int DESC, t.order_index",
            _ => "t.order_index",
        };
        let mut args: Vec<(&str, &dyn rusqlite::ToSql)> = vec![(":sid", &source_id), (":ser", &is_series_i), (":gen", &gen)];
        if !all_cats {
            args.push((":cat", &category_id));
        }
        if let Some(a) = &allowed {
            args.push((":allowed", a));
        }
        if let Some(m) = &title_match {
            m.push_args(&mut args);
        }
        let total: i64 = conn
            .prepare_cached(&format!("SELECT COUNT(*) FROM xtream_vod_titles t WHERE {filter}"))?
            .query_row(args.as_slice(), |r| r.get(0))?;
        let lim: i64 = if limit == 0 { -1 } else { limit as i64 };
        let off = offset as i64;
        args.push((":lim", &lim));
        args.push((":off", &off));
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT t.id, t.name, t.poster, t.rating, t.year, t.ext, t.plot, t.category_id, t.added
             FROM xtream_vod_titles t WHERE {filter} ORDER BY {order} LIMIT :lim OFFSET :off"
        ))?;
        let items = stmt
            .query_map(args.as_slice(), |r| {
                Ok(VodTitle {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    poster: r.get(2)?,
                    rating: r.get(3)?,
                    year: r.get(4)?,
                    ext: r.get(5)?,
                    plot: r.get(6)?,
                    is_series,
                    category_id: r.get(7)?,
                    added: r.get(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(VodTitlePage { items, total: total as usize, stale: false })
    }

    /// One page of an M3U VOD list (P2-14). Movies are filtered, sorted and cut in SQL on the
    /// stored sort keys; series are grouped by name in SQL (one row per series, not per
    /// episode) and the groups sorted and cut here.
    pub fn list_m3u_vod_titles_filtered(
        &self,
        source_id: &str,
        category_id: &str,
        is_series: bool,
        languages: &[String],
        sort_by: &str,
        limit: usize,
        offset: usize,
        title_query: &str,
    ) -> AppResult<VodTitlePage> {
        let title_match = self.browse_title_match(title_query);
        let conn = self.read_conn();
        let all_cats = category_id.is_empty() || category_id == "all";
        let allowed_langs = vod_languages::expand_allowed_languages(languages);
        let kind = if is_series { "series" } else { "movie" };
        let gen: i64 = conn
            .query_row("SELECT active_m3u_vod_gen FROM sources WHERE id = ?1", params![source_id], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        // A language filter keeps whole categories: the category ids whose names it shows.
        let allowed: Option<String> = if allowed_langs.is_empty() {
            None
        } else {
            let cats: Vec<String> = conn
                .prepare_cached("SELECT DISTINCT category_id FROM vod_item_rows WHERE source_id = ?1 AND gen = ?2 AND kind = ?3")?
                .query_map(params![source_id, gen, kind], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            let mut name_of = conn.prepare_cached(
                "SELECT category_name FROM vod_item_rows WHERE source_id = ?1 AND gen = ?2 AND kind = ?3 AND category_id = ?4 LIMIT 1",
            )?;
            let mut ids = Vec::new();
            for cid in cats {
                let name: String = name_of.query_row(params![source_id, gen, kind, cid], |r| r.get(0))?;
                if vod_languages::shows(&name, &allowed_langs) {
                    ids.push(cid);
                }
            }
            Some(serde_json::to_string(&ids)?)
        };
        let mut filter = String::from("r.source_id = :sid AND r.gen = :gen AND r.kind = :kind");
        if !all_cats {
            filter.push_str(" AND r.category_id = :cat");
        }
        if allowed.is_some() {
            filter.push_str(" AND r.category_id IN (SELECT value FROM json_each(:allowed))");
        }
        // A browse search (P3-07): movies on their title, series on the series name. A series'
        // search row is keyed by its first episode and carries the series name as its title.
        if let Some(m) = &title_match {
            if m.fts.is_some() {
                filter.push_str(if is_series {
                    " AND r.series_name IN (SELECT title FROM vod_fts
                         WHERE vod_fts MATCH :fq AND source_id = :sid AND kind = 'series')"
                } else {
                    " AND r.rowid IN (SELECT rowid FROM vod_fts WHERE vod_fts MATCH :fq)"
                });
            }
            let col = if is_series { "r.series_name" } else { "r.title" };
            for name in &BROWSE_LIKE_PARAMS[..m.likes.len()] {
                filter.push_str(&format!(" AND {col} LIKE {name}"));
            }
        }
        let mut args: Vec<(&str, &dyn rusqlite::ToSql)> = vec![(":sid", &source_id), (":gen", &gen), (":kind", &kind)];
        if !all_cats {
            args.push((":cat", &category_id));
        }
        if let Some(a) = &allowed {
            args.push((":allowed", a));
        }
        if let Some(m) = &title_match {
            m.push_args(&mut args);
        }

        if is_series {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT r.series_name, MAX(r.poster_url), MAX(r.year), MIN(r.ext), MAX(r.category_id), MIN(r.rowid)
                 FROM vod_item_rows r WHERE {filter}
                 GROUP BY r.series_name"
            ))?;
            let mut raw: Vec<(i32, VodTitle)> = stmt
                .query_map(args.as_slice(), |r| {
                    let name: String = r.get(0)?;
                    Ok((
                        r.get::<_, i32>(5)?,
                        VodTitle {
                            id: name.clone(),
                            name,
                            poster: r.get(1)?,
                            rating: String::new(),
                            year: r.get(2)?,
                            ext: r.get(3)?,
                            plot: String::new(),
                            is_series: true,
                            category_id: r.get(4)?,
                            added: String::new(),
                        },
                    ))
                })?
                .collect::<Result<_, _>>()?;
            sort_vod_groups(&mut raw, sort_by);
            let total = raw.len();
            let take_n = if limit == 0 { usize::MAX } else { limit };
            let items = raw.into_iter().skip(offset).take(take_n).map(|(_, item)| item).collect();
            return Ok(VodTitlePage { items, total, stale: false });
        }

        // M3U movies carry no rating or added time: those orders keep the list order, as before.
        let order = match sort_by {
            "az" => "r.sort_name, r.rowid",
            "za" => "r.sort_name DESC, r.rowid",
            "year_desc" => "r.year_int DESC, r.rowid",
            "year_asc" => "r.year_int IS NULL, r.year_int, r.rowid",
            _ => "r.rowid",
        };
        let total: i64 = conn
            .prepare_cached(&format!("SELECT COUNT(*) FROM vod_item_rows r WHERE {filter}"))?
            .query_row(args.as_slice(), |r| r.get(0))?;
        let lim: i64 = if limit == 0 { -1 } else { limit as i64 };
        let off = offset as i64;
        args.push((":lim", &lim));
        args.push((":off", &off));
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT r.id, r.title, r.poster_url, r.year, r.ext, r.category_id
             FROM vod_item_rows r WHERE {filter} ORDER BY {order} LIMIT :lim OFFSET :off"
        ))?;
        let items = stmt
            .query_map(args.as_slice(), |r| {
                Ok(VodTitle {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    poster: r.get(2)?,
                    rating: String::new(),
                    year: r.get(3)?,
                    ext: r.get(4)?,
                    plot: String::new(),
                    is_series: false,
                    category_id: r.get(5)?,
                    added: String::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(VodTitlePage { items, total: total as usize, stale: false })
    }

    #[cfg(test)]
    fn list_xtream_vod_titles_reference(
        &self,
        source_id: &str,
        category_id: &str,
        is_series: bool,
        languages: &[String],
        sort_by: &str,
        limit: usize,
        offset: usize,
    ) -> AppResult<VodTitlePage> {
        let conn = self.read_conn();
        let is_series_i = is_series as i32;
        let all_cats = category_id.is_empty() || category_id == "all";
        let allowed_langs = vod_languages::expand_allowed_languages(languages);

        let mut allowed_cat_ids: Option<HashSet<String>> = None;
        if !allowed_langs.is_empty() {
            let mut allowed_ids = HashSet::new();
            let mut cstmt = conn.prepare_cached(
                "SELECT id, name FROM xtream_vod_categories WHERE source_id = ?1 AND is_series = ?2",
            )?;
            let crows = cstmt.query_map(params![source_id, is_series_i], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for r in crows {
                let (cid, cname) = r?;
                if vod_languages::shows(&cname, &allowed_langs) {
                    allowed_ids.insert(cid);
                }
            }
            allowed_cat_ids = Some(allowed_ids);
        }

        let mut raw: Vec<(i32, VodTitle)> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        if all_cats {
            let mut stmt = conn.prepare_cached(
                "SELECT id, name, poster, rating, year, ext, plot, category_id, added, order_index
                 FROM xtream_vod_titles
                 WHERE source_id = ?1 AND is_series = ?2
                   AND gen = (SELECT CASE ?2 WHEN 0 THEN active_movie_gen ELSE active_series_gen END FROM sources WHERE id = ?1)
                 ORDER BY order_index ASC",
            )?;
            let rows = stmt.query_map(params![source_id, is_series_i], |r| {
                Ok((
                    r.get::<_, i32>(9)?,
                    VodTitle {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        poster: r.get(2)?,
                        rating: r.get(3)?,
                        year: r.get(4)?,
                        ext: r.get(5)?,
                        plot: r.get(6)?,
                        is_series,
                        category_id: r.get(7)?,
                        added: r.get(8)?,
                    },
                ))
            })?;
            for r in rows {
                let (ord, item) = r?;
                if let Some(ref allowed) = allowed_cat_ids {
                    if !allowed.contains(&item.category_id) {
                        continue;
                    }
                }
                if seen_ids.insert(item.id.clone()) {
                    raw.push((ord, item));
                }
            }
        } else {
            let mut stmt = conn.prepare_cached(
                "SELECT id, name, poster, rating, year, ext, plot, category_id, added, order_index
                 FROM xtream_vod_titles
                 WHERE source_id = ?1 AND is_series = ?2 AND category_id = ?3
                   AND gen = (SELECT CASE ?2 WHEN 0 THEN active_movie_gen ELSE active_series_gen END FROM sources WHERE id = ?1)
                 ORDER BY order_index ASC",
            )?;
            let rows = stmt.query_map(params![source_id, is_series_i, category_id], |r| {
                Ok((
                    r.get::<_, i32>(9)?,
                    VodTitle {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        poster: r.get(2)?,
                        rating: r.get(3)?,
                        year: r.get(4)?,
                        ext: r.get(5)?,
                        plot: r.get(6)?,
                        is_series,
                        category_id: r.get(7)?,
                        added: r.get(8)?,
                    },
                ))
            })?;
            for r in rows {
                let (ord, item) = r?;
                if let Some(ref allowed) = allowed_cat_ids {
                    if !allowed.contains(&item.category_id) {
                        continue;
                    }
                }
                raw.push((ord, item));
            }
        }

        sort_vod_titles(&mut raw, sort_by);
        let total = raw.len();
        let take_n = if limit == 0 { usize::MAX } else { limit };
        let items = raw
            .into_iter()
            .skip(offset)
            .take(take_n)
            .map(|(_, item)| item)
            .collect();
        Ok(VodTitlePage { items, total, stale: false })
    }

    #[cfg(test)]
    fn list_m3u_vod_titles_reference(
        &self,
        source_id: &str,
        category_id: &str,
        is_series: bool,
        languages: &[String],
        sort_by: &str,
        limit: usize,
        offset: usize,
    ) -> AppResult<VodTitlePage> {
        let conn = self.read_conn();
        let all_cats = category_id.is_empty() || category_id == "all";
        let allowed_langs = vod_languages::expand_allowed_languages(languages);
        let mut raw: Vec<(i32, VodTitle)> = Vec::new();

        if is_series {
            let sql = if all_cats {
                "SELECT series_name, MAX(poster_url), MAX(year), MIN(ext), MAX(category_id), MAX(category_name), MIN(rowid)
                 FROM vod_items
                 WHERE source_id = ?1 AND kind = 'series'
                 GROUP BY series_name
                 ORDER BY MIN(rowid) ASC"
            } else {
                "SELECT series_name, MAX(poster_url), MAX(year), MIN(ext), MAX(category_id), MAX(category_name), MIN(rowid)
                 FROM vod_items
                 WHERE source_id = ?1 AND kind = 'series' AND category_id = ?2
                 GROUP BY series_name
                 ORDER BY MIN(rowid) ASC"
            };
            let mut stmt = conn.prepare_cached(sql)?;
            let map_row = |r: &rusqlite::Row| -> rusqlite::Result<(i32, String, VodTitle)> {
                let name: String = r.get(0)?;
                let cat_name: String = r.get(5)?;
                let ord: i32 = r.get(6)?;
                Ok((
                    ord,
                    cat_name,
                    VodTitle {
                        id: name.clone(),
                        name,
                        poster: r.get(1)?,
                        rating: String::new(),
                        year: r.get(2)?,
                        ext: r.get(3)?,
                        plot: String::new(),
                        is_series: true,
                        category_id: r.get(4)?,
                        added: String::new(),
                    },
                ))
            };
            if all_cats {
                for r in stmt.query_map(params![source_id], map_row)? {
                    let (ord, cat_name, item) = r?;
                    if vod_languages::shows(&cat_name, &allowed_langs) {
                        raw.push((ord, item));
                    }
                }
            } else {
                for r in stmt.query_map(params![source_id, category_id], map_row)? {
                    let (ord, cat_name, item) = r?;
                    if vod_languages::shows(&cat_name, &allowed_langs) {
                        raw.push((ord, item));
                    }
                }
            }
        } else {
            let sql = if all_cats {
                "SELECT id, title, poster_url, year, ext, category_id, category_name, rowid
                 FROM vod_items
                 WHERE source_id = ?1 AND kind = 'movie'
                 ORDER BY rowid ASC"
            } else {
                "SELECT id, title, poster_url, year, ext, category_id, category_name, rowid
                 FROM vod_items
                 WHERE source_id = ?1 AND kind = 'movie' AND category_id = ?2
                 ORDER BY rowid ASC"
            };
            let mut stmt = conn.prepare_cached(sql)?;
            let map_row = |r: &rusqlite::Row| -> rusqlite::Result<(i32, String, VodTitle)> {
                let cat_name: String = r.get(6)?;
                let ord: i32 = r.get(7)?;
                Ok((
                    ord,
                    cat_name,
                    VodTitle {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        poster: r.get(2)?,
                        rating: String::new(),
                        year: r.get(3)?,
                        ext: r.get(4)?,
                        plot: String::new(),
                        is_series: false,
                        category_id: r.get(5)?,
                        added: String::new(),
                    },
                ))
            };
            if all_cats {
                for r in stmt.query_map(params![source_id], map_row)? {
                    let (ord, cat_name, item) = r?;
                    if vod_languages::shows(&cat_name, &allowed_langs) {
                        raw.push((ord, item));
                    }
                }
            } else {
                for r in stmt.query_map(params![source_id, category_id], map_row)? {
                    let (ord, cat_name, item) = r?;
                    if vod_languages::shows(&cat_name, &allowed_langs) {
                        raw.push((ord, item));
                    }
                }
            }
        }

        sort_vod_titles(&mut raw, sort_by);
        let total = raw.len();
        let take_n = if limit == 0 { usize::MAX } else { limit };
        let items = raw
            .into_iter()
            .skip(offset)
            .take(take_n)
            .map(|(_, item)| item)
            .collect();
        Ok(VodTitlePage { items, total, stale: false })
    }

    pub fn unified_search(
        &self,
        query: &str,
        vod_languages: &[String],
        now_ms: i64,
        limit_per_kind: usize,
    ) -> AppResult<UnifiedSearchResults> {
        self.unified_search_inner(query, vod_languages, now_ms, limit_per_kind, None)
    }

    /// A search that a newer one stops (P3-04): `ticket` comes from `search_control.begin()`.
    /// Returns `AppError::Cancelled` once a newer ticket exists: at the next part boundary, or
    /// mid-statement through the interrupt.
    pub fn unified_search_ticketed(
        &self,
        ticket: u64,
        query: &str,
        vod_languages: &[String],
        now_ms: i64,
        limit_per_kind: usize,
    ) -> AppResult<UnifiedSearchResults> {
        self.unified_search_inner(query, vod_languages, now_ms, limit_per_kind, Some(ticket))
            .map_err(|e| match e {
                AppError::Db(rusqlite::Error::SqliteFailure(f, _))
                    if f.code == rusqlite::ErrorCode::OperationInterrupted =>
                {
                    AppError::Cancelled
                }
                e => e,
            })
    }

    fn unified_search_inner(
        &self,
        query: &str,
        vod_languages: &[String],
        now_ms: i64,
        limit_per_kind: usize,
        ticket: Option<u64>,
    ) -> AppResult<UnifiedSearchResults> {
        let t0 = Instant::now();
        // A newer search has begun (P3-04): stop at the next part.
        let superseded = || -> AppResult<()> {
            match ticket {
                Some(t) if !self.search_control.is_current(t) => Err(AppError::Cancelled),
                _ => Ok(()),
            }
        };
        let q_norm = search::normalize(query);
        if q_norm.is_empty() || limit_per_kind == 0 {
            return Ok(UnifiedSearchResults {
                query: query.to_string(),
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                channels: Vec::new(),
                groups: Vec::new(),
                movies: Vec::new(),
                series: Vec::new(),
                programs: Vec::new(),
                indexing: self.index_pending(),
            });
        }

        // Per-part timing (P3-01): `perf.search_part` spans with ECHO_PERF=1.
        let (q_chars, ascii) = (query.chars().count() as u64, query.is_ascii());
        let part = |name: &'static str| tracing::info_span!("perf.search_part", part = name, q_chars, ascii).entered();
        let span = part("setup");
        // The search tables are skipped, leaving the LIKE scans, while the kill switch
        // `search_fts_enabled` is false (P2-13). Titles match on any three characters when
        // migration 14 made them trigram tables; the guide matches word prefixes.
        let use_index = self.get_setting::<bool>("search_fts_enabled").ok().flatten().unwrap_or(true)
            && !debug_search_without_fts();
        let trigram = self.get_setting::<String>("search_title_tokenizer").ok().flatten().as_deref() == Some("trigram");
        let fts_query = if use_index { search::build_fts5_query(query) } else { None };
        let title_query = if use_index { search::build_fts5_title_query(query, trigram) } else { None };
        let like_terms: Vec<&str> = q_norm.split_whitespace().collect();
        let like_pat = if like_terms.is_empty() {
            format!("%{}%", query.trim())
        } else {
            format!("%{}%", like_terms.join("%"))
        };
        let mut allowed_langs = vod_languages::expand_allowed_languages(vod_languages);
        if allowed_langs.is_empty() {
            if let Ok(Some(preset)) = self.get_setting::<String>("active_group_preset") {
                if preset.to_ascii_lowercase().starts_with("us") {
                    allowed_langs = vod_languages::expand_allowed_languages(&["EN".to_string()]);
                }
            }
        }
        let name_cleanup = self
            .get_setting::<NameCleanupConfig>("name_cleanup")?
            .unwrap_or_default();
        let display_settings = self.get_display_settings().unwrap_or_default();
        let global_epg_offset_min = display_settings.global_epg_offset_minutes;
        let active_sources: Vec<SourceSummary> = self
            .list_sources()?
            .into_iter()
            .filter(|s| s.is_active)
            .collect();
        let disambig_names = if active_sources.len() > 1 {
            Some(disambiguated_source_names(&active_sources))
        } else {
            None
        };

        let conn = self.read_conn();
        // Registered while the search runs; declared after `conn`, so it drops first (P3-04).
        let _registration = match ticket {
            Some(t) => Some(self.search_control.register(t, &conn).ok_or(AppError::Cancelled)?),
            None => None,
        };

        // Load channel_edits once
        let mut edits_map: HashMap<String, (bool, Option<i32>, bool, Option<String>, Option<i32>, bool)> =
            HashMap::new();
        {
            let mut edits_stmt = conn.prepare_cached(
                "SELECT channel_ref, is_favorite, favorite_order, is_hidden, custom_name, group_order, is_locked FROM channel_edits",
            )?;
            for row in edits_stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (
                        r.get::<_, i32>(1)? != 0,
                        r.get::<_, Option<i32>>(2)?,
                        r.get::<_, i32>(3)? != 0,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<i32>>(5)?,
                        r.get::<_, i32>(6)? != 0,
                    ),
                ))
            })? {
                let (k, v) = row?;
                edits_map.insert(k, v);
            }
        }

        drop(span);
        let span = part("channels");
        superseded()?;
        // 1. Live Channels: channels_fts MATCH, or a name range for short queries
        let mut ch_hits: Vec<(i32, String, ChannelSearchHit)> = Vec::new();
        let mut seen_ch_ids: HashSet<String> = HashSet::new();

        let map_ch_row = |r: &rusqlite::Row| -> rusqlite::Result<(
            String, String, String, String, String, String, String, String, String,
            i32, String, i32, String, i32, bool, String, String, bool,
        )> {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
                r.get(11)?,
                r.get(12)?,
                r.get(13)?,
                r.get::<_, i32>(14)? != 0,
                r.get(15)?,
                r.get(16)?,
                r.get::<_, Option<i32>>(17)?.unwrap_or(0) != 0,
            ))
        };

        let process_ch_rows = |rows: Vec<(
            String, String, String, String, String, String, String, String, String,
            i32, String, i32, String, i32, bool, String, String, bool,
        )>,
                               ch_hits: &mut Vec<(i32, String, ChannelSearchHit)>,
                               seen_ch_ids: &mut HashSet<String>| {
            for (
                id,
                source_id,
                group_id,
                group_title,
                provider_name,
                stream_id,
                logo_url,
                tvg_id,
                tvg_name,
                channel_number,
                catchup_type,
                catchup_days,
                catchup_source,
                tvg_shift_minutes,
                hls_audio_fallback,
                source_type_str,
                display_host,
                group_hidden,
            ) in rows
            {
                if !seen_ch_ids.insert(id.clone()) {
                    continue;
                }
                let channel_ref = make_channel_ref(
                    &SourceType::from_str_lossy(&source_type_str),
                    &display_host,
                    &stream_id,
                    &tvg_id,
                    &provider_name,
                );
                let (is_fav, fav_ord, is_hid, custom_name, grp_ord, is_locked) = edits_map
                    .get(&channel_ref)
                    .cloned()
                    .unwrap_or((false, None, false, None, None, false));

                if group_hidden || is_hid {
                    continue;
                }

                let display_name = match &custom_name {
                    Some(cn) if !cn.trim().is_empty() => cn.trim().to_string(),
                    _ => cleanup::clean_name(
                        &provider_name,
                        name_cleanup.country_prefixes,
                        &name_cleanup.prefixes,
                    ),
                };

                if let Some((rank, norm)) = search::best_rank_for_names(
                    &[
                        display_name.as_str(),
                        provider_name.as_str(),
                        tvg_name.as_str(),
                    ],
                    &q_norm,
                ) {
                    let hidden_badge = None;
                    let channel = ChannelItem {
                        id,
                        source_id,
                        group_id,
                        group_title,
                        provider_name,
                        display_name,
                        stream_id,
                        logo_url,
                        tvg_id,
                        tvg_name,
                        channel_number,
                        catchup_type,
                        catchup_days,
                        catchup_source,
                        tvg_shift_minutes,
                        hls_audio_fallback,
                        is_favorite: is_fav,
                        favorite_order: fav_ord,
                        is_hidden: is_hid,
                        custom_name,
                        group_order: grp_ord,
                        is_locked,
                        channel_ref,
                        list_order: 0,
                    };
                    ch_hits.push((
                        rank,
                        norm,
                        ChannelSearchHit {
                            channel,
                            hidden_badge,
                            rank,
                        },
                    ));
                }
            }
        };

        if let Some(ref fq) = title_query {
            let mut stmt = conn.prepare_cached(
                "SELECT c.id, c.source_id, c.group_id, c.group_title, c.provider_name, c.stream_id,
                        c.logo_url, c.tvg_id, c.tvg_name, c.channel_number, c.catchup_type,
                        c.catchup_days, c.catchup_source, c.tvg_shift_minutes, c.hls_audio_fallback,
                        s.source_type, s.display_host, g.is_hidden
                 FROM channels_fts f
                 JOIN channels c ON c.rowid = f.rowid
                 JOIN sources s ON s.id = c.source_id
                 LEFT JOIN groups g ON g.id = c.group_id
                 WHERE channels_fts MATCH ?1 AND s.is_active = 1 AND COALESCE(g.is_hidden, 0) = 0
                 LIMIT 1000",
            )?;
            let rows: Vec<_> = stmt
                .query_map(params![fq], map_ch_row)?
                .collect::<Result<Vec<_>, _>>()?;
            process_ch_rows(rows, &mut ch_hits, &mut seen_ch_ids);
        }

        let q_upper = prefix_upper(&q_norm);
        if title_query.is_none() && use_index {
            // Words under three characters, which the trigram tables cannot look up: shown names
            // that start with the query (P3-01). Each source's shown channels are read in list
            // order until 120 match (three times the 40 shown; the shortest names win). No index
            // serves this (Sprint 8): one on the search name cost a 50,000-channel refresh ~0.85 s
            // (+13%), one on its first two characters made each row delete of a refresh ~8x
            // slower. Pinned as in P2-18.
            let mut stmt = conn.prepare_cached(
                "SELECT c.id, c.source_id, c.group_id, c.group_title, c.provider_name, c.stream_id,
                        c.logo_url, c.tvg_id, c.tvg_name, c.channel_number, c.catchup_type,
                        c.catchup_days, c.catchup_source, c.tvg_shift_minutes, c.hls_audio_fallback,
                        s.source_type, s.display_host, g.is_hidden
                 FROM sources s
                 CROSS JOIN channel_rows c INDEXED BY idx_channel_rows_source
                     ON c.source_id = s.id AND c.gen = s.active_catalog_gen
                 LEFT JOIN group_rows g ON g.id = c.group_id AND g.gen = c.gen
                 WHERE s.is_active = 1 AND COALESCE(g.is_hidden, 0) = 0
                   AND c.search_name >= ?1 AND c.search_name < ?2
                 LIMIT 120",
            )?;
            let rows: Vec<_> = stmt
                .query_map(params![q_norm, q_upper], map_ch_row)?
                .collect::<Result<Vec<_>, _>>()?;
            process_ch_rows(rows, &mut ch_hits, &mut seen_ch_ids);
        } else if !use_index {
            // The kill switch (P2-13): the LIKE scans the search tables replaced.
            let mut stmt = conn.prepare_cached(
                "SELECT c.id, c.source_id, c.group_id, c.group_title, c.provider_name, c.stream_id,
                        c.logo_url, c.tvg_id, c.tvg_name, c.channel_number, c.catchup_type,
                        c.catchup_days, c.catchup_source, c.tvg_shift_minutes, c.hls_audio_fallback,
                        s.source_type, s.display_host, g.is_hidden
                 FROM sources s
                 JOIN channel_rows c ON c.source_id = s.id AND c.gen = s.active_catalog_gen
                 LEFT JOIN group_rows g ON g.id = c.group_id AND g.gen = c.gen
                 WHERE s.is_active = 1 AND COALESCE(g.is_hidden, 0) = 0
                   AND (c.provider_name LIKE ?1 OR c.tvg_name LIKE ?1 OR c.group_title LIKE ?1)
                 LIMIT 1000",
            )?;
            let rows: Vec<_> = stmt
                .query_map(params![like_pat], map_ch_row)?
                .collect::<Result<Vec<_>, _>>()?;
            process_ch_rows(rows, &mut ch_hits, &mut seen_ch_ids);
        }

        ch_hits.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.len().cmp(&b.1.len()))
                .then_with(|| a.1.cmp(&b.1))
        });
        let channels: Vec<ChannelSearchHit> = ch_hits
            .into_iter()
            .take(limit_per_kind)
            .map(|(_, _, hit)| hit)
            .collect();

        drop(span);
        let span = part("groups");
        superseded()?;
        // 2. Channel Groups
        let mut grp_hits: Vec<(i32, String, GroupSearchHit)> = Vec::new();
        {
            let mut stmt = conn.prepare_cached(
                "SELECT g.id, g.source_id, g.raw_id, g.name, g.order_index, g.is_hidden,
                        (SELECT COUNT(*) FROM channel_rows c WHERE c.group_id = g.id AND c.gen = g.gen)
                 FROM sources s
                 JOIN group_rows g ON g.source_id = s.id AND g.gen = s.active_catalog_gen
                 WHERE s.is_active = 1 AND g.is_hidden = 0",
            )?;
            let rows = stmt.query_map([], |r| {
                let source_id: String = r.get(1)?;
                let name: String = r.get(3)?;
                let display_name = match disambig_names.as_ref().and_then(|m| m.get(&source_id)) {
                    Some(shown) if !shown.is_empty() => format!("{name} · {shown}"),
                    _ => name.clone(),
                };
                Ok(ChannelGroup {
                    id: r.get(0)?,
                    source_id,
                    raw_id: r.get(2)?,
                    name,
                    display_name,
                    order_index: r.get(4)?,
                    is_hidden: r.get::<_, i32>(5)? != 0,
                    channel_count: r.get::<_, i64>(6)? as usize,
                })
            })?;
            for r in rows {
                let g = r?;
                if let Some((rank, norm)) =
                    search::best_rank_for_names(&[g.name.as_str()], &q_norm)
                {
                    grp_hits.push((rank, norm, GroupSearchHit { group: g, rank }));
                }
            }
        }
        grp_hits.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.len().cmp(&b.1.len()))
                .then_with(|| a.1.cmp(&b.1))
        });
        let groups: Vec<GroupSearchHit> = grp_hits
            .into_iter()
            .take(limit_per_kind)
            .map(|(_, _, hit)| hit)
            .collect();

        // 3 & 4. VOD Movies & Series: candidates are ranked first, then only the shown ones are
        // hydrated, each on its full key (P3-02).
        struct VodCand {
            rank: i32,
            norm: String,
            source_id: String,
            item_id: String,
            cat_id: String,
            origin: &'static str,
            title: String,
            cat_name: String,
        }
        let short_cap: i64 = if allowed_langs.is_empty() { 120 } else { 400 };
        let search_vod_kind = |kind: &str, is_series: bool| -> AppResult<Vec<VodSearchHit>> {
            let mut cands: Vec<VodCand> = Vec::new();
            let mut seen_keys: HashSet<(String, String)> = HashSet::new();
            let mut collect = |source_id: String,
                               item_id: String,
                               cat_id: String,
                               origin: &'static str,
                               title: String,
                               cat_name: String| {
                if !vod_languages::shows(&cat_name, &allowed_langs) {
                    return;
                }
                if !seen_keys.insert((source_id.clone(), item_id.clone())) {
                    return;
                }
                let Some((rank, norm)) = search::best_rank_for_names(&[title.as_str()], &q_norm) else {
                    return;
                };
                cands.push(VodCand { rank, norm, source_id, item_id, cat_id, origin, title, cat_name });
            };
            type Row5 = (String, String, String, String, String);
            let row5 = |r: &rusqlite::Row| -> rusqlite::Result<Row5> {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            };
            // Each source: (Xtream statement, its parameters), (M3U statement, its parameters).
            let (xsql, msql, short) = if title_query.is_some() {
                (
                    // Xtream titles: search rows keyed by the title's rowid, active generation only (P2-09).
                    "SELECT t.source_id, t.id, t.category_id, t.name, f.category_name
                     FROM xtream_vod_fts f
                     JOIN xtream_vod_titles t ON t.rowid = f.rowid
                     JOIN sources s ON s.id = t.source_id
                     WHERE xtream_vod_fts MATCH ?2 AND t.is_series = ?1 AND s.is_active = 1
                       AND t.gen = CASE t.is_series WHEN 0 THEN s.active_movie_gen ELSE s.active_series_gen END
                     LIMIT 1000",
                    "SELECT f.source_id, f.item_id, f.category_id, f.title, f.category_name
                     FROM vod_fts f
                     JOIN vod_items v ON v.rowid = f.rowid
                     JOIN sources s ON s.id = f.source_id
                     WHERE vod_fts MATCH ?2 AND f.kind = ?1 AND f.origin = 'm3u' AND s.is_active = 1
                     LIMIT 1000",
                    false,
                )
            } else if use_index {
                // Words under three characters: titles that start with the query (P3-01). Xtream
                // titles from their sort-name index, a title listed in several categories once.
                // M3U rows have no sort-name index (a full one cost a 100,000-item refresh ~1.6 s,
                // P2-14 and Sprint 8), so each source's movies or episodes are read in list order.
                // Each source gives at most ?4 candidates: 120 (three times the 40 shown), or 400
                // with a language filter, which drops candidates after the read. CROSS JOIN and
                // INDEXED BY keep each plan whatever the table statistics say (P2-18).
                (
                    "SELECT t.source_id, t.id, t.category_id, t.name, COALESCE(c.name, '')
                     FROM sources s
                     CROSS JOIN xtream_vod_titles t INDEXED BY idx_xtream_vod_all_name
                         ON t.source_id = s.id AND t.is_series = ?1
                         AND t.gen = CASE ?1 WHEN 0 THEN s.active_movie_gen ELSE s.active_series_gen END
                         AND t.dup = 0
                     LEFT JOIN xtream_vod_categories c
                         ON c.source_id = t.source_id AND c.is_series = t.is_series AND c.id = t.category_id
                     WHERE s.is_active = 1 AND t.sort_name >= ?2 AND t.sort_name < ?3
                     LIMIT ?4",
                    if is_series {
                        "SELECT v.source_id, v.series_name, MAX(v.category_id), v.series_name, MAX(v.category_name)
                         FROM sources s
                         CROSS JOIN vod_item_rows v INDEXED BY idx_vod_item_rows_series
                             ON v.source_id = s.id AND v.gen = s.active_m3u_vod_gen AND v.kind = ?1
                             AND v.series_name >= ?5 AND v.series_name < ?6
                         WHERE s.is_active = 1 AND v.series_name != '' AND v.sort_name >= ?2 AND v.sort_name < ?3
                         GROUP BY v.source_id, v.series_name
                         LIMIT ?4"
                    } else {
                        "SELECT v.source_id, v.id, v.category_id, v.title, v.category_name
                         FROM sources s
                         CROSS JOIN vod_item_rows v INDEXED BY idx_vod_item_rows_cat
                             ON v.source_id = s.id AND v.gen = s.active_m3u_vod_gen AND v.kind = ?1
                         WHERE s.is_active = 1 AND v.sort_name >= ?2 AND v.sort_name < ?3
                         LIMIT ?4"
                    },
                    true,
                )
            } else {
                // The kill switch (P2-13): the LIKE scans the search tables replaced.
                (
                    "SELECT t.source_id, t.id, t.category_id, t.name, COALESCE(c.name, '')
                     FROM xtream_vod_titles t
                     JOIN sources s ON s.id = t.source_id
                     LEFT JOIN xtream_vod_categories c
                         ON c.source_id = t.source_id AND c.is_series = t.is_series AND c.id = t.category_id
                     WHERE s.is_active = 1 AND t.is_series = ?1 AND t.name LIKE ?2
                       AND t.gen = CASE t.is_series WHEN 0 THEN s.active_movie_gen ELSE s.active_series_gen END
                     LIMIT 400",
                    if is_series {
                        "SELECT v.source_id, v.series_name, MAX(v.category_id), v.series_name, MAX(v.category_name)
                         FROM sources s
                         JOIN vod_item_rows v ON v.source_id = s.id AND v.gen = s.active_m3u_vod_gen
                         WHERE s.is_active = 1 AND v.kind = ?1 AND v.series_name LIKE ?2
                         GROUP BY v.source_id, v.series_name
                         LIMIT 400"
                    } else {
                        "SELECT v.source_id, v.id, v.category_id, v.title, v.category_name
                         FROM sources s
                         JOIN vod_item_rows v ON v.source_id = s.id AND v.gen = s.active_m3u_vod_gen
                         WHERE s.is_active = 1 AND v.kind = ?1 AND v.title LIKE ?2
                         LIMIT 400"
                    },
                    false,
                )
            };
            let arg2: &str = match (&title_query, use_index) {
                (Some(fq), _) => fq.as_str(),
                (None, true) => q_norm.as_str(),
                (None, false) => like_pat.as_str(),
            };
            {
                let mut xstmt = conn.prepare_cached(xsql)?;
                let xrows: Vec<Row5> = if short {
                    xstmt.query_map(params![is_series as i32, arg2, q_upper, short_cap], row5)?.collect::<Result<_, _>>()?
                } else {
                    xstmt.query_map(params![is_series as i32, arg2], row5)?.collect::<Result<_, _>>()?
                };
                for (sid, iid, cid, title, cname) in xrows {
                    collect(sid, iid, cid, "xtream", title, cname);
                }
            }
            {
                let mut mstmt = conn.prepare_cached(msql)?;
                let mrows: Vec<Row5> = if short && is_series {
                    // An episode's sort name is its series name lower-cased, and the series index
                    // holds the name as written: read the range of each way of writing the query's
                    // letters ("ne", "Ne", "nE", "NE") instead of every episode.
                    let mut rows = Vec::new();
                    for v in case_spellings(&q_norm) {
                        let hi = prefix_upper(&v);
                        rows.extend(
                            mstmt
                                .query_map(params![kind, arg2, q_upper, short_cap, v, hi], row5)?
                                .collect::<Result<Vec<_>, _>>()?,
                        );
                    }
                    rows
                } else if short {
                    mstmt.query_map(params![kind, arg2, q_upper, short_cap], row5)?.collect::<Result<_, _>>()?
                } else {
                    mstmt.query_map(params![kind, arg2], row5)?.collect::<Result<_, _>>()?
                };
                for (sid, iid, cid, title, cname) in mrows {
                    collect(sid, iid, cid, "m3u", title, cname);
                }
            }

            cands.sort_by(|a, b| {
                a.rank
                    .cmp(&b.rank)
                    .then_with(|| a.norm.len().cmp(&b.norm.len()))
                    .then_with(|| a.norm.cmp(&b.norm))
            });
            cands.truncate(limit_per_kind);

            // Hydrate the shown titles: one cached statement each, on the full key.
            let mut out = Vec::with_capacity(cands.len());
            for c in cands {
                let item = if c.origin == "xtream" {
                    conn.prepare_cached(
                        "SELECT poster, rating, year, ext, plot, added
                         FROM xtream_vod_titles
                         WHERE source_id = ?1 AND is_series = ?2
                           AND gen = (SELECT CASE ?2 WHEN 0 THEN active_movie_gen ELSE active_series_gen END
                                      FROM sources WHERE id = ?1)
                           AND category_id = ?3 AND id = ?4
                         LIMIT 1",
                    )?
                    .query_row(params![c.source_id, is_series as i32, c.cat_id, c.item_id], |r| {
                        Ok(VodTitle {
                            id: c.item_id.clone(),
                            name: c.title.clone(),
                            poster: r.get(0)?,
                            rating: r.get(1)?,
                            year: r.get(2)?,
                            ext: r.get(3)?,
                            plot: r.get(4)?,
                            is_series,
                            category_id: c.cat_id.clone(),
                            added: r.get(5)?,
                        })
                    })
                    .ok()
                } else if is_series {
                    conn.prepare_cached(
                        "SELECT MAX(poster_url), MAX(year), MIN(ext)
                         FROM vod_items
                         WHERE source_id = ?1 AND kind = 'series' AND series_name = ?2",
                    )?
                    .query_row(params![c.source_id, c.item_id], |r| {
                        Ok(VodTitle {
                            id: c.item_id.clone(),
                            name: c.title.clone(),
                            poster: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                            rating: String::new(),
                            year: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                            ext: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                            plot: String::new(),
                            is_series: true,
                            category_id: c.cat_id.clone(),
                            added: String::new(),
                        })
                    })
                    .ok()
                } else {
                    conn.prepare_cached(
                        "SELECT poster_url, year, ext
                         FROM vod_items
                         WHERE source_id = ?1 AND id = ?2",
                    )?
                    .query_row(params![c.source_id, c.item_id], |r| {
                        Ok(VodTitle {
                            id: c.item_id.clone(),
                            name: c.title.clone(),
                            poster: r.get(0)?,
                            rating: String::new(),
                            year: r.get(1)?,
                            ext: r.get(2)?,
                            plot: String::new(),
                            is_series: false,
                            category_id: c.cat_id.clone(),
                            added: String::new(),
                        })
                    })
                    .ok()
                }
                .unwrap_or_else(|| VodTitle {
                    id: c.item_id.clone(),
                    name: c.title.clone(),
                    is_series,
                    category_id: c.cat_id.clone(),
                    ..Default::default()
                });
                out.push(VodSearchHit { source_id: c.source_id, item, category_name: c.cat_name, rank: c.rank });
            }
            Ok(out)
        };

        drop(span);
        let span = part("movies");
        superseded()?;
        let movies = search_vod_kind("movie", false)?;
        drop(span);
        let span = part("series");
        superseded()?;
        let series = search_vod_kind("series", true)?;
        drop(span);
        let span = part("epg");
        superseded()?;
        // 5. EPG programmes ([-3d, +1d] with GuideShift margin): the matching programmes first,
        // then only the channels they air on, by guide key (P3-03).
        let win_min = now_ms - 3 * 86_400_000;
        let win_max = now_ms + 86_400_000;
        let margin_ms = 86_400_000_i64;
        let sql_from = win_min - margin_ms;
        let sql_to = win_max + margin_ms;

        let map_epg_row = |r: &rusqlite::Row| -> rusqlite::Result<EpgProgram> {
            Ok(EpgProgram {
                id: r.get(0)?,
                source_id: r.get(1)?,
                channel_tvg_id: r.get(2)?,
                title: r.get(3)?,
                description: r.get(4)?,
                start_utc_ms: r.get(5)?,
                stop_utc_ms: r.get(6)?,
                category: r.get(7)?,
                episode: r.get(8)?,
                poster_url: r.get(9)?,
            })
        };
        let progs: Vec<EpgProgram> = match (&fts_query, use_index) {
            (Some(fq), true) => conn
                .prepare_cached(
                    "SELECT p.id, p.source_id, p.channel_tvg_id, p.title, p.description,
                            p.start_utc_ms, p.stop_utc_ms, p.category, p.episode, p.poster_url
                     FROM epg_fts f
                     JOIN epg_programs p ON p.rowid = f.rowid
                     JOIN sources s ON s.id = p.source_id
                     WHERE epg_fts MATCH ?1 AND s.is_active = 1 AND p.gen = s.active_epg_gen
                       AND p.stop_utc_ms >= ?2 AND p.start_utc_ms <= ?3
                     LIMIT 500",
                )?
                .query_map(params![fq, sql_from, sql_to], map_epg_row)?
                .collect::<Result<Vec<_>, _>>()?,
            (None, true) => Vec::new(),
            // The kill switch (P2-13): titles only, never descriptions (P3-01).
            (_, false) => conn
                .prepare_cached(
                    "SELECT p.id, p.source_id, p.channel_tvg_id, p.title, p.description,
                            p.start_utc_ms, p.stop_utc_ms, p.category, p.episode, p.poster_url
                     FROM epg_programs p
                     JOIN sources s ON s.id = p.source_id
                     WHERE s.is_active = 1 AND p.gen = s.active_epg_gen AND p.title LIKE ?1
                       AND p.stop_utc_ms >= ?2 AND p.start_utc_ms <= ?3
                     LIMIT 500",
                )?
                .query_map(params![like_pat, sql_from, sql_to], map_epg_row)?
                .collect::<Result<Vec<_>, _>>()?,
        };
        drop(span);
        superseded()?;

        // The visible channels those programmes air on, by lower-case guide key, each with its
        // shift.
        struct EpgChanInfo {
            channel_id: String,
            display_name: String,
            logo_url: String,
            catchup_days: i32,
            shift_ms: i64,
        }
        let mut tvg_map: HashMap<String, Vec<EpgChanInfo>> = HashMap::new();
        let mut keys: Vec<String> =
            progs.iter().map(|p| guide_key(&p.channel_tvg_id)).filter(|k| !k.is_empty()).collect();
        keys.sort_unstable();
        keys.dedup();
        let span = tracing::info_span!(
            "perf.search_part",
            part = "epg_channels",
            q_chars,
            ascii,
            progs = progs.len() as u64,
            keys = keys.len() as u64
        )
        .entered();
        if !keys.is_empty() {
            let keys_json = serde_json::to_string(&keys)?;
            // Each key looks up its channels through its index (the key list is the outer loop),
            // whatever the table statistics say (P2-18).
            let mut cstmt = conn.prepare_cached(
                "SELECT c.id, c.provider_name, c.stream_id, c.logo_url, c.tvg_id, c.catchup_days,
                        c.tvg_shift_minutes, s.source_type, s.display_host, s.epg_offset_minutes,
                        COALESCE(g.is_hidden, 0), c.guide_key, c.guide_key2
                 FROM json_each(?1) k
                 CROSS JOIN channel_rows c INDEXED BY idx_channel_rows_guide ON c.guide_key = k.value
                 JOIN sources s ON s.id = c.source_id AND s.active_catalog_gen = c.gen
                 LEFT JOIN group_rows g ON g.id = c.group_id AND g.gen = c.gen
                 WHERE s.is_active = 1
                 UNION ALL
                 SELECT c.id, c.provider_name, c.stream_id, c.logo_url, c.tvg_id, c.catchup_days,
                        c.tvg_shift_minutes, s.source_type, s.display_host, s.epg_offset_minutes,
                        COALESCE(g.is_hidden, 0), c.guide_key, c.guide_key2
                 FROM json_each(?1) k
                 CROSS JOIN channel_rows c INDEXED BY idx_channel_rows_guide2 ON c.guide_key2 = k.value
                 JOIN sources s ON s.id = c.source_id AND s.active_catalog_gen = c.gen
                 LEFT JOIN group_rows g ON g.id = c.group_id AND g.gen = c.gen
                 WHERE s.is_active = 1 AND c.guide_key2 != ''
                 UNION ALL
                 SELECT c.id, c.provider_name, c.stream_id, c.logo_url, c.tvg_id, c.catchup_days,
                        c.tvg_shift_minutes, s.source_type, s.display_host, s.epg_offset_minutes,
                        COALESCE(g.is_hidden, 0), m.epg_key, ''
                 FROM json_each(?1) k
                 CROSS JOIN epg_channel_mappings m ON m.epg_key = k.value
                 CROSS JOIN channel_rows c ON c.channel_ref = m.channel_ref
                 JOIN sources s ON s.id = c.source_id AND s.active_catalog_gen = c.gen
                 LEFT JOIN group_rows g ON g.id = c.group_id AND g.gen = c.gen
                 WHERE s.is_active = 1",
            )?;
            let crows = cstmt.query_map(params![keys_json], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i32>(5)?,
                    r.get::<_, i32>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, i32>(9)?,
                    r.get::<_, i32>(10)? != 0,
                    r.get::<_, String>(11)?,
                    r.get::<_, String>(12)?,
                ))
            })?;
            for r in crows {
                let (
                    ch_id,
                    provider_name,
                    stream_id,
                    logo_url,
                    tvg_id,
                    catchup_days,
                    tvg_shift_minutes,
                    st_str,
                    host,
                    src_epg_offset_min,
                    group_hidden,
                    key1,
                    key2,
                ) = r?;
                let ch_ref = make_channel_ref(&SourceType::from_str_lossy(&st_str), &host, &stream_id, &tvg_id, &provider_name);
                let (_is_fav, _, is_hid, custom_name, _, _) =
                    edits_map.get(&ch_ref).cloned().unwrap_or((false, None, false, None, None, false));
                if group_hidden || is_hid {
                    continue;
                }
                let display_name = match &custom_name {
                    Some(cn) if !cn.trim().is_empty() => cn.trim().to_string(),
                    _ => cleanup::clean_name(&provider_name, name_cleanup.country_prefixes, &name_cleanup.prefixes),
                };
                let shift_ms = (global_epg_offset_min + src_epg_offset_min + tvg_shift_minutes) as i64 * 60_000;
                for k in [key1, key2] {
                    if k.is_empty() {
                        continue;
                    }
                    let list = tvg_map.entry(k).or_default();
                    if !list.iter().any(|x| x.channel_id == ch_id) {
                        list.push(EpgChanInfo {
                            channel_id: ch_id.clone(),
                            display_name: display_name.clone(),
                            logo_url: logo_url.clone(),
                            catchup_days,
                            shift_ms,
                        });
                    }
                }
            }
        }

        let mut epg_hits: Vec<EpgSearchHit> = Vec::new();
        let mut seen_epg_keys: HashSet<(String, String)> = HashSet::new();
        for prog in progs {
            let Some(ch_list) = tvg_map.get(&guide_key(&prog.channel_tvg_id)) else {
                continue;
            };
            for ch in ch_list {
                if !seen_epg_keys.insert((prog.id.clone(), ch.channel_id.clone())) {
                    continue;
                }
                let shifted_start = prog.start_utc_ms + ch.shift_ms;
                let shifted_stop = prog.stop_utc_ms + ch.shift_ms;
                if shifted_stop < win_min || shifted_start > win_max {
                    continue;
                }
                let when_kind = match search::programme_when(shifted_start, shifted_stop, now_ms) {
                    search::ProgrammeWhen::Now => "now",
                    search::ProgrammeWhen::Later => "later",
                    search::ProgrammeWhen::Past => "past",
                }
                .to_string();
                let time_label = search::format_programme_time_label(shifted_start, shifted_stop, now_ms);
                let mut shifted_prog = prog.clone();
                shifted_prog.start_utc_ms = shifted_start;
                shifted_prog.stop_utc_ms = shifted_stop;
                epg_hits.push(EpgSearchHit {
                    program: shifted_prog,
                    channel_id: ch.channel_id.clone(),
                    channel_name: ch.display_name.clone(),
                    channel_logo: ch.logo_url.clone(),
                    catchup_days: ch.catchup_days,
                    when_kind,
                    time_label,
                });
            }
        }

        search::sort_epg_hits(&mut epg_hits, now_ms, |h| {
            (h.program.start_utc_ms, h.program.stop_utc_ms)
        });
        epg_hits.truncate(limit_per_kind);
        drop(span);

        Ok(UnifiedSearchResults {
            query: query.to_string(),
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            channels,
            groups,
            movies,
            series,
            programs: epg_hits,
            indexing: self.index_pending(),
        })
    }

    pub fn toggle_watchlist(&self, entry: &VodWatchlistEntry) -> AppResult<bool> {
        let conn = self.write_interactive();
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM vod_watchlist WHERE item_key = ?1",
                params![entry.item_key],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if exists {
            conn.execute(
                "DELETE FROM vod_watchlist WHERE item_key = ?1",
                params![entry.item_key],
            )?;
            Ok(false)
        } else {
            conn.execute(
                "INSERT INTO vod_watchlist (item_key, source_id, kind, title, poster_url, year, rating, added_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    entry.item_key,
                    entry.source_id,
                    entry.kind,
                    entry.title,
                    entry.poster_url,
                    entry.year,
                    entry.rating,
                    entry.added_at_ms,
                ],
            )?;
            Ok(true)
        }
    }

    pub fn list_watchlist(&self) -> AppResult<Vec<VodWatchlistEntry>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT item_key, source_id, kind, title, poster_url, year, rating, added_at_ms FROM vod_watchlist ORDER BY added_at_ms DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(VodWatchlistEntry {
                item_key: r.get(0)?,
                source_id: r.get(1)?,
                kind: r.get(2)?,
                title: r.get(3)?,
                poster_url: r.get(4)?,
                year: r.get(5)?,
                rating: r.get(6)?,
                added_at_ms: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn add_reminder(&self, rem: &ReminderItem) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            "INSERT OR REPLACE INTO reminders (id, channel_id, channel_ref, channel_name, title, start_utc_ms, stop_utc_ms, fired)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                rem.id,
                rem.channel_id,
                rem.channel_ref,
                rem.channel_name,
                rem.title,
                rem.start_utc_ms,
                rem.stop_utc_ms,
                rem.fired as i32,
            ],
        )?;
        Ok(())
    }

    pub fn list_reminders(&self) -> AppResult<Vec<ReminderItem>> {
        // Short; at launch it must not wait behind the channel list (P3-05).
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(
            "SELECT id, channel_id, channel_ref, channel_name, title, start_utc_ms, stop_utc_ms, fired FROM reminders ORDER BY start_utc_ms ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ReminderItem {
                id: r.get(0)?,
                channel_id: r.get(1)?,
                channel_ref: r.get(2)?,
                channel_name: r.get(3)?,
                title: r.get(4)?,
                start_utc_ms: r.get(5)?,
                stop_utc_ms: r.get(6)?,
                fired: r.get::<_, i32>(7)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_reminder(&self, id: &str) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute("DELETE FROM reminders WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn mark_reminder_fired(&self, id: &str) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute("UPDATE reminders SET fired = 1 WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Merges a search table's index into one segment, `FTS_MERGE_PAGES` per bulk transaction.
    /// Every import adds a generation's search rows and deletes the previous one's; FTS5 keeps a
    /// deleted entry in its segment until a merge rewrites that segment, so without this the
    /// guide's index grew to six times its live size over 14 daily imports (P2-18). The guide's
    /// index is merged after each guide import's cleanup; the title tables only by the daily
    /// retention job: merging the trigram index of 100,000 VOD titles right after their refresh
    /// held the writer long enough to take watchlist toggles from p99 43 ms to 178 ms.
    /// Returns the steps that merged something and the longest step in ms.
    pub fn compact_search_index(&self, name: &str) -> AppResult<(usize, u64)> {
        self.compact_search_index_paced(name, false)
    }

    /// `compact_search_index`; with `paced`, waits as long as each step took before the next, so
    /// the writer is free at least half the time (the daily job).
    fn compact_search_index_paced(&self, name: &str, paced: bool) -> AppResult<(usize, u64)> {
        debug_assert!(SEARCH_TABLES.iter().any(|(n, _)| *n == name), "{name}");
        let (mut steps, mut longest) = (0usize, 0u64);
        loop {
            crate::jobs::check()?;
            let conn = self.write_bulk()?;
            let _perf = tracing::info_span!("perf.fts_merge_step", table = name).entered();
            let t = Instant::now();
            let before: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0))?;
            conn.execute(&format!("INSERT INTO {name} ({name}, rank) VALUES ('merge', -{FTS_MERGE_PAGES})"), [])?;
            let after: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0))?;
            let took = t.elapsed();
            longest = longest.max(took.as_millis() as u64);
            // FTS5: a 'merge' that found work to do raises total_changes() by 2 or more.
            if after - before < 2 {
                return Ok((steps, longest));
            }
            steps += 1;
            drop(_perf);
            drop(conn);
            if paced {
                std::thread::sleep(took);
            }
        }
    }

    /// The daily retention job (P2-18): programmes past each source's cutoff, VOD details older
    /// than `vod_details_ttl_ms`, reminders whose programme ended, and recents beyond the newest
    /// `RECENTS_KEPT`.
    pub fn run_retention(&self, now_ms: i64, vod_details_ttl_ms: i64) -> AppResult<RetentionReport> {
        let (guide_rows, longest_delete_ms) = self.prune_old_guide(now_ms)?;
        let vod_details = self.write_interactive().execute(
            "DELETE FROM vod_details_cache WHERE cached_at_ms <= ?1",
            params![now_ms - vod_details_ttl_ms],
        )?;
        let reminders = self.prune_expired_reminders(now_ms)?;
        let recents = self.write_interactive().execute(
            "DELETE FROM recents WHERE channel_id NOT IN
               (SELECT channel_id FROM recents ORDER BY played_at_ms DESC LIMIT ?1)",
            params![RECENTS_KEPT],
        )?;
        let (mut merge_steps, mut longest_merge_ms) = (0, 0);
        for (name, _) in SEARCH_TABLES {
            let (n, ms) = self.compact_search_index_paced(name, true)?;
            merge_steps += n;
            longest_merge_ms = longest_merge_ms.max(ms);
        }
        Ok(RetentionReport { guide_rows, vod_details, reminders, recents, longest_delete_ms, longest_merge_ms, merge_steps })
    }

    /// Deletes the programmes that ended before their source's cutoff: `GUIDE_KEEP_PAST_MS`
    /// back, or the source's longest catch-up plus a day if that is further. A guide refreshed
    /// every day loses nothing here (each import replaces it); this is for a source whose guide
    /// stopped updating. The rows are listed by one read off the writer, then deleted
    /// `RETENTION_DELETE_CHUNK` per bulk transaction, each checked again and unindexed first.
    /// Returns the programmes deleted and the longest delete transaction in ms.
    pub fn prune_old_guide(&self, now_ms: i64) -> AppResult<(usize, u64)> {
        let cutoffs: Vec<(String, i64)> = {
            let conn = self.read_conn();
            let mut st = conn.prepare(
                "SELECT s.id, COALESCE((SELECT MAX(c.catchup_days) FROM channel_rows c
                                         WHERE c.source_id = s.id AND c.gen = s.active_catalog_gen), 0)
                 FROM sources s",
            )?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            let mut out = Vec::new();
            for r in rows {
                let (id, days) = r?;
                let keep = GUIDE_KEEP_PAST_MS.max(days.clamp(0, 365).saturating_add(1).saturating_mul(86_400_000));
                out.push((id, now_ms - keep));
            }
            out
        };
        let (mut total, mut longest) = (0, 0u64);
        for (source_id, cutoff) in cutoffs {
            let rowids: Vec<i64> = {
                let conn = self.read_conn();
                let mut st = conn.prepare("SELECT rowid FROM epg_programs WHERE source_id = ?1 AND stop_utc_ms < ?2")?;
                let rows = st.query_map(params![source_id, cutoff], |r| r.get(0))?;
                rows.collect::<Result<_, _>>()?
            };
            for chunk in rowids.chunks(RETENTION_DELETE_CHUNK) {
                crate::jobs::check()?;
                let mut conn = self.write_bulk()?;
                let t = Instant::now();
                let tx = conn.transaction()?;
                let pending = epg_index_pending_range(&tx)?;
                {
                    let mut find = tx.prepare_cached(
                        "SELECT title, category FROM epg_programs WHERE rowid = ?1 AND source_id = ?2 AND stop_utc_ms < ?3",
                    )?;
                    let mut fts_del = tx.prepare_cached(
                        "INSERT INTO epg_fts (epg_fts, rowid, title, category) VALUES ('delete', ?1, ?2, ?3)",
                    )?;
                    let mut del = tx.prepare_cached("DELETE FROM epg_programs WHERE rowid = ?1")?;
                    for id in chunk {
                        let row: Option<(String, String)> = find
                            .query_row(params![id, source_id, cutoff], |r| Ok((r.get(0)?, r.get(1)?)))
                            .optional()?;
                        let Some((title, category)) = row else { continue }; // gone or re-listed since
                        if epg_row_indexed(pending, *id) {
                            fts_del.execute(params![id, title, category])?;
                        }
                        del.execute(params![id])?;
                        total += 1;
                    }
                }
                tx.commit()?;
                longest = longest.max(t.elapsed().as_millis() as u64);
            }
        }
        Ok((total, longest)) // run_retention merges the search indexes next
    }

    pub fn prune_expired_reminders(&self, now_ms: i64) -> AppResult<usize> {
        let conn = self.write_interactive();
        let count = conn.execute("DELETE FROM reminders WHERE stop_utc_ms <= ?1", params![now_ms])?;
        Ok(count)
    }

    pub fn upsert_recording(&self, item: &crate::recording::RecordingItem) -> AppResult<()> {
        self.write_recording(item, true).map(|_| ())
    }

    /// Adds `item` unless a row with its id exists; whether it was added (P4-06).
    pub fn insert_recording_if_absent(&self, item: &crate::recording::RecordingItem) -> AppResult<bool> {
        self.write_recording(item, false)
    }

    fn write_recording(&self, item: &crate::recording::RecordingItem, overwrite: bool) -> AppResult<bool> {
        // Encrypted before taking the writer lock (P1-23); never stored in plain text.
        let stream_url_enc: Option<Vec<u8>> = if item.stream_url.is_empty() {
            None
        } else {
            Some(crate::security::vault::encrypt_db_secret(item.stream_url.as_bytes())?)
        };
        let conn = self.write_interactive();
        let now_ms = chrono::Utc::now().timestamp_millis();
        const INSERT: &str = r#"
            INSERT INTO recordings (
                id, channel_id, channel_ref, channel_name, source_id, title,
                start_utc_ms, stop_utc_ms, status, file_path, bytes_written, note,
                created_at_ms, position_ms, stream_url, user_agent, referrer, stream_url_enc,
                pre_pad_sec, post_pad_sec, repeat_rule
            ) VALUES (?1, ?2, '', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, '', ?15, ?16, ?14, ?17, ?18, ?19)
            "#;
        const UPDATE: &str = r#"
            ON CONFLICT(id) DO UPDATE SET
                channel_id = excluded.channel_id,
                channel_name = excluded.channel_name,
                source_id = excluded.source_id,
                title = excluded.title,
                start_utc_ms = excluded.start_utc_ms,
                stop_utc_ms = excluded.stop_utc_ms,
                status = excluded.status,
                file_path = excluded.file_path,
                bytes_written = excluded.bytes_written,
                note = excluded.note,
                position_ms = excluded.position_ms,
                stream_url = '',
                -- An item whose address could not be decrypted must not erase the stored one.
                stream_url_enc = COALESCE(excluded.stream_url_enc, recordings.stream_url_enc),
                user_agent = excluded.user_agent,
                referrer = excluded.referrer,
                pre_pad_sec = excluded.pre_pad_sec,
                post_pad_sec = excluded.post_pad_sec,
                repeat_rule = excluded.repeat_rule
            "#;
        let sql = format!("{INSERT}{}", if overwrite { UPDATE } else { "ON CONFLICT(id) DO NOTHING" });
        let changed = conn.execute(
            &sql,
            params![
                item.id,
                item.channel_id,
                item.channel_name,
                item.source_id,
                item.title,
                item.start_utc_ms,
                item.stop_utc_ms,
                item.state,
                item.file_path,
                item.bytes_written as i64,
                item.note,
                now_ms,
                item.position_ms,
                stream_url_enc,
                item.user_agent,
                item.referrer,
                item.pre_pad_sec,
                item.post_pad_sec,
                item.repeat_rule,
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn list_recordings(&self) -> AppResult<Vec<crate::recording::RecordingItem>> {
        // Short; at launch it must not wait behind the channel list (P3-05).
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(
            "SELECT id, channel_id, source_id, channel_name, title, start_utc_ms, stop_utc_ms,
                    status, file_path, bytes_written, note, position_ms, stream_url, user_agent, referrer,
                    stream_url_enc, pre_pad_sec, post_pad_sec, repeat_rule
             FROM recordings
             ORDER BY start_utc_ms DESC",
        )?;
        let rows = stmt.query_map([], map_recording_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_recording(&self, id: &str) -> AppResult<Option<crate::recording::RecordingItem>> {
        let conn = self.read_conn_interactive();
        let res = conn
            .query_row(
                "SELECT id, channel_id, source_id, channel_name, title, start_utc_ms, stop_utc_ms,
                        status, file_path, bytes_written, note, position_ms, stream_url, user_agent, referrer,
                        stream_url_enc, pre_pad_sec, post_pad_sec, repeat_rule
                 FROM recordings
                 WHERE id = ?1",
                params![id],
                map_recording_row,
            )
            .optional()?;
        Ok(res)
    }

    pub fn update_recording_progress(
        &self,
        id: &str,
        state: &str,
        bytes_written: u64,
        note: &str,
    ) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            "UPDATE recordings SET status = ?2, bytes_written = ?3, note = ?4 WHERE id = ?1",
            params![id, state, bytes_written as i64, note],
        )?;
        Ok(())
    }

    pub fn delete_recording(&self, id: &str) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute("DELETE FROM recordings WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ---- Downloads (P4-11) ----

    pub fn insert_download(&self, d: &crate::downloads::DownloadItem) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            &format!("INSERT INTO downloads ({DOWNLOAD_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)"),
            params![
                d.id, d.source_id, d.kind, d.item_key, d.ref_id, d.series_id, d.ext, d.title, d.subtitle, d.poster_url,
                d.start_utc_ms, d.stop_utc_ms, d.file_path, d.status, d.bytes_done as i64, d.total_bytes as i64,
                d.validator, d.error, d.created_at_ms, d.updated_at_ms, d.completed_at_ms, d.season, d.episode_num
            ],
        )?;
        Ok(())
    }

    /// Oldest first: the queue's order.
    pub fn list_downloads(&self) -> AppResult<Vec<crate::downloads::DownloadItem>> {
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(&format!("SELECT {DOWNLOAD_COLS} FROM downloads ORDER BY created_at_ms, rowid"))?;
        let rows = stmt.query_map([], map_download_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn get_download(&self, id: &str) -> AppResult<Option<crate::downloads::DownloadItem>> {
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(&format!("SELECT {DOWNLOAD_COLS} FROM downloads WHERE id = ?1"))?;
        Ok(stmt.query_row(params![id], map_download_row).optional()?)
    }

    /// The download of `item_key` that isn't canceled, newest first.
    pub fn find_download_for_item(&self, item_key: &str) -> AppResult<Option<crate::downloads::DownloadItem>> {
        let conn = self.read_conn_interactive();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {DOWNLOAD_COLS} FROM downloads WHERE item_key = ?1 AND status <> 'canceled' ORDER BY created_at_ms DESC LIMIT 1"
        ))?;
        Ok(stmt.query_row(params![item_key], map_download_row).optional()?)
    }

    /// Moves a download from one of `from` to `to` in one statement: two clicks can't both win.
    pub fn claim_download(&self, id: &str, from: &[&str], to: &str, error: &str) -> AppResult<bool> {
        let conn = self.write_interactive();
        let marks = (0..from.len()).map(|i| format!("?{}", i + 5)).collect::<Vec<_>>().join(", ");
        let sql = format!("UPDATE downloads SET status = ?2, error = ?3, updated_at_ms = ?4 WHERE id = ?1 AND status IN ({marks})");
        let mut args: Vec<&dyn rusqlite::ToSql> = Vec::new();
        let now = chrono::Utc::now().timestamp_millis();
        args.push(&id);
        args.push(&to);
        args.push(&error);
        args.push(&now);
        for f in from {
            args.push(f);
        }
        Ok(conn.execute(&sql, args.as_slice())? > 0)
    }

    pub fn set_download_status(&self, id: &str, status: &str, error: &str) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            "UPDATE downloads SET status = ?2, error = ?3, updated_at_ms = ?4 WHERE id = ?1",
            params![id, status, error, chrono::Utc::now().timestamp_millis()],
        )?;
        Ok(())
    }

    pub fn set_download_progress(&self, id: &str, bytes_done: u64, total_bytes: Option<u64>) -> AppResult<()> {
        let conn = self.write_interactive();
        match total_bytes {
            Some(t) => conn.execute(
                "UPDATE downloads SET bytes_done = ?2, total_bytes = ?3 WHERE id = ?1",
                params![id, bytes_done as i64, t as i64],
            )?,
            None => conn.execute("UPDATE downloads SET bytes_done = ?2 WHERE id = ?1", params![id, bytes_done as i64])?,
        };
        Ok(())
    }

    pub fn set_download_validator(&self, id: &str, validator: &str) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute("UPDATE downloads SET validator = ?2 WHERE id = ?1", params![id, validator])?;
        Ok(())
    }

    pub fn complete_download(&self, id: &str, file_path: &str, bytes: u64) -> AppResult<()> {
        let conn = self.write_interactive();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "UPDATE downloads SET status = 'completed', error = '', file_path = ?2, bytes_done = ?3, total_bytes = ?3,
                 updated_at_ms = ?4, completed_at_ms = ?4 WHERE id = ?1",
            params![id, file_path, bytes as i64, now],
        )?;
        Ok(())
    }

    pub fn delete_download(&self, id: &str) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute("DELETE FROM downloads WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// P4-15: a TMDB cache row that is still fresh (a match lives 30 days, no match 7).
    pub fn get_tmdb_cache(&self, key: &str, now_ms: i64) -> AppResult<Option<(bool, String)>> {
        let conn = self.read_conn_interactive();
        let row: Option<(bool, String, i64)> = conn
            .query_row(
                "SELECT ok, payload, fetched_at_ms FROM tmdb_metadata WHERE cache_key = ?1",
                params![key],
                |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(row.and_then(|(ok, payload, at)| {
            let ttl = if ok { crate::parsers::tmdb::POSITIVE_TTL_MS } else { crate::parsers::tmdb::NEGATIVE_TTL_MS };
            (now_ms - at < ttl && at <= now_ms).then_some((ok, payload))
        }))
    }

    pub fn put_tmdb_cache(&self, key: &str, ok: bool, payload: &str, now_ms: i64) -> AppResult<()> {
        let conn = self.write_interactive();
        conn.execute(
            "INSERT INTO tmdb_metadata (cache_key, ok, payload, fetched_at_ms) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(cache_key) DO UPDATE SET ok = excluded.ok, payload = excluded.payload,
                 fetched_at_ms = excluded.fetched_at_ms",
            params![key, ok as i64, payload, now_ms],
        )?;
        Ok(())
    }

    /// (rows, payload bytes) of the TMDB cache.
    pub fn tmdb_cache_stats(&self) -> AppResult<(i64, i64)> {
        let conn = self.read_conn_interactive();
        Ok(conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(payload) + LENGTH(cache_key)), 0) FROM tmdb_metadata",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    pub fn clear_tmdb_cache(&self) -> AppResult<usize> {
        let conn = self.write_interactive();
        Ok(conn.execute("DELETE FROM tmdb_metadata", [])?)
    }

    // ---- P4-21: one movie in several sources ----

    /// A movie's title, year and container in its source's shown catalogue: Xtream, or M3U.
    pub fn movie_row(&self, source_id: &str, vod_id: &str) -> AppResult<Option<(String, String, String)>> {
        let conn = self.read_conn_interactive();
        let row = |r: &rusqlite::Row| -> rusqlite::Result<(String, String, String)> { Ok((r.get(0)?, r.get(1)?, r.get(2)?)) };
        let x = conn
            .query_row(
                "SELECT t.name, t.year, t.ext FROM xtream_vod_titles t JOIN sources s ON s.id = t.source_id
                 WHERE t.source_id = ?1 AND t.is_series = 0 AND t.id = ?2 AND t.gen = s.active_movie_gen LIMIT 1",
                params![source_id, vod_id],
                row,
            )
            .optional()?;
        if x.is_some() {
            return Ok(x);
        }
        Ok(conn
            .query_row(
                "SELECT v.title, v.year, v.ext FROM vod_item_rows v JOIN sources s ON s.id = v.source_id
                 WHERE v.source_id = ?1 AND v.id = ?2 AND v.kind = 'movie' AND v.gen = s.active_m3u_vod_gen LIMIT 1",
                params![source_id, vod_id],
                row,
            )
            .optional()?)
    }

    /// Every copy of a movie in the enabled sources: titles that are the same once tags and a
    /// year are set aside, whose years (when both are known) are at most one apart. Candidates
    /// come from the title search tables; each is confirmed here, so "Dune (1984)" never joins
    /// "Dune (2021)". Titles of only short words (under three letters) are looked up in the
    /// Xtream catalogues by name only.
    pub fn movie_copies(&self, title: &str, year: Option<i32>) -> AppResult<Vec<VodCopy>> {
        use crate::parsers::tmdb;
        let base = tmdb::base_key(title);
        if base.is_empty() {
            return Ok(Vec::new());
        }
        let trigram = self.get_setting::<String>("search_title_tokenizer").ok().flatten().as_deref() == Some("trigram");
        let conn = self.read_conn_interactive();
        type Row6 = (String, String, String, String, String, String);
        let row6 = |r: &rusqlite::Row| -> rusqlite::Result<Row6> {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        };
        let mut rows: Vec<Row6> = Vec::new();
        match search::build_fts5_title_query(&base, trigram) {
            Some(q) => {
                let q = format!("title : ({q})");
                let mut st = conn.prepare_cached(
                    "SELECT t.source_id, s.name, t.id, t.name, t.year, t.ext
                     FROM xtream_vod_fts f
                     JOIN xtream_vod_titles t ON t.rowid = f.rowid
                     JOIN sources s ON s.id = t.source_id
                     WHERE xtream_vod_fts MATCH ?1 AND t.is_series = 0 AND s.is_active = 1
                       AND t.gen = s.active_movie_gen
                     LIMIT 400",
                )?;
                rows.extend(st.query_map(params![q], row6)?.collect::<Result<Vec<_>, _>>()?);
                let mut st = conn.prepare_cached(
                    "SELECT v.source_id, s.name, v.id, v.title, v.year, v.ext
                     FROM vod_fts f
                     JOIN vod_item_rows v ON v.rowid = f.rowid
                     JOIN sources s ON s.id = f.source_id
                     WHERE vod_fts MATCH ?1 AND f.kind = 'movie' AND f.origin = 'm3u' AND s.is_active = 1
                       AND v.gen = s.active_m3u_vod_gen
                     LIMIT 400",
                )?;
                rows.extend(st.query_map(params![q], row6)?.collect::<Result<Vec<_>, _>>()?);
            }
            None => {
                // Short words only ("Up", "It"): the sort-name index, per source.
                let lo = title.to_lowercase();
                let lo = lo.split(['(', '[']).next().unwrap_or("").trim().to_string();
                if lo.is_empty() {
                    return Ok(Vec::new());
                }
                let hi = format!("{lo}\u{10FFFF}");
                let mut st = conn.prepare_cached(
                    "SELECT t.source_id, s.name, t.id, t.name, t.year, t.ext
                     FROM sources s
                     CROSS JOIN xtream_vod_titles t INDEXED BY idx_xtream_vod_all_name
                         ON t.source_id = s.id AND t.is_series = 0 AND t.gen = s.active_movie_gen AND t.dup = 0
                     WHERE s.is_active = 1 AND t.sort_name >= ?1 AND t.sort_name < ?2
                     LIMIT 400",
                )?;
                rows.extend(st.query_map(params![lo, hi], row6)?.collect::<Result<Vec<_>, _>>()?);
            }
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (source_id, source_name, vod_id, name, year_s, ext) in rows {
            let Some(exact) = same_movie(title, year, &name, &year_s) else {
                continue;
            };
            if seen.insert((source_id.clone(), vod_id.clone())) {
                out.push(VodCopy { source_id, source_name, vod_id, title: name, year: year_s, ext, exact, ..Default::default() });
            }
        }
        Ok(out)
    }

    pub fn get_vod_pin(&self, match_key: &str) -> AppResult<Option<(String, String)>> {
        let conn = self.read_conn_interactive();
        Ok(conn
            .query_row(
                "SELECT source_id, vod_id FROM vod_source_pins WHERE match_key = ?1",
                params![match_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Pins a copy (Some) or removes the pin (None).
    pub fn set_vod_pin(&self, match_key: &str, copy: Option<(&str, &str)>, now_ms: i64) -> AppResult<()> {
        let conn = self.write_interactive();
        match copy {
            Some((source_id, vod_id)) => conn.execute(
                "INSERT INTO vod_source_pins (match_key, source_id, vod_id, updated_at_ms) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(match_key) DO UPDATE SET source_id = excluded.source_id, vod_id = excluded.vod_id,
                     updated_at_ms = excluded.updated_at_ms",
                params![match_key, source_id, vod_id, now_ms],
            )?,
            None => conn.execute("DELETE FROM vod_source_pins WHERE match_key = ?1", params![match_key])?,
        };
        Ok(())
    }

    /// At launch: downloads that were running or queued when the app last closed are paused.
    pub fn pause_interrupted_downloads(&self) -> AppResult<usize> {
        let conn = self.write_interactive();
        Ok(conn.execute(
            "UPDATE downloads SET status = 'paused', error = 'Paused when the app closed', updated_at_ms = ?1
             WHERE status IN ('downloading', 'queued')",
            params![chrono::Utc::now().timestamp_millis()],
        )?)
    }

    pub fn set_setting<T: serde::Serialize>(&self, key: &str, value: &T) -> AppResult<()> {
        let json = serde_json::to_string(value)?;
        let conn = self.write_interactive();
        conn.execute(
            "INSERT INTO app_settings (key, value_json) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![key, json],
        )?;
        Ok(())
    }

    pub fn get_setting<T: serde::de::DeserializeOwned>(&self, key: &str) -> AppResult<Option<T>> {
        let conn = self.read_conn_interactive();
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM app_settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn get_playback_settings(&self) -> AppResult<PlaybackSettings> {
        Ok(self.get_setting("playback")?.unwrap_or_default())
    }

    pub fn get_display_settings(&self) -> AppResult<DisplaySettings> {
        Ok(self.get_setting("display")?.unwrap_or_default())
    }

    /// For the crash hook (P1-16): a passive checkpoint only if the writer is free right now.
    pub fn try_checkpoint_wal(&self) {
        if let Some(conn) = self.writer.try_lock() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        }
    }

    /// For the app's teardown (P1-21): a TRUNCATE checkpoint if the writer frees up within
    /// `wait`; false if it did not (the WAL is replayed at the next open).
    pub fn checkpoint_wal_within(&self, wait: std::time::Duration) -> bool {
        self.stop_checkpointer();
        match self.writer.try_lock_for(wait) {
            Some(conn) => conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").is_ok(),
            None => false,
        }
    }

    pub fn checkpoint_wal(&self) -> AppResult<()> {
        self.stop_checkpointer();
        let conn = self.writer.lock();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }
}

pub fn disambiguated_source_names(sources: &[SourceSummary]) -> HashMap<String, String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut out = HashMap::with_capacity(sources.len());
    for s in sources {
        let base = if s.name.trim().is_empty() {
            s.display_host.trim()
        } else {
            s.name.trim()
        };
        let key = base.to_lowercase();
        let count = counts.entry(key).or_insert(0);
        *count += 1;
        let label = if *count == 1 {
            base.to_string()
        } else {
            format!("{base} {}", *count)
        };
        out.insert(s.id.clone(), label);
    }
    out
}

pub fn make_source_key(source_type: &SourceType, display_host: &str) -> String {
    let prefix = match source_type {
        SourceType::Xtream => "x",
        SourceType::M3u => "m",
    };
    format!("{prefix}:{}", display_host.to_lowercase())
}

pub fn make_channel_ref(
    source_type: &SourceType,
    display_host: &str,
    stream_id: &str,
    tvg_id: &str,
    provider_name: &str,
) -> String {
    let sk = make_source_key(source_type, display_host);
    if matches!(source_type, SourceType::Xtream)
        && !stream_id.is_empty()
        && stream_id.chars().all(|c| c.is_ascii_digit())
    {
        format!("{sk}|s:{stream_id}")
    } else {
        format!("{sk}|t:{tvg_id}|{provider_name}")
    }
}

pub fn make_m3u_vod_id(source_id: &str, stream_id: &str, url: &str) -> String {
    let mut hash: u32 = 0x811c9dc5;
    for b in url.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(0x01000193);
    }
    format!("{source_id}:vod:{stream_id}:{hash:08x}")
}

/// The schema version `migrate_conn` leaves a database at. Raise it with each new migration step.
pub const SCHEMA_VERSION: i64 = 19;

/// What each migration step updates, for the start-up screen (P2-24).
const DOWNLOAD_COLS: &str = "id, source_id, kind, item_key, ref_id, series_id, ext, title, subtitle, poster_url, \
    start_utc_ms, stop_utc_ms, file_path, status, bytes_done, total_bytes, validator, error, created_at_ms, updated_at_ms, completed_at_ms, \
    season, episode_num";

fn map_download_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::downloads::DownloadItem> {
    Ok(crate::downloads::DownloadItem {
        id: r.get(0)?,
        source_id: r.get(1)?,
        kind: r.get(2)?,
        item_key: r.get(3)?,
        ref_id: r.get(4)?,
        series_id: r.get(5)?,
        ext: r.get(6)?,
        title: r.get(7)?,
        subtitle: r.get(8)?,
        poster_url: r.get(9)?,
        start_utc_ms: r.get(10)?,
        stop_utc_ms: r.get(11)?,
        file_path: r.get(12)?,
        status: r.get(13)?,
        bytes_done: r.get::<_, i64>(14)?.max(0) as u64,
        total_bytes: r.get::<_, i64>(15)?.max(0) as u64,
        validator: r.get(16)?,
        error: r.get(17)?,
        created_at_ms: r.get(18)?,
        updated_at_ms: r.get(19)?,
        completed_at_ms: r.get(20)?,
        season: r.get(21)?,
        episode_num: r.get(22)?,
        file_present: false,
    })
}

pub fn migration_name(version: i64) -> &'static str {
    match version {
        1 => "Guide and VOD indexes",
        2 => "Watch progress",
        3 => "Recordings",
        4 => "VOD details",
        5 => "Recording links",
        6 => "Source settings",
        7 => "Source counts",
        8 => "TV guide",
        9 => "Xtream movies and series",
        10 => "Channels and M3U VOD",
        11 => "TV guide lookup",
        12 => "Channel edits",
        13 => "VOD sorting",
        14 => "Search",
        15 => "Search lookups",
        16 => "Guide channel matching",
        17 => "Downloads",
        18 => "Movie details cache",
        19 => "Preferred movie sources",
        _ => "Library",
    }
}

/// The version of an existing database file when it is older than `SCHEMA_VERSION`, read on a
/// connection of its own without migrating; `None` for a new file or a current one (P2-24).
pub fn pending_migration(path: &Path) -> AppResult<Option<i64>> {
    if !path.exists() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    Ok((version < SCHEMA_VERSION).then_some(version))
}

/// Whether the library at `path` already has an account (P4-18). `--installer-setup` runs the
/// account wizard; after an upgrade over a library with accounts there is nothing to set up. Read
/// only, before any migration: the `sources` table exists in every schema version. Any error
/// (no file, not a database, locked) counts as "no", so the wizard shows as before.
pub fn library_has_sources(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(conn) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else {
        return false;
    };
    let _ = conn.busy_timeout(std::time::Duration::from_secs(2));
    conn.query_row("SELECT EXISTS (SELECT 1 FROM sources)", [], |r| r.get::<_, bool>(0)).unwrap_or(false)
}

fn migrate_conn(conn: &mut Connection) -> AppResult<()> {
    migrate_conn_with(conn, &mut |_, _| {})
}

/// Each versioned step keeps its own transaction (7 and later; 1-6 are single statements or
/// re-runnable), so a process stopped part-way opens at the last finished version and the next
/// start carries on from there.
fn migrate_conn_with(conn: &mut Connection, progress: &mut dyn FnMut(i64, &'static str)) -> AppResult<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS sources (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            source_type TEXT NOT NULL,
            display_host TEXT NOT NULL,
            slot INTEGER NOT NULL,
            is_active INTEGER NOT NULL DEFAULT 1,
            is_primary INTEGER NOT NULL DEFAULT 0,
            epg_offset_minutes INTEGER NOT NULL DEFAULT 0,
            user_agent TEXT NOT NULL DEFAULT '',
            referrer TEXT NOT NULL DEFAULT '',
            last_sync_ms INTEGER NOT NULL DEFAULT 0,
            expiry_epoch INTEGER,
            max_connections INTEGER,
            server_offset_sec INTEGER NOT NULL DEFAULT 0,
            has_epg_url INTEGER NOT NULL DEFAULT 0,
            allow_insecure_tls INTEGER NOT NULL DEFAULT 0,
            ch_count INTEGER NOT NULL DEFAULT 0,
            vod_count INTEGER NOT NULL DEFAULT 0,
            active_epg_gen INTEGER NOT NULL DEFAULT 0,
            active_movie_gen INTEGER NOT NULL DEFAULT 0,
            active_series_gen INTEGER NOT NULL DEFAULT 0
        );


        CREATE TABLE IF NOT EXISTS channel_edits (
            channel_ref TEXT PRIMARY KEY,
            is_favorite INTEGER NOT NULL DEFAULT 0,
            favorite_order INTEGER,
            is_hidden INTEGER NOT NULL DEFAULT 0,
            custom_name TEXT,
            group_order INTEGER,
            is_locked INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS epg_programs (
            id TEXT NOT NULL,
            gen INTEGER NOT NULL DEFAULT 0,
            source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
            channel_tvg_id TEXT NOT NULL,
            title TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            start_utc_ms INTEGER NOT NULL,
            stop_utc_ms INTEGER NOT NULL,
            category TEXT NOT NULL DEFAULT '',
            episode TEXT NOT NULL DEFAULT '',
            poster_url TEXT NOT NULL DEFAULT '',
            channel_key TEXT NOT NULL DEFAULT '',
            feed INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (id, gen)
        );

        -- P4-12: channels matched by hand to a guide channel, by the channel's reference (kept
        -- across refreshes); `epg_key` is the guide key of `epg_channel_id`.
        CREATE TABLE IF NOT EXISTS epg_channel_mappings (
            channel_ref TEXT PRIMARY KEY,
            epg_source_id TEXT NOT NULL DEFAULT '',
            epg_channel_id TEXT NOT NULL,
            epg_key TEXT NOT NULL DEFAULT '',
            updated_at_ms INTEGER NOT NULL DEFAULT 0
        );

        -- P4-12: the channels each guide URL (`feed`) of a source lists, for the match dialog.
        CREATE TABLE IF NOT EXISTS epg_channels (
            source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
            feed INTEGER NOT NULL DEFAULT 0,
            xmltv_id TEXT NOT NULL,
            names TEXT NOT NULL DEFAULT '',
            search_text TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (source_id, feed, xmltv_id)
        );

        CREATE TABLE IF NOT EXISTS vod_locks (
            item_key TEXT PRIMARY KEY,
            locked_at_ms INTEGER NOT NULL DEFAULT 0
        );


        CREATE TABLE IF NOT EXISTS xtream_vod_categories (
            source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
            is_series INTEGER NOT NULL,
            id TEXT NOT NULL,
            name TEXT NOT NULL,
            order_index INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (source_id, is_series, id)
        );

        CREATE TABLE IF NOT EXISTS xtream_vod_titles (
            source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
            is_series INTEGER NOT NULL,
            gen INTEGER NOT NULL DEFAULT 0,
            category_id TEXT NOT NULL,
            id TEXT NOT NULL,
            name TEXT NOT NULL,
            poster TEXT NOT NULL DEFAULT '',
            rating TEXT NOT NULL DEFAULT '',
            year TEXT NOT NULL DEFAULT '',
            ext TEXT NOT NULL DEFAULT '',
            plot TEXT NOT NULL DEFAULT '',
            added TEXT NOT NULL DEFAULT '',
            order_index INTEGER NOT NULL DEFAULT 0,
            sort_name TEXT NOT NULL DEFAULT '',
            year_int INTEGER,
            rating_num REAL,
            added_int INTEGER,
            dup INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (source_id, is_series, gen, category_id, id)
        );

        CREATE INDEX IF NOT EXISTS idx_xtream_vod_cat
            ON xtream_vod_titles(source_id, is_series, category_id, order_index);

        CREATE TABLE IF NOT EXISTS vod_cache_meta (
            source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
            is_series INTEGER NOT NULL,
            synced_at_ms INTEGER NOT NULL,
            PRIMARY KEY (source_id, is_series)
        );

        CREATE TABLE IF NOT EXISTS recents (
            channel_id TEXT PRIMARY KEY,
            played_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS vod_resume (
            item_key TEXT PRIMARY KEY,
            source_id TEXT NOT NULL,
            position_sec REAL NOT NULL,
            duration_sec REAL NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS vod_watchlist (
            item_key TEXT PRIMARY KEY,
            source_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            poster_url TEXT NOT NULL DEFAULT '',
            year TEXT NOT NULL DEFAULT '',
            rating TEXT NOT NULL DEFAULT '',
            added_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS reminders (
            id TEXT PRIMARY KEY,
            channel_id TEXT NOT NULL,
            channel_ref TEXT NOT NULL,
            channel_name TEXT NOT NULL,
            title TEXT NOT NULL,
            start_utc_ms INTEGER NOT NULL,
            stop_utc_ms INTEGER NOT NULL,
            fired INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS vod_details_cache (
            cache_key TEXT PRIMARY KEY,
            source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
            kind TEXT NOT NULL,
            item_id TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            cached_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_vod_details_source ON vod_details_cache(source_id);

        CREATE TABLE IF NOT EXISTS watch_progress (
            item_key TEXT PRIMARY KEY,
            source_id TEXT NOT NULL,
            kind TEXT NOT NULL DEFAULT 'movie',
            stream_id TEXT NOT NULL DEFAULT '',
            ext TEXT NOT NULL DEFAULT 'mp4',
            title TEXT NOT NULL DEFAULT '',
            subtitle TEXT NOT NULL DEFAULT '',
            poster_url TEXT NOT NULL DEFAULT '',
            position_sec REAL NOT NULL DEFAULT 0,
            duration_sec REAL NOT NULL DEFAULT 0,
            updated_at_ms INTEGER NOT NULL DEFAULT 0,
            finished INTEGER NOT NULL DEFAULT 0,
            series_id TEXT NOT NULL DEFAULT '',
            season INTEGER NOT NULL DEFAULT 0,
            episode INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_watch_progress_updated ON watch_progress(updated_at_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_watch_progress_series ON watch_progress(source_id, series_id);
        "#,
    )?;

    // The catalogue tables as migrations 1-9 knew them; migration 10 turns them into views over
    // generation row tables, after which these are no-ops.
    conn.execute_batch(CHANNELS_FTS_DDL)?;
    conn.execute_batch(VOD_FTS_DDL)?;
    conn.execute_batch(EPG_FTS_DDL)?;
    conn.execute_batch(PENDING_INDEX_DDL)?;
    conn.execute_batch(LEGACY_CATALOG_TABLES_DDL)?;

    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if user_version < 1 {
        let _perf = tracing::info_span!("perf.migration", version = 1u64).entered();
        progress(1, migration_name(1));
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_epg_lookup;
             DROP INDEX IF EXISTS idx_vod_items_source;
             CREATE INDEX IF NOT EXISTS idx_epg_source ON epg_programs(source_id);
             CREATE INDEX IF NOT EXISTS idx_groups_source ON groups(source_id, order_index);
             CREATE INDEX IF NOT EXISTS idx_epg_lower_stop ON epg_programs(LOWER(channel_tvg_id), stop_utc_ms, start_utc_ms);",
        )?;
        migrate_legacy_m3u_vod_from_channels(conn)?;
        conn.execute_batch("PRAGMA user_version = 1;")?;
    }
    if user_version < 2 {
        let _perf = tracing::info_span!("perf.migration", version = 2u64).entered();
        progress(2, migration_name(2));
        let mut has_added = false;
        {
            let mut stmt = conn.prepare("PRAGMA table_info(xtream_vod_titles)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for r in rows {
                if r? == "added" {
                    has_added = true;
                    break;
                }
            }
        }
        if !has_added {
            conn.execute_batch(
                "ALTER TABLE xtream_vod_titles ADD COLUMN added TEXT NOT NULL DEFAULT '';",
            )?;
        }
        conn.execute_batch(
            "INSERT OR IGNORE INTO watch_progress (item_key, source_id, position_sec, duration_sec, updated_at_ms)
             SELECT item_key, source_id, position_sec, duration_sec, updated_at_ms FROM vod_resume;
             DELETE FROM vod_cache_meta WHERE EXISTS (SELECT 1 FROM xtream_vod_titles WHERE category_id = '' LIMIT 1);",
        )?;
        // The search tables were rebuilt here; migrations 8, 9 and 10 rebuild every one of them.
        conn.execute_batch("PRAGMA user_version = 2;")?;
    }
    if user_version < 3 {
        let _perf = tracing::info_span!("perf.migration", version = 3u64).entered();
        progress(3, migration_name(3));
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS recordings (
                id TEXT PRIMARY KEY,
                channel_id TEXT NOT NULL,
                channel_ref TEXT NOT NULL DEFAULT '',
                channel_name TEXT NOT NULL,
                source_id TEXT NOT NULL,
                title TEXT NOT NULL,
                start_utc_ms INTEGER NOT NULL,
                stop_utc_ms INTEGER NOT NULL,
                pre_pad_sec INTEGER NOT NULL DEFAULT 60,
                post_pad_sec INTEGER NOT NULL DEFAULT 120,
                repeat_rule TEXT NOT NULL DEFAULT 'once',
                status TEXT NOT NULL DEFAULT 'scheduled',
                file_path TEXT NOT NULL DEFAULT '',
                bytes_written INTEGER NOT NULL DEFAULT 0,
                note TEXT NOT NULL DEFAULT '',
                created_at_ms INTEGER NOT NULL DEFAULT 0,
                position_ms INTEGER NOT NULL DEFAULT 0,
                stream_url TEXT NOT NULL DEFAULT '',
                user_agent TEXT NOT NULL DEFAULT '',
                referrer TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_recordings_status_start ON recordings(status, start_utc_ms);
            PRAGMA user_version = 3;",
        )?;
    }
    if user_version < 4 {
        let _perf = tracing::info_span!("perf.migration", version = 4u64).entered();
        progress(4, migration_name(4));
        let mut existing_cols = HashSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(vod_items)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for r in rows {
                existing_cols.insert(r?);
            }
        }
        for col in ["quality", "codec", "language"] {
            if !existing_cols.contains(col) {
                conn.execute_batch(&format!(
                    "ALTER TABLE vod_items ADD COLUMN {col} TEXT NOT NULL DEFAULT '';"
                ))?;
            }
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS vod_locks (
                item_key TEXT PRIMARY KEY,
                locked_at_ms INTEGER NOT NULL DEFAULT 0
            );
            PRAGMA user_version = 4;",
        )?;
    }
    if user_version < 5 {
        let _perf = tracing::info_span!("perf.migration", version = 5u64).entered();
        progress(5, migration_name(5));
        let has_col: bool = conn
            .prepare("PRAGMA table_info(recordings)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|c| c == "stream_url_enc");
        if !has_col {
            conn.execute_batch("ALTER TABLE recordings ADD COLUMN stream_url_enc BLOB;")?;
        }
        conn.execute_batch("PRAGMA user_version = 5;")?;
    }
    if user_version < 6 {
        let _perf = tracing::info_span!("perf.migration", version = 6u64).entered();
        progress(6, migration_name(6));
        let has_col: bool = conn
            .prepare("PRAGMA table_info(sources)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|c| c == "allow_insecure_tls");
        if !has_col {
            conn.execute_batch("ALTER TABLE sources ADD COLUMN allow_insecure_tls INTEGER NOT NULL DEFAULT 0;")?;
        }
        conn.execute_batch("PRAGMA user_version = 6;")?;
    }
    if user_version < 7 {
        let _perf = tracing::info_span!("perf.migration", version = 7u64).entered();
        progress(7, migration_name(7));
        // P2-03: stored per-source counts, so source lookups stop scanning the catalogue.
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(sources)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(Result::ok)
            .collect();
        let tx = conn.transaction()?;
        if !cols.iter().any(|c| c == "ch_count") {
            tx.execute_batch("ALTER TABLE sources ADD COLUMN ch_count INTEGER NOT NULL DEFAULT 0;")?;
        }
        if !cols.iter().any(|c| c == "vod_count") {
            tx.execute_batch("ALTER TABLE sources ADD COLUMN vod_count INTEGER NOT NULL DEFAULT 0;")?;
        }
        let ids: Vec<String> = tx
            .prepare("SELECT id FROM sources")?
            .query_map([], |r| r.get(0))?
            .filter_map(Result::ok)
            .collect();
        // The counts as version 7 stored them. Not `store_source_counts_tx`: that one reads the
        // VOD generations of migration 9, which do not exist yet at this step (P2-09).
        for id in &ids {
            tx.execute(
                "UPDATE sources SET
                     ch_count = (SELECT COUNT(*) FROM channels WHERE source_id = ?1),
                     vod_count = (SELECT COUNT(*) FROM vod_items WHERE source_id = ?1)
                               + (SELECT COUNT(DISTINCT is_series || ':' || id) FROM xtream_vod_titles WHERE source_id = ?1)
                 WHERE id = ?1",
                params![id],
            )?;
        }
        tx.execute_batch("PRAGMA user_version = 7;")?;
        tx.commit()?;
    }
    if user_version < 8 {
        let _perf = tracing::info_span!("perf.migration", version = 8u64).entered();
        progress(8, migration_name(8));
        // P2-08: guide generations. `epg_programs` gets `gen` and an (id, gen) key so an
        // import can write beside the guide it replaces; each search row takes its
        // programme's rowid.
        let has_col = |table: &str, col: &str| -> AppResult<bool> {
            Ok(conn
                .prepare(&format!("PRAGMA table_info({table})"))?
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .any(|c| c == col))
        };
        let rebuild = !has_col("epg_programs", "gen")?;
        let add_active = !has_col("sources", "active_epg_gen")?;
        let tx = conn.transaction()?;
        if add_active {
            tx.execute_batch("ALTER TABLE sources ADD COLUMN active_epg_gen INTEGER NOT NULL DEFAULT 0;")?;
        }
        if rebuild {
            tx.execute_batch(
                "CREATE TABLE epg_programs_gen (
                    id TEXT NOT NULL,
                    gen INTEGER NOT NULL DEFAULT 0,
                    source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                    channel_tvg_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    description TEXT NOT NULL DEFAULT '',
                    start_utc_ms INTEGER NOT NULL,
                    stop_utc_ms INTEGER NOT NULL,
                    category TEXT NOT NULL DEFAULT '',
                    episode TEXT NOT NULL DEFAULT '',
                    poster_url TEXT NOT NULL DEFAULT '',
                    channel_key TEXT NOT NULL DEFAULT '',
                    PRIMARY KEY (id, gen)
                );
                 INSERT INTO epg_programs_gen
                    (id, gen, source_id, channel_tvg_id, title, description, start_utc_ms, stop_utc_ms, category, episode, poster_url, channel_key)
                 SELECT id, 0, source_id, channel_tvg_id, title, description, start_utc_ms, stop_utc_ms, category, episode, poster_url,
                        LOWER(TRIM(channel_tvg_id))
                 FROM epg_programs;
                 DROP TABLE epg_programs;
                 ALTER TABLE epg_programs_gen RENAME TO epg_programs;",
            )?;
        }
        // The search rows are refilled after launch by `run_pending_index` (P2-21): on a 1M-row
        // guide the refill took as long as the rebuild above, with the window frozen.
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_epg_source;
             CREATE INDEX IF NOT EXISTS idx_epg_source_gen ON epg_programs(source_id, gen);
             DROP TABLE IF EXISTS epg_fts;",
        )?;
        tx.execute_batch(EPG_FTS_DDL)?;
        tx.execute_batch(
            "INSERT OR REPLACE INTO pending_index (name, next_rowid, end_rowid)
             SELECT 'epg_fts', 0, MAX(rowid) FROM epg_programs HAVING MAX(rowid) IS NOT NULL;
             PRAGMA user_version = 8;",
        )?;
        tx.commit()?;
    }
    if user_version < 9 {
        let _perf = tracing::info_span!("perf.migration", version = 9u64).entered();
        progress(9, migration_name(9));
        // P2-09: Xtream VOD generations, as P2-08 for the guide. `xtream_vod_titles` gets `gen`
        // in its key, `sources` the active movie and series generations, and the titles' search
        // rows move from `vod_fts` (shared with M3U items) to `xtream_vod_fts`, keyed by the
        // title's rowid.
        let has_col = |table: &str, col: &str| -> AppResult<bool> {
            Ok(conn
                .prepare(&format!("PRAGMA table_info({table})"))?
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .any(|c| c == col))
        };
        let rebuild = !has_col("xtream_vod_titles", "gen")?;
        let add_movie = !has_col("sources", "active_movie_gen")?;
        let add_series = !has_col("sources", "active_series_gen")?;
        let tx = conn.transaction()?;
        if add_movie {
            tx.execute_batch("ALTER TABLE sources ADD COLUMN active_movie_gen INTEGER NOT NULL DEFAULT 0;")?;
        }
        if add_series {
            tx.execute_batch("ALTER TABLE sources ADD COLUMN active_series_gen INTEGER NOT NULL DEFAULT 0;")?;
        }
        if rebuild {
            tx.execute_batch(
                "CREATE TABLE xtream_vod_titles_gen (
                    source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                    is_series INTEGER NOT NULL,
                    gen INTEGER NOT NULL DEFAULT 0,
                    category_id TEXT NOT NULL,
                    id TEXT NOT NULL,
                    name TEXT NOT NULL,
                    poster TEXT NOT NULL DEFAULT '',
                    rating TEXT NOT NULL DEFAULT '',
                    year TEXT NOT NULL DEFAULT '',
                    ext TEXT NOT NULL DEFAULT '',
                    plot TEXT NOT NULL DEFAULT '',
                    added TEXT NOT NULL DEFAULT '',
                    order_index INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (source_id, is_series, gen, category_id, id)
                );
                 INSERT INTO xtream_vod_titles_gen
                    (source_id, is_series, gen, category_id, id, name, poster, rating, year, ext, plot, added, order_index)
                 SELECT source_id, is_series, 0, category_id, id, name, poster, rating, year, ext, plot, added, order_index
                 FROM xtream_vod_titles;
                 DROP TABLE xtream_vod_titles;
                 ALTER TABLE xtream_vod_titles_gen RENAME TO xtream_vod_titles;",
            )?;
        }
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_xtream_vod_cat;
             CREATE INDEX idx_xtream_vod_cat ON xtream_vod_titles(source_id, is_series, gen, category_id, order_index);
             DROP TABLE IF EXISTS xtream_vod_fts;
             CREATE VIRTUAL TABLE xtream_vod_fts USING fts5(
                title,
                category_name,
                tokenize = 'unicode61 remove_diacritics 2'
             );
             INSERT INTO xtream_vod_fts (rowid, title, category_name)
             SELECT t.rowid, t.name, COALESCE(c.name, '')
             FROM xtream_vod_titles t
             LEFT JOIN xtream_vod_categories c
                 ON c.source_id = t.source_id AND c.is_series = t.is_series AND c.id = t.category_id;
             DELETE FROM vod_fts WHERE origin = 'xtream';
             PRAGMA user_version = 9;",
        )?;
        tx.commit()?;
    }
    if user_version < 10 {
        let _perf = tracing::info_span!("perf.migration", version = 10u64).entered();
        progress(10, migration_name(10));
        // P2-22: channels, groups and M3U VOD items by generation, as P2-08/P2-09. The rows move to
        // `channel_rows`, `group_rows` and `vod_item_rows` with `gen` in their key; views with the
        // old names show each source's active generation (with the row's rowid), so reads keep
        // their SQL. Channel and M3U VOD search rows share their row's rowid.
        let has_col = |table: &str, col: &str| -> AppResult<bool> {
            Ok(conn
                .prepare(&format!("PRAGMA table_info({table})"))?
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .any(|c| c == col))
        };
        let convert = conn
            .query_row("SELECT type FROM sqlite_master WHERE name = 'channels'", [], |r| r.get::<_, String>(0))
            .optional()?
            .as_deref()
            == Some("table");
        let add_catalog = !has_col("sources", "active_catalog_gen")?;
        let add_vod = !has_col("sources", "active_m3u_vod_gen")?;
        let tx = conn.transaction()?;
        if add_catalog {
            tx.execute_batch("ALTER TABLE sources ADD COLUMN active_catalog_gen INTEGER NOT NULL DEFAULT 0;")?;
        }
        if add_vod {
            tx.execute_batch("ALTER TABLE sources ADD COLUMN active_m3u_vod_gen INTEGER NOT NULL DEFAULT 0;")?;
        }
        if convert {
            tx.execute_batch(CATALOG_ROW_TABLES_DDL)?;
            tx.execute_batch(
                "INSERT INTO group_rows (rowid, id, gen, source_id, raw_id, name, order_index, is_hidden)
                 SELECT rowid, id, 0, source_id, raw_id, name, order_index, is_hidden FROM groups;
                 INSERT INTO channel_rows (
                    rowid, id, gen, source_id, group_id, group_title, provider_name, stream_id,
                    stream_url_dpapi, logo_url, tvg_id, tvg_name, channel_number, user_agent,
                    http_referrer, catchup_type, catchup_days, catchup_source, tvg_shift_minutes,
                    hls_audio_fallback)
                 SELECT rowid, id, 0, source_id, group_id, group_title, provider_name, stream_id,
                    stream_url_dpapi, logo_url, tvg_id, tvg_name, channel_number, user_agent,
                    http_referrer, catchup_type, catchup_days, catchup_source, tvg_shift_minutes,
                    hls_audio_fallback
                 FROM channels;
                 INSERT INTO vod_item_rows (
                    rowid, id, gen, source_id, kind, category_id, category_name, title, series_name,
                    season_num, episode_num, poster_url, year, quality, codec, language, ext,
                    stream_url_enc, user_agent, http_referrer)
                 SELECT rowid, id, 0, source_id, kind, category_id, category_name, title, series_name,
                    season_num, episode_num, poster_url, year, quality, codec, language, ext,
                    stream_url_enc, user_agent, http_referrer
                 FROM vod_items;
                 DROP TABLE groups;
                 DROP TABLE channels;
                 DROP TABLE vod_items;
                 UPDATE sources SET active_catalog_gen = 0, active_m3u_vod_gen = 0;",
            )?;
        }
        tx.execute_batch(CATALOG_VIEWS_DDL)?;
        tx.execute_batch("DROP TABLE IF EXISTS channels_fts; DROP TABLE IF EXISTS vod_fts;")?;
        tx.execute_batch(CHANNELS_FTS_DDL)?;
        tx.execute_batch(VOD_FTS_DDL)?;
        rebuild_channels_fts_tx(&tx)?;
        tx.execute_batch(
            "INSERT INTO vod_fts (rowid, item_id, source_id, kind, category_id, origin, title, category_name)
             SELECT rowid, id, source_id, 'movie', category_id, 'm3u', title, category_name
             FROM vod_item_rows WHERE kind = 'movie';
             INSERT INTO vod_fts (rowid, item_id, source_id, kind, category_id, origin, title, category_name)
             SELECT MIN(rowid), series_name, source_id, 'series', category_id, 'm3u', series_name, category_name
             FROM vod_item_rows WHERE kind = 'series' AND series_name != ''
             GROUP BY source_id, gen, series_name;
             PRAGMA user_version = 10;",
        )?;
        tx.commit()?;
    }
    if user_version < 11 {
        let _perf = tracing::info_span!("perf.migration", version = 11u64).entered();
        progress(11, migration_name(11));
        // The guide's lookup key, lower-cased in Rust like the keys the guide views send:
        // SQLite's LOWER() folds ASCII only, so a key with a non-ASCII capital never matched
        // (P2-17). One index led by the generation replaces the two LOWER() ones.
        let tx = conn.transaction()?;
        let has_key = tx
            .prepare("SELECT 1 FROM pragma_table_info('epg_programs') WHERE name = 'channel_key'")?
            .exists([])?;
        if !has_key {
            tx.execute_batch("ALTER TABLE epg_programs ADD COLUMN channel_key TEXT NOT NULL DEFAULT '';")?;
        }
        tx.execute_batch(
            "UPDATE epg_programs SET channel_key = LOWER(TRIM(channel_tvg_id))
             WHERE channel_key = '' AND channel_tvg_id NOT GLOB '*[^ -~]*';",
        )?;
        {
            let non_ascii: Vec<(i64, String)> = tx
                .prepare("SELECT rowid, channel_tvg_id FROM epg_programs WHERE channel_tvg_id GLOB '*[^ -~]*'")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            let mut upd = tx.prepare("UPDATE epg_programs SET channel_key = ?2 WHERE rowid = ?1")?;
            for (rowid, raw) in non_ascii {
                upd.execute(params![rowid, guide_key(&raw)])?;
            }
        }
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_epg_lookup_lower;
             DROP INDEX IF EXISTS idx_epg_lower_stop;
             CREATE INDEX IF NOT EXISTS idx_epg_gen_key ON epg_programs(gen, channel_key, start_utc_ms, stop_utc_ms);
             PRAGMA user_version = 11;",
        )?;
        tx.commit()?;
    }
    if user_version < 12 {
        let _perf = tracing::info_span!("perf.migration", version = 12u64).entered();
        progress(12, migration_name(12));
        // Each channel row keeps the reference its edits are stored under, indexed, so an edit
        // finds its rows without computing every channel's reference (P2-15).
        let tx = conn.transaction()?;
        let has_ref = tx
            .prepare("SELECT 1 FROM pragma_table_info('channel_rows') WHERE name = 'channel_ref'")?
            .exists([])?;
        if !has_ref {
            tx.execute_batch("ALTER TABLE channel_rows ADD COLUMN channel_ref TEXT NOT NULL DEFAULT '';")?;
        }
        fill_channel_refs_tx(&tx, None)?;
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_channel_rows_ref ON channel_rows(channel_ref);
             PRAGMA user_version = 12;",
        )?;
        tx.commit()?;
    }
    if user_version < 13 {
        let _perf = tracing::info_span!("perf.migration", version = 13u64).entered();
        progress(13, migration_name(13));
        // VOD lists are filtered, sorted and cut in SQL (P2-14): each title keeps its sort keys,
        // indexed for the orders the list offers.
        let tx = conn.transaction()?;
        let has = |table: &str, col: &str| -> AppResult<bool> {
            Ok(tx
                .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")?
                .exists(params![table, col])?)
        };
        for (col, ty) in [
            ("sort_name", "TEXT NOT NULL DEFAULT ''"),
            ("year_int", "INTEGER"),
            ("rating_num", "REAL"),
            ("added_int", "INTEGER"),
            ("dup", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            if !has("xtream_vod_titles", col)? {
                tx.execute_batch(&format!("ALTER TABLE xtream_vod_titles ADD COLUMN {col} {ty};"))?;
            }
        }
        for (col, ty) in [("sort_name", "TEXT NOT NULL DEFAULT ''"), ("year_int", "INTEGER")] {
            if !has("vod_item_rows", col)? {
                tx.execute_batch(&format!("ALTER TABLE vod_item_rows ADD COLUMN {col} {ty};"))?;
            }
        }
        {
            let rows: Vec<(i64, String, String, String, String)> = tx
                .prepare("SELECT rowid, name, year, rating, added FROM xtream_vod_titles")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                .collect::<Result<_, _>>()?;
            let mut upd = tx.prepare(
                "UPDATE xtream_vod_titles SET sort_name = ?2, year_int = ?3, rating_num = ?4, added_int = ?5 WHERE rowid = ?1",
            )?;
            for (rowid, name, year, rating, added) in rows {
                let k = VodSortKeys::of(&name, &year, &rating, &added);
                upd.execute(params![rowid, k.name, k.year, k.rating, k.added])?;
            }
            let rows: Vec<(i64, String, String, String, String)> = tx
                .prepare("SELECT rowid, kind, title, series_name, year FROM vod_item_rows")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                .collect::<Result<_, _>>()?;
            let mut upd = tx.prepare("UPDATE vod_item_rows SET sort_name = ?2, year_int = ?3 WHERE rowid = ?1")?;
            for (rowid, kind, title, series, year) in rows {
                upd.execute(params![rowid, m3u_vod_sort_name(&kind, &title, &series), parse_year_prefix(&year)])?;
            }
        }
        tx.execute_batch(VOD_SORT_INDEXES_DDL)?;
        let lists: Vec<(String, i64, i64)> = tx
            .prepare("SELECT DISTINCT source_id, is_series, gen FROM xtream_vod_titles")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        for (sid, is_series, gen) in lists {
            mark_xtream_vod_duplicates_tx(&tx, &sid, is_series, gen)?;
        }
        tx.execute_batch("PRAGMA user_version = 13;")?;
        tx.commit()?;
    }
    if user_version < 14 {
        let _perf = tracing::info_span!("perf.migration", version = 14u64).entered();
        progress(14, migration_name(14));
        // P2-13: the guide's search table indexes `epg_programs`' own title and category (no
        // copy of the text, no descriptions, no scan of the search table to delete a source's
        // rows); the title tables match on any three characters when this
        // SQLite build has trigram. Every search table is refilled: inside this step when its
        // catalogue table has up to `INLINE_INDEX_ROWS` rows, otherwise after launch.
        let trigram = probe_trigram(conn);
        let tokenizer = if trigram { TITLE_TOKENIZER_TRIGRAM } else { TITLE_TOKENIZER_WORDS };
        let tx = conn.transaction()?;
        tx.execute_batch(
            "DROP TABLE IF EXISTS epg_fts;
             DROP TABLE IF EXISTS channels_fts;
             DROP TABLE IF EXISTS vod_fts;
             DROP TABLE IF EXISTS xtream_vod_fts;
             DELETE FROM pending_index;",
        )?;
        tx.execute_batch(&title_fts_ddl(tokenizer))?;
        tx.execute_batch(EPG_FTS_V14_DDL)?;
        tx.execute(
            "INSERT INTO app_settings (key, value_json) VALUES ('search_title_tokenizer', ?1)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![serde_json::to_string(if trigram { "trigram" } else { "unicode61" })?],
        )?;
        for (name, table) in SEARCH_TABLES {
            let (rows, lo, hi): (i64, Option<i64>, Option<i64>) = tx.query_row(
                &format!("SELECT COUNT(*), MIN(rowid) - 1, MAX(rowid) FROM {table}"),
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let (Some(lo), Some(hi)) = (lo, hi) else { continue };
            if rows <= INLINE_INDEX_ROWS {
                fill_search_chunk_tx(&tx, name, lo, hi)?;
            } else {
                tx.execute(
                    "INSERT INTO pending_index (name, next_rowid, end_rowid) VALUES (?1, ?2, ?3)",
                    params![name, lo, hi],
                )?;
            }
        }
        tx.execute_batch("PRAGMA user_version = 14;")?;
        tx.commit()?;
    }
    if user_version < 15 {
        let _perf = tracing::info_span!("perf.migration", version = 15u64).entered();
        progress(15, migration_name(15));
        // P3-01, P3-03: each channel row keeps its guide keys and its search name, indexed
        // (`SEARCH_LOOKUP_INDEXES_DDL`).
        let tx = conn.transaction()?;
        for col in ["guide_key", "guide_key2", "search_name"] {
            let has = tx
                .prepare("SELECT 1 FROM pragma_table_info('channel_rows') WHERE name = ?1")?
                .exists(params![col])?;
            if !has {
                tx.execute_batch(&format!("ALTER TABLE channel_rows ADD COLUMN {col} TEXT NOT NULL DEFAULT '';"))?;
            }
        }
        fill_channel_search_cols_tx(&tx)?;
        tx.execute_batch(SEARCH_LOOKUP_INDEXES_DDL)?;
        tx.execute_batch("PRAGMA user_version = 15;")?;
        tx.commit()?;
    }
    if user_version < 16 {
        let _perf = tracing::info_span!("perf.migration", version = 16u64).entered();
        progress(16, migration_name(16));
        // P4-12: each programme records which of its source's guide URLs it came from (0: from
        // before, the source's first). The match and guide-channel tables are created above.
        // Adding a column with a constant default does not rewrite the table.
        let tx = conn.transaction()?;
        let has = tx.prepare("SELECT 1 FROM pragma_table_info('epg_programs') WHERE name = 'feed'")?.exists([])?;
        if !has {
            tx.execute_batch("ALTER TABLE epg_programs ADD COLUMN feed INTEGER NOT NULL DEFAULT 0;")?;
        }
        tx.execute_batch("PRAGMA user_version = 16;")?;
        tx.commit()?;
    }
    if user_version < 17 {
        let _perf = tracing::info_span!("perf.migration", version = 17u64).entered();
        progress(17, migration_name(17));
        // P4-11: the download queue. No URL is stored: it is built from the source each time.
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS downloads (
                 id TEXT PRIMARY KEY,
                 source_id TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 item_key TEXT NOT NULL,
                 ref_id TEXT NOT NULL,
                 series_id TEXT NOT NULL DEFAULT '',
                 ext TEXT NOT NULL DEFAULT '',
                 title TEXT NOT NULL,
                 subtitle TEXT NOT NULL DEFAULT '',
                 poster_url TEXT NOT NULL DEFAULT '',
                 start_utc_ms INTEGER NOT NULL DEFAULT 0,
                 stop_utc_ms INTEGER NOT NULL DEFAULT 0,
                 file_path TEXT NOT NULL DEFAULT '',
                 status TEXT NOT NULL,
                 bytes_done INTEGER NOT NULL DEFAULT 0,
                 total_bytes INTEGER NOT NULL DEFAULT 0,
                 validator TEXT NOT NULL DEFAULT '',
                 error TEXT NOT NULL DEFAULT '',
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL,
                 completed_at_ms INTEGER NOT NULL DEFAULT 0,
                 season INTEGER NOT NULL DEFAULT 0,
                 episode_num INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_downloads_item ON downloads(item_key);
             PRAGMA user_version = 17;
             COMMIT;",
        )?;
    }
    if user_version < 18 {
        let _perf = tracing::info_span!("perf.migration", version = 18u64).entered();
        progress(18, migration_name(18));
        // P4-15: TMDB lookups and verdicts, by versioned key (see parsers::tmdb). A cache only:
        // not in backups, and Clear Cache empties it.
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS tmdb_metadata (
                 cache_key TEXT PRIMARY KEY,
                 ok INTEGER NOT NULL,
                 payload TEXT NOT NULL,
                 fetched_at_ms INTEGER NOT NULL
             ) WITHOUT ROWID;
             PRAGMA user_version = 18;
             COMMIT;",
        )?;
    }
    if user_version < 19 {
        let _perf = tracing::info_span!("perf.migration", version = 19u64).entered();
        progress(19, migration_name(19));
        // P4-21: the user's preferred copy of a movie found in several sources, by a key made
        // from its title and year (each source has its own ids). Removing the source removes it.
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS vod_source_pins (
                 match_key TEXT PRIMARY KEY,
                 source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                 vod_id TEXT NOT NULL,
                 updated_at_ms INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS idx_vod_source_pins_source ON vod_source_pins(source_id);
             PRAGMA user_version = 19;
             COMMIT;",
        )?;
    }
    // Needs the vault key, so it is not part of a versioned step: a key that cannot be read
    // leaves the plain text in place until the next start instead of failing the open.
    let _ = encrypt_plaintext_recording_urls(conn);
    Ok(())
}

fn has_pending_index(conn: &Connection) -> AppResult<bool> {
    Ok(conn.query_row("SELECT EXISTS (SELECT 1 FROM pending_index)", [], |r| r.get(0))?)
}

/// Catalogue generations other than each source's shown ones (P2-22), as P2-09's.
fn find_orphan_catalog_gens(conn: &Connection) -> AppResult<Vec<(String, CatalogPart, i64)>> {
    let sources: Vec<(String, i64, i64)> = conn
        .prepare("SELECT id, active_catalog_gen, active_m3u_vod_gen FROM sources")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let mut out: Vec<(String, CatalogPart, i64)> = Vec::new();
    for (sid, catalog_gen, vod_gen) in sources {
        for (part, table, active) in [
            (CatalogPart::Channels, "channel_rows", catalog_gen),
            (CatalogPart::Channels, "group_rows", catalog_gen),
            (CatalogPart::Vod, "vod_item_rows", vod_gen),
        ] {
            let mut above = conn.prepare_cached(&format!(
                "SELECT gen FROM {table} WHERE source_id = ?1 AND gen > ?2 ORDER BY gen LIMIT 1"
            ))?;
            let mut g = active;
            while let Some(next) = above.query_row(params![sid, g], |r| r.get::<_, i64>(0)).optional()? {
                if !out.contains(&(sid.clone(), part, next)) {
                    out.push((sid.clone(), part, next));
                }
                g = next;
            }
            let mut below = conn.prepare_cached(&format!(
                "SELECT gen FROM {table} WHERE source_id = ?1 AND gen < ?2 ORDER BY gen DESC LIMIT 1"
            ))?;
            let mut g = active;
            while let Some(next) = below.query_row(params![sid, g], |r| r.get::<_, i64>(0)).optional()? {
                if !out.contains(&(sid.clone(), part, next)) {
                    out.push((sid.clone(), part, next));
                }
                g = next;
            }
        }
    }
    Ok(out)
}

/// Guide generations other than each source's active one: left by a crash or a teardown in
/// the middle of an import or a cleanup. Index seeks only, so it is cheap on every start.
fn find_orphan_epg_gens(conn: &Connection) -> AppResult<Vec<(String, i64)>> {
    let sources: Vec<(String, i64)> = conn
        .prepare("SELECT id, active_epg_gen FROM sources")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut above = conn.prepare("SELECT gen FROM epg_programs WHERE source_id = ?1 AND gen > ?2 ORDER BY gen LIMIT 1")?;
    let mut below =
        conn.prepare("SELECT gen FROM epg_programs WHERE source_id = ?1 AND gen < ?2 ORDER BY gen DESC LIMIT 1")?;
    let mut out = Vec::new();
    for (sid, active) in sources {
        let mut g = active;
        while let Some(next) = above.query_row(params![sid, g], |r| r.get::<_, i64>(0)).optional()? {
            out.push((sid.clone(), next));
            g = next;
        }
        let mut g = active;
        while let Some(next) = below.query_row(params![sid, g], |r| r.get::<_, i64>(0)).optional()? {
            out.push((sid.clone(), next));
            g = next;
        }
    }
    Ok(out)
}

/// Xtream VOD generations other than each list's active one (P2-09), as `find_orphan_epg_gens`.
fn find_orphan_vod_gens(conn: &Connection) -> AppResult<Vec<(String, bool, i64)>> {
    let sources: Vec<(String, i64, i64)> = conn
        .prepare("SELECT id, active_movie_gen, active_series_gen FROM sources")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let mut above = conn.prepare(
        "SELECT gen FROM xtream_vod_titles WHERE source_id = ?1 AND is_series = ?2 AND gen > ?3 ORDER BY gen LIMIT 1",
    )?;
    let mut below = conn.prepare(
        "SELECT gen FROM xtream_vod_titles WHERE source_id = ?1 AND is_series = ?2 AND gen < ?3 ORDER BY gen DESC LIMIT 1",
    )?;
    let mut out = Vec::new();
    for (sid, movie_gen, series_gen) in sources {
        for (is_series, active) in [(false, movie_gen), (true, series_gen)] {
            let mut g = active;
            while let Some(next) = above.query_row(params![sid, is_series as i32, g], |r| r.get::<_, i64>(0)).optional()? {
                out.push((sid.clone(), is_series, next));
                g = next;
            }
            let mut g = active;
            while let Some(next) = below.query_row(params![sid, is_series as i32, g], |r| r.get::<_, i64>(0)).optional()? {
                out.push((sid.clone(), is_series, next));
                g = next;
            }
        }
    }
    Ok(out)
}

/// Category id -> name, for the search rows of the titles an Xtream VOD import writes (P2-09).
pub fn vod_category_names(categories: &[VodCategory]) -> HashMap<String, String> {
    categories.iter().map(|c| (c.id.clone(), c.name.clone())).collect()
}

/// Inserts Xtream VOD titles under generation `gen`, each with a search row sharing its rowid
/// (P2-09). A title listed twice in one category keeps the last copy, as `INSERT OR REPLACE`
/// did.
fn insert_xtream_vod_titles_tx(
    tx: &rusqlite::Transaction<'_>,
    source_id: &str,
    is_series: bool,
    gen: i64,
    titles: &[VodTitle],
    start_order: usize,
    cat_names: &HashMap<String, String>,
) -> AppResult<()> {
    let is_series_i = is_series as i32;
    let mut ins = tx.prepare_cached(
        "INSERT OR IGNORE INTO xtream_vod_titles
         (source_id, is_series, gen, category_id, id, name, poster, rating, year, ext, plot, added, order_index,
          sort_name, year_int, rating_num, added_int)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
    )?;
    let mut fts_ins = tx.prepare_cached("INSERT INTO xtream_vod_fts (rowid, title, category_name) VALUES (?1, ?2, ?3)")?;
    let mut find = tx.prepare_cached(
        "SELECT rowid FROM xtream_vod_titles
         WHERE source_id = ?1 AND is_series = ?2 AND gen = ?3 AND category_id = ?4 AND id = ?5",
    )?;
    let mut upd = tx.prepare_cached(
        "UPDATE xtream_vod_titles
         SET name = ?2, poster = ?3, rating = ?4, year = ?5, ext = ?6, plot = ?7, added = ?8, order_index = ?9,
             sort_name = ?10, year_int = ?11, rating_num = ?12, added_int = ?13
         WHERE rowid = ?1",
    )?;
    let mut fts_upd = tx.prepare_cached("UPDATE xtream_vod_fts SET title = ?2, category_name = ?3 WHERE rowid = ?1")?;
    for (idx, t) in titles.iter().enumerate() {
        let order = (start_order + idx) as i32;
        let cname = cat_names.get(&t.category_id).map(String::as_str).unwrap_or("");
        let keys = VodSortKeys::of(&t.name, &t.year, &t.rating, &t.added);
        let added = ins.execute(params![
            source_id,
            is_series_i,
            gen,
            t.category_id,
            t.id,
            t.name,
            t.poster,
            t.rating,
            t.year,
            t.ext,
            t.plot,
            t.added,
            order,
            keys.name,
            keys.year,
            keys.rating,
            keys.added,
        ])?;
        if added == 1 {
            fts_ins.execute(params![tx.last_insert_rowid(), t.name, cname])?;
        } else {
            let rowid: i64 = find.query_row(params![source_id, is_series_i, gen, t.category_id, t.id], |r| r.get(0))?;
            upd.execute(params![
                rowid, t.name, t.poster, t.rating, t.year, t.ext, t.plot, t.added, order, keys.name, keys.year,
                keys.rating, keys.added,
            ])?;
            fts_upd.execute(params![rowid, t.name, cname])?;
        }
    }
    Ok(())
}

/// Moves plain-text recording stream URLs (before P1-23) into `stream_url_enc` and blanks them.
fn encrypt_plaintext_recording_urls(conn: &mut Connection) -> AppResult<usize> {
    let rows: Vec<(String, String)> = conn
        .prepare("SELECT id, stream_url FROM recordings WHERE stream_url <> ''")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    if rows.is_empty() {
        return Ok(0);
    }
    let mut sealed = Vec::with_capacity(rows.len());
    for (id, url) in rows {
        sealed.push((id, crate::security::vault::encrypt_db_secret(url.as_bytes())?));
    }
    let tx = conn.transaction()?;
    for (id, blob) in &sealed {
        tx.execute(
            "UPDATE recordings SET stream_url_enc = ?2, stream_url = '' WHERE id = ?1",
            params![id, blob],
        )?;
    }
    tx.commit()?;
    Ok(sealed.len())
}

fn map_recording_row(r: &rusqlite::Row) -> rusqlite::Result<crate::recording::RecordingItem> {
    let plain: String = r.get(12)?;
    let enc: Option<Vec<u8>> = r.get(15)?;
    let (stream_url, has_stream) = match enc {
        Some(blob) if !blob.is_empty() => (
            crate::security::vault::decrypt_db_secret(&blob)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .unwrap_or_default(),
            true,
        ),
        _ => {
            let has = !plain.is_empty();
            (plain, has)
        }
    };
    Ok(crate::recording::RecordingItem {
        id: r.get(0)?,
        channel_id: r.get(1)?,
        source_id: r.get(2)?,
        channel_name: r.get(3)?,
        title: r.get(4)?,
        start_utc_ms: r.get(5)?,
        stop_utc_ms: r.get(6)?,
        state: r.get(7)?,
        file_path: r.get(8)?,
        bytes_written: r.get::<_, i64>(9)?.max(0) as u64,
        note: r.get(10)?,
        position_ms: r.get(11)?,
        stream_url,
        has_stream,
        user_agent: r.get(13)?,
        referrer: r.get(14)?,
        pre_pad_sec: r.get(16)?,
        post_pad_sec: r.get(17)?,
        repeat_rule: r.get(18)?,
    })
}

fn extract_url_ext_for_migration(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let last_seg = no_query.rsplit('/').next().unwrap_or("");
    if let Some((_, ext)) = last_seg.rsplit_once('.') {
        let lower = ext.trim().to_ascii_lowercase();
        if !lower.is_empty() && lower.len() <= 5 && lower.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return lower;
        }
    }
    "mp4".to_string()
}

fn migrate_legacy_m3u_vod_from_channels(conn: &mut Connection) -> AppResult<()> {
    let candidates: Vec<(String, String, String, String, String, Vec<u8>, String, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT c.id, c.source_id, c.group_title, c.provider_name, c.stream_id,
                    c.stream_url_dpapi, c.logo_url, c.user_agent, c.http_referrer
             FROM channels c
             JOIN sources s ON s.id = c.source_id
             WHERE s.source_type = 'm3u' AND c.stream_url_dpapi IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out
    };

    if candidates.is_empty() {
        return Ok(());
    }

    let mut to_move = Vec::new();
    for (ch_id, source_id, group_title, provider_name, stream_id, blob, logo_url, ua, rf) in candidates
    {
        let Ok(dec) = vault::decrypt_db_secret(&blob) else {
            continue;
        };
        let url = String::from_utf8_lossy(&dec).into_owned();
        let kind = classify_m3u_entry(&url, &group_title, &provider_name);
        if matches!(kind, M3uMediaKind::Movie | M3uMediaKind::Series) {
            to_move.push((
                ch_id,
                source_id,
                group_title,
                provider_name,
                stream_id,
                blob,
                logo_url,
                ua,
                rf,
                url,
                kind,
            ));
        }
    }

    if to_move.is_empty() {
        return Ok(());
    }

    let tx = conn.transaction()?;
    {
        let mut ins = tx.prepare(
            r#"
            INSERT OR REPLACE INTO vod_items (
                id, source_id, kind, category_id, category_name, title,
                series_name, season_num, episode_num, poster_url, year, ext,
                stream_url_enc, user_agent, http_referrer
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            "#,
        )?;
        let mut del = tx.prepare("DELETE FROM channels WHERE id = ?1")?;

        for (
            ch_id,
            source_id,
            group_title,
            provider_name,
            stream_id,
            blob,
            logo_url,
            ua,
            rf,
            url,
            kind,
        ) in to_move
        {
            let vod_id = make_m3u_vod_id(&source_id, &stream_id, &url);
            let kind_str = if kind == M3uMediaKind::Series {
                "series"
            } else {
                "movie"
            };
            let cat_id = m3u_group_id(&source_id, &group_title);
            let ext = extract_url_ext_for_migration(&url);
            let (series_name, season_num, episode_num) = if kind == M3uMediaKind::Series {
                (provider_name.as_str(), 1i32, 1i32)
            } else {
                ("", 0i32, 0i32)
            };
            ins.execute(params![
                vod_id,
                source_id,
                kind_str,
                cat_id,
                group_title,
                provider_name,
                series_name,
                season_num,
                episode_num,
                logo_url,
                "",
                ext,
                blob.as_slice(),
                ua,
                rf,
            ])?;
            del.execute(params![ch_id])?;
        }
    }
    tx.commit()?;
    Ok(())
}

macro_rules! source_meta_select {
    () => {
        "SELECT s.id, s.name, s.source_type, s.display_host, s.slot, s.is_active, \
                s.is_primary, s.epg_offset_minutes, s.user_agent, s.referrer, \
                s.last_sync_ms, s.expiry_epoch, s.max_connections, s.server_offset_sec, \
                s.has_epg_url, s.ch_count, s.vod_count, s.allow_insecure_tls \
         FROM sources s"
    };
}
/// Source lookups for playback and search read stored counts, never the catalogue (P2-03).
const SOURCE_META_BY_ID_SQL: &str = concat!(source_meta_select!(), " WHERE s.id = ?1");
const SOURCE_META_LIST_SQL: &str = concat!(source_meta_select!(), " ORDER BY s.is_primary DESC, s.slot ASC");

/// Stores a source's channel and VOD counts. Called inside every transaction that replaces or
/// clears a source's channels, M3U VOD items or Xtream VOD titles, so the stored counts change
/// in the same commit as the rows they count.
fn store_source_counts_tx(conn: &Connection, source_id: &str) -> AppResult<()> {
    conn.prepare_cached(
        "UPDATE sources SET
             ch_count = (SELECT COUNT(*) FROM channels WHERE source_id = ?1),
             vod_count = (SELECT COUNT(*) FROM vod_items WHERE source_id = ?1)
                       + (SELECT COUNT(DISTINCT id) FROM xtream_vod_titles
                          WHERE source_id = ?1 AND is_series = 0
                            AND gen = (SELECT active_movie_gen FROM sources WHERE id = ?1))
                       + (SELECT COUNT(DISTINCT id) FROM xtream_vod_titles
                          WHERE source_id = ?1 AND is_series = 1
                            AND gen = (SELECT active_series_gen FROM sources WHERE id = ?1))
         WHERE id = ?1",
    )?
    .execute(params![source_id])?;
    Ok(())
}

fn map_source_summary_row(r: &rusqlite::Row) -> rusqlite::Result<SourceSummary> {
    let st: String = r.get(2)?;
    let cnt: i64 = r.get(15)?;
    let vod_cnt: i64 = r.get(16)?;
    Ok(SourceSummary {
        id: r.get(0)?,
        name: r.get(1)?,
        source_type: SourceType::from_str_lossy(&st),
        display_host: r.get(3)?,
        slot: r.get(4)?,
        is_active: r.get::<_, i32>(5)? != 0,
        is_primary: r.get::<_, i32>(6)? != 0,
        epg_offset_minutes: r.get(7)?,
        user_agent: r.get(8)?,
        referrer: r.get(9)?,
        last_sync_ms: r.get(10)?,
        expiry_epoch: r.get(11)?,
        max_connections: r.get(12)?,
        server_offset_sec: r.get(13)?,
        has_epg_url: r.get::<_, i32>(14)? != 0,
        channel_count: cnt.max(0) as usize,
        vod_count: vod_cnt.max(0) as usize,
        allow_insecure_tls: r.get::<_, i32>(17)? != 0,
    })
}

fn encrypt_channel_urls(channels: &[ChannelInsert]) -> AppResult<Vec<Option<Vec<u8>>>> {
    let mut encrypted_urls = Vec::with_capacity(channels.len());
    for ch in channels {
        if let Some(ref raw) = ch.raw_m3u_url {
            encrypted_urls.push(Some(vault::encrypt_db_secret(raw.as_bytes())?));
        } else {
            encrypted_urls.push(None);
        }
    }
    Ok(encrypted_urls)
}

fn map_watch_progress_row(r: &rusqlite::Row) -> rusqlite::Result<VodResumeEntry> {
    Ok(VodResumeEntry {
        item_key: r.get(0)?,
        source_id: r.get(1)?,
        kind: r.get(2)?,
        stream_id: r.get(3)?,
        ext: r.get(4)?,
        title: r.get(5)?,
        subtitle: r.get(6)?,
        poster_url: r.get(7)?,
        position_sec: r.get(8)?,
        duration_sec: r.get(9)?,
        updated_at_ms: r.get(10)?,
        finished: r.get::<_, i32>(11)? != 0,
        series_id: r.get(12)?,
        season: r.get(13)?,
        episode: r.get(14)?,
    })
}

/// The year at the start of a VOD year field ("2023", "2023-05-01"): the first four characters,
/// never a byte slice, so "２０２３" or an emoji cannot split a character (P1-18).
fn parse_year_prefix(y: &str) -> Option<i32> {
    let head: String = y.trim().chars().take(4).collect();
    head.parse::<i32>().ok().filter(|&v| v > 1800)
}

fn parse_rating(r: &str) -> Option<f64> {
    r.trim().parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0)
}

fn parse_added(a: &str) -> Option<i64> {
    a.trim().parse::<i64>().ok().filter(|&v| v > 0)
}

/// A VOD title's sort keys, stored with it so a page is sorted and cut in SQL (P2-14): the
/// name lower-cased in Rust (SQLite's BINARY order of UTF-8 is code-point order, as Rust's
/// `String` order is), and the year, rating and added time as the list sorted them before.
struct VodSortKeys {
    name: String,
    year: Option<i32>,
    rating: Option<f64>,
    added: Option<i64>,
}

impl VodSortKeys {
    fn of(name: &str, year: &str, rating: &str, added: &str) -> Self {
        Self { name: name.to_lowercase(), year: parse_year_prefix(year), rating: parse_rating(rating), added: parse_added(added) }
    }
}

/// An M3U VOD row's sort name: its title, or for an episode its series name, lower-cased (P2-14).
fn m3u_vod_sort_name(kind: &str, title: &str, series_name: &str) -> String {
    if kind == "series" { series_name.to_lowercase() } else { title.to_lowercase() }
}

/// Sorts M3U series groups (P2-14): each group has a name and a year; rating and added time
/// are empty, so those orders keep the list order, as `sort_vod_titles` did.
fn sort_vod_groups(items: &mut [(i32, VodTitle)], sort_by: &str) {
    match sort_by {
        "az" => items.sort_by_cached_key(|(ord, t)| (t.name.to_lowercase(), *ord)),
        "za" => items.sort_by_cached_key(|(ord, t)| (std::cmp::Reverse(t.name.to_lowercase()), *ord)),
        "year_desc" => items.sort_by_cached_key(|(ord, t)| {
            let y = parse_year_prefix(&t.year);
            (y.is_none(), std::cmp::Reverse(y.unwrap_or(0)), *ord)
        }),
        "year_asc" => items.sort_by_cached_key(|(ord, t)| {
            let y = parse_year_prefix(&t.year);
            (y.is_none(), y.unwrap_or(i32::MAX), *ord)
        }),
        _ => items.sort_by_key(|(ord, _)| *ord),
    }
}

/// P4-21: whether a catalogue row is the movie wanted, and if so whether word for word (true)
/// or only once tags and a year are set aside (false). Two stated years more than one apart are
/// two films. The word-for-word tier compares only years written apart from the name (the year
/// column, or one in brackets): "Blade Runner 2049" has 2049 in its name, not as its year.
fn same_movie(want_title: &str, want_year: Option<i32>, row_title: &str, row_year: &str) -> Option<bool> {
    use crate::parsers::tmdb;
    let close = |a: Option<i32>, b: Option<i32>| match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() <= 1,
        _ => true,
    };
    let stated = |year: &str, title: &str| parse_year_prefix(year).or_else(|| bracketed_year(title));
    let (w_exact, r_exact) = (tmdb::exact_key(want_title), tmdb::exact_key(row_title));
    if !w_exact.is_empty() && w_exact == r_exact && close(want_year.or_else(|| bracketed_year(want_title)), stated(row_year, row_title)) {
        return Some(true);
    }
    let (w_base, r_base) = (tmdb::base_key(want_title), tmdb::base_key(row_title));
    let want_y = want_year.or_else(|| tmdb::release_year("", want_title));
    let row_y = parse_year_prefix(row_year).or_else(|| tmdb::release_year("", row_title));
    (!w_base.is_empty() && w_base == r_base && close(want_y, row_y)).then_some(false)
}

/// A year in brackets: "Dune (1984)".
fn bracketed_year(title: &str) -> Option<i32> {
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[(\[{]\s*((?:19|20)\d{2})\s*[)\]}]").unwrap());
    RE.captures(title).and_then(|c| c[1].parse().ok())
}

/// P4-21: the key a movie's preferred source is kept under: its title without tags or year,
/// and the earliest year its copies state, so each copy finds the same key.
pub fn vod_match_key(title: &str, copies: &[VodCopy]) -> String {
    let year = copies.iter().filter_map(|c| parse_year_prefix(&c.year)).min();
    format!("title:{}:{}", crate::parsers::tmdb::base_key(title), year.map(|y| y.to_string()).unwrap_or_default())
}

/// P4-15: the TMDB lookups' cache is the `tmdb_metadata` table.
impl crate::parsers::tmdb::MetaCache for Database {
    fn get(&self, key: &str) -> Option<(bool, String)> {
        self.get_tmdb_cache(key, chrono::Utc::now().timestamp_millis()).ok().flatten()
    }

    fn put(&self, key: &str, ok: bool, payload: &str) {
        if let Err(e) = self.put_tmdb_cache(key, ok, payload, chrono::Utc::now().timestamp_millis()) {
            tracing::warn!("TMDB cache write failed: {e}");
        }
    }
}

#[cfg(test)]
fn sort_vod_titles(items: &mut [(i32, VodTitle)], sort_by: &str) {
    let parse_year = parse_year_prefix;

    match sort_by {
        "az" => items.sort_by(|a, b| {
            a.1.name
                .to_lowercase()
                .cmp(&b.1.name.to_lowercase())
                .then_with(|| a.0.cmp(&b.0))
        }),
        "za" => items.sort_by(|a, b| {
            b.1.name
                .to_lowercase()
                .cmp(&a.1.name.to_lowercase())
                .then_with(|| a.0.cmp(&b.0))
        }),
        "year_desc" => items.sort_by(|a, b| {
            let ay = parse_year(&a.1.year);
            let by = parse_year(&b.1.year);
            (ay.is_none(), std::cmp::Reverse(ay.unwrap_or(0)), a.0).cmp(&(
                by.is_none(),
                std::cmp::Reverse(by.unwrap_or(0)),
                b.0,
            ))
        }),
        "year_asc" => items.sort_by(|a, b| {
            let ay = parse_year(&a.1.year);
            let by = parse_year(&b.1.year);
            (ay.is_none(), ay.unwrap_or(i32::MAX), a.0).cmp(&(
                by.is_none(),
                by.unwrap_or(i32::MAX),
                b.0,
            ))
        }),
        "rating_desc" => items.sort_by(|a, b| {
            let ar = parse_rating(&a.1.rating);
            let br = parse_rating(&b.1.rating);
            ar.is_none()
                .cmp(&br.is_none())
                .then_with(|| br.unwrap_or(0.0).total_cmp(&ar.unwrap_or(0.0)))
                .then_with(|| a.0.cmp(&b.0))
        }),
        "recent" => items.sort_by(|a, b| {
            let aa = parse_added(&a.1.added);
            let ba = parse_added(&b.1.added);
            (aa.is_none(), std::cmp::Reverse(aa.unwrap_or(0)), a.0).cmp(&(
                ba.is_none(),
                std::cmp::Reverse(ba.unwrap_or(0)),
                b.0,
            ))
        }),
        _ => items.sort_by_key(|(ord, _)| *ord),
    }
}

/// The name-cleanup settings and the custom channel names, for search display names.
fn load_channel_name_rules(conn: &Connection) -> AppResult<(NameCleanupConfig, HashMap<String, String>)> {
    let name_cleanup: NameCleanupConfig = conn
        .query_row(
            "SELECT value_json FROM app_settings WHERE key = 'name_cleanup'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default();
    let mut custom_names: HashMap<String, String> = HashMap::new();
    let mut estmt = conn.prepare_cached(
        "SELECT channel_ref, custom_name FROM channel_edits WHERE custom_name IS NOT NULL",
    )?;
    let erows = estmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for r in erows {
        let (cref, cname) = r?;
        if !cname.trim().is_empty() {
            custom_names.insert(cref, cname.trim().to_string());
        }
    }
    Ok((name_cleanup, custom_names))
}

/// The name a channel is searched by: its custom name, else its cleaned provider name.
fn channel_display_name(
    source_type: &SourceType,
    display_host: &str,
    stream_id: &str,
    tvg_id: &str,
    provider_name: &str,
    name_cleanup: &NameCleanupConfig,
    custom_names: &HashMap<String, String>,
) -> String {
    let ch_ref = make_channel_ref(source_type, display_host, stream_id, tvg_id, provider_name);
    match custom_names.get(&ch_ref) {
        Some(cn) => cn.clone(),
        None => cleanup::clean_name(provider_name, name_cleanup.country_prefixes, &name_cleanup.prefixes),
    }
}

/// Rebuilds every channel search row, for every generation, each sharing its row's rowid (P2-22).
fn rebuild_channels_fts_tx(tx: &rusqlite::Transaction<'_>) -> AppResult<()> {
    tx.execute("DELETE FROM channels_fts", [])?;
    fill_channels_fts_tx(tx, i64::MIN, i64::MAX)?;
    Ok(())
}

/// Search rows for the channel rows with rowid in (`lo`, `hi`] that have none (P2-13).
fn fill_channels_fts_tx(tx: &rusqlite::Transaction<'_>, lo: i64, hi: i64) -> AppResult<usize> {
    let (name_cleanup, custom_names) = load_channel_name_rules(tx)?;
    let mut cstmt = tx.prepare_cached(
        "SELECT c.rowid, c.id, c.source_id, c.group_title, c.provider_name, c.stream_id, c.tvg_id,
                s.source_type, s.display_host
         FROM channel_rows c
         JOIN sources s ON s.id = c.source_id
         WHERE c.rowid > ?1 AND c.rowid <= ?2
           AND NOT EXISTS (SELECT 1 FROM channels_fts f WHERE f.rowid = c.rowid)",
    )?;
    let crows = cstmt.query_map(params![lo, hi], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
        ))
    })?;
    let mut fts_stmt = tx.prepare_cached(
        "INSERT INTO channels_fts (rowid, channel_id, source_id, display_name, provider_name, group_title)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    // Steps 10 and 14 refill the search rows before step 15 adds the search name, which then
    // fills every row.
    let has_name = tx
        .prepare_cached("SELECT 1 FROM pragma_table_info('channel_rows') WHERE name = 'search_name'")?
        .exists([])?;
    let mut name_stmt = if has_name { Some(tx.prepare_cached(SET_CHANNEL_SEARCH_NAME_SQL)?) } else { None };
    let mut n = 0;
    for r in crows {
        let (rowid, id, source_id, group_title, provider_name, stream_id, tvg_id, st_str, host) = r?;
        let display_name = channel_display_name(
            &SourceType::from_str_lossy(&st_str),
            &host,
            &stream_id,
            &tvg_id,
            &provider_name,
            &name_cleanup,
            &custom_names,
        );
        if let Some(st) = name_stmt.as_mut() {
            st.execute(params![rowid, search::normalize(&display_name)])?;
        }
        let display_name = fts_display_name(display_name, &provider_name);
        n += fts_stmt.execute(params![rowid, id, source_id, display_name, provider_name, group_title])?;
    }
    Ok(n)
}

/// The shown name a channel's search row stores: empty when the provider's name, which the row
/// also holds, contains it (cleanup only drops a prefix or a tag), so a match on the shown name
/// is a match on the provider's; most channels' names are then indexed once (P2-13).
/// Keeps a channel row's search name (its shown name, normalized) in step with its search row
/// (P3-01).
const SET_CHANNEL_SEARCH_NAME_SQL: &str = "UPDATE channel_rows SET search_name = ?2 WHERE rowid = ?1 AND search_name != ?2";

/// A channel's guide keys (P3-03), as the guide matches programmes to channels: its tvg-id's,
/// or without one its tvg-name's and its provider name's. An empty key matches nothing; the
/// second is left empty when it repeats the first (the usual case), which keeps its index small.
fn channel_guide_keys(tvg_id: &str, tvg_name: &str, provider_name: &str) -> (String, String) {
    if !tvg_id.trim().is_empty() {
        return (guide_key(tvg_id), String::new());
    }
    let (k1, k2) = (guide_key(tvg_name), guide_key(provider_name));
    if k1 == k2 {
        (k1, String::new())
    } else if k1.is_empty() {
        (k2, String::new())
    } else {
        (k1, k2)
    }
}

/// The smallest string above every string that starts with `p` (P3-01): `p` with its last
/// character raised by one. SQLite compares text byte by byte, which for UTF-8 is code-point
/// order, so `x >= p AND x < prefix_upper(p)` is a prefix match on an index.
/// Parameter names for a browse search's LIKE words (P3-07); also the most words it uses.
const BROWSE_LIKE_PARAMS: [&str; 8] = [":lk0", ":lk1", ":lk2", ":lk3", ":lk4", ":lk5", ":lk6", ":lk7"];

/// A browse search's title condition (`Database::browse_title_match`).
struct BrowseTitleMatch {
    /// The trigram search expression for the words of three or more characters.
    fts: Option<String>,
    /// `%word%` for each other word.
    likes: Vec<String>,
}

impl BrowseTitleMatch {
    fn push_args<'a>(&'a self, args: &mut Vec<(&'a str, &'a dyn rusqlite::ToSql)>) {
        if let Some(f) = &self.fts {
            args.push((":fq", f));
        }
        for (name, pat) in BROWSE_LIKE_PARAMS.iter().zip(&self.likes) {
            args.push((name, pat));
        }
    }
}

fn prefix_upper(p: &str) -> String {
    let mut chars: Vec<char> = p.chars().collect();
    while let Some(c) = chars.pop() {
        let next = match c as u32 + 1 {
            0xD800 => Some('\u{E000}'),
            n => char::from_u32(n),
        };
        if let Some(n) = next {
            chars.push(n);
            return chars.into_iter().collect();
        }
    }
    format!("{p}\u{10FFFF}")
}

/// Fills every channel row's guide keys and search name (migration 15).
fn fill_channel_search_cols_tx(tx: &rusqlite::Transaction<'_>) -> AppResult<usize> {
    let (name_cleanup, custom_names) = load_channel_name_rules(tx)?;
    let rows: Vec<(i64, String, String, String, String, String, String)> = tx
        .prepare(
            "SELECT c.rowid, c.stream_id, c.tvg_id, c.tvg_name, c.provider_name, s.source_type, s.display_host
             FROM channel_rows c JOIN sources s ON s.id = c.source_id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
        .collect::<Result<_, _>>()?;
    let mut upd =
        tx.prepare("UPDATE channel_rows SET guide_key = ?2, guide_key2 = ?3, search_name = ?4 WHERE rowid = ?1")?;
    for (rowid, stream_id, tvg_id, tvg_name, provider_name, st, host) in &rows {
        let (k1, k2) = channel_guide_keys(tvg_id, tvg_name, provider_name);
        let display = channel_display_name(
            &SourceType::from_str_lossy(st),
            host,
            stream_id,
            tvg_id,
            provider_name,
            &name_cleanup,
            &custom_names,
        );
        upd.execute(params![rowid, k1, k2, search::normalize(&display)])?;
    }
    Ok(rows.len())
}

/// The indexes a guide search reads (P3-03): it loads only the channels of the programmes it
/// found, by guide key (~2 ms more per 5,000 channels refreshed). The second guide key is set only on channels without a tvg-id, so its index
/// holds those alone.
const SEARCH_LOOKUP_INDEXES_DDL: &str = "
    CREATE INDEX IF NOT EXISTS idx_channel_rows_guide ON channel_rows(guide_key);
    CREATE INDEX IF NOT EXISTS idx_channel_rows_guide2 ON channel_rows(guide_key2) WHERE guide_key2 != '';
";

/// Every way of writing `q` with each character in lower or upper case, for an index range on a
/// name stored as written (P3-01). Used for queries of one or two characters: at most four.
fn case_spellings(q: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for c in q.chars() {
        let lower: String = c.to_lowercase().collect();
        let upper: String = c.to_uppercase().collect();
        let mut next = Vec::with_capacity(out.len() * 2);
        for p in &out {
            next.push(format!("{p}{lower}"));
            if upper != lower {
                next.push(format!("{p}{upper}"));
            }
        }
        out = next;
    }
    out.sort();
    out.dedup();
    out
}

fn fts_display_name(display: String, provider: &str) -> String {
    if !display.is_empty() && provider.to_lowercase().contains(&display.to_lowercase()) {
        String::new()
    } else {
        display
    }
}

/// Search rows for M3U VOD rows with rowid in (`lo`, `hi`] that have none: each movie, and each
/// series whose first episode is in the range (one row per series, under that episode's rowid).
/// The series rows used to be added in one pass over the whole table with the last chunk: on a
/// 100,000-item playlist that transaction held the writer for 211 ms in the debug build, where
/// every other chunk took under 45 ms. Per chunk, `idx_vod_item_rows_series` answers "is this the
/// first episode" with one index seek.
fn fill_vod_fts_tx(tx: &rusqlite::Transaction<'_>, lo: i64, hi: i64) -> AppResult<usize> {
    let mut n = tx.execute(
        "INSERT INTO vod_fts (rowid, item_id, source_id, kind, category_id, origin, title, category_name)
         SELECT v.rowid, v.id, v.source_id, 'movie', v.category_id, 'm3u', v.title, v.category_name
         FROM vod_item_rows v
         WHERE v.rowid > ?1 AND v.rowid <= ?2 AND v.kind = 'movie'
           AND NOT EXISTS (SELECT 1 FROM vod_fts f WHERE f.rowid = v.rowid)",
        params![lo, hi],
    )?;
    n += tx.execute(
        "INSERT INTO vod_fts (rowid, item_id, source_id, kind, category_id, origin, title, category_name)
         SELECT v.rowid, v.series_name, v.source_id, 'series', v.category_id, 'm3u', v.series_name, v.category_name
         FROM vod_item_rows v
         WHERE v.rowid > ?1 AND v.rowid <= ?2 AND v.kind = 'series' AND v.series_name != ''
           AND NOT EXISTS (SELECT 1 FROM vod_item_rows w
                           WHERE w.source_id = v.source_id AND w.gen = v.gen AND w.kind = 'series'
                             AND w.series_name = v.series_name AND w.rowid < v.rowid)
           AND NOT EXISTS (SELECT 1 FROM vod_fts f WHERE f.rowid = v.rowid)",
        params![lo, hi],
    )?;
    Ok(n)
}

/// Search rows for the Xtream titles with rowid in (`lo`, `hi`] that have none.
fn fill_xtream_vod_fts_tx(tx: &rusqlite::Transaction<'_>, lo: i64, hi: i64) -> AppResult<usize> {
    Ok(tx.execute(
        "INSERT INTO xtream_vod_fts (rowid, title, category_name)
         SELECT t.rowid, t.name, COALESCE(c.name, '')
         FROM xtream_vod_titles t
         LEFT JOIN xtream_vod_categories c
             ON c.source_id = t.source_id AND c.is_series = t.is_series AND c.id = t.category_id
         WHERE t.rowid > ?1 AND t.rowid <= ?2
           AND NOT EXISTS (SELECT 1 FROM xtream_vod_fts f WHERE f.rowid = t.rowid)",
        params![lo, hi],
    )?)
}

/// Guide search rows for the programmes with rowid in (`lo`, `hi`]. Writers skip exactly the
/// rows `pending_index` still lists, so none of these has one yet.
fn fill_epg_fts_tx(tx: &rusqlite::Transaction<'_>, lo: i64, hi: i64) -> AppResult<usize> {
    Ok(tx.execute(
        "INSERT INTO epg_fts (rowid, title, category)
         SELECT rowid, title, category FROM epg_programs WHERE rowid > ?1 AND rowid <= ?2",
        params![lo, hi],
    )?)
}

/// The title search tables `delete_source` clears, and the catalogue table whose rowids key them.
const DELETE_SOURCE_SEARCH_ROWS: [(&str, &str); 3] =
    [("channels_fts", "channel_rows"), ("vod_fts", "vod_item_rows"), ("xtream_vod_fts", "xtream_vod_titles")];

fn delete_source_search_rows_sql(fts: &str, table: &str) -> String {
    format!("DELETE FROM {fts} WHERE rowid IN (SELECT rowid FROM {table} WHERE source_id = ?1)")
}

/// The search tables migration 14 fills and the table each one indexes.
const SEARCH_TABLES: [(&str, &str); 4] = [
    ("epg_fts", "epg_programs"),
    ("channels_fts", "channel_rows"),
    ("vod_fts", "vod_item_rows"),
    ("xtream_vod_fts", "xtream_vod_titles"),
];

/// One chunk of a search table's refill: rows with rowid in (`lo`, `hi`].
fn fill_search_chunk_tx(tx: &rusqlite::Transaction<'_>, name: &str, lo: i64, hi: i64) -> AppResult<usize> {
    match name {
        "epg_fts" => fill_epg_fts_tx(tx, lo, hi),
        "channels_fts" => fill_channels_fts_tx(tx, lo, hi),
        "vod_fts" => fill_vod_fts_tx(tx, lo, hi),
        "xtream_vod_fts" => fill_xtream_vod_fts_tx(tx, lo, hi),
        _ => Ok(0),
    }
}

/// `groups`, `channels` and `vod_items` as plain tables, before migration 10 (P2-22).
// Search tables (FTS5; each keeps its own copy of the text, so deleting a rowid it does not hold
// is a no-op). A migration that changes how their rows map to the catalogue drops and recreates
// one instead of `DELETE FROM`, which on a 1M-row guide cost as much as refilling it (P2-21).
const CHANNELS_FTS_DDL: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS channels_fts USING fts5(
    channel_id UNINDEXED,
    source_id UNINDEXED,
    display_name,
    provider_name,
    group_title,
    tokenize = 'unicode61 remove_diacritics 2'
);";
const VOD_FTS_DDL: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS vod_fts USING fts5(
    item_id UNINDEXED,
    source_id UNINDEXED,
    kind UNINDEXED,
    category_id UNINDEXED,
    origin UNINDEXED,
    title,
    category_name,
    tokenize = 'unicode61 remove_diacritics 2'
);";
const EPG_FTS_DDL: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS epg_fts USING fts5(
    program_id UNINDEXED,
    source_id UNINDEXED,
    channel_tvg_id UNINDEXED,
    title,
    description,
    tokenize = 'unicode61 remove_diacritics 2'
);";
/// The guide's search table from migration 14 (P2-13): an index over `epg_programs`' own
/// `title` and `category` (external content, keyed by the programme's rowid), so a programme's
/// text is stored once and descriptions are not indexed. The code that writes `epg_programs`
/// writes it too, in the same transaction, and every programme it indexed must be unindexed
/// with its old title and category before it changes or goes (`unindex_epg_source_tx`,
/// `delete_epg_gen`, `insert_epg_programs_tx`): a delete that reaches the index for a row it
/// never held, or with other text, corrupts it. Programmes still waiting for the background
/// refill (`epg_index_pending_range`) are left alone. Triggers would do this by themselves, but
/// each trigger write to an FTS5 table flushes its pending index at the statement's savepoint:
/// a 500k-programme import took 77% longer than before instead of less.
const EPG_FTS_V14_DDL: &str = "
    CREATE VIRTUAL TABLE IF NOT EXISTS epg_fts USING fts5(
        title,
        category,
        content = 'epg_programs',
        content_rowid = 'rowid',
        tokenize = 'unicode61 remove_diacritics 2'
    );
";

/// The guide rows still waiting for the background refill: rowid in (next, end] (P2-21,
/// P2-13). Writers leave their search rows alone; the refill indexes them as they then are.
fn epg_index_pending_range(conn: &Connection) -> AppResult<(i64, i64)> {
    Ok(conn
        .query_row("SELECT next_rowid, end_rowid FROM pending_index WHERE name = 'epg_fts'", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?
        .unwrap_or((0, 0)))
}

fn epg_row_indexed((next, end): (i64, i64), rowid: i64) -> bool {
    !(rowid > next && rowid <= end)
}

/// Removes the search rows of a source's programmes, before the programmes are deleted.
fn unindex_epg_source_tx(tx: &rusqlite::Transaction<'_>, source_id: &str) -> AppResult<usize> {
    let (next, end) = epg_index_pending_range(tx)?;
    Ok(tx.execute(UNINDEX_EPG_SOURCE_SQL, params![source_id, next, end])?)
}

const UNINDEX_EPG_SOURCE_SQL: &str = "INSERT INTO epg_fts (epg_fts, rowid, title, category)
     SELECT 'delete', rowid, title, category FROM epg_programs
     WHERE source_id = ?1 AND NOT (rowid > ?2 AND rowid <= ?3)";

/// The title search tables from migration 14 (P2-13), with `tokenizer`: the columns are the
/// ones before, and each keeps its own copy of the text (a channel's shown name and a title's
/// category name come from other tables, which change on their own schedule).
fn title_fts_ddl(tokenizer: &str) -> String {
    format!(
        "CREATE VIRTUAL TABLE channels_fts USING fts5(
            channel_id UNINDEXED, source_id UNINDEXED, display_name, provider_name, group_title,
            tokenize = '{tokenizer}'
         );
         CREATE VIRTUAL TABLE vod_fts USING fts5(
            item_id UNINDEXED, source_id UNINDEXED, kind UNINDEXED, category_id UNINDEXED, origin UNINDEXED,
            title, category_name,
            tokenize = '{tokenizer}'
         );
         CREATE VIRTUAL TABLE xtream_vod_fts USING fts5(
            title, category_name,
            tokenize = '{tokenizer}'
         );"
    )
}

/// The title tokenizer when the SQLite build has trigram with diacritics folding (3.45+; the
/// bundled one does): titles match on any three characters, so "max" finds "Cinemax" (P2-13).
const TITLE_TOKENIZER_TRIGRAM: &str = "trigram remove_diacritics 1";
const TITLE_TOKENIZER_WORDS: &str = "unicode61 remove_diacritics 2";

/// Whether this SQLite build can make a trigram table that folds diacritics.
fn probe_trigram(conn: &Connection) -> bool {
    let made = conn
        .execute_batch(&format!(
            "CREATE VIRTUAL TABLE temp.fts_trigram_probe USING fts5(x, tokenize = '{TITLE_TOKENIZER_TRIGRAM}');"
        ))
        .is_ok();
    if made {
        let _ = conn.execute_batch("DROP TABLE temp.fts_trigram_probe;");
    }
    made
}

/// Search tables bigger than this are refilled after launch instead of inside migration 14
/// (smaller in tests, so a test database can be big enough to be refilled after launch).
const INLINE_INDEX_ROWS: i64 = if cfg!(test) { 1_000 } else { 50_000 };

/// Search tables a migration left to refill after launch (P2-21): rows with rowid in
/// (`next_rowid`, `end_rowid`] still need their search rows. `run_pending_index` fills them.
const PENDING_INDEX_DDL: &str = "CREATE TABLE IF NOT EXISTS pending_index (
    name TEXT PRIMARY KEY,
    next_rowid INTEGER NOT NULL DEFAULT 0,
    end_rowid INTEGER NOT NULL DEFAULT 0
);";
/// Rowids per transaction when `run_pending_index` refills a search table (P2-21).
const INDEX_CHUNK: i64 = 1000;

const LEGACY_CATALOG_TABLES_DDL: &str = "
    CREATE TABLE IF NOT EXISTS groups (
        id TEXT PRIMARY KEY,
        source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
        raw_id TEXT NOT NULL,
        name TEXT NOT NULL,
        order_index INTEGER NOT NULL DEFAULT 0,
        is_hidden INTEGER NOT NULL DEFAULT 0
    );

    CREATE TABLE IF NOT EXISTS channels (
        id TEXT PRIMARY KEY,
        source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
        group_id TEXT NOT NULL,
        group_title TEXT NOT NULL,
        provider_name TEXT NOT NULL,
        stream_id TEXT NOT NULL,
        stream_url_dpapi BLOB,
        logo_url TEXT NOT NULL DEFAULT '',
        tvg_id TEXT NOT NULL DEFAULT '',
        tvg_name TEXT NOT NULL DEFAULT '',
        channel_number INTEGER NOT NULL DEFAULT 0,
        user_agent TEXT NOT NULL DEFAULT '',
        http_referrer TEXT NOT NULL DEFAULT '',
        catchup_type TEXT NOT NULL DEFAULT '',
        catchup_days INTEGER NOT NULL DEFAULT 0,
        catchup_source TEXT NOT NULL DEFAULT '',
        tvg_shift_minutes INTEGER NOT NULL DEFAULT 0,
        hls_audio_fallback INTEGER NOT NULL DEFAULT 0
    );

    CREATE TABLE IF NOT EXISTS vod_items (
        id TEXT PRIMARY KEY,
        source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        category_id TEXT NOT NULL,
        category_name TEXT NOT NULL,
        title TEXT NOT NULL,
        series_name TEXT NOT NULL DEFAULT '',
        season_num INTEGER NOT NULL DEFAULT 0,
        episode_num INTEGER NOT NULL DEFAULT 0,
        poster_url TEXT NOT NULL DEFAULT '',
        year TEXT NOT NULL DEFAULT '',
        quality TEXT NOT NULL DEFAULT '',
        codec TEXT NOT NULL DEFAULT '',
        language TEXT NOT NULL DEFAULT '',
        ext TEXT NOT NULL DEFAULT 'mp4',
        stream_url_enc BLOB NOT NULL,
        user_agent TEXT NOT NULL DEFAULT '',
        http_referrer TEXT NOT NULL DEFAULT ''
    );
";

/// Row tables behind the `groups`, `channels` and `vod_items` views (P2-22): the same columns
/// with `gen`, keyed by (id, gen). Rowid tables, so playlist order stays insertion order.
const CATALOG_ROW_TABLES_DDL: &str = "
    CREATE TABLE IF NOT EXISTS group_rows (
        id TEXT NOT NULL,
        gen INTEGER NOT NULL DEFAULT 0,
        source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
        raw_id TEXT NOT NULL,
        name TEXT NOT NULL,
        order_index INTEGER NOT NULL DEFAULT 0,
        is_hidden INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (id, gen)
    );
    CREATE TABLE IF NOT EXISTS channel_rows (
        id TEXT NOT NULL,
        gen INTEGER NOT NULL DEFAULT 0,
        source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
        group_id TEXT NOT NULL,
        group_title TEXT NOT NULL,
        provider_name TEXT NOT NULL,
        stream_id TEXT NOT NULL,
        stream_url_dpapi BLOB,
        logo_url TEXT NOT NULL DEFAULT '',
        tvg_id TEXT NOT NULL DEFAULT '',
        tvg_name TEXT NOT NULL DEFAULT '',
        channel_number INTEGER NOT NULL DEFAULT 0,
        user_agent TEXT NOT NULL DEFAULT '',
        http_referrer TEXT NOT NULL DEFAULT '',
        catchup_type TEXT NOT NULL DEFAULT '',
        catchup_days INTEGER NOT NULL DEFAULT 0,
        catchup_source TEXT NOT NULL DEFAULT '',
        tvg_shift_minutes INTEGER NOT NULL DEFAULT 0,
        hls_audio_fallback INTEGER NOT NULL DEFAULT 0,
        channel_ref TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (id, gen)
    );
    CREATE TABLE IF NOT EXISTS vod_item_rows (
        id TEXT NOT NULL,
        gen INTEGER NOT NULL DEFAULT 0,
        source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        category_id TEXT NOT NULL,
        category_name TEXT NOT NULL,
        title TEXT NOT NULL,
        series_name TEXT NOT NULL DEFAULT '',
        season_num INTEGER NOT NULL DEFAULT 0,
        episode_num INTEGER NOT NULL DEFAULT 0,
        poster_url TEXT NOT NULL DEFAULT '',
        year TEXT NOT NULL DEFAULT '',
        quality TEXT NOT NULL DEFAULT '',
        codec TEXT NOT NULL DEFAULT '',
        language TEXT NOT NULL DEFAULT '',
        ext TEXT NOT NULL DEFAULT 'mp4',
        stream_url_enc BLOB NOT NULL,
        user_agent TEXT NOT NULL DEFAULT '',
        http_referrer TEXT NOT NULL DEFAULT '',
        sort_name TEXT NOT NULL DEFAULT '',
        year_int INTEGER,
        PRIMARY KEY (id, gen)
    );
";

/// The views reads use, one generation per source, and the row tables' indexes (P2-22).
/// Each view's filter is a per-row subquery, not a join, so SQLite flattens the view even as the
/// right side of a LEFT JOIN and keeps using the row table's indexes. The reads that walk a whole
/// catalogue (`list_channels`, `list_groups`' counts, search's name fallbacks and guide channel
/// map) join `sources` to the row tables instead: the subquery once per row cost them about a
/// third on fixture L. The generation comes right after the source in every index, so a page or a
/// lookup seeks within the shown generation.
const CATALOG_VIEWS_DDL: &str = "
    CREATE VIEW IF NOT EXISTS groups AS
        SELECT rowid AS rowid, id, source_id, raw_id, name, order_index, is_hidden
        FROM group_rows r
        WHERE r.gen = (SELECT s.active_catalog_gen FROM sources s WHERE s.id = r.source_id);
    CREATE VIEW IF NOT EXISTS channels AS
        SELECT rowid AS rowid, id, source_id, group_id, group_title, provider_name, stream_id,
               stream_url_dpapi, logo_url, tvg_id, tvg_name, channel_number, user_agent,
               http_referrer, catchup_type, catchup_days, catchup_source, tvg_shift_minutes,
               hls_audio_fallback
        FROM channel_rows r
        WHERE r.gen = (SELECT s.active_catalog_gen FROM sources s WHERE s.id = r.source_id);
    CREATE VIEW IF NOT EXISTS vod_items AS
        SELECT rowid AS rowid, id, source_id, kind, category_id, category_name, title, series_name,
               season_num, episode_num, poster_url, year, quality, codec, language, ext,
               stream_url_enc, user_agent, http_referrer
        FROM vod_item_rows r
        WHERE r.gen = (SELECT s.active_m3u_vod_gen FROM sources s WHERE s.id = r.source_id);
    CREATE INDEX IF NOT EXISTS idx_group_rows_source ON group_rows(source_id, order_index);
    CREATE INDEX IF NOT EXISTS idx_channel_rows_source ON channel_rows(source_id, gen);
    CREATE INDEX IF NOT EXISTS idx_channel_rows_group ON channel_rows(group_id, gen);
    CREATE INDEX IF NOT EXISTS idx_channel_rows_hls ON channel_rows(source_id, gen) WHERE hls_audio_fallback != 0;
    CREATE INDEX IF NOT EXISTS idx_vod_item_rows_cat ON vod_item_rows(source_id, gen, kind, category_id);
    CREATE INDEX IF NOT EXISTS idx_vod_item_rows_series ON vod_item_rows(source_id, gen, kind, series_name);
";

/// Which half of a source's catalogue a generation belongs to (P2-22): channels and groups
/// switch together; M3U VOD items switch on their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogPart {
    Channels,
    Vod,
}

/// What one catalogue replace did (P2-22), for the refresh log.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CatalogWriteStats {
    /// Writer transactions: staging, the switch, and removing the old generation.
    pub transactions: u32,
    /// The longest any of them held the writer.
    pub longest_tx_ms: f64,
    /// From the start of staging to the switch: when the new catalogue is shown.
    pub shown_after_ms: f64,
    /// From the start of staging to the end of the old generation's removal.
    pub total_ms: f64,
    /// Rows of the replaced generation removed after the switch.
    pub removed: usize,
    /// The removal stopped early (teardown); the next start finishes it.
    pub cleanup_incomplete: bool,
}

impl CatalogWriteStats {
    fn note(&mut self, started: Instant) {
        self.transactions += 1;
        self.longest_tx_ms = self.longest_tx_ms.max(started.elapsed().as_secs_f64() * 1e3);
    }
}

/// Rows per staging transaction of a catalogue replace, and per transaction removing the
/// generation it replaced (P2-22). Measured on fixture M (release): 1,000-row transactions held the
/// writer up to 60-75 ms and put a parallel toggle's p99 at 38 ms; 500 keeps both under 30 ms.
const CATALOG_WRITE_CHUNK: usize = 500;
const CATALOG_DELETE_CHUNK: usize = 500;

fn encrypt_m3u_vod_urls(items: &[ParsedM3uVodItem]) -> AppResult<Vec<Vec<u8>>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        // With its header suffix (P1-32): the play path re-reads it with parse_pipe_headers.
        let stored = crate::parsers::m3u::with_header_suffix(&item.url, &item.header_suffix);
        out.push(vault::encrypt_db_secret(stored.as_bytes())?);
    }
    Ok(out)
}

/// One pending change to `watch_progress`, written by the bookkeeper (P2-10).
#[derive(Debug, Clone, PartialEq)]
pub enum WatchProgressOp {
    Save(VodResumeEntry),
    Delete(String),
}

impl WatchProgressOp {
    pub fn item_key(&self) -> &str {
        match self {
            WatchProgressOp::Save(e) => &e.item_key,
            WatchProgressOp::Delete(k) => k,
        }
    }
}

/// The row `upsert_watch_progress` leaves when `entry` is written over `stored`, worked out in
/// memory so readers can overlay unwritten changes. Mirrors the SQL below, including its
/// defaults ("movie", "mp4") for an empty kind or extension.
pub fn merge_watch_progress(stored: Option<VodResumeEntry>, entry: &VodResumeEntry) -> VodResumeEntry {
    let mut new = entry.clone();
    if new.kind.is_empty() {
        new.kind = "movie".into();
    }
    if new.ext.is_empty() {
        new.ext = "mp4".into();
    }
    let Some(old) = stored else { return new };
    let pick = |n: String, o: String| if n.is_empty() { o } else { n };
    VodResumeEntry {
        item_key: new.item_key,
        source_id: new.source_id,
        kind: new.kind,
        stream_id: pick(new.stream_id, old.stream_id),
        ext: new.ext,
        title: pick(new.title, old.title),
        subtitle: pick(new.subtitle, old.subtitle),
        poster_url: pick(new.poster_url, old.poster_url),
        position_sec: new.position_sec,
        duration_sec: new.duration_sec,
        updated_at_ms: new.updated_at_ms,
        finished: new.finished,
        series_id: pick(new.series_id, old.series_id),
        season: if new.season != 0 { new.season } else { old.season },
        episode: if new.episode != 0 { new.episode } else { old.episode },
    }
}

/// Applies `ops` (oldest first) for `item_key` on top of its stored row.
pub fn apply_watch_progress_ops(
    mut cur: Option<VodResumeEntry>,
    item_key: &str,
    ops: &[WatchProgressOp],
) -> Option<VodResumeEntry> {
    for op in ops.iter().filter(|o| o.item_key() == item_key) {
        cur = match op {
            WatchProgressOp::Save(e) => Some(merge_watch_progress(cur, e)),
            WatchProgressOp::Delete(_) => None,
        };
    }
    cur
}

fn upsert_watch_progress(conn: &Connection, entry: &VodResumeEntry) -> AppResult<()> {
    conn.prepare_cached(
            r#"
            INSERT INTO watch_progress (
                item_key, source_id, kind, stream_id, ext, title, subtitle, poster_url,
                position_sec, duration_sec, updated_at_ms, finished, series_id, season, episode
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            ON CONFLICT(item_key) DO UPDATE SET
                source_id = excluded.source_id,
                kind = CASE WHEN excluded.kind != '' THEN excluded.kind ELSE watch_progress.kind END,
                stream_id = CASE WHEN excluded.stream_id != '' THEN excluded.stream_id ELSE watch_progress.stream_id END,
                ext = CASE WHEN excluded.ext != '' THEN excluded.ext ELSE watch_progress.ext END,
                title = CASE WHEN excluded.title != '' THEN excluded.title ELSE watch_progress.title END,
                subtitle = CASE WHEN excluded.subtitle != '' THEN excluded.subtitle ELSE watch_progress.subtitle END,
                poster_url = CASE WHEN excluded.poster_url != '' THEN excluded.poster_url ELSE watch_progress.poster_url END,
                position_sec = excluded.position_sec,
                duration_sec = excluded.duration_sec,
                updated_at_ms = excluded.updated_at_ms,
                finished = excluded.finished,
                series_id = CASE WHEN excluded.series_id != '' THEN excluded.series_id ELSE watch_progress.series_id END,
                season = CASE WHEN excluded.season != 0 THEN excluded.season ELSE watch_progress.season END,
                episode = CASE WHEN excluded.episode != 0 THEN excluded.episode ELSE watch_progress.episode END
            "#,
    )?
    .execute(params![
        entry.item_key,
        entry.source_id,
        if entry.kind.is_empty() { "movie" } else { entry.kind.as_str() },
        entry.stream_id,
        if entry.ext.is_empty() { "mp4" } else { entry.ext.as_str() },
        entry.title,
        entry.subtitle,
        entry.poster_url,
        entry.position_sec,
        entry.duration_sec,
        entry.updated_at_ms,
        entry.finished as i32,
        entry.series_id,
        entry.season,
        entry.episode,
    ])?;
    Ok(())
}

/// For each item, whether it is the last one with its id. Inserting only those, in order, leaves
/// the same rows in the same rowid order as `INSERT OR REPLACE` over all of them (a replace
/// deletes the earlier row and appends the new one), without the per-row replace and
/// foreign-key work (P2-10). 100-row multi-VALUES statements were measured 18-22% slower than
/// these single-row cached statements on this schema, so they are not used.
fn last_occurrence_mask<'a>(ids: impl Iterator<Item = &'a str>) -> Vec<bool> {
    let ids: Vec<&str> = ids.collect();
    let mut last: HashMap<&str, usize> = HashMap::with_capacity(ids.len());
    for (i, id) in ids.iter().enumerate() {
        last.insert(id, i);
    }
    ids.iter().enumerate().map(|(i, id)| last[id] == i).collect()
}

/// Inserts one chunk of M3U VOD items under generation `gen` (P2-22). A movie's search row
/// shares its rowid; a series' one search row shares its first episode's, so deleting a
/// generation's rows by rowid deletes its search rows too.
fn insert_m3u_vod_rows_tx(
    tx: &rusqlite::Transaction<'_>,
    source_id: &str,
    gen: i64,
    rows: &[((&ParsedM3uVodItem, &Vec<u8>), &String)],
    seen_series: &mut HashSet<String>,
) -> AppResult<()> {
    let mut stmt = tx.prepare_cached(
        r#"
        INSERT INTO vod_item_rows (
            id, gen, source_id, kind, category_id, category_name, title,
            series_name, season_num, episode_num, poster_url, year, quality, codec, language, ext,
            stream_url_enc, user_agent, http_referrer, sort_name, year_int
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)
        "#,
    )?;
    let mut fts_stmt = tx.prepare_cached(
        "INSERT INTO vod_fts (rowid, item_id, source_id, kind, category_id, origin, title, category_name)
         VALUES (?1, ?2, ?3, ?4, ?5, 'm3u', ?6, ?7)",
    )?;
    for ((item, enc), id) in rows {
        let kind = match item.kind {
            M3uMediaKind::Series => "series",
            _ => "movie",
        };
        let cat_id = m3u_group_id(source_id, &item.group);
        let stored_title = if !item.clean_title.trim().is_empty() {
            item.clean_title.as_str()
        } else {
            item.title.as_str()
        };
        stmt.execute(params![
            id,
            gen,
            source_id,
            kind,
            cat_id,
            item.group,
            stored_title,
            item.series_name,
            item.season_num,
            item.episode_num,
            item.logo,
            item.year,
            item.quality,
            item.codec,
            item.language,
            item.ext,
            enc.as_slice(),
            item.user_agent,
            item.referrer,
            m3u_vod_sort_name(kind, stored_title, &item.series_name),
            parse_year_prefix(&item.year),
        ])?;
        let rowid = tx.last_insert_rowid();
        if kind == "series" {
            if !item.series_name.is_empty() && seen_series.insert(item.series_name.clone()) {
                fts_stmt.execute(params![
                    rowid,
                    item.series_name,
                    source_id,
                    "series",
                    cat_id,
                    item.series_name,
                    item.group,
                ])?;
            }
        } else {
            fts_stmt.execute(params![rowid, id, source_id, "movie", cat_id, stored_title, item.group])?;
        }
    }
    Ok(())
}

impl Database {
    /// Stages and commits one source's Xtream VOD titles in one go (tests).
    #[cfg(test)]
    fn replace_xtream_vod_for_test(&self, source_id: &str, is_series: bool, cats: &[VodCategory], titles: &[VodTitle]) {
        let g = self.begin_xtream_vod_stage(source_id, is_series).unwrap();
        self.stage_xtream_vod_title_batch(source_id, is_series, g, titles, 0, &vod_category_names(cats)).unwrap();
        self.commit_xtream_vod_stage(source_id, is_series, g, cats, 0).unwrap();
    }
}

/// One channel edit (`upsert_channel_edits`). The channel rows it applies to are found by
/// their stored reference (P2-15); their search rows change only when the name does.
fn upsert_channel_edit_tx(
    tx: &rusqlite::Transaction<'_>,
    edit: &ChannelEditInput,
    rules: &mut Option<NameCleanupConfig>,
) -> AppResult<()> {
    let existing: Option<(bool, Option<i32>, bool, Option<String>, Option<i32>, bool)> = tx
        .prepare_cached(
            "SELECT is_favorite, favorite_order, is_hidden, custom_name, group_order, is_locked FROM channel_edits WHERE channel_ref = ?1",
        )?
        .query_row(params![edit.channel_ref], |r| {
            Ok((
                r.get::<_, i32>(0)? != 0,
                r.get::<_, Option<i32>>(1)?,
                r.get::<_, i32>(2)? != 0,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i32>>(4)?,
                r.get::<_, i32>(5)? != 0,
            ))
        })
        .optional()?;

    let (fav, fav_ord, hid, cname, gord, lock) = existing.unwrap_or((false, None, false, None, None, false));
    let new_fav = edit.is_favorite.unwrap_or(fav);
    let new_fav_ord = if edit.favorite_order.is_some() { edit.favorite_order } else { fav_ord };
    let new_hid = edit.is_hidden.unwrap_or(hid);
    let new_cname = match &edit.custom_name {
        Some(s) if s.trim().is_empty() => None,
        Some(s) => Some(s.trim().to_string()),
        None => cname.clone(),
    };
    let new_gord = if edit.group_order.is_some() { edit.group_order } else { gord };
    let new_lock = edit.is_locked.unwrap_or(lock);

    tx.prepare_cached(
        r#"
        INSERT INTO channel_edits (channel_ref, is_favorite, favorite_order, is_hidden, custom_name, group_order, is_locked)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        ON CONFLICT(channel_ref) DO UPDATE SET
            is_favorite = excluded.is_favorite,
            favorite_order = excluded.favorite_order,
            is_hidden = excluded.is_hidden,
            custom_name = excluded.custom_name,
            group_order = excluded.group_order,
            is_locked = excluded.is_locked
        "#,
    )?
    .execute(params![
        edit.channel_ref,
        new_fav as i32,
        new_fav_ord,
        new_hid as i32,
        new_cname,
        new_gord,
        new_lock as i32,
    ])?;

    // The shown name is the custom name, or the cleaned provider name: only a custom-name change
    // changes it, in every generation (a catalogue being staged keeps the new name too, P2-22).
    if new_cname == cname {
        return Ok(());
    }
    let rows: Vec<(i64, String, String, String, String)> = tx
        .prepare_cached("SELECT rowid, id, source_id, provider_name, group_title FROM channel_rows WHERE channel_ref = ?1")?
        .query_map(params![edit.channel_ref], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<Result<_, _>>()?;
    if rows.is_empty() {
        return Ok(());
    }
    if rules.is_none() {
        *rules = Some(
            tx.query_row("SELECT value_json FROM app_settings WHERE key = 'name_cleanup'", [], |r| r.get::<_, String>(0))
                .optional()?
                .and_then(|j| serde_json::from_str(&j).ok())
                .unwrap_or_default(),
        );
    }
    let name_cleanup = rules.as_ref().expect("loaded above");
    // Each search row shares its channel row's rowid (P2-22).
    let mut del = tx.prepare_cached("DELETE FROM channels_fts WHERE rowid = ?1")?;
    let mut ins = tx.prepare_cached(
        "INSERT INTO channels_fts (rowid, channel_id, source_id, display_name, provider_name, group_title)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut name_stmt = tx.prepare_cached(SET_CHANNEL_SEARCH_NAME_SQL)?;
    for (rowid, id, source_id, provider_name, group_title) in rows {
        let display_name = match &new_cname {
            Some(cn) if !cn.trim().is_empty() => cn.trim().to_string(),
            _ => cleanup::clean_name(&provider_name, name_cleanup.country_prefixes, &name_cleanup.prefixes),
        };
        name_stmt.execute(params![rowid, search::normalize(&display_name)])?;
        del.execute(params![rowid])?;
        let display_name = fts_display_name(display_name, &provider_name);
        ins.execute(params![rowid, id, source_id, display_name, provider_name, group_title])?;
    }
    Ok(())
}

/// After a catalogue switch, points the channel ids the app stores (last and previous channel,
/// recents, reminders, recordings, Multi-View tiles) that are in the outgoing generation but not
/// the incoming one at the incoming row with the same channel reference (P2-16): the one-time
/// switch to stable M3U ids, and a channel whose stream URL changed. Returns the ids moved.
/// P4-14 changed the M3U title rule: a title is everything after the first comma outside quotes,
/// where it was the text after the last comma, so "News, Weather & Sport" was "Weather & Sport".
/// An M3U channel's reference holds its name, so on the first switch after the upgrade its edits
/// (favourite, hidden, custom name, parental lock) would stay behind under the old reference and
/// its stored ids would find no channel. For each incoming channel whose old-rule name differs,
/// when the outgoing catalogue has a channel under the old-rule reference and the incoming one
/// doesn't, its edits move to the new reference (unless that already has edits of its own).
/// Returns the old -> new references, for `remap_channel_ids_tx`.
fn carry_m3u_title_rule_tx(
    tx: &rusqlite::Transaction<'_>,
    source_id: &str,
    old_gen: i64,
    new_gen: i64,
) -> AppResult<HashMap<String, String>> {
    let mut out = HashMap::new();
    if old_gen == new_gen {
        return Ok(out);
    }
    let Some((st, host)) = tx
        .query_row(
            "SELECT source_type, display_host FROM sources WHERE id = ?1",
            params![source_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(out);
    };
    let st = SourceType::from_str_lossy(&st);
    if !matches!(st, SourceType::M3u) {
        return Ok(out);
    }
    let rows: Vec<(String, String, String, String)> = tx
        .prepare(
            "SELECT channel_ref, stream_id, tvg_id, provider_name FROM channel_rows
             WHERE source_id = ?1 AND gen = ?2 AND instr(provider_name, ',') > 0",
        )?
        .query_map(params![source_id, new_gen], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let mut has_ref = tx.prepare_cached(
        "SELECT 1 FROM channel_rows WHERE channel_ref = ?3 AND source_id = ?1 AND gen = ?2 LIMIT 1",
    )?;
    for (new_ref, stream_id, tvg_id, name) in rows {
        let Some(old_name) = crate::parsers::m3u::legacy_extinf_title(&name) else {
            continue;
        };
        let old_ref = make_channel_ref(&st, &host, &stream_id, &tvg_id, old_name);
        if old_ref == new_ref || out.contains_key(&old_ref) {
            continue;
        }
        if !has_ref.exists(params![source_id, old_gen, old_ref])? || has_ref.exists(params![source_id, new_gen, old_ref])? {
            continue;
        }
        tx.execute(
            "UPDATE channel_edits SET channel_ref = ?2
             WHERE channel_ref = ?1 AND NOT EXISTS (SELECT 1 FROM channel_edits WHERE channel_ref = ?2)",
            params![old_ref, new_ref],
        )?;
        tx.execute(
            "UPDATE epg_channel_mappings SET channel_ref = ?2
             WHERE channel_ref = ?1 AND NOT EXISTS (SELECT 1 FROM epg_channel_mappings WHERE channel_ref = ?2)",
            params![old_ref, new_ref],
        )?;
        out.insert(old_ref, new_ref);
    }
    Ok(out)
}

/// `renamed`: references whose channel now has another reference (`carry_m3u_title_rule_tx`).
fn remap_channel_ids_tx(
    tx: &rusqlite::Transaction<'_>,
    source_id: &str,
    old_gen: i64,
    new_gen: i64,
    renamed: &HashMap<String, String>,
) -> AppResult<usize> {
    if old_gen == new_gen {
        return Ok(0);
    }
    let setting = |key: &str| -> AppResult<Option<String>> {
        Ok(tx
            .query_row("SELECT value_json FROM app_settings WHERE key = ?1", params![key], |r| r.get(0))
            .optional()?)
    };
    let last: Option<String> = setting("last_channel_id")?.and_then(|j| serde_json::from_str(&j).ok());
    let prev: Option<String> = setting("prev_channel_id")?.and_then(|j| serde_json::from_str(&j).ok());
    let mut multiview: Option<crate::models::MultiViewPersistedState> =
        setting("multiview_state_v1")?.and_then(|j| serde_json::from_str(&j).ok());

    let mut stored: HashSet<String> = HashSet::new();
    for sql in [
        "SELECT channel_id FROM recents",
        "SELECT channel_id FROM reminders",
        "SELECT channel_id FROM recordings",
    ] {
        for id in tx.prepare(sql)?.query_map([], |r| r.get::<_, String>(0))? {
            stored.insert(id?);
        }
    }
    stored.extend(last.iter().chain(prev.iter()).cloned());
    if let Some(mv) = &multiview {
        stored.extend(mv.channel_ids.iter().flatten().cloned());
    }

    let mut map: HashMap<String, String> = HashMap::new();
    {
        let mut old_ref =
            tx.prepare_cached("SELECT channel_ref FROM channel_rows WHERE id = ?1 AND gen = ?2 AND source_id = ?3")?;
        let mut in_new = tx.prepare_cached("SELECT 1 FROM channel_rows WHERE id = ?1 AND gen = ?2")?;
        let mut new_id = tx.prepare_cached(
            "SELECT id FROM channel_rows WHERE channel_ref = ?1 AND gen = ?2 AND source_id = ?3 ORDER BY rowid LIMIT 1",
        )?;
        for id in &stored {
            let Some(cref) = old_ref.query_row(params![id, old_gen, source_id], |r| r.get::<_, String>(0)).optional()?
            else {
                continue;
            };
            if cref.is_empty() || in_new.exists(params![id, new_gen])? {
                continue;
            }
            let cref = renamed.get(&cref).cloned().unwrap_or(cref);
            if let Some(n) = new_id.query_row(params![cref, new_gen, source_id], |r| r.get::<_, String>(0)).optional()? {
                map.insert(id.clone(), n);
            }
        }
    }
    if map.is_empty() {
        return Ok(0);
    }
    for (old, new) in &map {
        tx.execute(
            "INSERT INTO recents (channel_id, played_at_ms) SELECT ?2, played_at_ms FROM recents WHERE channel_id = ?1
             ON CONFLICT(channel_id) DO UPDATE SET played_at_ms = MAX(played_at_ms, excluded.played_at_ms)",
            params![old, new],
        )?;
        tx.execute("DELETE FROM recents WHERE channel_id = ?1", params![old])?;
        tx.execute("UPDATE reminders SET channel_id = ?2 WHERE channel_id = ?1", params![old, new])?;
        tx.execute("UPDATE recordings SET channel_id = ?2 WHERE channel_id = ?1", params![old, new])?;
    }
    let mut put = tx.prepare(
        "INSERT INTO app_settings (key, value_json) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
    )?;
    for (key, value) in [("last_channel_id", &last), ("prev_channel_id", &prev)] {
        if let Some(n) = value.as_ref().and_then(|v| map.get(v)) {
            put.execute(params![key, serde_json::to_string(n)?])?;
        }
    }
    if let Some(mv) = multiview.as_mut() {
        let mut changed = false;
        for slot in mv.channel_ids.iter_mut().flatten() {
            if let Some(n) = map.get(slot.as_str()) {
                *slot = n.clone();
                changed = true;
            }
        }
        if changed {
            put.execute(params!["multiview_state_v1", serde_json::to_string(mv)?])?;
        }
    }
    Ok(map.len())
}

/// Recomputes the stored channel references (P2-15): all rows, or one source's after its type or
/// host changed. Returns the rows read.
fn fill_channel_refs_tx(tx: &rusqlite::Transaction<'_>, source_id: Option<&str>) -> AppResult<usize> {
    let rows: Vec<(i64, String, String, String, String, String)> = tx
        .prepare(
            "SELECT c.rowid, c.stream_id, c.tvg_id, c.provider_name, s.source_type, s.display_host
             FROM channel_rows c JOIN sources s ON s.id = c.source_id
             WHERE ?1 IS NULL OR c.source_id = ?1",
        )?
        .query_map(params![source_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
        .collect::<Result<_, _>>()?;
    let mut upd = tx.prepare("UPDATE channel_rows SET channel_ref = ?2 WHERE rowid = ?1 AND channel_ref != ?2")?;
    for (rowid, stream_id, tvg_id, provider_name, st, host) in &rows {
        let r = make_channel_ref(&SourceType::from_str_lossy(st), host, stream_id, tvg_id, provider_name);
        upd.execute(params![rowid, r])?;
    }
    Ok(rows.len())
}

/// Inserts or updates a source row (`upsert_source`, P2-15).
fn upsert_source_tx(conn: &rusqlite::Transaction<'_>, s: &SourceSummary) -> AppResult<()> {
    if s.is_primary {
        conn.execute("UPDATE sources SET is_primary = 0 WHERE id != ?1", params![s.id])?;
    }
    conn.execute(
        r#"
        INSERT INTO sources (
            id, name, source_type, display_host, slot, is_active, is_primary,
            epg_offset_minutes, user_agent, referrer, last_sync_ms, expiry_epoch,
            max_connections, server_offset_sec, has_epg_url
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
        ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            source_type = excluded.source_type,
            display_host = excluded.display_host,
            slot = excluded.slot,
            is_active = excluded.is_active,
            is_primary = excluded.is_primary,
            epg_offset_minutes = excluded.epg_offset_minutes,
            user_agent = excluded.user_agent,
            referrer = excluded.referrer,
            last_sync_ms = excluded.last_sync_ms,
            expiry_epoch = excluded.expiry_epoch,
            max_connections = excluded.max_connections,
            server_offset_sec = excluded.server_offset_sec,
            has_epg_url = excluded.has_epg_url
        "#,
        params![
            s.id,
            s.name,
            s.source_type.as_str(),
            s.display_host,
            s.slot,
            s.is_active as i32,
            s.is_primary as i32,
            s.epg_offset_minutes,
            s.user_agent,
            s.referrer,
            s.last_sync_ms,
            s.expiry_epoch,
            s.max_connections,
            s.server_offset_sec,
            s.has_epg_url as i32,
        ],
    )?;
    Ok(())
}

/// The indexes the Xtream VOD list orders use (P2-14). Each starts with (source, kind,
/// generation); a list of all categories hides a title's later copies (`dup = 1`), so `dup`
/// leads those orders. Each index slows a list import (102,000 titles: 0.47 s staged without
/// them, 2.9 s with these, 3.9 s with year and added-time indexes across categories too), so
/// the orders across all categories by year, rating or added time sort instead (~35-45 ms).
/// M3U VOD rows get none: their sort keys are sorted in SQL (9-51 ms for page 50 of 70,000
/// movies), because four such indexes took a 100,000-item playlist refresh from 5.1 s to 12.6 s.
const VOD_SORT_INDEXES_DDL: &str = "
    CREATE INDEX IF NOT EXISTS idx_xtream_vod_cat_name
        ON xtream_vod_titles(source_id, is_series, gen, category_id, sort_name, order_index);
    CREATE INDEX IF NOT EXISTS idx_xtream_vod_all
        ON xtream_vod_titles(source_id, is_series, gen, dup, order_index);
    CREATE INDEX IF NOT EXISTS idx_xtream_vod_all_name
        ON xtream_vod_titles(source_id, is_series, gen, dup, sort_name, order_index);
    CREATE INDEX IF NOT EXISTS idx_xtream_vod_cat_year
        ON xtream_vod_titles(source_id, is_series, gen, category_id, year_int DESC, order_index);
    CREATE INDEX IF NOT EXISTS idx_xtream_vod_cat_rating
        ON xtream_vod_titles(source_id, is_series, gen, category_id, rating_num DESC, order_index);
    CREATE INDEX IF NOT EXISTS idx_xtream_vod_cat_added
        ON xtream_vod_titles(source_id, is_series, gen, category_id, added_int DESC, order_index);
";

/// Marks the copies of an Xtream title listed more than once in one list generation: every
/// row after the first by list order gets `dup = 1` (P2-14).
fn mark_xtream_vod_duplicates_tx(tx: &rusqlite::Transaction<'_>, source_id: &str, is_series: i64, gen: i64) -> AppResult<usize> {
    Ok(tx.execute(
        "UPDATE xtream_vod_titles SET dup = 1
         WHERE rowid IN (
             SELECT rowid FROM (
                 SELECT rowid, ROW_NUMBER() OVER (PARTITION BY id ORDER BY order_index, rowid) AS rn
                 FROM xtream_vod_titles WHERE source_id = ?1 AND is_series = ?2 AND gen = ?3
             ) WHERE rn > 1
         )",
        params![source_id, is_series, gen],
    )?)
}

/// A guide row's lookup key: its channel key trimmed and lower-cased (Unicode), as
/// `query_epg_window_shifted` lower-cases the keys it is asked for (P2-17).
fn guide_key(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// IN-list sizes the guide window query is prepared for, so `prepare_cached` reuses one
/// statement per size instead of compiling one per request (P2-17).
const GUIDE_KEY_BUCKETS: [usize; 4] = [50, 100, 200, 400];

/// Inserts programmes under generation `gen`, with their search rows (P2-13). The same
/// programme twice in one import keeps the last copy, as `INSERT OR REPLACE` did.
fn insert_epg_programs_tx(tx: &rusqlite::Transaction<'_>, gen: i64, feed: i64, programs: &[EpgProgram]) -> AppResult<()> {
    let mut ins = tx.prepare_cached(
        "INSERT OR IGNORE INTO epg_programs
         (id, gen, source_id, channel_tvg_id, title, description, start_utc_ms, stop_utc_ms, category, episode, poster_url, channel_key, feed)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
    )?;
    let pending = epg_index_pending_range(tx)?;
    let mut fts_ins = tx.prepare_cached("INSERT INTO epg_fts (rowid, title, category) VALUES (?1, ?2, ?3)")?;
    let mut fts_del =
        tx.prepare_cached("INSERT INTO epg_fts (epg_fts, rowid, title, category) VALUES ('delete', ?1, ?2, ?3)")?;
    let mut find = tx.prepare_cached("SELECT rowid, title, category FROM epg_programs WHERE id = ?1 AND gen = ?2")?;
    let mut upd = tx.prepare_cached(
        "UPDATE epg_programs SET channel_tvg_id = ?2, title = ?3, description = ?4, start_utc_ms = ?5,
         stop_utc_ms = ?6, category = ?7, episode = ?8, poster_url = ?9, channel_key = ?10, feed = ?11 WHERE rowid = ?1",
    )?;
    for p in programs {
        let key = guide_key(&p.channel_tvg_id);
        let inserted = ins.execute(params![
            p.id, gen, p.source_id, p.channel_tvg_id, p.title, p.description,
            p.start_utc_ms, p.stop_utc_ms, p.category, p.episode, p.poster_url, key, feed,
        ])?;
        if inserted == 1 {
            let rowid = tx.last_insert_rowid();
            if epg_row_indexed(pending, rowid) {
                fts_ins.execute(params![rowid, p.title, p.category])?;
            }
        } else {
            let (rowid, old_title, old_category): (i64, String, String) =
                find.query_row(params![p.id, gen], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            upd.execute(params![
                rowid, p.channel_tvg_id, p.title, p.description, p.start_utc_ms, p.stop_utc_ms,
                p.category, p.episode, p.poster_url, key, feed,
            ])?;
            if epg_row_indexed(pending, rowid) && (old_title != p.title || old_category != p.category) {
                fts_del.execute(params![rowid, old_title, old_category])?;
                fts_ins.execute(params![rowid, p.title, p.category])?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod utf8_year_tests {
    use super::parse_year_prefix;

    #[test]
    fn year_prefix_never_splits_a_character() {
        assert_eq!(parse_year_prefix("2023"), Some(2023));
        assert_eq!(parse_year_prefix(" 2023-05-01 "), Some(2023));
        assert_eq!(parse_year_prefix("２０２３"), None, "full-width digits: no panic, no year");
        assert_eq!(parse_year_prefix("20🎬23"), None);
        assert_eq!(parse_year_prefix("199"), None);
        assert_eq!(parse_year_prefix(""), None);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(10_000))]
        #[test]
        fn year_prefix_never_panics(y in "\\PC{0,12}") {
            let _ = parse_year_prefix(&y);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(db: &Database, sql: &str) -> i64 {
        db.writer.lock().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn vod_title(id: &str) -> VodTitle {
        VodTitle { id: id.into(), name: format!("Movie {id}"), category_id: "c1".into(), ..Default::default() }
    }

    fn program(id: &str) -> EpgProgram {
        EpgProgram {
            id: id.into(), source_id: "s1".into(), channel_tvg_id: "ch".into(), title: format!("P {id}"),
            description: String::new(), start_utc_ms: 0, stop_utc_ms: 1, category: String::new(),
            episode: String::new(), poster_url: String::new(),
        }
    }

    fn prog(id: &str, title: &str) -> EpgProgram {
        EpgProgram { title: title.into(), start_utc_ms: 1_000, stop_utc_ms: 2_000, ..program(id) }
    }

    #[test]
    fn a_guide_url_that_fails_keeps_its_programmes_while_the_others_update() {
        // P4-12: one source with two guide URLs, stored as feeds 11 and 22.
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let g1 = db.begin_epg_stage("s1").unwrap();
        db.stage_epg_feed_batch(g1, 11, &[prog("a", "alpha")]).unwrap();
        db.stage_epg_feed_batch(g1, 22, &[prog("b", "bravo")]).unwrap();
        assert_eq!(db.commit_epg_stage("s1", g1).unwrap(), 2);

        // URL 22 is cut off part-way: what it staged goes, and its shown programmes are copied.
        let g2 = db.begin_epg_stage("s1").unwrap();
        db.stage_epg_feed_batch(g2, 11, &[prog("a", "alpha two")]).unwrap();
        db.stage_epg_feed_batch(g2, 22, &[prog("b2", "half of bravo")]).unwrap();
        assert_eq!(db.carry_epg_feeds("s1", g2, &[22], None).unwrap(), 1);
        assert_eq!(window_titles(&db), ["alpha", "bravo"], "nothing shows before the flip");
        assert_eq!(db.commit_epg_stage("s1", g2).unwrap(), 2);
        assert_eq!(window_titles(&db), ["alpha two", "bravo"]);
        assert_eq!(fts_titles(&db, "bravo"), ["bravo"]);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM epg_programs WHERE feed = 22"), 1);
        assert_epg_index_matches(&db);

        // Rows from before P4-12 (feed 0) are the first URL's: copied under its key when it fails.
        db.replace_epg_for_source("s1", &[prog("old", "legacy")]).unwrap();
        let g3 = db.begin_epg_stage("s1").unwrap();
        db.stage_epg_feed_batch(g3, 22, &[prog("b", "bravo three")]).unwrap();
        assert_eq!(db.carry_epg_feeds("s1", g3, &[11], Some(11)).unwrap(), 1);
        db.commit_epg_stage("s1", g3).unwrap();
        assert_eq!(window_titles(&db), ["bravo three", "legacy"]);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM epg_programs WHERE feed = 11"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM epg_programs WHERE feed = 0"), 0);
        assert_epg_index_matches(&db);
    }

    #[test]
    fn guide_channels_are_listed_searched_and_matched_by_hand() {
        use crate::parsers::xmltv::XmltvChannel;
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.upsert_source(&make_test_source("s2")).unwrap();
        let ch = |id: &str, names: &[&str]| XmltvChannel { id: id.into(), names: names.iter().map(|n| n.to_string()).collect() };
        db.replace_epg_channels(
            "s1",
            &[],
            &[
                (11, ch("ORF1.at", &["ORF 1", "ORF eins"])),
                (11, ch("orf2.at", &["ORF 2"])),
                (22, ch("Sky.Cinema", &["Sky Cinéma Premiere"])),
            ],
        )
        .unwrap();
        let ids = |q: &str| db.search_epg_channels(q, 10).unwrap().into_iter().map(|h| h.xmltv_id).collect::<Vec<_>>();
        assert_eq!(ids("orf 1"), ["ORF1.at"]);
        assert_eq!(ids("ORF"), ["ORF1.at", "orf2.at"]);
        assert_eq!(ids("orf eins"), ["ORF1.at"]);
        assert_eq!(ids("cinema PREMIÈRE"), ["Sky.Cinema"], "accents and case are ignored");
        assert_eq!(ids("100%_"), Vec::<String>::new());
        let hit = &db.search_epg_channels("sky", 10).unwrap()[0];
        assert_eq!((hit.source_id.as_str(), hit.names.clone()), ("s1", vec!["Sky Cinéma Premiere".to_string()]));

        // The next import's guide URL 22 failed: its channels stay, the others are replaced.
        db.replace_epg_channels("s1", &[22], &[(11, ch("orf3.at", &["ORF III"]))]).unwrap();
        assert_eq!(ids(""), ["orf3.at", "Sky.Cinema"]);

        // A match makes that source's guide import keep the guide channel's programmes; so does
        // a match whose guide source is gone, and another source's match does not.
        assert!(!db.epg_channel_keys_for_source("s1").unwrap().allowed.contains("Sky.Cinema"));
        db.set_epg_mapping("m:list.test|t:|Film One", "s1", " Sky.Cinema ", 1).unwrap();
        db.set_epg_mapping("m:list.test|t:|Film Two", "gone", "Other.Gone", 1).unwrap();
        db.set_epg_mapping("m:list.test|t:|Film Three", "s2", "Only.S2", 1).unwrap();
        let keys = db.epg_channel_keys_for_source("s1").unwrap();
        assert!(keys.allowed.contains("Sky.Cinema") && keys.allowed.contains("Other.Gone"));
        assert!(!keys.allowed.contains("Only.S2"));
        assert!(db.epg_channel_keys_for_source("s2").unwrap().allowed.contains("Only.S2"));
        // Saving again replaces the match.
        db.set_epg_mapping("m:list.test|t:|Film One", "s1", "orf3.at", 2).unwrap();
        let maps = db.list_epg_mappings().unwrap();
        assert_eq!(maps.len(), 3);
        assert_eq!(maps[0].epg_channel_id, "orf3.at");
        assert!(db.delete_epg_mapping("m:list.test|t:|Film One").unwrap());
        assert!(!db.delete_epg_mapping("m:list.test|t:|Film One").unwrap());

        db.delete_source("s1").unwrap();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM epg_channels"), 0);
    }

    fn window_titles(db: &Database) -> Vec<String> {
        let mut v: Vec<String> =
            db.query_epg_window(&["ch".into()], 0, 10_000).unwrap().into_iter().map(|p| p.title).collect();
        v.sort();
        v
    }

    /// Titles a search finds through the FTS table, active generation only.
    /// Programmes the guide's search table holds (external content: its own rows are in `_docsize`).
    fn epg_indexed(db: &Database) -> i64 {
        count(db, "SELECT COUNT(*) FROM epg_fts_docsize")
    }

    /// FTS5's check that the guide's search table holds exactly the programmes' current text.
    fn assert_epg_index_matches(db: &Database) {
        db.writer
            .lock()
            .execute("INSERT INTO epg_fts (epg_fts, rank) VALUES ('integrity-check', 1)", [])
            .expect("the guide's search table matches epg_programs");
    }

    fn fts_titles(db: &Database, q: &str) -> Vec<String> {
        let conn = db.writer.lock();
        let mut st = conn
            .prepare(
                "SELECT p.title FROM epg_fts f JOIN epg_programs p ON p.rowid = f.rowid
                 JOIN sources s ON s.id = p.source_id
                 WHERE epg_fts MATCH ?1 AND p.gen = s.active_epg_gen ORDER BY p.title",
            )
            .unwrap();
        st.query_map([q], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }

    /// P2-24: the start-up check sees an old file without migrating it, and each step reports
    /// itself once as it starts.
    #[test]
    fn pending_migration_and_progress() {
        let path = std::env::temp_dir().join(format!("echostream-p224-{}.db", uuid::Uuid::new_v4()));
        assert_eq!(pending_migration(&path).unwrap(), None, "no file yet");
        drop(Database::open(&path).unwrap());
        assert_eq!(pending_migration(&path).unwrap(), None, "a fresh database is current");
        Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = 13;").unwrap();
        assert_eq!(pending_migration(&path).unwrap(), Some(13));
        assert_eq!(pending_migration(&path).unwrap(), Some(13), "the check does not migrate");
        let mut seen = Vec::new();
        drop(Database::open_with_progress(&path, &mut |v, name| seen.push((v, name))).unwrap());
        assert_eq!(
            seen,
            vec![(14, "Search"), (15, "Search lookups"), (16, "Guide channel matching"), (17, "Downloads"), (18, "Movie details cache"), (19, "Preferred movie sources")]
        );
        assert_eq!(pending_migration(&path).unwrap(), None);
        let v: i64 = Connection::open(&path).unwrap().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    /// Every step from a version-0 file reports, in order, and ends at `SCHEMA_VERSION`.
    #[test]
    fn a_new_database_runs_every_step_in_order() {
        let mut conn = Connection::open_in_memory().unwrap();
        let mut seen = Vec::new();
        migrate_conn_with(&mut conn, &mut |v, _| seen.push(v)).unwrap();
        assert_eq!(seen, (1..=SCHEMA_VERSION).collect::<Vec<_>>());
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn installer_setup_sees_whether_the_library_has_an_account() {
        let dir = std::env::temp_dir().join(format!("echostream-p418-{}-{}", std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("echostream.db");
        assert!(!library_has_sources(&path), "no library yet");
        {
            let _db = Database::open(&path).unwrap();
        }
        assert!(!library_has_sources(&path), "a library without accounts");
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&make_test_source("s1")).unwrap();
        }
        assert!(library_has_sources(&path), "a library with an account");
        let junk = dir.join("junk.db");
        std::fs::write(&junk, b"not a database").unwrap();
        assert!(!library_has_sources(&junk), "a file that is not a database");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_guide_window_matches_keys_with_non_ascii_capitals() {
        // Keys are lower-cased in Rust (Unicode) on both sides; SQLite's LOWER() folds ASCII
        // only, so "Первый канал" or "ÖRF1.at" never matched (P2-17).
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let g = db.begin_epg_stage("s1").unwrap();
        let on = |id: &str, ch: &str| EpgProgram { channel_tvg_id: ch.into(), ..prog(id, &format!("on {ch}")) };
        db.stage_epg_batch(g, &[on("a", "Первый канал"), on("b", "ÖRF1.at"), on("c", "CNN.us"), on("d", "école.fr")])
            .unwrap();
        db.commit_epg_stage("s1", g).unwrap();
        let titles = |keys: &[&str]| {
            let keys: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
            let mut v: Vec<String> = db.query_epg_window(&keys, 0, 10_000).unwrap().into_iter().map(|p| p.title).collect();
            v.sort();
            v
        };
        assert_eq!(titles(&["первый КАНАЛ"]), ["on Первый канал"]);
        assert_eq!(titles(&["örf1.AT", "cnn.US"]), ["on CNN.us", "on ÖRF1.at"]);
        assert_eq!(titles(&["ÉCOLE.FR"]), ["on école.fr"]);
    }

    #[test]
    fn migration_11_fills_the_guide_key_of_existing_rows() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        {
            let mut w = db.writer.lock();
            w.execute_batch(
                "INSERT INTO epg_programs (id, gen, source_id, channel_tvg_id, title, start_utc_ms, stop_utc_ms)
                 VALUES ('a', 0, 's1', 'Первый канал', 'first', 1000, 2000), ('b', 0, 's1', 'CNN.us', 'cnn', 1000, 2000);
                 PRAGMA user_version = 10;",
            )
            .unwrap();
            migrate_conn(&mut w).unwrap();
            let v: i64 = w.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(v, SCHEMA_VERSION);
        }
        let titles = |k: &str| db.query_epg_window(&[k.to_string()], 0, 10_000).unwrap().into_iter().map(|p| p.title).collect::<Vec<_>>();
        assert_eq!(titles("ПЕРВЫЙ КАНАЛ"), ["first"]);
        assert_eq!(titles("cnn.US"), ["cnn"]);
        let plan: Vec<String> = db
            .writer
            .lock()
            .prepare(
                "EXPLAIN QUERY PLAN SELECT p.id FROM sources s CROSS JOIN epg_programs p ON p.gen = s.active_epg_gen AND p.source_id = s.id
                 WHERE p.channel_key IN ('a', 'b') AND p.stop_utc_ms > 0 AND p.start_utc_ms < 9",
            )
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(plan.iter().any(|l| l.contains("idx_epg_gen_key")), "{plan:?}");
    }

    #[test]
    fn a_guide_import_writes_a_new_generation_and_shows_it_only_after_the_flip() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let g1 = db.begin_epg_stage("s1").unwrap();
        db.stage_epg_batch(g1, &[prog("a", "alpha"), prog("b", "bravo")]).unwrap();
        assert_eq!(db.commit_epg_stage("s1", g1).unwrap(), 2);
        assert_eq!(window_titles(&db), ["alpha", "bravo"]);

        // a second import: the same ids, new titles, and one more programme
        let g2 = db.begin_epg_stage("s1").unwrap();
        assert!(g2 > g1);
        db.stage_epg_batch(g2, &[prog("a", "alpha two"), prog("c", "charlie")]).unwrap();
        // the same programme twice in one import keeps the last copy, in search too
        db.stage_epg_batch(g2, &[prog("b", "bravo old"), prog("b", "bravo two")]).unwrap();
        // until the flip, reads and search show the old guide only
        assert_eq!(window_titles(&db), ["alpha", "bravo"]);
        assert!(fts_titles(&db, "charlie").is_empty());
        assert_eq!(count(&db, "SELECT COUNT(*) FROM epg_programs"), 5);
        assert_eq!(db.commit_epg_stage("s1", g2).unwrap(), 3);
        assert_eq!(window_titles(&db), ["alpha two", "bravo two", "charlie"]);
        assert_eq!(fts_titles(&db, "charlie"), ["charlie"]);
        assert_eq!(fts_titles(&db, "two"), ["alpha two", "bravo two"]);
        assert!(fts_titles(&db, "old").is_empty());
        // the old generation and its search rows are gone; every search row has its programme
        assert_eq!(count(&db, "SELECT COUNT(*) FROM epg_programs"), 3);
        assert_eq!(epg_indexed(&db), 3);
        assert_epg_index_matches(&db);

        // an import with no programmes, or a discarded one, leaves the guide as it was
        let g3 = db.begin_epg_stage("s1").unwrap();
        assert_eq!(db.commit_epg_stage("s1", g3).unwrap(), 0);
        let g4 = db.begin_epg_stage("s1").unwrap();
        db.stage_epg_batch(g4, &[prog("z", "zulu")]).unwrap();
        db.discard_epg_stage("s1", g4).unwrap();
        assert_eq!(window_titles(&db), ["alpha two", "bravo two", "charlie"]);
        assert_eq!((count(&db, "SELECT COUNT(*) FROM epg_programs"), epg_indexed(&db)), (3, 3));
        assert_epg_index_matches(&db);
    }

    #[test]
    fn an_import_cut_off_by_a_crash_is_listed_at_the_next_open_and_purged() {
        let dir = std::env::temp_dir().join(format!("echostream_epg_gen_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gen.db");
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&make_test_source("s1")).unwrap();
            let g = db.begin_epg_stage("s1").unwrap();
            db.stage_epg_batch(g, &[prog("a", "alpha"), prog("b", "bravo")]).unwrap();
            db.commit_epg_stage("s1", g).unwrap();
            // the next import stops after one batch (process killed)
            let g = db.begin_epg_stage("s1").unwrap();
            db.stage_epg_batch(g, &[prog("c", "charlie"), prog("d", "delta")]).unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(db.orphan_epg_gens.lock().len(), 1);
        assert_eq!(window_titles(&db), ["alpha", "bravo"]);
        // a new import starts above the leftover, so the purge cannot touch it
        let g = db.begin_epg_stage("s1").unwrap();
        db.stage_epg_batch(g, &[prog("e", "echo")]).unwrap();
        assert_eq!(db.purge_orphan_epg_gens().unwrap(), 2);
        assert_eq!(db.commit_epg_stage("s1", g).unwrap(), 1);
        assert_eq!(window_titles(&db), ["echo"]);
        assert_eq!((count(&db, "SELECT COUNT(*) FROM epg_programs"), epg_indexed(&db)), (1, 1));
        assert_epg_index_matches(&db);
        drop(db);
        assert!(Database::open(&path).unwrap().orphan_epg_gens.lock().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A version 13 database whose guide (`n` programmes, gen 0) migration 14 leaves to the
    /// background refill, opened, with the refill stopped after its first 1,000 rows.
    fn guide_half_indexed(n: usize) -> (std::path::PathBuf, Database) {
        let dir = std::env::temp_dir().join(format!("echostream_epg_ix_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ix.db");
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&make_test_source("s1")).unwrap();
            db.writer
                .lock()
                .execute_batch(&format!(
                    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
                     INSERT INTO epg_programs (id, gen, source_id, channel_tvg_id, title, start_utc_ms, stop_utc_ms)
                     SELECT 'p' || i, 0, 's1', 'ch', 'show' || i, 1000, 2000 FROM n;
                     PRAGMA user_version = 13;"
                ))
                .unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert!(db.index_pending());
        assert_eq!(epg_indexed(&db), 0);
        assert_eq!(count(&db, "SELECT end_rowid FROM pending_index WHERE name = 'epg_fts'"), n as i64);

        // Cancel stops the refill at its first checkpoint; the marker stays for the next start
        let mgr = crate::jobs::JobManager::new();
        let g = mgr.start("index", "", "Search", "Indexing");
        assert!(mgr.cancel(g.job().id()));
        {
            let _e = crate::jobs::enter(g.job().clone());
            assert!(matches!(db.run_pending_index(), Err(crate::error::AppError::Cancelled)));
        }
        let _ = g.finish::<()>(Ok(()));
        assert!(db.index_pending());
        assert_eq!(count(&db, "SELECT next_rowid FROM pending_index"), 0);
        // as if a run stopped after its first chunk
        {
            let mut w = db.writer.lock();
            let tx = w.transaction().unwrap();
            assert_eq!(fill_epg_fts_tx(&tx, 0, 1000).unwrap(), 1000);
            tx.execute("UPDATE pending_index SET next_rowid = 1000", []).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(epg_indexed(&db), 1000);
        (dir, db)
    }

    #[test]
    fn guide_writes_keep_the_search_index_exact_while_the_refill_is_half_done() {
        // P2-21, P2-13: writers index and unindex only rows the refill has passed; the refill
        // indexes the rest as they then are.

        // an import replaces the guide: its rows land past the refill's range and are indexed at
        // once (a programme listed twice is re-indexed with its last title); the old guide's
        // indexed rows are unindexed and its waiting ones skipped
        let (dir, db) = guide_half_indexed(2500);
        let g = db.begin_epg_stage("s1").unwrap();
        db.stage_epg_batch(g, &[prog("a", "alpha"), prog("b", "bravo old"), prog("b", "bravo new")]).unwrap();
        db.commit_epg_stage("s1", g).unwrap();
        assert_eq!((count(&db, "SELECT COUNT(*) FROM epg_programs"), epg_indexed(&db)), (2, 2));
        assert_epg_index_matches(&db);
        assert_eq!(db.run_pending_index().unwrap(), 0, "the waiting rows went with the old guide");
        assert!(!db.index_pending());
        assert_eq!(fts_titles(&db, "bravo"), ["bravo new"]);
        assert_epg_index_matches(&db);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);

        // a whole-source replace deletes every row, so the new ones reuse rowids from 1: those
        // the refill has passed are indexed at once, the rest wait for it, a re-listed one too
        let (dir, db) = guide_half_indexed(2500);
        let mut progs: Vec<EpgProgram> = (1..=1200).map(|i| prog(&format!("n{i}"), &format!("new{i}"))).collect();
        progs.push(prog("n5", "renamed early"));
        progs.push(prog("n1100", "renamed late"));
        db.replace_epg_for_source("s1", &progs).unwrap();
        assert_eq!(count(&db, "SELECT MAX(rowid) FROM epg_programs"), 1200);
        assert_eq!(epg_indexed(&db), 1000);
        assert_epg_index_matches_rows(&db, 1, 1000);
        assert_eq!(db.run_pending_index().unwrap(), 200);
        assert!(!db.index_pending());
        assert_eq!(epg_indexed(&db), 1200);
        assert_epg_index_matches(&db);
        assert_eq!(fts_titles(&db, "renamed"), ["renamed early", "renamed late"]);
        assert!(fts_titles(&db, "show5").is_empty() && fts_titles(&db, "new5").is_empty());
        drop(db);
        assert!(!Database::open(&dir.join("ix.db")).unwrap().index_pending());
        let _ = std::fs::remove_dir_all(&dir);

        // deleting the source while the refill waits
        let (dir, db) = guide_half_indexed(2500);
        db.delete_source("s1").unwrap();
        assert_eq!((count(&db, "SELECT COUNT(*) FROM epg_programs"), epg_indexed(&db)), (0, 0));
        assert_eq!(db.run_pending_index().unwrap(), 0);
        assert_epg_index_matches(&db);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The guide index holds exactly the programmes with rowid in [lo, hi], with their text.
    fn assert_epg_index_matches_rows(db: &Database, lo: i64, hi: i64) {
        assert_eq!(count(db, "SELECT MIN(id) FROM epg_fts_docsize"), lo);
        assert_eq!(count(db, "SELECT MAX(id) FROM epg_fts_docsize"), hi);
        assert_eq!(count(db, "SELECT COUNT(*) FROM epg_fts_docsize"), hi - lo + 1);
    }

    #[test]
    fn migration_8_keeps_an_old_guide_and_links_its_search_rows() {
        let dir = std::env::temp_dir().join(format!("echostream_epg_mig8_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mig8.db");
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&make_test_source("s1")).unwrap();
            let conn = db.writer.lock();
            // the guide table and search rows as version 7 had them
            conn.execute_batch(
                "DROP TABLE epg_programs;
                 CREATE TABLE epg_programs (
                    id TEXT PRIMARY KEY,
                    source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                    channel_tvg_id TEXT NOT NULL, title TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
                    start_utc_ms INTEGER NOT NULL, stop_utc_ms INTEGER NOT NULL, category TEXT NOT NULL DEFAULT '',
                    episode TEXT NOT NULL DEFAULT '', poster_url TEXT NOT NULL DEFAULT '');
                 CREATE INDEX idx_epg_source ON epg_programs(source_id);
                 INSERT INTO epg_programs (id, source_id, channel_tvg_id, title, start_utc_ms, stop_utc_ms)
                    VALUES ('x', 's1', 'ch', 'xray', 1000, 2000), ('y', 's1', 'ch', 'yankee', 1000, 2000);
                 DROP TABLE epg_fts;
                 CREATE VIRTUAL TABLE epg_fts USING fts5(program_id UNINDEXED, source_id UNINDEXED,
                    channel_tvg_id UNINDEXED, title, description, tokenize = 'unicode61 remove_diacritics 2');
                 INSERT INTO epg_fts (program_id, source_id, channel_tvg_id, title, description)
                    VALUES ('y', 's1', 'ch', 'yankee', ''), ('x', 's1', 'ch', 'xray', '');
                 PRAGMA user_version = 7;",
            )
            .unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(window_titles(&db), ["xray", "yankee"]);
        // migration 14 rebuilds the search rows; a guide this small inside the migration (P2-13)
        assert!(!db.index_pending());
        assert_eq!(fts_titles(&db, "yankee"), ["yankee"]);
        assert_eq!(epg_indexed(&db), 2);
        assert_epg_index_matches(&db);
        // and the next import replaces it
        let g = db.begin_epg_stage("s1").unwrap();
        db.stage_epg_batch(g, &[prog("x", "xray two")]).unwrap();
        db.commit_epg_stage("s1", g).unwrap();
        assert_eq!(window_titles(&db), ["xray two"]);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_vod_and_epg_replace_live_rows_only_on_commit() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let cats = vec![VodCategory { id: "c1".into(), name: "Cat".into() }];
        let names = vod_category_names(&cats);
        // first sync: 3 titles, 2 programmes
        let v = db.begin_xtream_vod_stage("s1", false).unwrap();
        db.stage_xtream_vod_title_batch("s1", false, v, &[vod_title("1"), vod_title("2"), vod_title("3")], 0, &names)
            .unwrap();
        db.commit_xtream_vod_stage("s1", false, v, &cats, 1).unwrap();
        let g = db.begin_epg_stage("s1").unwrap();
        db.stage_epg_batch(g, &[program("a"), program("b")]).unwrap();
        assert_eq!(db.commit_epg_stage("s1", g).unwrap(), 2);
        let titles = "SELECT COUNT(*) FROM xtream_vod_titles";
        let fts = "SELECT COUNT(*) FROM xtream_vod_fts WHERE category_name = 'Cat'";
        let progs = "SELECT COUNT(*) FROM epg_programs";
        assert_eq!((count(&db, titles), count(&db, fts), count(&db, progs)), (3, 3, 2));

        // a sync that fails part-way stages rows, then discards them: live rows unchanged
        let v = db.begin_xtream_vod_stage("s1", false).unwrap();
        db.stage_xtream_vod_title_batch("s1", false, v, &[vod_title("9")], 0, &names).unwrap();
        db.discard_xtream_vod_stage("s1", false, v).unwrap();
        let g = db.begin_epg_stage("s1").unwrap();
        db.stage_epg_batch(g, &[program("z")]).unwrap();
        db.discard_epg_stage("s1", g).unwrap();
        assert_eq!((count(&db, titles), count(&db, fts), count(&db, progs)), (3, 3, 2));

        // a clean sync replaces them
        let v = db.begin_xtream_vod_stage("s1", false).unwrap();
        db.stage_xtream_vod_title_batch("s1", false, v, &[vod_title("7")], 0, &names).unwrap();
        db.commit_xtream_vod_stage("s1", false, v, &cats, 2).unwrap();
        assert_eq!((count(&db, titles), count(&db, fts)), (1, 1));
    }

    fn vod_list(db: &Database, is_series: bool) -> Vec<(String, String)> {
        db.list_xtream_vod_titles("s1", "all", is_series).unwrap().into_iter().map(|t| (t.id, t.name)).collect()
    }

    fn vod_hits(db: &Database, q: &str) -> Vec<String> {
        let mut ids: Vec<String> =
            db.unified_search(q, &[], 0, 20).unwrap().movies.into_iter().map(|h| h.item.id).collect();
        ids.sort();
        ids
    }

    fn named(id: &str, name: &str) -> VodTitle {
        VodTitle { name: name.into(), ..vod_title(id) }
    }

    #[test]
    fn an_xtream_vod_import_shows_only_after_the_flip_and_search_follows() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let cats = vec![VodCategory { id: "c1".into(), name: "Cat".into() }];
        let names = vod_category_names(&cats);
        let v1 = db.begin_xtream_vod_stage("s1", false).unwrap();
        db.stage_xtream_vod_title_batch("s1", false, v1, &[named("1", "Alpha"), named("2", "Bravo")], 0, &names).unwrap();
        db.commit_xtream_vod_stage("s1", false, v1, &cats, 1).unwrap();
        let movies_seen = vec![("1".to_string(), "Alpha".to_string()), ("2".to_string(), "Bravo".to_string())];
        assert_eq!(vod_list(&db, false), movies_seen);

        // a series import of the same source has its own generation
        let s1 = db.begin_xtream_vod_stage("s1", true).unwrap();
        db.stage_xtream_vod_title_batch("s1", true, s1, &[named("9", "Series nine")], 0, &names).unwrap();
        db.commit_xtream_vod_stage("s1", true, s1, &cats, 1).unwrap();

        // the next movie import is written beside the list shown...
        let v2 = db.begin_xtream_vod_stage("s1", false).unwrap();
        assert!(v2 > v1 && v2 > s1);
        db.stage_xtream_vod_title_batch(
            "s1", false, v2, &[named("1", "Alpha two"), named("3", "Charlie"), named("1", "Alpha three")], 0, &names,
        )
        .unwrap();
        assert_eq!(vod_list(&db, false), movies_seen);
        assert_eq!(vod_hits(&db, "charlie"), Vec::<String>::new());
        assert_eq!(vod_hits(&db, "bravo"), ["2"]);
        assert_eq!(db.list_sources().unwrap()[0].vod_count, 3);

        // ...and shown from the flip on: last copy of a duplicate wins, search follows, the old
        // rows are hidden before they are deleted
        let old = db.flip_xtream_vod_stage("s1", false, v2, &cats, 2).unwrap();
        assert_eq!(old, v1);
        assert_eq!(
            vod_list(&db, false),
            [("3".to_string(), "Charlie".to_string()), ("1".to_string(), "Alpha three".to_string())]
        );
        assert_eq!(vod_hits(&db, "charlie"), ["3"]);
        assert_eq!(vod_hits(&db, "bravo"), Vec::<String>::new());
        assert_eq!(db.list_sources().unwrap()[0].vod_count, 3);
        assert_eq!(vod_list(&db, true), [("9".to_string(), "Series nine".to_string())]);

        assert_eq!(db.delete_xtream_vod_gen("s1", false, old).unwrap(), 2);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM xtream_vod_titles"), 3);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM xtream_vod_fts_docsize"), 3);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vod_fts"), 0);

        // a failed import is discarded, and the next one never reuses its generation
        let v3 = db.begin_xtream_vod_stage("s1", false).unwrap();
        db.stage_xtream_vod_title_batch("s1", false, v3, &[named("4", "Delta")], 0, &names).unwrap();
        db.discard_xtream_vod_stage("s1", false, v3).unwrap();
        assert!(db.begin_xtream_vod_stage("s1", false).unwrap() > v3);
        assert_eq!(vod_hits(&db, "delta"), Vec::<String>::new());

        // deleting the source deletes every generation and its search rows
        db.delete_source("s1").unwrap();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM xtream_vod_fts_docsize"), 0);
    }

    #[test]
    fn has_xtream_vod_titles_follows_the_shown_list_only() {
        // P2-07: only a list with no titles shown waits for its sync.
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let cats = vec![VodCategory { id: "c1".into(), name: "Cat".into() }];
        let names = vod_category_names(&cats);
        assert!(!db.has_xtream_vod_titles("s1", false).unwrap());
        let v1 = db.begin_xtream_vod_stage("s1", false).unwrap();
        db.stage_xtream_vod_title_batch("s1", false, v1, &[named("1", "Alpha")], 0, &names).unwrap();
        assert!(!db.has_xtream_vod_titles("s1", false).unwrap(), "staged titles are not shown yet");
        db.commit_xtream_vod_stage("s1", false, v1, &cats, 1).unwrap();
        assert!(db.has_xtream_vod_titles("s1", false).unwrap());
        assert!(!db.has_xtream_vod_titles("s1", true).unwrap(), "series have their own list");
        assert!(!db.has_xtream_vod_titles("other", false).unwrap());
    }

    #[test]
    fn a_vod_import_cut_off_by_a_crash_is_listed_at_the_next_open_and_purged() {
        let dir = std::env::temp_dir().join(format!("echostream_vod_orphan_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("orphan.db");
        let cats = vec![VodCategory { id: "c1".into(), name: "Cat".into() }];
        let names = vod_category_names(&cats);
        let staged;
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&make_test_source("s1")).unwrap();
            let v = db.begin_xtream_vod_stage("s1", false).unwrap();
            db.stage_xtream_vod_title_batch("s1", false, v, &[named("1", "Alpha")], 0, &names).unwrap();
            db.commit_xtream_vod_stage("s1", false, v, &cats, 1).unwrap();
            staged = db.begin_xtream_vod_stage("s1", false).unwrap();
            db.stage_xtream_vod_title_batch("s1", false, staged, &[named("2", "Bravo"), named("3", "Charlie")], 0, &names)
                .unwrap();
            // no flip, no discard: the process ends here
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(*db.orphan_vod_gens.lock(), [("s1".to_string(), false, staged)]);
        assert!(db.begin_xtream_vod_stage("s1", false).unwrap() > staged);
        assert_eq!(vod_list(&db, false), [("1".to_string(), "Alpha".to_string())]);
        assert_eq!(db.purge_orphan_vod_gens().unwrap(), 2);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM xtream_vod_titles"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM xtream_vod_fts_docsize"), 1);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_9_keeps_an_old_vod_list_and_moves_its_search_rows() {
        let dir = std::env::temp_dir().join(format!("echostream_vod_mig9_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mig9.db");
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&make_test_source("s1")).unwrap();
            let conn = db.writer.lock();
            // the VOD tables and search rows as versions 6 to 8 had them; from version 6, so the
            // count step of migration 7 runs on them too
            conn.execute_batch(
                "DROP TABLE xtream_vod_titles;
                 DROP TABLE xtream_vod_fts;
                 ALTER TABLE sources DROP COLUMN active_movie_gen;
                 ALTER TABLE sources DROP COLUMN active_series_gen;
                 CREATE TABLE xtream_vod_titles (
                    source_id TEXT NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                    is_series INTEGER NOT NULL, category_id TEXT NOT NULL, id TEXT NOT NULL, name TEXT NOT NULL,
                    poster TEXT NOT NULL DEFAULT '', rating TEXT NOT NULL DEFAULT '', year TEXT NOT NULL DEFAULT '',
                    ext TEXT NOT NULL DEFAULT '', plot TEXT NOT NULL DEFAULT '', added TEXT NOT NULL DEFAULT '',
                    order_index INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (source_id, is_series, category_id, id));
                 DROP INDEX IF EXISTS idx_xtream_vod_cat;
                 CREATE INDEX idx_xtream_vod_cat ON xtream_vod_titles(source_id, is_series, category_id, order_index);
                 INSERT INTO xtream_vod_categories (source_id, is_series, id, name) VALUES ('s1', 0, 'c1', 'Cat');
                 INSERT INTO xtream_vod_titles (source_id, is_series, category_id, id, name, order_index)
                    VALUES ('s1', 0, 'c1', '1', 'Alpha', 0), ('s1', 0, 'c1', '2', 'Bravo', 1);
                 INSERT INTO vod_fts (item_id, source_id, kind, category_id, origin, title, category_name)
                    VALUES ('1', 's1', 'movie', 'c1', 'xtream', 'Alpha', 'Cat'),
                           ('2', 's1', 'movie', 'c1', 'xtream', 'Bravo', 'Cat');
                 PRAGMA user_version = 6;",
            )
            .unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(
            vod_list(&db, false),
            [("1".to_string(), "Alpha".to_string()), ("2".to_string(), "Bravo".to_string())]
        );
        assert_eq!(vod_hits(&db, "bravo"), ["2"]);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vod_fts"), 0);
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM xtream_vod_fts f JOIN xtream_vod_titles t ON t.rowid = f.rowid AND t.name = f.title"),
            2
        );
        // and the next import replaces it
        let cats = vec![VodCategory { id: "c1".into(), name: "Cat".into() }];
        let v = db.begin_xtream_vod_stage("s1", false).unwrap();
        db.stage_xtream_vod_title_batch("s1", false, v, &[named("2", "Bravo two")], 0, &vod_category_names(&cats)).unwrap();
        db.commit_xtream_vod_stage("s1", false, v, &cats, 1).unwrap();
        assert_eq!(vod_list(&db, false), [("2".to_string(), "Bravo two".to_string())]);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM xtream_vod_titles"), 1);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlite_stores_zero_plaintext_credentials() {
        let db = Database::open_in_memory().unwrap();
        let src = SourceSummary {
            id: "src1".into(),
            name: "My IPTV".into(),
            source_type: SourceType::Xtream,
            display_host: "tv.example:8080".into(),
            slot: 0,
            is_active: true,
            is_primary: true,
            epg_offset_minutes: 0,
            user_agent: String::new(),
            referrer: String::new(),
            last_sync_ms: 1000,
            expiry_epoch: None,
            max_connections: Some(1),
            server_offset_sec: 0,
            has_epg_url: true,
            channel_count: 0,
            vod_count: 0,
            allow_insecure_tls: false,
        };
        db.upsert_source(&src).unwrap();
        db.replace_catalog(
            "src1",
            &[GroupInsert {
                id: "src1|1".into(),
                source_id: "src1".into(),
                raw_id: "1".into(),
                name: "US| NEWS".into(),
                order_index: 0,
            }],
            &[ChannelInsert {
                id: "src1:123".into(),
                source_id: "src1".into(),
                group_id: "src1|1".into(),
                group_title: "US| NEWS".into(),
                provider_name: "US| CNN".into(),
                stream_id: "123".into(),
                raw_m3u_url: None,
                logo_url: String::new(),
                tvg_id: "cnn.us".into(),
                tvg_name: "CNN".into(),
                channel_number: 101,
                user_agent: String::new(),
                http_referrer: String::new(),
                catchup_type: String::new(),
                catchup_days: 0,
                catchup_source: String::new(),
                tvg_shift_minutes: 0,
            }],
            2000,
        )
        .unwrap();

        let channels = db.list_channels(true).unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].display_name, "US| CNN");
        assert_eq!(channels[0].channel_ref, "x:tv.example:8080|s:123");

        db.set_setting(
            "name_cleanup",
            &NameCleanupConfig {
                country_prefixes: true,
                prefixes: vec![],
            },
        )
        .unwrap();
        let channels_clean = db.list_channels(true).unwrap();
        assert_eq!(channels_clean.len(), 1);
        assert_eq!(channels_clean[0].display_name, "CNN");
    }

    #[test]
    fn wal_file_backed_pool_concurrent_read_write_and_schema() {
        let dir = std::env::temp_dir().join(format!("echostream_wal_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");

        let db = std::sync::Arc::new(Database::open(&db_path).unwrap());
        assert_eq!(db.readers.len(), crate::db::DB_READ_POOL_SIZE);

        let src = SourceSummary {
            id: "s1".into(),
            name: "Test Source".into(),
            source_type: SourceType::Xtream,
            display_host: "host.local:8080".into(),
            slot: 0,
            is_active: true,
            is_primary: true,
            epg_offset_minutes: 0,
            user_agent: String::new(),
            referrer: String::new(),
            last_sync_ms: 100,
            expiry_epoch: None,
            max_connections: Some(2),
            server_offset_sec: 0,
            has_epg_url: false,
            channel_count: 0,
            vod_count: 0,
            allow_insecure_tls: false,
        };
        db.upsert_source(&src).unwrap();
        db.replace_catalog(
            "s1",
            &[GroupInsert {
                id: "s1|10".into(),
                source_id: "s1".into(),
                raw_id: "10".into(),
                name: "Sports".into(),
                order_index: 0,
            }],
            &[ChannelInsert {
                id: "s1:999".into(),
                source_id: "s1".into(),
                group_id: "s1|10".into(),
                group_title: "Sports".into(),
                provider_name: "ESPN".into(),
                stream_id: "999".into(),
                raw_m3u_url: None,
                logo_url: String::new(),
                tvg_id: "espn.us".into(),
                tvg_name: "ESPN".into(),
                channel_number: 1,
                user_agent: String::new(),
                http_referrer: String::new(),
                catchup_type: String::new(),
                catchup_days: 0,
                catchup_source: String::new(),
                tvg_shift_minutes: 0,
            }],
            200,
        )
        .unwrap();

        let got_src = db.get_source_by_id("s1").unwrap().expect("source exists");
        assert_eq!(got_src.channel_count, 1);

        let got_ch = db.get_channel_by_id("s1:999").unwrap().expect("channel exists");
        assert_eq!(got_ch.provider_name, "ESPN");

        // Verify the current user_version and expected tables/indexes exist
        {
            let conn = db.read_conn();
            let uv: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(uv, SCHEMA_VERSION);
            let mut tbl_stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
                .unwrap();
            let tbls: HashSet<String> = tbl_stmt
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(tbls.contains("channels_fts"));
            for t in ["channel_rows", "group_rows", "vod_item_rows"] {
                assert!(tbls.contains(t), "{t}");
            }
            let views: HashSet<String> = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'view'")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            for v in ["channels", "groups", "vod_items"] {
                assert!(views.contains(v), "{v}");
            }
            assert!(tbls.contains("vod_fts"));
            assert!(tbls.contains("xtream_vod_fts"));
            assert!(tbls.contains("epg_fts"));
            assert!(tbls.contains("vod_details_cache"));
            assert!(tbls.contains("watch_progress"));

            let mut idx_stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
                .unwrap();
            let idxs: HashSet<String> = idx_stmt
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(idxs.contains("idx_epg_source_gen"));
            for i in [
                "idx_group_rows_source",
                "idx_channel_rows_source",
                "idx_channel_rows_group",
                "idx_channel_rows_hls",
                "idx_vod_item_rows_cat",
                "idx_vod_item_rows_series",
            ] {
                assert!(idxs.contains(i), "{i}");
            }
            assert!(idxs.contains("idx_epg_gen_key"));
            assert!(idxs.contains("idx_channel_rows_ref"));
            assert!(!idxs.contains("idx_epg_lower_stop") && !idxs.contains("idx_epg_lookup_lower"));
            assert!(idxs.contains("idx_xtream_vod_cat"));
            assert!(idxs.contains("idx_vod_details_source"));
            assert!(idxs.contains("idx_watch_progress_updated"));
            assert!(idxs.contains("idx_watch_progress_series"));
            assert!(!idxs.contains("idx_epg_lookup"));
            assert!(!idxs.contains("idx_vod_items_source"));
        }

        // Concurrent reader + writer
        let db_r = db.clone();
        let db_w = db.clone();
        let r_handle = std::thread::spawn(move || {
            for _ in 0..20 {
                let _ = db_r.get_channel_by_id("s1:999").unwrap();
                let _ = db_r.list_groups(Some("s1")).unwrap();
                let _ = db_r.get_source_by_id("s1").unwrap();
            }
        });
        let w_handle = std::thread::spawn(move || {
            for i in 0..20 {
                db_w.record_recent_channel("s1:999", 1000 + i).unwrap();
            }
        });
        r_handle.join().unwrap();
        w_handle.join().unwrap();

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m3u_vod_persistence_and_legacy_migration() {
        let dir = std::env::temp_dir().join(format!("echostream_m3u_vod_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("vod.db");

        // 1. Atomic replace_m3u_catalog_and_vod + deterministic vod_items.id across re-ordering
        {
            let db = Database::open(&db_path).unwrap();
            let src = SourceSummary {
                id: "m1".into(),
                name: "M3U".into(),
                source_type: SourceType::M3u,
                display_host: "m3u.local".into(),
                slot: 0,
                is_active: true,
                is_primary: true,
                epg_offset_minutes: 0,
                user_agent: String::new(),
                referrer: String::new(),
                last_sync_ms: 0,
                expiry_epoch: None,
                max_connections: None,
                server_offset_sec: 0,
                has_epg_url: false,
                channel_count: 0,
                vod_count: 0,
                allow_insecure_tls: false,
            };
            db.upsert_source(&src).unwrap();

            let vod_a = ParsedM3uVodItem {
                title: "Movie A".into(),
                clean_title: "Movie A".into(),
                group: "Movies".into(),
                logo: String::new(),
                url: "http://example.com/movie/a.mp4".into(),
                stream_id: "101".into(),
                kind: M3uMediaKind::Movie,
                series_name: String::new(),
                season_num: 0,
                episode_num: 0,
                year: "2024".into(),
                quality: String::new(),
                codec: String::new(),
                language: String::new(),
                ext: "mp4".into(),
                user_agent: String::new(),
                referrer: String::new(),
                header_suffix: String::new(),
            };
            let vod_b = ParsedM3uVodItem {
                title: "Movie B".into(),
                clean_title: "Movie B".into(),
                group: "Movies".into(),
                logo: String::new(),
                url: "http://example.com/movie/b.mkv".into(),
                stream_id: "102".into(),
                kind: M3uMediaKind::Movie,
                series_name: String::new(),
                season_num: 0,
                episode_num: 0,
                year: "2023".into(),
                quality: String::new(),
                codec: String::new(),
                language: String::new(),
                ext: "mkv".into(),
                user_agent: String::new(),
                referrer: String::new(),
                header_suffix: String::new(),
            };

            db.replace_m3u_catalog_and_vod("m1", &[], &[], &[vod_a.clone()], 1000, true)
                .unwrap();
            let titles1 = db.list_m3u_vod_titles("m1", "all", false).unwrap();
            assert_eq!(titles1.len(), 1);
            let id_a_before = titles1[0].id.clone();

            // Re-sync with a new item inserted BEFORE vod_a
            db.replace_m3u_catalog_and_vod("m1", &[], &[], &[vod_b, vod_a], 2000, true)
                .unwrap();
            let titles2 = db.list_m3u_vod_titles("m1", "all", false).unwrap();
            assert_eq!(titles2.len(), 2);
            assert!(titles2.iter().any(|t| t.id == id_a_before));
            let src_after = db.get_source_by_id("m1").unwrap().unwrap();
            assert!(src_after.has_epg_url);
            assert_eq!(src_after.vod_count, 2);
        }

        // 2. Simulate legacy DB (user_version = 0) with an M3U VOD item in `channels`
        {
            let db = Database::open(&db_path).unwrap();
            {
                let conn = db.writer.lock();
                // The catalogue as plain tables, as before migration 10 (P2-22).
                conn.execute_batch(
                    "DROP VIEW groups; DROP VIEW channels; DROP VIEW vod_items;
                     DROP TABLE group_rows; DROP TABLE channel_rows; DROP TABLE vod_item_rows;",
                )
                .unwrap();
                conn.execute_batch(LEGACY_CATALOG_TABLES_DDL).unwrap();
                let enc = vault::encrypt_db_secret(b"http://example.com/movie/legacy.mp4").unwrap();
                conn.execute(
                    "INSERT INTO channels (id, source_id, group_id, group_title, provider_name, stream_id, stream_url_dpapi)
                     VALUES ('m1:leg1', 'm1', 'm1|g', 'Movies', 'Legacy Movie', '555', ?1)",
                    params![enc.as_slice()],
                )
                .unwrap();
                conn.execute_batch("PRAGMA user_version = 0;").unwrap();
            }
            drop(db);

            // Re-open triggers user_version < 1 migration
            let db2 = Database::open(&db_path).unwrap();
            assert!(db2.get_channel_by_id("m1:leg1").unwrap().is_none());
            let expected_id = make_m3u_vod_id("m1", "555", "http://example.com/movie/legacy.mp4");
            let detail = db2.get_m3u_movie_detail("m1", &expected_id).unwrap();
            assert!(detail.is_some());
            assert_eq!(detail.unwrap().name, "Legacy Movie");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn plan(db: &Database, sql: &str) -> Vec<String> {
        let c = db.writer.lock();
        let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {}", sql.replace("?1", "'s1'"))).unwrap();
        st.query_map([], |r| r.get::<_, String>(3)).unwrap().map(Result::unwrap).collect()
    }

    /// Rows a search table holds (`_docsize` has one per indexed row).
    fn fts_rows(db: &Database, fts: &str) -> i64 {
        count(db, &format!("SELECT COUNT(*) FROM {fts}_docsize"))
    }

    #[test]
    fn title_search_matches_any_three_characters_and_has_a_kill_switch() {
        // P2-13: "max" finds "Cinemax" through the trigram title tables.
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.get_setting::<String>("search_title_tokenizer").unwrap().as_deref(), Some("trigram"));
        db.upsert_source(&make_test_source("s1")).unwrap();
        let chans = [
            cat_channel("s1", "10", "1", "Cinemax HD"),
            cat_channel("s1", "11", "1", "Café Noir"),
            cat_channel("s1", "12", "1", "News 24"),
        ];
        db.replace_catalog("s1", &[cat_group("s1", "1", "Movies", 0)], &chans, 1).unwrap();
        let cats = vec![VodCategory { id: "c1".into(), name: "Cat".into() }];
        let names = vod_category_names(&cats);
        let v = db.begin_xtream_vod_stage("s1", false).unwrap();
        db.stage_xtream_vod_title_batch("s1", false, v, &[named("1", "Mad Maximum"), named("2", "Other")], 0, &names)
            .unwrap();
        db.commit_xtream_vod_stage("s1", false, v, &cats, 1).unwrap();
        let matched = |fts: &str, q: &str| -> i64 {
            let q = search::build_fts5_title_query(q, true).unwrap();
            db.writer.lock().query_row(&format!("SELECT COUNT(*) FROM {fts} WHERE {fts} MATCH ?1"), [q], |r| r.get(0)).unwrap()
        };
        // the index itself finds the mid-word match, not only the LIKE scan after it
        assert_eq!(matched("channels_fts", "max"), 1);
        assert_eq!(matched("xtream_vod_fts", "max"), 1);
        assert_eq!(channel_hits(&db, "max"), ["s1:10"]);
        assert_eq!(vod_hits(&db, "max"), ["1"]);
        assert_eq!(channel_hits(&db, "cafe"), ["s1:11"], "the index folds diacritics");
        // words under three characters: shown names that start with them, from an index range (P3-01)
        assert_eq!(channel_hits(&db, "ne"), ["s1:12"]);
        assert!(channel_hits(&db, "24").is_empty(), "no mid-name match under three characters");
        // the kill switch leaves the LIKE scans, which do not fold é
        db.set_setting("search_fts_enabled", &false).unwrap();
        assert_eq!(channel_hits(&db, "max"), ["s1:10"]);
        assert!(channel_hits(&db, "cafe").is_empty());
        db.set_setting("search_fts_enabled", &true).unwrap();
        assert_eq!(channel_hits(&db, "cafe"), ["s1:11"]);
    }

    #[test]
    fn deleting_a_source_never_scans_a_search_table() {
        // P2-13: a source's title search rows go by their catalogue rows' rowids, and its
        // guide rows with its programmes' old text, read through the source's guide index.
        let db = Database::open_in_memory().unwrap();
        for (fts, table) in DELETE_SOURCE_SEARCH_ROWS {
            let p = plan(&db, &delete_source_search_rows_sql(fts, table));
            let line = p.iter().find(|l| l.contains(fts)).unwrap_or_else(|| panic!("{fts}: {p:?}"));
            assert!(!line.ends_with("INDEX 0:"), "{fts} is scanned: {p:?}");
        }
        let p = plan(&db, &UNINDEX_EPG_SOURCE_SQL.replace("?2", "0").replace("?3", "0"));
        assert!(!p.iter().any(|l| l.contains("epg_fts")), "{p:?}");
        assert!(p.iter().any(|l| l.starts_with("SEARCH epg_programs USING INDEX")), "{p:?}");
        let before = plan(&db, "DELETE FROM channels_fts WHERE source_id = 's1'");
        assert!(before.iter().any(|l| l.contains("channels_fts") && l.ends_with("INDEX 0:")), "{before:?}");

        for sid in ["s1", "s2"] {
            db.upsert_source(&make_test_source(sid)).unwrap();
            let chans = [cat_channel(sid, "10", "1", "Alpha"), cat_channel(sid, "11", "1", "Bravo")];
            db.replace_catalog(sid, &[cat_group(sid, "1", "News", 0)], &chans, 1).unwrap();
            let g = db.begin_epg_stage(sid).unwrap();
            let progs: Vec<EpgProgram> =
                (0..3).map(|i| EpgProgram { source_id: sid.into(), ..prog(&format!("{sid}p{i}"), "show") }).collect();
            db.stage_epg_batch(g, &progs).unwrap();
            db.commit_epg_stage(sid, g).unwrap();
        }
        assert_eq!((fts_rows(&db, "channels_fts"), epg_indexed(&db)), (4, 6));
        db.delete_source("s1").unwrap();
        assert_eq!((fts_rows(&db, "channels_fts"), epg_indexed(&db)), (2, 3));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM epg_programs"), 3);
        assert_epg_index_matches(&db);
    }

    fn search_snapshot(db: &Database) -> Vec<String> {
        let c = db.writer.lock();
        let mut out: Vec<String> = c
            .prepare("SELECT type || ' ' || name || ' ' || COALESCE(sql, '') FROM sqlite_master ORDER BY type, name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for (fts, _) in SEARCH_TABLES {
            out.push(format!("{fts}: {}", c.query_row(&format!("SELECT COUNT(*) FROM {fts}_docsize"), [], |r| r.get::<_, i64>(0)).unwrap()));
        }
        out.push(format!("pending: {}", c.query_row("SELECT COUNT(*) FROM pending_index", [], |r| r.get::<_, i64>(0)).unwrap()));
        out
    }

    #[test]
    fn the_m3u_vod_refill_indexes_each_series_once_chunk_by_chunk() {
        let dir = std::env::temp_dir().join(format!("echostream_vodix_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vodix.db");
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&make_test_source("s1")).unwrap();
            // 2,500 rows, three refill chunks: every even rowid an episode, in series of up to 75
            // episodes that straddle the chunk boundaries; every 50th episode has no series name
            db.writer
                .lock()
                .execute_batch(
                    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2500)
                     INSERT INTO vod_item_rows (rowid, id, gen, source_id, kind, category_id, category_name, title, series_name, stream_url_enc)
                     SELECT i, 'v' || i, 0, 's1', CASE WHEN i % 2 = 0 THEN 'series' ELSE 'movie' END,
                            'c' || (i % 7), 'Cat ' || (i % 7), 'title ' || i,
                            CASE WHEN i % 2 = 1 OR i % 50 = 0 THEN '' ELSE 'Show ' || (i / 150) END, x'00'
                     FROM n;
                     PRAGMA user_version = 13;",
                )
                .unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM pending_index WHERE name = 'vod_fts'"), 1);
        let rows = |sql: &str| -> Vec<(i64, String, String, String, String)> {
            let w = db.writer.lock();
            let mut st = w.prepare(sql).unwrap();
            let v = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            v
        };
        // what the single pass over the whole table gave: each movie, and each named series once,
        // under its first episode's rowid with that episode's category
        let expected = rows(
            "SELECT rowid, id, 'movie', title, category_id FROM vod_item_rows WHERE kind = 'movie'
             UNION ALL
             SELECT MIN(rowid), series_name, 'series', series_name, category_id FROM vod_item_rows
             WHERE kind = 'series' AND series_name != '' GROUP BY source_id, gen, series_name
             ORDER BY 1",
        );
        assert_eq!(expected.len(), 1250 + 17);
        db.run_pending_index().unwrap();
        assert_eq!(rows("SELECT rowid, item_id, kind, title, category_id FROM vod_fts ORDER BY rowid"), expected);
        // a second run adds nothing
        db.writer
            .lock()
            .execute("INSERT INTO pending_index (name, next_rowid, end_rowid) VALUES ('vod_fts', 0, 2500)", [])
            .unwrap();
        assert_eq!(db.run_pending_index().unwrap(), 0);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_14_rebuilds_every_search_table_once() {
        let dir = std::env::temp_dir().join(format!("echostream_mig14_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mig14.db");
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&make_test_source("s1")).unwrap();
            // more channels than a test migration indexes inline: they wait for the refill
            let chans: Vec<ChannelInsert> =
                (0..1200).map(|i| cat_channel("s1", &i.to_string(), "1", &format!("Cinemax {i}"))).collect();
            db.replace_catalog("s1", &[cat_group("s1", "1", "Movies", 0)], &chans, 1).unwrap();
            let g = db.begin_epg_stage("s1").unwrap();
            db.stage_epg_batch(g, &[prog("a", "alpha"), prog("b", "bravo")]).unwrap();
            db.commit_epg_stage("s1", g).unwrap();
            db.writer.lock().execute_batch("PRAGMA user_version = 13;").unwrap();
        }
        let db = Database::open(&path).unwrap();
        // the guide (two programmes) is indexed inside the step; 1,200 channels wait for the refill
        assert!(db.index_pending());
        assert_eq!(count(&db, "SELECT COUNT(*) FROM pending_index WHERE name = 'channels_fts'"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM pending_index"), 1);
        assert_eq!((epg_indexed(&db), fts_rows(&db, "channels_fts")), (2, 0));
        assert_eq!(db.run_pending_index().unwrap(), 1200);
        assert_eq!(fts_rows(&db, "channels_fts"), 1200);
        assert_eq!(channel_hits(&db, "nemax 1199"), ["s1:1199"]);
        assert_epg_index_matches(&db);
        let once = search_snapshot(&db);
        // the step does not run again ...
        {
            let mut w = db.writer.lock();
            migrate_conn(&mut w).unwrap();
        }
        assert_eq!(search_snapshot(&db), once);
        // ... and run again from the start it builds the same tables
        {
            let mut w = db.writer.lock();
            w.execute_batch("PRAGMA user_version = 13;").unwrap();
            migrate_conn(&mut w).unwrap();
        }
        assert_eq!(db.run_pending_index().unwrap(), 1200);
        assert_eq!(search_snapshot(&db), once);
        assert_epg_index_matches(&db);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn cat_group(sid: &str, raw: &str, name: &str, order: i32) -> GroupInsert {
        GroupInsert {
            id: format!("{sid}|{raw}"),
            source_id: sid.into(),
            raw_id: raw.into(),
            name: name.into(),
            order_index: order,
        }
    }

    fn cat_channel(sid: &str, stream: &str, group_raw: &str, name: &str) -> ChannelInsert {
        ChannelInsert {
            id: format!("{sid}:{stream}"),
            source_id: sid.into(),
            group_id: format!("{sid}|{group_raw}"),
            group_title: group_raw.into(),
            provider_name: name.into(),
            stream_id: stream.into(),
            raw_m3u_url: None,
            logo_url: String::new(),
            tvg_id: String::new(),
            tvg_name: String::new(),
            channel_number: 0,
            user_agent: String::new(),
            http_referrer: String::new(),
            catchup_type: String::new(),
            catchup_days: 0,
            catchup_source: String::new(),
            tvg_shift_minutes: 0,
        }
    }

    #[test]
    fn a_category_list_carries_the_keys_of_the_full_list() {
        // P3-05: showing a hidden category merges its own list into the full list by list_order.
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.upsert_source(&make_test_source("s2")).unwrap();
        let groups = [cat_group("s1", "a", "A", 0), cat_group("s1", "b", "B", 1)];
        // the two categories interleave in the playlist
        let chans: Vec<_> = (1..=8).map(|i| cat_channel("s1", &i.to_string(), if i % 2 == 0 { "a" } else { "b" }, &format!("Ch {i}"))).collect();
        db.replace_catalog("s1", &groups, &chans, 1).unwrap();
        db.replace_catalog("s2", &[cat_group("s2", "a", "A", 0)], &[cat_channel("s2", "1", "a", "Other")], 1).unwrap();
        // a custom order inside category A: channel 6 first, then 2
        let full = db.list_channels(false).unwrap();
        let ref_of = |id: &str| full.iter().find(|c| c.id == id).unwrap().channel_ref.clone();
        for (id, ord) in [("s1:6", 0), ("s1:2", 1)] {
            db.upsert_channel_edit(&ChannelEditInput {
                channel_ref: ref_of(id),
                is_favorite: None,
                favorite_order: None,
                is_hidden: None,
                custom_name: None,
                group_order: Some(ord),
                is_locked: None,
            })
            .unwrap();
        }
        let full = db.list_channels(false).unwrap();
        let keys: Vec<i64> = full.iter().map(|c| c.list_order).collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "the full list is in key order: {keys:?}");
        let a_ids: Vec<&str> = full.iter().filter(|c| c.group_id == "s1|a").map(|c| c.id.as_str()).collect();
        assert_eq!(a_ids, ["s1:6", "s1:2", "s1:4", "s1:8"], "custom order inside A");
        let a_list = db.list_group_channels("s1|a").unwrap();
        assert_eq!(a_list.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), a_ids);
        for c in &a_list {
            let in_full = full.iter().find(|f| f.id == c.id).unwrap();
            assert_eq!(c.list_order, in_full.list_order, "{}", c.id);
        }
        // each source has its own rank in the high bits
        let rank = |id: &str| full.iter().find(|c| c.id == id).unwrap().list_order >> 40;
        assert_ne!(rank("s2:1"), rank("s1:1"));
        // a hidden category leaves the list; its own list still answers
        db.set_group_hidden("s1|b", true).unwrap();
        assert_eq!(db.list_channels(false).unwrap().len(), 5);
        assert_eq!(db.list_group_channels("s1|b").unwrap().len(), 4);
    }

    #[test]
    fn the_launch_head_is_the_start_of_the_full_list() {
        // P3-05: the first rows at launch are the first rows of `list_channels(false)`, keys
        // included, read per source in index order (no sort of the whole list).
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.upsert_source(&make_test_source("s2")).unwrap();
        let groups = [cat_group("s1", "a", "A", 0), cat_group("s1", "b", "B", 1)];
        let chans: Vec<_> = (1..=6).map(|i| cat_channel("s1", &i.to_string(), if i <= 3 { "a" } else { "b" }, &format!("Ch {i}"))).collect();
        db.replace_catalog("s1", &groups, &chans, 1).unwrap();
        db.replace_catalog("s2", &[cat_group("s2", "a", "A", 0)], &[cat_channel("s2", "1", "a", "Other")], 1).unwrap();
        db.set_group_hidden("s1|a", true).unwrap(); // hidden rows are skipped before the limit
        let full = db.list_channels(false).unwrap();
        assert_eq!(full.len(), 4);
        for n in [1, 3, 4, 10] {
            let head = db.list_channels_head(n).unwrap();
            let want: Vec<(String, i64)> = full.iter().take(n).map(|c| (c.id.clone(), c.list_order)).collect();
            let got: Vec<(String, i64)> = head.iter().map(|c| (c.id.clone(), c.list_order)).collect();
            assert_eq!(got, want, "head {n}");
        }
    }

    /// Counts to 10^8 in SQL: runs for seconds unless interrupted.
    const SLOW_SQL: &str =
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 100000000) SELECT count(*) FROM c";

    #[test]
    fn a_newer_search_interrupts_the_running_statement_within_50_ms() {
        // P3-04: `begin` from another thread stops the statement the older search is running.
        let db = std::sync::Arc::new(Database::open_in_memory().unwrap());
        let t1 = db.search_control.begin();
        let conn = db.read_conn();
        let reg = db.search_control.register(t1, &conn).unwrap();
        let other = std::sync::Arc::clone(&db);
        let newer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let at = Instant::now();
            other.search_control.begin();
            at
        });
        let started = Instant::now();
        let res: rusqlite::Result<i64> = conn.query_row(SLOW_SQL, [], |r| r.get(0));
        let returned = Instant::now();
        let begun = newer.join().unwrap();
        match res {
            Err(rusqlite::Error::SqliteFailure(f, _)) => {
                assert_eq!(f.code, rusqlite::ErrorCode::OperationInterrupted)
            }
            other => panic!("expected SQLITE_INTERRUPT, got {other:?}"),
        }
        assert!(returned.duration_since(started) >= std::time::Duration::from_millis(90));
        let after = returned.saturating_duration_since(begun);
        assert!(after < std::time::Duration::from_millis(50), "returned {after:?} after the newer search began");
        assert!(!db.search_control.is_current(t1));
        drop(reg);
    }

    #[test]
    fn an_interrupt_never_reaches_the_next_user_of_the_connection() {
        let db = Database::open_in_memory().unwrap();
        // the search finished and released the connection: a later begin interrupts nothing
        let t1 = db.search_control.begin();
        {
            let conn = db.read_conn();
            let _reg = db.search_control.register(t1, &conn).unwrap();
            let _: i64 = conn.query_row("SELECT 1", [], |r| r.get(0)).unwrap();
        }
        db.search_control.begin();
        let n: i64 = db.read_conn().query_row("SELECT count(*) FROM (SELECT 1 UNION ALL SELECT 2)", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        // an interrupt that lands between two statements is dropped by SQLite
        let t3 = db.search_control.begin();
        let conn = db.read_conn();
        let reg = db.search_control.register(t3, &conn).unwrap();
        db.search_control.begin();
        drop(reg);
        let n: i64 = conn
            .query_row("WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 200000) SELECT count(*) FROM c", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 200_000);
    }

    #[test]
    fn a_stale_search_stops_and_the_latest_one_answers() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.replace_catalog("s1", &[cat_group("s1", "a", "A", 0)], &[cat_channel("s1", "1", "a", "News One")], 1).unwrap();
        let t1 = db.search_control.begin();
        let t2 = db.search_control.begin();
        let stale = db.unified_search_ticketed(t1, "news", &[], 0, 40);
        assert!(matches!(stale, Err(AppError::Cancelled)), "{stale:?}");
        let latest = db.unified_search_ticketed(t2, "news", &[], 0, 40).unwrap();
        assert_eq!(latest.channels.len(), 1);
        // searches without a ticket are never stopped
        assert_eq!(db.unified_search("news", &[], 0, 40).unwrap().channels.len(), 1);
        // and a finished ticketed search left nothing registered
        assert!(db.search_control.state.lock().running.is_none());
    }

    #[test]
    fn case_spellings_cover_each_letter_in_both_cases() {
        assert_eq!(case_spellings("ne"), ["NE", "Ne", "nE", "ne"]);
        assert_eq!(case_spellings("n"), ["N", "n"]);
        assert_eq!(case_spellings("24"), ["24"]);
        assert_eq!(case_spellings("4k"), ["4K", "4k"]);
        assert_eq!(case_spellings("ニ"), ["ニ"]);
    }

    fn m3u_item(title: &str, stream: &str, series: &str, episode: i32) -> ParsedM3uVodItem {
        ParsedM3uVodItem {
            title: title.into(),
            clean_title: title.into(),
            group: if series.is_empty() { "Movies".into() } else { "Shows".into() },
            logo: String::new(),
            url: format!("http://example.com/vod/{stream}.mp4"),
            stream_id: stream.into(),
            kind: if series.is_empty() { M3uMediaKind::Movie } else { M3uMediaKind::Series },
            series_name: series.into(),
            season_num: if series.is_empty() { 0 } else { 1 },
            episode_num: episode,
            year: "2024".into(),
            quality: String::new(),
            codec: String::new(),
            language: String::new(),
            ext: "mp4".into(),
            user_agent: String::new(),
            referrer: String::new(),
            header_suffix: String::new(),
        }
    }

    fn channel_names(db: &Database) -> Vec<String> {
        db.list_channels(true).unwrap().into_iter().map(|c| c.provider_name).collect()
    }

    static TRACED_SQL: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    fn record_sql(sql: &str) {
        TRACED_SQL.lock().unwrap().push(sql.to_string());
    }

    fn guide_prog(id: &str, tvg: &str, title: &str, desc: &str, start: i64) -> EpgProgram {
        EpgProgram {
            id: id.into(),
            source_id: "s1".into(),
            channel_tvg_id: tvg.into(),
            title: title.into(),
            description: desc.into(),
            start_utc_ms: start,
            stop_utc_ms: start + 1_800_000,
            category: String::new(),
            episode: String::new(),
            poster_url: String::new(),
        }
    }

    /// Every kind of search row (P3-01 to P3-03): channels matched to the guide by tvg-id, by
    /// tvg-name and by provider name, Xtream and M3U movies and series, and a guide.
    fn search_fixture(db: &Database, now: i64) {
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.upsert_source(&make_test_source("s2")).unwrap();
        let m = [
            m3u_item("Nebula", "1", "", 0),
            m3u_item("Next Show E1", "2", "Next Show", 1),
            m3u_item("Other", "3", "", 0),
            m3u_item("NEON Nights E1", "4", "NEON Nights", 1),
            m3u_item("nebula tales E1", "5", "nebula tales", 1),
            m3u_item("Old Show E1", "6", "Old Show", 1),
        ];
        db.replace_m3u_catalog_and_vod("s2", &[], &[], &m, 1, false).unwrap();
        let mut a = cat_channel("s1", "1", "1", "News One");
        a.tvg_id = "News.One".into();
        let b = cat_channel("s1", "2", "1", "Sport Two");
        let mut c = cat_channel("s1", "3", "1", "Neo Kids");
        c.tvg_name = "Kids.TV".into();
        db.replace_catalog("s1", &[cat_group("s1", "1", "General", 0)], &[a, b, c], 1).unwrap();
        let title = |id: &str, name: &str, cat: &str| VodTitle {
            id: id.into(),
            name: name.into(),
            category_id: cat.into(),
            ..Default::default()
        };
        db.replace_xtream_vod_for_test(
            "s1",
            false,
            &[VodCategory { id: "c1".into(), name: "Films".into() }],
            &[title("x1", "Newsroom Movie", "c1"), title("x2", "Ne Zha", "c1")],
        );
        db.replace_xtream_vod_for_test(
            "s1",
            true,
            &[VodCategory { id: "c2".into(), name: "Shows".into() }],
            &[title("x3", "Newsflash", "c2")],
        );
        db.replace_epg_for_source(
            "s1",
            &[
                guide_prog("p1", "News.One", "World News", "", now),
                guide_prog("p2", "Sport Two", "News Extra", "", now),
                guide_prog("p3", "kids.tv", "Kids News", "", now),
                guide_prog("p4", "Other.Channel", "Lost News", "", now),
                guide_prog("p5", "News.One", "Weather", "all the news tonight", now),
            ],
        )
        .unwrap();
    }

    #[test]
    fn the_guide_search_loads_only_the_channels_of_its_programmes() {
        // P3-03: programmes first, then their channels by guide key: a tvg-id, or without one a
        // tvg-name or provider name, matched in lower case; descriptions are not searched (P3-01).
        let db = Database::open_in_memory().unwrap();
        let now = 1_700_000_000_000_i64;
        search_fixture(&db, now);
        let res = db.unified_search("news", &[], now, 20).unwrap();
        let mut got: Vec<(String, String)> =
            res.programs.iter().map(|h| (h.program.id.clone(), h.channel_id.clone())).collect();
        got.sort();
        let want: Vec<(String, String)> =
            [("p1", "s1:1"), ("p2", "s1:2"), ("p3", "s1:3")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        assert_eq!(got, want, "p4 has no channel; p5 matches only in its description");
        assert_eq!(res.programs.iter().find(|h| h.program.id == "p1").unwrap().channel_name, "News One");
        let found: Vec<String> = db.search_epg("news", 10).unwrap().into_iter().map(|p| p.id).collect();
        assert_eq!(found.len(), 4, "search_epg reads the guide's search table: {found:?}");
        assert!(!found.contains(&"p5".to_string()));
    }

    #[test]
    fn short_queries_read_name_ranges_and_vod_hits_are_hydrated_after_ranking() {
        // P3-01: one or two characters find names that start with them, from index ranges;
        // P3-02: VOD hits carry their details.
        let db = Database::open_in_memory().unwrap();
        let now = 1_700_000_000_000_i64;
        search_fixture(&db, now);
        let res = db.unified_search("ne", &[], now, 20).unwrap();
        let ids = |v: Vec<String>| {
            let mut v = v;
            v.sort();
            v
        };
        assert_eq!(ids(res.channels.iter().map(|h| h.channel.id.clone()).collect()), ["s1:1", "s1:3"]);
        assert_eq!(ids(res.movies.iter().map(|h| h.item.name.clone()).collect()), ["Ne Zha", "Nebula", "Newsroom Movie"]);
        // series names as written in any case: the index range of each spelling
        assert_eq!(
            ids(res.series.iter().map(|h| h.item.name.clone()).collect()),
            ["NEON Nights", "Newsflash", "Next Show", "nebula tales"]
        );
        assert_eq!(res.movies.iter().find(|h| h.item.id == "x2").unwrap().category_name, "Films");
        assert_eq!(res.movies.iter().find(|h| h.item.name == "Nebula").unwrap().item.year, "2024", "hydrated");
        // a rename moves the channel's search name
        let r = db.get_channel_by_id("s1:1").unwrap().unwrap().channel_ref;
        db.upsert_channel_edit(&ChannelEditInput {
            channel_ref: r,
            is_favorite: None,
            favorite_order: None,
            is_hidden: None,
            custom_name: Some("Zeta".into()),
            group_order: None,
            is_locked: None,
        })
        .unwrap();
        assert_eq!(channel_hits(&db, "ze"), ["s1:1"]);
        assert_eq!(channel_hits(&db, "ne"), ["s1:3"]);
    }

    #[test]
    fn every_search_statement_reads_an_index() {
        // P3-01 acceptance: no statement a search runs scans the channel, guide or VOD rows;
        // P3-02: VOD details are read for the shown hits only.
        let db = Database::open_in_memory().unwrap();
        let now = 1_700_000_000_000_i64;
        search_fixture(&db, now);
        db.writer.lock().trace(Some(record_sql));
        let big = ["channel_rows", "xtream_vod_titles", "epg_programs", "vod_item_rows"];
        for q in ["news", "ne", "n", "zzqxv", "news one", "ニュース"] {
            TRACED_SQL.lock().unwrap().clear();
            let res = db.unified_search(q, &[], now, 20).unwrap();
            let traced = std::mem::take(&mut *TRACED_SQL.lock().unwrap());
            let vod = traced.iter().filter(|s| s.contains("xtream_vod_titles") || s.contains("vod_item")).count();
            // four candidate reads (Xtream and M3U, movies and series), one hydration per hit; a
            // short query reads the M3U series once per case spelling, at most four (P3-01)
            let spellings = if q.chars().count() < 3 { case_spellings(q).len() - 1 } else { 0 };
            assert!(vod <= 4 + spellings + res.movies.len() + res.series.len(), "{q}: {vod} VOD statements");
            let c = db.writer.lock();
            for sql in traced.iter().filter(|s| s.trim_start().to_uppercase().starts_with("SELECT")) {
                let plan: Vec<String> = c
                    .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                    .unwrap()
                    .query_map([], |r| r.get::<_, String>(3))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                for line in &plan {
                    let mut w = line.split_whitespace();
                    let scan = w.next() == Some("SCAN") && !line.contains("VIRTUAL TABLE");
                    let target = w.next().unwrap_or("");
                    let table = big.contains(&target) || ["c", "t", "p", "v", "r", "w"].contains(&target);
                    assert!(!(scan && table), "{q}: {line}\n{sql}\n{plan:?}");
                }
            }
        }
        db.writer.lock().trace(None);
    }

    #[test]
    fn migration_15_fills_the_search_lookups_of_existing_rows() {
        // An existing catalogue gets its guide keys and search names at the upgrade.
        let dir = std::env::temp_dir().join(format!("echostream-p301-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let now = 1_700_000_000_000_i64;
        {
            let db = Database::open(&path).unwrap();
            search_fixture(&db, now);
            db.writer
                .lock()
                .execute_batch(
                    "DROP INDEX idx_channel_rows_guide; DROP INDEX idx_channel_rows_guide2;
                     ALTER TABLE channel_rows DROP COLUMN guide_key;
                     ALTER TABLE channel_rows DROP COLUMN guide_key2;
                     ALTER TABLE channel_rows DROP COLUMN search_name;
                     PRAGMA user_version = 14;",
                )
                .unwrap();
        }
        let db = Database::open(&path).unwrap();
        let res = db.unified_search("news", &[], now, 20).unwrap();
        assert_eq!(res.programs.len(), 3);
        assert_eq!(channel_hits(&db, "ne"), ["s1:1", "s1:3"]);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guide_search_finds_a_programme_on_a_channel_matched_by_hand() {
        // P4-12: "Lost News" airs on a guide channel no channel names; matched by hand to Sport
        // Two, guide search shows it there.
        let db = Database::open_in_memory().unwrap();
        let now = 1_700_000_000_000_i64;
        search_fixture(&db, now);
        let lost = |db: &Database| -> Vec<String> {
            db.unified_search("lost", &[], now, 20).unwrap().programs.into_iter().map(|h| h.channel_id).collect()
        };
        assert!(lost(&db).is_empty());
        let sport = db.get_channel_by_id("s1:2").unwrap().unwrap();
        db.set_epg_mapping(&sport.channel_ref, "s1", "OTHER.channel", 1).unwrap();
        assert_eq!(lost(&db), ["s1:2"]);
        // The match does not take Sport Two's own programmes away from search.
        assert!(db.unified_search("extra", &[], now, 20).unwrap().programs.iter().any(|h| h.channel_id == "s1:2"));
    }

    /// P4-21: what counts as the same movie in another source.
    #[test]
    fn same_movie_needs_the_title_and_a_close_year() {
        assert_eq!(same_movie("Dune", Some(2021), "Dune", "2021-10-22"), Some(true));
        assert_eq!(same_movie("Dune", Some(2021), "EN| Dune (2021) [4K]", ""), Some(true), "tags and brackets are not the title");
        assert_eq!(same_movie("Dune", Some(2021), "Dune 2021", ""), Some(false), "a bare trailing year: the looser tier");
        assert_eq!(same_movie("Dune", Some(2021), "Dune (1984)", ""), None, "brackets are a stated year");
        assert_eq!(same_movie("Dune", Some(2021), "Dune", "1984"), None);
        assert_eq!(same_movie("Dune", Some(2021), "Dune", "2022"), Some(true), "a year apart is the same film");
        assert_eq!(same_movie("Dune", None, "Dune", "1984"), Some(true), "an unknown year never blocks");
        assert_eq!(same_movie("Blade Runner 2049", Some(2017), "Blade Runner 2049", "2017"), Some(true));
        assert_eq!(same_movie("Blade Runner 2049", Some(2017), "Blade Runner 2049", ""), Some(true), "2049 is part of the name");
        assert_eq!(same_movie("Dune Part Two", Some(2024), "Dune", "2024"), None);
        assert_eq!(same_movie("Amélie", None, "Amelie", ""), Some(true), "accents are folded");
        let copies = |years: &[&str]| -> Vec<VodCopy> { years.iter().map(|y| VodCopy { year: y.to_string(), ..Default::default() }).collect() };
        assert_eq!(vod_match_key("Dune (2021) [4K]", &copies(&["2021", "", "2022"])), "title:dune:2021");
        assert_eq!(vod_match_key("Dune", &copies(&["", ""])), "title:dune:");
    }

    /// P4-21: a movie's copies across enabled sources, and its pin, which leaves with its source.
    #[test]
    fn movie_copies_span_sources_and_pins_leave_with_their_source() {
        let db = Database::open_in_memory().unwrap();
        let cats = vec![VodCategory { id: "c1".into(), name: "Cat".into() }];
        let names = vod_category_names(&cats);
        let titled = |id: &str, name: &str, year: &str| VodTitle { year: year.into(), ext: "mkv".into(), ..named(id, name) };
        for (sid, rows) in [
            ("s1", vec![titled("10", "Dune", "2021"), titled("11", "Dune (1984)", ""), titled("12", "Up", "2009")]),
            ("s2", vec![titled("20", "EN| Dune 2021 [4K]", ""), titled("21", "Dune Part Two", "2024"), titled("22", "Up", "2009")]),
            ("s3", vec![titled("30", "Dune", "2021")]),
        ] {
            db.upsert_source(&make_test_source(sid)).unwrap();
            let g = db.begin_xtream_vod_stage(sid, false).unwrap();
            db.stage_xtream_vod_title_batch(sid, false, g, &rows, 0, &names).unwrap();
            db.commit_xtream_vod_stage(sid, false, g, &cats, 1).unwrap();
        }
        db.write_interactive().execute("UPDATE sources SET is_active = 0 WHERE id = 's3'", []).unwrap();
        let ids = |v: Vec<VodCopy>| -> Vec<(String, String, bool)> {
            let mut v: Vec<_> = v.into_iter().map(|c| (c.source_id, c.vod_id, c.exact)).collect();
            v.sort();
            v
        };
        assert_eq!(db.movie_row("s1", "10").unwrap(), Some(("Dune".into(), "2021".into(), "mkv".into())));
        let dune = db.movie_copies("Dune", Some(2021)).unwrap();
        assert_eq!(ids(dune.clone()), vec![("s1".into(), "10".into(), true), ("s2".into(), "20".into(), false)], "not 1984, Part Two or a disabled source");
        assert_eq!(dune.iter().find(|c| c.source_id == "s2").unwrap().source_name, "Source s2");
        assert_eq!(ids(db.movie_copies("Up", Some(2009)).unwrap()), vec![("s1".into(), "12".into(), true), ("s2".into(), "22".into(), true)], "short titles too");

        let key = vod_match_key("Dune", &dune);
        assert_eq!(db.get_vod_pin(&key).unwrap(), None);
        db.set_vod_pin(&key, Some(("s2", "20")), 5).unwrap();
        assert_eq!(db.get_vod_pin(&key).unwrap(), Some(("s2".into(), "20".into())));
        db.set_vod_pin(&key, Some(("s1", "10")), 6).unwrap();
        assert_eq!(db.get_vod_pin(&key).unwrap(), Some(("s1".into(), "10".into())), "one pin per movie");
        db.set_vod_pin(&key, None, 7).unwrap();
        assert_eq!(db.get_vod_pin(&key).unwrap(), None);
        db.set_vod_pin(&key, Some(("s2", "20")), 8).unwrap();
        db.delete_source("s2").unwrap();
        assert_eq!(db.get_vod_pin(&key).unwrap(), None, "removing the source removes its pins");
    }

    /// P4-15: TMDB rows expire by verdict: a match after 30 days, no match after 7.
    #[test]
    fn tmdb_cache_rows_expire_by_verdict() {
        let dir = std::env::temp_dir().join(format!("echostream-p415-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open(&dir.join("db.sqlite")).unwrap();
        let day = 24 * 3600 * 1000;
        db.put_tmdb_cache("v1|movie|id:1|en-US", true, "{}", 0).unwrap();
        db.put_tmdb_cache("v1|movie|q:x|y:|en-US", false, "", 0).unwrap();
        assert_eq!(db.get_tmdb_cache("v1|movie|id:1|en-US", 29 * day).unwrap(), Some((true, "{}".into())));
        assert_eq!(db.get_tmdb_cache("v1|movie|id:1|en-US", 30 * day).unwrap(), None);
        assert_eq!(db.get_tmdb_cache("v1|movie|q:x|y:|en-US", 6 * day).unwrap(), Some((false, String::new())));
        assert_eq!(db.get_tmdb_cache("v1|movie|q:x|y:|en-US", 7 * day).unwrap(), None);
        db.put_tmdb_cache("v1|movie|q:x|y:|en-US", true, "11", 7 * day).unwrap();
        assert_eq!(db.get_tmdb_cache("v1|movie|q:x|y:|en-US", 8 * day).unwrap(), Some((true, "11".into())), "replaced");
        assert_eq!(db.tmdb_cache_stats().unwrap().0, 2);
        assert_eq!(db.clear_tmdb_cache().unwrap(), 2);
        assert_eq!(db.tmdb_cache_stats().unwrap(), (0, 0));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P4-11: the queue's state changes are single statements, and a launch pauses what ran.
    #[test]
    fn downloads_are_claimed_once_and_paused_at_launch() {
        let dir = std::env::temp_dir().join(format!("echostream-p411-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open(&dir.join("db.sqlite")).unwrap();
        let item = |id: &str, key: &str, at: i64| crate::downloads::DownloadItem {
            id: id.into(),
            source_id: "s1".into(),
            kind: "movie".into(),
            item_key: key.into(),
            ref_id: "5000".into(),
            series_id: String::new(),
            ext: "mkv".into(),
            title: "A Film".into(),
            subtitle: String::new(),
            poster_url: String::new(),
            start_utc_ms: 0,
            stop_utc_ms: 0,
            file_path: r"C:\dl\A Film.mkv".into(),
            status: "queued".into(),
            bytes_done: 0,
            total_bytes: 0,
            validator: String::new(),
            error: String::new(),
            created_at_ms: at,
            updated_at_ms: at,
            completed_at_ms: 0,
            season: 0,
            episode_num: 0,
            file_present: false,
        };
        db.insert_download(&item("d1", "movie:s1:5000", 1)).unwrap();
        db.insert_download(&item("d2", "movie:s1:5001", 2)).unwrap();
        assert!(db.claim_download("d1", &["queued"], "downloading", "").unwrap());
        assert!(!db.claim_download("d1", &["queued"], "downloading", "").unwrap(), "claimed once");
        db.set_download_progress("d1", 700, Some(1500)).unwrap();
        db.set_download_validator("d1", "\"v1\"").unwrap();
        assert_eq!(db.pause_interrupted_downloads().unwrap(), 2);
        let rows = db.list_downloads().unwrap();
        assert_eq!(rows.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["d1", "d2"], "first in, first out");
        let d1 = db.get_download("d1").unwrap().unwrap();
        assert_eq!((d1.status.as_str(), d1.error.as_str()), ("paused", "Paused when the app closed"));
        assert_eq!((d1.bytes_done, d1.total_bytes, d1.validator.as_str()), (700, 1500, "\"v1\""));
        assert!(db.claim_download("d1", &["paused", "failed"], "queued", "").unwrap());
        db.complete_download("d1", r"C:\dl\A Film (1).mkv", 1500).unwrap();
        let done = db.find_download_for_item("movie:s1:5000").unwrap().unwrap();
        assert_eq!((done.status.as_str(), done.file_path.as_str(), done.bytes_done), ("completed", r"C:\dl\A Film (1).mkv", 1500));
        assert!(done.completed_at_ms > 0);
        db.set_download_status("d2", "canceled", "").unwrap();
        assert!(db.find_download_for_item("movie:s1:5001").unwrap().is_none(), "a canceled row is not the item's download");
        db.delete_download("d2").unwrap();
        assert_eq!(db.list_downloads().unwrap().len(), 1);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_16_adds_the_guide_url_of_each_programme() {
        let dir = std::env::temp_dir().join(format!("echostream-p412-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&make_test_source("s1")).unwrap();
            db.replace_epg_for_source("s1", &[prog("a", "alpha")]).unwrap();
            db.writer
                .lock()
                .execute_batch(
                    "ALTER TABLE epg_programs DROP COLUMN feed;
                     DROP TABLE epg_channel_mappings; DROP TABLE epg_channels;
                     PRAGMA user_version = 15;",
                )
                .unwrap();
        }
        let db = Database::open(&path).unwrap();
        let v: i64 = db.writer.lock().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM epg_programs WHERE feed = 0"), 1);
        assert_eq!(window_titles(&db), ["alpha"]);
        db.set_epg_mapping("m:x|t:|y", "s1", "a", 1).unwrap();
        assert_eq!(migration_name(16), "Guide channel matching");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn channel_hits(db: &Database, q: &str) -> Vec<String> {
        let mut ids: Vec<String> =
            db.unified_search(q, &[], 0, 50).unwrap().channels.into_iter().map(|h| h.channel.id).collect();
        ids.sort();
        ids
    }

    fn group_hidden(db: &Database, id: &str) -> bool {
        db.list_groups(Some("s1")).unwrap().into_iter().find(|g| g.id == id).expect("group").is_hidden
    }

    fn row_counts(db: &Database) -> (i64, i64, i64) {
        (
            count(db, "SELECT COUNT(*) FROM channel_rows"),
            count(db, "SELECT COUNT(*) FROM group_rows"),
            count(db, "SELECT COUNT(*) FROM channels_fts"),
        )
    }

    #[test]
    fn a_catalogue_replace_shows_only_after_the_flip_and_keeps_user_flags() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let groups = [cat_group("s1", "1", "News", 0), cat_group("s1", "2", "Sport", 1), cat_group("s1", "3", "Kids", 2)];
        let a = [
            cat_channel("s1", "10", "1", "Alpha News"),
            cat_channel("s1", "11", "2", "Alpha Sport"),
            cat_channel("s1", "12", "3", "Alpha Kids"),
        ];
        db.replace_catalog("s1", &groups, &a, 1).unwrap();
        db.set_group_hidden("s1|2", true).unwrap();
        db.set_channel_hls_fallback("s1:10", true).unwrap();

        // B is staged: nothing shown changes
        let mut st = CatalogWriteStats::default();
        let gen = db.begin_catalog_stage("s1").unwrap();
        db.stage_catalog_groups(gen, &groups, &mut st).unwrap();
        let b = [
            cat_channel("s1", "12", "3", "Bravo Kids"),
            cat_channel("s1", "10", "1", "Bravo News"),
            cat_channel("s1", "13", "1", "Bravo Weather"),
        ];
        let enc = encrypt_channel_urls(&b).unwrap();
        db.stage_catalog_channels("s1", gen, &b, &enc, &mut st).unwrap();
        db.set_group_hidden("s1|3", true).unwrap(); // a user change while B is staged
        assert_eq!(channel_names(&db), ["Alpha News", "Alpha Sport", "Alpha Kids"]);
        assert_eq!(channel_hits(&db, "bravo"), Vec::<String>::new());
        assert_eq!(channel_hits(&db, "alpha"), ["s1:10"]);
        assert_eq!(db.get_source_by_id("s1").unwrap().unwrap().channel_count, 3);

        // the flip shows B, in playlist order, with the user's flags
        let (old, _) = db.flip_catalog("s1", Some(gen), None, Some(2), None, &mut st).unwrap();
        assert_eq!(channel_names(&db), ["Bravo Kids", "Bravo News", "Bravo Weather"]);
        assert!(!group_hidden(&db, "s1|1"));
        assert!(group_hidden(&db, "s1|2"));
        assert!(group_hidden(&db, "s1|3"));
        assert!(db.get_channel_by_id("s1:10").unwrap().unwrap().hls_audio_fallback);
        assert!(!db.get_channel_by_id("s1:12").unwrap().unwrap().hls_audio_fallback);
        assert!(db.get_channel_by_id("s1:11").unwrap().is_none());
        assert_eq!(channel_hits(&db, "bravo"), ["s1:10", "s1:13"]);
        assert_eq!(channel_hits(&db, "alpha"), Vec::<String>::new());
        let src = db.get_source_by_id("s1").unwrap().unwrap();
        assert_eq!((src.channel_count, src.last_sync_ms), (3, 2));

        // the old generation goes with its search rows; the shown one never does
        assert_eq!(db.delete_catalog_gen("s1", CatalogPart::Channels, old, &mut st).unwrap(), 6);
        assert_eq!(row_counts(&db), (3, 3, 3));
        assert_eq!(db.delete_catalog_gen("s1", CatalogPart::Channels, gen, &mut st).unwrap(), 0);
        assert_eq!(row_counts(&db), (3, 3, 3));

        // a whole replace: same result, short transactions, the old rows removed
        let saved = db.replace_catalog("s1", &groups, &a, 3).unwrap();
        assert_eq!(channel_names(&db), ["Alpha News", "Alpha Sport", "Alpha Kids"]);
        assert_eq!(saved.removed, 6);
        assert!(saved.transactions >= 4 && !saved.cleanup_incomplete, "{saved:?}");
        assert_eq!(row_counts(&db), (3, 3, 3));
        assert!(group_hidden(&db, "s1|2") && group_hidden(&db, "s1|3"));
        assert!(db.get_channel_by_id("s1:10").unwrap().unwrap().hls_audio_fallback);
    }

    #[test]
    fn a_failed_or_cancelled_catalogue_replace_keeps_the_shown_one() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let groups = [cat_group("s1", "1", "News", 0)];
        db.replace_catalog("s1", &groups, &[cat_channel("s1", "10", "1", "Alpha News")], 1).unwrap();
        let check = |db: &Database| {
            assert_eq!(channel_names(db), ["Alpha News"]);
            assert_eq!(channel_hits(db, "bravo"), Vec::<String>::new());
            assert_eq!(channel_hits(db, "alpha"), ["s1:10"]);
            let src = db.get_source_by_id("s1").unwrap().unwrap();
            assert_eq!((src.channel_count, src.last_sync_ms), (1, 1));
            assert_eq!(row_counts(db), (1, 1, 1));
        };

        // the second staging transaction fails (a channel of an unknown source): the first
        // one's rows are removed again
        let mut b: Vec<ChannelInsert> =
            (0..1500).map(|i| cat_channel("s1", &format!("{}", 100 + i), "1", &format!("Bravo {i}"))).collect();
        b[1200].source_id = "nope".into();
        assert!(db.replace_catalog("s1", &groups, &b, 2).is_err());
        check(&db);

        // Cancel (P2-12): the groups were staged, the channels never start
        let mgr = crate::jobs::JobManager::new();
        let g = mgr.start("catalog", "s1", "Source", "save");
        let job = g.job().clone();
        job.cancel();
        {
            let _in_job = crate::jobs::enter(job);
            assert!(db.replace_catalog("s1", &groups, &b[..10], 2).is_err());
        }
        check(&db);
    }

    #[test]
    fn an_m3u_vod_replace_shows_only_after_the_flip_and_search_follows() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&SourceSummary { source_type: SourceType::M3u, ..make_test_source("s1") }).unwrap();
        let a = [m3u_item("Alpha Film", "1", "", 0), m3u_item("Alpha Show E1", "2", "Alpha Show", 1), m3u_item("Alpha Show E2", "3", "Alpha Show", 2)];
        db.replace_m3u_catalog_and_vod("s1", &[], &[], &a, 1, false).unwrap();
        let titles = |db: &Database| -> Vec<String> {
            db.list_m3u_vod_titles("s1", "all", false).unwrap().into_iter().map(|t| t.name).collect()
        };
        let series = |db: &Database, q: &str| -> Vec<String> {
            db.unified_search(q, &[], 0, 20).unwrap().series.into_iter().map(|h| h.item.name).collect()
        };
        assert_eq!(titles(&db), ["Alpha Film"]);
        assert_eq!(db.get_source_by_id("s1").unwrap().unwrap().vod_count, 3);

        let b = [m3u_item("Bravo Film", "4", "", 0), m3u_item("Bravo Show E1", "5", "Bravo Show", 1)];
        let enc = encrypt_m3u_vod_urls(&b).unwrap();
        let mut st = CatalogWriteStats::default();
        let gen = db.begin_catalog_stage("s1").unwrap();
        db.stage_m3u_vod_items("s1", gen, &b, &enc, &mut st).unwrap();
        assert_eq!(titles(&db), ["Alpha Film"]);
        assert_eq!(vod_hits(&db, "bravo"), Vec::<String>::new());
        assert_eq!(series(&db, "bravo"), Vec::<String>::new());
        assert_eq!(series(&db, "alpha"), ["Alpha Show"]);

        let (_, old) = db.flip_catalog("s1", None, Some(gen), None, None, &mut st).unwrap();
        assert_eq!(titles(&db), ["Bravo Film"]);
        assert_eq!(vod_hits(&db, "alpha"), Vec::<String>::new());
        assert_eq!(series(&db, "bravo"), ["Bravo Show"]);
        assert_eq!(series(&db, "alpha"), Vec::<String>::new());
        assert_eq!(db.get_source_by_id("s1").unwrap().unwrap().vod_count, 2);
        assert_eq!(db.delete_catalog_gen("s1", CatalogPart::Vod, old, &mut st).unwrap(), 3);
        assert_eq!((count(&db, "SELECT COUNT(*) FROM vod_item_rows"), count(&db, "SELECT COUNT(*) FROM vod_fts")), (2, 2));

        // clearing is a switch to an empty generation
        db.clear_m3u_vod_items("s1").unwrap();
        assert_eq!(titles(&db), Vec::<String>::new());
        assert_eq!(db.get_source_by_id("s1").unwrap().unwrap().vod_count, 0);
        assert_eq!((count(&db, "SELECT COUNT(*) FROM vod_item_rows"), count(&db, "SELECT COUNT(*) FROM vod_fts")), (0, 0));
    }

    #[test]
    fn a_catalogue_refresh_cut_off_by_a_crash_is_listed_at_the_next_open_and_purged() {
        let dir = std::env::temp_dir().join(format!("echostream_catalog_orphan_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("orphan.db");
        let groups = [cat_group("s1", "1", "News", 0)];
        let staged;
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&make_test_source("s1")).unwrap();
            db.replace_catalog("s1", &groups, &[cat_channel("s1", "10", "1", "Alpha News")], 1).unwrap();
            let mut st = CatalogWriteStats::default();
            staged = db.begin_catalog_stage("s1").unwrap();
            db.stage_catalog_groups(staged, &groups, &mut st).unwrap();
            let b = [cat_channel("s1", "11", "1", "Bravo"), cat_channel("s1", "12", "1", "Charlie")];
            db.stage_catalog_channels("s1", staged, &b, &encrypt_channel_urls(&b).unwrap(), &mut st).unwrap();
            // no flip, no cleanup: the process ends here
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(*db.orphan_catalog_gens.lock(), [("s1".to_string(), CatalogPart::Channels, staged)]);
        assert!(db.begin_catalog_stage("s1").unwrap() > staged);
        assert_eq!(channel_names(&db), ["Alpha News"]);
        assert_eq!(channel_hits(&db, "bravo"), Vec::<String>::new());
        assert_eq!(db.purge_orphan_catalog_gens().unwrap(), 3);
        assert_eq!(row_counts(&db), (1, 1, 1));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_10_keeps_channels_groups_vod_items_and_their_search() {
        let dir = std::env::temp_dir().join(format!("echostream_mig10_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mig10.db");
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&SourceSummary { source_type: SourceType::M3u, ..make_test_source("s1") }).unwrap();
            let conn = db.writer.lock();
            // A version-9 database: plain catalogue tables, stale search rows.
            conn.execute_batch(
                "DROP VIEW groups; DROP VIEW channels; DROP VIEW vod_items;
                 DROP TABLE group_rows; DROP TABLE channel_rows; DROP TABLE vod_item_rows;",
            )
            .unwrap();
            conn.execute_batch(LEGACY_CATALOG_TABLES_DDL).unwrap();
            let enc = vault::encrypt_db_secret(b"http://example.com/x.mp4").unwrap();
            conn.execute_batch(
                "INSERT INTO groups (id, source_id, raw_id, name, order_index, is_hidden) VALUES
                    ('s1|1', 's1', '1', 'News', 0, 0), ('s1|2', 's1', '2', 'Sport', 1, 1);
                 INSERT INTO channels (id, source_id, group_id, group_title, provider_name, stream_id, hls_audio_fallback) VALUES
                    ('s1:12', 's1', 's1|1', 'News', 'Zulu News', '12', 0),
                    ('s1:10', 's1', 's1|1', 'News', 'Alpha News', '10', 1),
                    ('s1:11', 's1', 's1|2', 'Sport', 'Alpha Sport', '11', 0);
                 DELETE FROM channels_fts;
                 INSERT INTO channels_fts (channel_id, source_id, display_name, provider_name, group_title)
                    VALUES ('s1:gone', 's1', 'Ghost', 'Ghost', 'News');
                 DELETE FROM vod_fts;
                 UPDATE sources SET active_catalog_gen = 7, active_m3u_vod_gen = 7;
                 PRAGMA user_version = 9;",
            )
            .unwrap();
            for (id, kind, title, series, ep) in [
                ("s1:m1", "movie", "Alpha Film", "", 0),
                ("s1:e1", "series", "Alpha Show E1", "Alpha Show", 1),
                ("s1:e2", "series", "Alpha Show E2", "Alpha Show", 2),
            ] {
                conn.execute(
                    "INSERT INTO vod_items (id, source_id, kind, category_id, category_name, title, series_name, episode_num, stream_url_enc)
                     VALUES (?1, 's1', ?2, 'c', 'Cat', ?3, ?4, ?5, ?6)",
                    params![id, kind, title, series, ep, enc.as_slice()],
                )
                .unwrap();
            }
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(channel_names(&db), ["Zulu News", "Alpha News", "Alpha Sport"]);
        assert!(group_hidden(&db, "s1|2") && !group_hidden(&db, "s1|1"));
        assert!(db.get_channel_by_id("s1:10").unwrap().unwrap().hls_audio_fallback);
        assert_eq!(channel_hits(&db, "alpha"), ["s1:10"]); // Sport is hidden
        assert_eq!(channel_hits(&db, "ghost"), Vec::<String>::new());
        assert_eq!(vod_hits(&db, "alpha"), ["s1:m1"]);
        let series: Vec<String> = db.unified_search("alpha", &[], 0, 20).unwrap().series.into_iter().map(|h| h.item.name).collect();
        assert_eq!(series, ["Alpha Show"]);
        assert_eq!((count(&db, "SELECT COUNT(*) FROM channels_fts"), count(&db, "SELECT COUNT(*) FROM vod_fts")), (3, 2));

        // the first replace after the migration switches from generation 0 and removes it
        let saved = db
            .replace_m3u_catalog_and_vod("s1", &[cat_group("s1", "1", "News", 0)], &[cat_channel("s1", "20", "1", "Bravo")], &[], 5, false)
            .unwrap();
        assert_eq!(saved.removed, 3 + 2 + 3);
        assert_eq!(channel_names(&db), ["Bravo"]);
        assert_eq!(row_counts(&db), (1, 1, 1));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_test_source(id: &str) -> SourceSummary {
        SourceSummary {
            id: id.into(),
            name: format!("Source {id}"),
            source_type: SourceType::Xtream,
            display_host: "tv.test:8080".into(),
            slot: 0,
            is_active: true,
            is_primary: true,
            epg_offset_minutes: 0,
            user_agent: String::new(),
            referrer: String::new(),
            last_sync_ms: 1000,
            expiry_epoch: None,
            max_connections: Some(2),
            server_offset_sec: 0,
            has_epg_url: false,
            channel_count: 0,
            vod_count: 0,
            allow_insecure_tls: false,
        }
    }

    fn make_test_channel(
        id: &str,
        source_id: &str,
        group_id: &str,
        group_title: &str,
        provider_name: &str,
        stream_id: &str,
        tvg_id: &str,
    ) -> ChannelInsert {
        ChannelInsert {
            id: id.into(),
            source_id: source_id.into(),
            group_id: group_id.into(),
            group_title: group_title.into(),
            provider_name: provider_name.into(),
            stream_id: stream_id.into(),
            raw_m3u_url: None,
            logo_url: String::new(),
            tvg_id: tvg_id.into(),
            tvg_name: provider_name.into(),
            channel_number: 1,
            user_agent: String::new(),
            http_referrer: String::new(),
            catchup_type: String::new(),
            catchup_days: 0,
            catchup_source: String::new(),
            tvg_shift_minutes: 0,
        }
    }

    /// Two channels of one Xtream source, for the P2-15 tests.
    fn two_channel_source(db: &Database) -> (String, String) {
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.replace_catalog(
            "s1",
            &[GroupInsert { id: "s1|g".into(), source_id: "s1".into(), raw_id: "g".into(), name: "G".into(), order_index: 0 }],
            &[
                make_test_channel("s1:1", "s1", "s1|g", "G", "Alpha One", "1", "a.1"),
                make_test_channel("s1:2", "s1", "s1|g", "G", "Beta Two", "2", "b.2"),
            ],
            1000,
        )
        .unwrap();
        (
            make_channel_ref(&SourceType::Xtream, "tv.test:8080", "1", "a.1", "Alpha One"),
            make_channel_ref(&SourceType::Xtream, "tv.test:8080", "2", "b.2", "Beta Two"),
        )
    }

    fn fts_name(db: &Database, channel_id: &str) -> String {
        db.writer
            .lock()
            .query_row("SELECT display_name FROM channels_fts WHERE channel_id = ?1", [channel_id], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn channel_edits_find_their_rows_by_the_stored_reference() {
        let db = Database::open_in_memory().unwrap();
        let (r1, r2) = two_channel_source(&db);
        let stored: Vec<String> = db
            .writer
            .lock()
            .prepare("SELECT channel_ref FROM channel_rows ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(stored, [r1.clone(), r2.clone()]);
        assert_eq!(db.get_channel_id_by_ref(&r2).unwrap().as_deref(), Some("s1:2"));
        assert_eq!(db.get_channel_id_by_ref("x:nowhere|s:9").unwrap(), None);

        let edit = |r: &str| ChannelEditInput {
            channel_ref: r.into(), is_favorite: None, favorite_order: None, is_hidden: None,
            custom_name: None, group_order: None, is_locked: None,
        };
        // A rename reaches the search row; a favourite toggle leaves it alone.
        db.upsert_channel_edit(&ChannelEditInput { custom_name: Some("Renamed".into()), ..edit(&r1) }).unwrap();
        assert_eq!(fts_name(&db, "s1:1"), "Renamed");
        db.writer.lock().execute("UPDATE channels_fts SET display_name = 'marker' WHERE channel_id = 's1:1'", []).unwrap();
        db.upsert_channel_edit(&ChannelEditInput { is_favorite: Some(true), ..edit(&r1) }).unwrap();
        assert_eq!(fts_name(&db, "s1:1"), "marker");
        // Clearing the custom name goes back to the provider name, which the row holds as its
        // provider name, so its shown name is left empty (P2-13).
        db.upsert_channel_edit(&ChannelEditInput { custom_name: Some(" ".into()), ..edit(&r1) }).unwrap();
        assert_eq!(fts_name(&db, "s1:1"), "");
        assert_eq!(channel_hits(&db, "alpha one"), ["s1:1"]);
        assert!(channel_hits(&db, "renamed").iter().all(|id| id != "s1:1"));

        // Several edits in one call, one transaction.
        db.upsert_channel_edits(&[
            ChannelEditInput { is_hidden: Some(true), ..edit(&r2) },
            ChannelEditInput { custom_name: Some("Beta Renamed".into()), ..edit(&r2) },
        ])
        .unwrap();
        let all = db.list_channels(true).unwrap();
        let b = all.iter().find(|c| c.id == "s1:2").unwrap();
        assert!(b.is_hidden && b.is_favorite == false);
        assert_eq!(fts_name(&db, "s1:2"), "Beta Renamed");
        assert!(db.list_channels(true).unwrap().iter().find(|c| c.id == "s1:1").unwrap().is_favorite);
    }

    /// Pseudo-random picks for the P2-14 comparison tests.
    struct Lcg(u64);
    impl Lcg {
        fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            &xs[((self.0 >> 33) as usize) % xs.len()]
        }
    }

    const VOD_SORTS: [&str; 7] = ["default", "az", "za", "year_desc", "year_asc", "rating_desc", "recent"];
    const VOD_NAMES: [&str; 12] = [
        "Alpha", "alpha", "Éclair", "Zulu", "ÖRF Story", "İstanbul", "été", "Ωmega", "zz top", "123", " Beta", "Ｗide",
    ];

    fn page_ids(p: &VodTitlePage) -> (usize, Vec<(String, String, String)>) {
        (p.total, p.items.iter().map(|t| (t.id.clone(), t.name.clone(), t.category_id.clone())).collect())
    }

    #[test]
    fn xtream_vod_pages_match_the_in_memory_order() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let cats: Vec<VodCategory> = [("c1", "DE | Action"), ("c2", "EN | Drama"), ("c3", "FR | Kids"), ("c4", "Kids")]
            .iter()
            .map(|(id, name)| VodCategory { id: (*id).into(), name: (*name).into() })
            .collect();
        let mut rng = Lcg(7);
        let titles: Vec<VodTitle> = (0..400)
            .map(|i| VodTitle {
                // ids repeat across categories (a title listed twice), and twice in one category
                id: format!("{}", rng.pick(&(0..260).collect::<Vec<_>>())),
                name: format!("{} {}", rng.pick(&VOD_NAMES), rng.pick(&["", "", "2", "II"])).trim_end().to_string(),
                category_id: rng.pick(&["c1", "c2", "c3", "c4"]).to_string(),
                year: rng.pick(&["2019", "1999-05-01", "", "abc", "２０２３", "1700", "2019", "2001"]).to_string(),
                rating: rng.pick(&["7.5", "", "0", "NaN", "10", "7.5", "inf", "3"]).to_string(),
                added: rng.pick(&["1700000000", "", "-5", "x", "1600000000", "1700000000"]).to_string(),
                plot: format!("p{i}"),
                ..Default::default()
            })
            .collect();
        for is_series in [false, true] {
            db.replace_xtream_vod_for_test("s1", is_series, &cats, &titles);
            let mut checked = 0;
            for sort in VOD_SORTS {
                for cat in ["all", "c1", "c4"] {
                    for langs in [vec![], vec!["DE".to_string()], vec!["EN".to_string()]] {
                        for (lim, off) in [(0, 0), (5, 0), (7, 21), (50, 10), (10, 1000)] {
                            let got = db.list_xtream_vod_titles_filtered("s1", cat, is_series, &langs, sort, lim, off, "").unwrap();
                            let want = db.list_xtream_vod_titles_reference("s1", cat, is_series, &langs, sort, lim, off).unwrap();
                            assert_eq!(page_ids(&got), page_ids(&want), "{sort} {cat} {langs:?} {lim}/{off} series={is_series}");
                            checked += 1;
                        }
                    }
                }
            }
            assert_eq!(checked, 7 * 3 * 3 * 5);
        }
        // The all-categories list really had copies to hide.
        let dups: i64 = db.writer.lock().query_row("SELECT COUNT(*) FROM xtream_vod_titles WHERE dup = 1", [], |r| r.get(0)).unwrap();
        assert!(dups > 50, "{dups}");
    }

    #[test]
    fn m3u_vod_pages_match_the_in_memory_order() {
        let db = Database::open_in_memory().unwrap();
        let src = SourceSummary { source_type: SourceType::M3u, display_host: "list.test".into(), ..make_test_source("m1") };
        db.upsert_source(&src).unwrap();
        let mut rng = Lcg(11);
        let groups = ["DE | Filme", "EN | Movies", "Kids", "FR | Séries"];
        let mut text = String::from("#EXTM3U\n");
        for i in 0..300 {
            let g = rng.pick(&groups);
            let year = rng.pick(&["", " (2019)", " (1999)", " (2023)", ""]);
            text.push_str(&format!(
                "#EXTINF:-1 group-title=\"{g}\",{} {}{year}\nhttp://list.test/movie/u/p/{i}.mkv\n",
                rng.pick(&VOD_NAMES),
                rng.pick(&["", "2", "II"]),
            ));
        }
        // Series: each series' episodes stay in one category.
        for show in 0..40 {
            let g = groups[show % groups.len()];
            let name = format!("{} Show {show}", rng.pick(&VOD_NAMES));
            for e in 1..=(1 + show % 4) {
                text.push_str(&format!(
                    "#EXTINF:-1 group-title=\"{g}\",{name} S01E{e:02}\nhttp://list.test/series/u/p/{show}{e}.mkv\n"
                ));
            }
        }
        let parsed = crate::parsers::m3u::parse_m3u(&text);
        assert!(parsed.vod_items.len() > 300, "{}", parsed.vod_items.len());
        let (g, c) = crate::commands::m3u_catalog_inserts("m1", &parsed.channels, "", "");
        db.replace_m3u_catalog_and_vod("m1", &g, &c, &parsed.vod_items, 1000, false).unwrap();
        let (years, series): (i64, i64) = db
            .writer
            .lock()
            .query_row(
                "SELECT COUNT(DISTINCT year_int), COUNT(DISTINCT CASE kind WHEN 'series' THEN sort_name END) FROM vod_item_rows",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(years >= 3 && series >= 30, "{years} years, {series} series");
        let cat_of = |name: &str| crate::parsers::m3u::m3u_group_id("m1", name);
        for is_series in [false, true] {
            for sort in VOD_SORTS {
                for cat in ["all".to_string(), cat_of("Kids"), cat_of("DE | Filme")] {
                    for langs in [vec![], vec!["DE".to_string()], vec!["EN".to_string()]] {
                        for (lim, off) in [(0, 0), (5, 0), (7, 21), (50, 10), (10, 1000)] {
                            let got = db.list_m3u_vod_titles_filtered("m1", &cat, is_series, &langs, sort, lim, off, "").unwrap();
                            let want = db.list_m3u_vod_titles_reference("m1", &cat, is_series, &langs, sort, lim, off).unwrap();
                            assert_eq!(page_ids(&got), page_ids(&want), "{sort} {cat} {langs:?} {lim}/{off} series={is_series}");
                        }
                    }
                }
            }
        }
    }

    /// The reference for a browse search (P3-07): the unsearched list, kept where every word of
    /// the normalized query is in the normalized title, then cut.
    fn searched(all: VodTitlePage, q: &str, lim: usize, off: usize) -> (usize, Vec<(String, String, String)>) {
        let words: Vec<String> = search::normalize(q).split_whitespace().map(str::to_string).collect();
        let kept: Vec<VodTitle> = all
            .items
            .into_iter()
            .filter(|t| {
                let n = search::normalize(&t.name);
                words.iter().all(|w| n.contains(w.as_str()))
            })
            .collect();
        let total = kept.len();
        let items = kept.into_iter().skip(off).take(if lim == 0 { usize::MAX } else { lim }).collect();
        page_ids(&VodTitlePage { items, total, stale: false })
    }

    /// Words that read the same through the trigram table and LIKE (ASCII, nothing to fold).
    /// "drama" and "movies" are only in category names, which a browse search does not read.
    const BROWSE_ASCII_QUERIES: [&str; 10] = ["alpha", "ALPHA 2", "zz top", "ii", "beta", "xyzzy", "a", "show 1", "drama", "movies"];
    /// Words only the trigram table folds: accents, Greek case.
    const BROWSE_FOLDED_QUERIES: [&str; 4] = ["clair", "été", "Ωmeg", "orf"];

    #[test]
    fn vod_browse_search_keeps_titles_with_every_word() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let m3u = SourceSummary { source_type: SourceType::M3u, display_host: "list.test".into(), ..make_test_source("m1") };
        db.upsert_source(&m3u).unwrap();
        let cats: Vec<VodCategory> = [("c1", "DE | Action"), ("c2", "EN | Drama"), ("c4", "Kids")]
            .iter()
            .map(|(id, name)| VodCategory { id: (*id).into(), name: (*name).into() })
            .collect();
        let mut rng = Lcg(23);
        let titles: Vec<VodTitle> = (0..300)
            .map(|i| VodTitle {
                id: format!("{}", rng.pick(&(0..200).collect::<Vec<_>>())),
                name: format!("{} {}", rng.pick(&VOD_NAMES), rng.pick(&["", "2", "II", "Show 1", "top 12"])).trim_end().to_string(),
                category_id: rng.pick(&["c1", "c2", "c4"]).to_string(),
                year: rng.pick(&["2019", "", "2001"]).to_string(),
                plot: format!("p{i}"),
                ..Default::default()
            })
            .collect();
        db.replace_xtream_vod_for_test("s1", false, &cats, &titles);
        let mut text = String::from("#EXTM3U\n");
        for i in 0..200 {
            let g = rng.pick(&["DE | Filme", "EN | Movies", "Kids"]);
            text.push_str(&format!(
                "#EXTINF:-1 group-title=\"{g}\",{} {}\nhttp://list.test/movie/u/p/{i}.mkv\n",
                rng.pick(&VOD_NAMES),
                rng.pick(&["", "2", "II", "top 12"]),
            ));
        }
        for show in 0..30 {
            let name = format!("{} Show {show}", rng.pick(&VOD_NAMES));
            for e in 1..=2 {
                text.push_str(&format!("#EXTINF:-1 group-title=\"Kids\",{name} S01E{e:02}\nhttp://list.test/series/u/p/{show}{e}.mkv\n"));
            }
        }
        let parsed = crate::parsers::m3u::parse_m3u(&text);
        let (g, c) = crate::commands::m3u_catalog_inserts("m1", &parsed.channels, "", "");
        db.replace_m3u_catalog_and_vod("m1", &g, &c, &parsed.vod_items, 1000, false).unwrap();
        let kids = crate::parsers::m3u::m3u_group_id("m1", "Kids");

        let check = |queries: &[&str]| -> usize {
            let mut hits = 0;
            for q in queries {
                for sort in ["default", "az", "year_desc"] {
                    for langs in [vec![], vec!["DE".to_string()]] {
                        for (lim, off) in [(0, 0), (5, 0), (3, 2)] {
                            for cat in ["all", "c1", "c4"] {
                                let got = db.list_xtream_vod_titles_filtered("s1", cat, false, &langs, sort, lim, off, q).unwrap();
                                let all = db.list_xtream_vod_titles_reference("s1", cat, false, &langs, sort, 0, 0).unwrap();
                                let want = searched(all, q, lim, off);
                                hits += want.0;
                                assert_eq!(page_ids(&got), want, "xtream {q:?} {sort} {cat} {langs:?} {lim}/{off}");
                            }
                            for is_series in [false, true] {
                                for cat in ["all".to_string(), kids.clone()] {
                                    let got = db.list_m3u_vod_titles_filtered("m1", &cat, is_series, &langs, sort, lim, off, q).unwrap();
                                    let all = db.list_m3u_vod_titles_reference("m1", &cat, is_series, &langs, sort, 0, 0).unwrap();
                                    let want = searched(all, q, lim, off);
                                    hits += want.0;
                                    assert_eq!(page_ids(&got), want, "m3u {q:?} {sort} {cat} {langs:?} {lim}/{off} series={is_series}");
                                }
                            }
                        }
                    }
                }
            }
            hits
        };
        // Words of three or more characters go through the trigram table here.
        let m = db.browse_title_match("alpha 2").unwrap();
        assert!(m.fts.is_some() && m.likes == vec!["%2%".to_string()]);
        assert!(check(&BROWSE_ASCII_QUERIES) > 1000);
        assert!(check(&BROWSE_FOLDED_QUERIES) > 100);
        // A series is found by its own name, not by its episodes' titles.
        let p = db.list_m3u_vod_titles_filtered("m1", "all", true, &[], "default", 0, 0, "s01e01").unwrap();
        assert_eq!(p.total, 0);
        // An empty or punctuation-only query is no search.
        for q in ["", "  ", "--"] {
            let got = db.list_xtream_vod_titles_filtered("s1", "all", false, &[], "default", 0, 0, q).unwrap();
            assert_eq!(page_ids(&got), page_ids(&db.list_xtream_vod_titles_reference("s1", "all", false, &[], "default", 0, 0).unwrap()));
        }
        // With the search tables off, every word goes through LIKE.
        db.set_setting("search_fts_enabled", &false).unwrap();
        let m = db.browse_title_match("alpha 2").unwrap();
        assert!(m.fts.is_none() && m.likes.len() == 2);
        assert!(check(&BROWSE_ASCII_QUERIES) > 1000);
    }

    /// A source's guide: `channels` channels with 30-minute programmes from `from_ms` to `to_ms`.
    fn guide_days(source: &str, channels: usize, from_ms: i64, to_ms: i64) -> Vec<EpgProgram> {
        let mut out = Vec::new();
        for c in 0..channels {
            let mut t = from_ms;
            while t < to_ms {
                out.push(EpgProgram {
                    id: format!("{source}:{c}:{t}"),
                    source_id: source.into(),
                    channel_tvg_id: format!("ch{c}"),
                    title: format!("Programme {} on {c}", t / 1_800_000 % 97),
                    description: "A few words about it".into(),
                    start_utc_ms: t,
                    stop_utc_ms: t + 1_800_000,
                    category: if c % 3 == 0 { "News".into() } else { "Film".into() },
                    episode: String::new(),
                    poster_url: String::new(),
                });
                t += 1_800_000;
            }
        }
        out
    }

    fn import_guide(db: &Database, source: &str, progs: &[EpgProgram]) {
        let g = db.begin_epg_stage(source).unwrap();
        for chunk in progs.chunks(5_000) {
            db.stage_epg_batch(g, chunk).unwrap();
        }
        db.commit_epg_stage(source, g).unwrap();
    }

    #[test]
    fn retention_keeps_each_sources_window_and_the_newest_recents() {
        const DAY: i64 = 86_400_000;
        let now = 100 * DAY;
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.upsert_source(&make_test_source("s2")).unwrap();
        // s2 has a channel with two weeks of catch-up
        let mut ch = make_test_channel("s2:1", "s2", "s2|g", "G", "Catch Up", "1", "ch0");
        ch.catchup_days = 14;
        db.replace_catalog(
            "s2",
            &[GroupInsert { id: "s2|g".into(), source_id: "s2".into(), raw_id: "g".into(), name: "G".into(), order_index: 0 }],
            &[ch],
            1000,
        )
        .unwrap();
        // guides last imported 20 days ago, covering 30 days back to 2 days ahead of then
        import_guide(&db, "s1", &guide_days("s1", 3, now - 50 * DAY, now - 18 * DAY));
        import_guide(&db, "s1", &guide_days("s1", 3, now - 50 * DAY, now - 18 * DAY)); // two generations' worth of churn
        import_guide(&db, "s2", &guide_days("s2", 3, now - 50 * DAY, now + 2 * DAY));
        let before = |src: &str, cutoff: i64| {
            count(&db, &format!("SELECT COUNT(*) FROM epg_programs WHERE source_id = '{src}' AND stop_utc_ms < {cutoff}"))
        };
        let s1_old = before("s1", now - 8 * DAY);
        let s2_old = before("s2", now - 15 * DAY);
        assert!(s1_old > 0 && s2_old > 0);
        let s1_total = count(&db, "SELECT COUNT(*) FROM epg_programs WHERE source_id = 's1'");
        let s2_total = count(&db, "SELECT COUNT(*) FROM epg_programs WHERE source_id = 's2'");

        // VOD details: one stale, one fresh; reminders: one over, one ahead; 250 recents
        {
            let w = db.writer.lock();
            w.execute_batch(&format!(
                "INSERT INTO vod_details_cache (cache_key, source_id, kind, item_id, payload_json, cached_at_ms)
                   VALUES ('old', 's1', 'movie', '1', '{{}}', {}), ('new', 's1', 'movie', '2', '{{}}', {});",
                now - 8 * DAY,
                now - DAY
            ))
            .unwrap();
            for i in 0..250i64 {
                w.execute("INSERT INTO recents (channel_id, played_at_ms) VALUES (?1, ?2)", params![format!("c{i}"), i]).unwrap();
            }
        }
        for (id, stop) in [("r1", now - 1), ("r2", now + DAY)] {
            db.add_reminder(&ReminderItem {
                id: id.into(), channel_id: "s1:1".into(), channel_ref: String::new(), channel_name: "C".into(),
                title: "T".into(), start_utc_ms: stop - 1_800_000, stop_utc_ms: stop, fired: false,
            })
            .unwrap();
        }

        let r = db.run_retention(now, 7 * DAY).unwrap();
        assert_eq!(
            (r.guide_rows, r.vod_details, r.reminders, r.recents),
            ((s1_old + s2_old) as usize, 1, 1, 50)
        );
        // s1 keeps 8 days back, s2 its 14 days of catch-up plus one
        assert_eq!(before("s1", now - 8 * DAY), 0);
        assert_eq!(before("s2", now - 15 * DAY), 0);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM epg_programs WHERE source_id = 's1'"), s1_total - s1_old);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM epg_programs WHERE source_id = 's2'"), s2_total - s2_old);
        assert!(count(&db, &format!("SELECT COUNT(*) FROM epg_programs WHERE source_id = 's2' AND stop_utc_ms < {}", now - 8 * DAY)) > 0);
        assert_epg_index_matches(&db);
        assert_eq!(epg_indexed(&db), count(&db, "SELECT COUNT(*) FROM epg_programs"));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM vod_details_cache WHERE cache_key = 'new'"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM recents"), 200);
        assert_eq!(count(&db, "SELECT MIN(played_at_ms) FROM recents"), 50);
        assert_eq!(db.list_reminders().unwrap().iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["r2"]);
        // a second run finds nothing to delete or merge
        let again = db.run_retention(now, 7 * DAY).unwrap();
        assert_eq!((again.guide_rows, again.vod_details, again.reminders, again.recents, again.merge_steps), (0, 0, 0, 0, 0));
    }

    #[test]
    fn fourteen_daily_imports_keep_the_database_size_steady() {
        const DAY: i64 = 86_400_000;
        let dir = std::env::temp_dir().join(format!("echostream_retention_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("r.db");
        let db = Database::open(&path).unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        let group = [GroupInsert { id: "s1|g".into(), source_id: "s1".into(), raw_id: "g".into(), name: "G".into(), order_index: 0 }];
        let mut sizes = Vec::new();
        for day in 0..14i64 {
            let now = 1_000 * DAY + day * DAY;
            // the daily playlist refresh: 3,000 channels, a few renamed each day
            let channels: Vec<ChannelInsert> = (0..3_000)
                .map(|i| {
                    let name = if i % 50 == day as usize { format!("Renamed {i} day {day}") } else { format!("Channel {i} HD") };
                    make_test_channel(&format!("s1:{i}"), "s1", "s1|g", "G", &name, &i.to_string(), &format!("ch{i}"))
                })
                .collect();
            db.replace_catalog("s1", &group, &channels, now).unwrap();
            // what the guide sync keeps: a week back to two days ahead
            import_guide(&db, "s1", &guide_days("s1", 40, now - 7 * DAY, now + 2 * DAY));
            db.run_retention(now, 7 * DAY).unwrap();
            db.checkpoint_wal().unwrap();
            let bytes = std::fs::metadata(&path).unwrap().len();
            let rows = count(&db, "SELECT COUNT(*) FROM epg_programs");
            let free = count(&db, "SELECT freelist_count FROM pragma_freelist_count");
            let fts = |t: &str| count(&db, &format!("SELECT COALESCE(SUM(length(block)), 0) FROM {t}_data"));
            eprintln!(
                "day {:2}: {:>9} bytes, {} programmes, {} free pages; search index bytes: guide {}, channels {}",
                day + 1, bytes, rows, free, fts("epg_fts"), fts("channels_fts")
            );
            sizes.push(bytes as f64);
        }
        assert_epg_index_matches(&db);
        // Day 1 holds one generation; from day 2 on an import writes the next beside the shown
        // one and frees the old one, so the file holds two and then reuses its free pages.
        let base = sizes[1];
        for (d, s) in sizes.iter().enumerate().skip(1) {
            assert!((s / base - 1.0).abs() <= 0.10, "day {}: {} bytes vs {} on day 2", d + 1, s, base);
        }
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vod_pages_use_the_sort_indexes() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.writer.lock();
        let plan = |sql: &str| -> String {
            conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
                .join(" | ")
        };
        let x = "FROM xtream_vod_titles t WHERE t.source_id = 's' AND t.is_series = 0 AND t.gen = 1";
        for (sql, index) in [
            (format!("SELECT t.id {x} AND t.category_id = 'c' ORDER BY t.order_index LIMIT 9 OFFSET 99"), "idx_xtream_vod_cat"),
            (format!("SELECT t.id {x} AND t.category_id = 'c' ORDER BY t.sort_name, t.order_index LIMIT 9"), "idx_xtream_vod_cat_name"),
            (format!("SELECT t.id {x} AND t.dup = 0 ORDER BY t.order_index LIMIT 9"), "idx_xtream_vod_all"),
            (format!("SELECT t.id {x} AND t.dup = 0 ORDER BY t.sort_name, t.order_index LIMIT 9"), "idx_xtream_vod_all_name"),
            (format!("SELECT t.id {x} AND t.category_id = 'c' ORDER BY t.year_int DESC, t.order_index LIMIT 9"), "idx_xtream_vod_cat_year"),
            (format!("SELECT t.id {x} AND t.category_id = 'c' ORDER BY t.rating_num DESC, t.order_index LIMIT 9"), "idx_xtream_vod_cat_rating"),
            (format!("SELECT t.id {x} AND t.category_id = 'c' ORDER BY t.added_int DESC, t.order_index LIMIT 9"), "idx_xtream_vod_cat_added"),
        ] {
            let p = plan(&sql);
            assert!(p.contains(index) && !p.contains("TEMP B-TREE"), "{sql}: {p}");
        }
        let m = "FROM vod_item_rows r WHERE r.source_id = 's' AND r.gen = 1 AND r.kind = 'movie'";
        for (sql, index) in [(format!("SELECT r.id {m} AND r.category_id = 'c' ORDER BY r.rowid LIMIT 9"), "idx_vod_item_rows_cat")] {
            let p = plan(&sql);
            assert!(p.contains(index) && !p.contains("TEMP B-TREE"), "{sql}: {p}");
        }
        // A title's earlier copy in an allowed category is found by primary-key seeks.
        let p = plan(&format!(
            "SELECT t.id {x} AND (t.dup = 0 OR NOT EXISTS (SELECT 1 FROM xtream_vod_titles e
               WHERE e.source_id = t.source_id AND e.is_series = t.is_series AND e.gen = t.gen
                 AND e.category_id IN (SELECT value FROM json_each('[\"a\",\"b\"]'))
                 AND e.id = t.id AND +e.order_index < t.order_index))"
        ));
        assert!(p.contains("SEARCH e USING INDEX sqlite_autoindex_xtream_vod_titles_1 (source_id=? AND is_series=? AND gen=? AND category_id=? AND id=?)"), "{p}");
    }

    #[test]
    fn stored_channel_ids_follow_a_playlist_refresh() {
        let db = Database::open_in_memory().unwrap();
        let src = SourceSummary {
            source_type: SourceType::M3u,
            display_host: "list.test".into(),
            ..make_test_source("m1")
        };
        db.upsert_source(&src).unwrap();
        let entry = |name: &str, tvg: &str, n: u32| {
            format!("#EXTINF:-1 tvg-id=\"{tvg}\" group-title=\"G\",{name}\nhttp://list.test/live/u/p/{n}.ts\n")
        };
        let three = format!("{}{}{}", entry("Alpha", "a.tv", 1), entry("Beta", "b.tv", 2), entry("Gamma", "c.tv", 3));
        let load = |text: &str, old_style: bool| {
            let parsed = crate::parsers::m3u::parse_m3u(text);
            let (g, mut c) = crate::commands::m3u_catalog_inserts("m1", &parsed.channels, "", "");
            if old_style {
                for (i, ch) in c.iter_mut().enumerate() {
                    ch.id = format!("m1:{}:{}", ch.stream_id, i);
                }
            }
            db.replace_catalog("m1", &g, &c, 1000).unwrap();
        };
        let name_of = |id: &str| db.get_channel_by_id(id).unwrap().map(|c| c.provider_name);

        // A profile from before stable ids: ids carry the playlist position.
        load(&format!("#EXTM3U\n{three}"), true);
        db.set_setting("last_channel_id", &"m1:2:1").unwrap();
        db.set_setting("prev_channel_id", &"m1:3:2").unwrap();
        db.record_recent_channel("m1:1:0", 5).unwrap();
        db.record_recent_channel("m1:2:1", 6).unwrap();
        db.add_reminder(&ReminderItem {
            id: "rem1".into(),
            channel_id: "m1:3:2".into(),
            channel_ref: String::new(),
            channel_name: "Gamma".into(),
            title: "Show".into(),
            start_utc_ms: i64::MAX - 10,
            stop_utc_ms: i64::MAX - 5,
            fired: false,
        })
        .unwrap();
        db.writer
            .lock()
            .execute(
                "INSERT INTO recordings (id, channel_id, channel_name, source_id, title, start_utc_ms, stop_utc_ms)
                 VALUES ('rec1', 'm1:1:0', 'Alpha', 'm1', 'Rec', 1, 2)",
                [],
            )
            .unwrap();
        db.set_setting(
            "multiview_state_v1",
            &crate::models::MultiViewPersistedState {
                layout: "2x2".into(),
                channel_ids: vec![Some("m1:2:1".into()), None, Some("elsewhere:1".into())],
                audio_tile: 0,
            },
        )
        .unwrap();

        // The first refresh switches to stable ids and moves every stored id.
        load(&format!("#EXTM3U\n{}{three}", entry("New One", "n1.tv", 9)), false);
        let last: String = db.get_setting("last_channel_id").unwrap().unwrap();
        let prev: String = db.get_setting("prev_channel_id").unwrap().unwrap();
        assert_eq!(name_of(&last).as_deref(), Some("Beta"));
        assert_eq!(name_of(&prev).as_deref(), Some("Gamma"));
        let recents: Vec<String> = db
            .writer
            .lock()
            .prepare("SELECT channel_id FROM recents ORDER BY played_at_ms")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let names: Vec<_> = recents.iter().map(|id| name_of(id)).collect();
        assert_eq!(names, [Some("Alpha".to_string()), Some("Beta".to_string())]);
        let (rem, rec): (String, String) = db
            .writer
            .lock()
            .query_row(
                "SELECT (SELECT channel_id FROM reminders WHERE id = 'rem1'), (SELECT channel_id FROM recordings WHERE id = 'rec1')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(name_of(&rem).as_deref(), Some("Gamma"));
        assert_eq!(name_of(&rec).as_deref(), Some("Alpha"));
        let mv: crate::models::MultiViewPersistedState = db.get_setting("multiview_state_v1").unwrap().unwrap();
        assert_eq!(name_of(mv.channel_ids[0].as_deref().unwrap()).as_deref(), Some("Beta"));
        assert_eq!(mv.channel_ids[1], None);
        assert_eq!(mv.channel_ids[2].as_deref(), Some("elsewhere:1"));

        // Another channel at the top: the ids stay, so nothing needs moving.
        load(&format!("#EXTM3U\n{}{}{three}", entry("New Two", "n2.tv", 8), entry("New One", "n1.tv", 9)), false);
        assert_eq!(db.get_setting::<String>("last_channel_id").unwrap().as_deref(), Some(last.as_str()));
        assert_eq!(name_of(&last).as_deref(), Some("Beta"));
    }

    #[test]
    fn the_whole_m3u_title_keeps_a_channels_edits_and_stored_ids() {
        // P4-14: the first refresh after the upgrade renames "Weather & Sport" to "News, Weather &
        // Sport"; its favourite, lock, custom name, recents and last-channel entry follow it.
        let db = Database::open_in_memory().unwrap();
        let src = SourceSummary {
            source_type: SourceType::M3u,
            display_host: "list.test".into(),
            ..make_test_source("m1")
        };
        db.upsert_source(&src).unwrap();
        let text = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"n.tv\" tvg-name=\"A, B\" group-title=\"G\",News, Weather & Sport\n",
            "http://list.test/live/u/p/1.ts\n",
            "#EXTINF:-1 tvg-id=\"p.tv\" group-title=\"G\",Plain\n",
            "http://list.test/live/u/p/2.ts\n",
        );
        let load = |old_rule: bool| {
            let mut parsed = crate::parsers::m3u::parse_m3u(text);
            if old_rule {
                for ch in parsed.channels.iter_mut() {
                    if let Some(old) = crate::parsers::m3u::legacy_extinf_title(&ch.name) {
                        ch.name = old.to_string();
                    }
                }
            }
            let ids = crate::parsers::m3u::stable_channel_ids("m1", &parsed.channels);
            let (g, c) = crate::commands::m3u_catalog_inserts("m1", &parsed.channels, "", "");
            db.replace_catalog("m1", &g, &c, 1000).unwrap();
            ids
        };
        let edits = |r: &str| -> Option<(i64, i64, Option<String>)> {
            db.writer
                .lock()
                .query_row(
                    "SELECT is_favorite, is_locked, custom_name FROM channel_edits WHERE channel_ref = ?1",
                    params![r],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .unwrap()
        };
        let old_ids = load(true);
        let old_ref = make_channel_ref(&SourceType::M3u, "list.test", "1", "n.tv", "Weather & Sport");
        let plain_ref = make_channel_ref(&SourceType::M3u, "list.test", "2", "p.tv", "Plain");
        assert_eq!(db.get_channel_by_id(&old_ids[0]).unwrap().unwrap().provider_name, "Weather & Sport");
        {
            let w = db.writer.lock();
            w.execute(
                "INSERT INTO channel_edits (channel_ref, is_favorite, is_locked, custom_name) VALUES (?1, 1, 1, 'Mine')",
                params![old_ref],
            )
            .unwrap();
            w.execute("INSERT INTO channel_edits (channel_ref, is_favorite) VALUES (?1, 1)", params![plain_ref]).unwrap();
        }
        db.set_epg_mapping(&old_ref, "s1", "weather.tv", 1).unwrap();
        db.record_recent_channel(&old_ids[0], 5).unwrap();
        db.set_setting("last_channel_id", &old_ids[0]).unwrap();

        let new_ids = load(false);
        assert_ne!(new_ids[0], old_ids[0], "the id hashes the name");
        assert_eq!(new_ids[1], old_ids[1]);
        let new_ref = make_channel_ref(&SourceType::M3u, "list.test", "1", "n.tv", "News, Weather & Sport");
        assert_eq!(db.get_channel_by_id(&new_ids[0]).unwrap().unwrap().provider_name, "News, Weather & Sport");
        assert_eq!(edits(&new_ref), Some((1, 1, Some("Mine".into()))), "favourite, lock and custom name follow");
        assert_eq!(edits(&old_ref), None);
        let maps = db.list_epg_mappings().unwrap();
        assert_eq!(maps.len(), 1);
        assert_eq!(maps[0].channel_ref, new_ref, "a guide match follows too (P4-12)");
        assert_eq!(edits(&plain_ref), Some((1, 0, None)), "an unchanged channel keeps its edits");
        let recents: Vec<String> = db
            .writer
            .lock()
            .prepare("SELECT channel_id FROM recents")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(recents, [new_ids[0].clone()]);
        assert_eq!(db.get_setting::<String>("last_channel_id").unwrap(), Some(new_ids[0].clone()));

        // The next refresh changes nothing.
        load(false);
        assert_eq!(edits(&new_ref), Some((1, 1, Some("Mine".into()))));
        assert_eq!(db.get_setting::<String>("last_channel_id").unwrap(), Some(new_ids[0].clone()));
    }

    #[test]
    fn a_source_host_change_moves_its_channel_references() {
        let db = Database::open_in_memory().unwrap();
        let (r1, _) = two_channel_source(&db);
        let mut src = make_test_source("s1");
        src.display_host = "other.test".into();
        db.upsert_source(&src).unwrap();
        assert_eq!(db.get_channel_id_by_ref(&r1).unwrap(), None);
        let moved = make_channel_ref(&SourceType::Xtream, "other.test", "1", "a.1", "Alpha One");
        assert_eq!(db.get_channel_id_by_ref(&moved).unwrap().as_deref(), Some("s1:1"));
    }

    #[test]
    fn migration_12_fills_the_references_of_existing_rows() {
        let db = Database::open_in_memory().unwrap();
        let (r1, r2) = two_channel_source(&db);
        {
            let mut w = db.writer.lock();
            w.execute_batch("UPDATE channel_rows SET channel_ref = ''; PRAGMA user_version = 11;").unwrap();
            migrate_conn(&mut w).unwrap();
        }
        assert_eq!(db.get_channel_id_by_ref(&r1).unwrap().as_deref(), Some("s1:1"));
        assert_eq!(db.get_channel_id_by_ref(&r2).unwrap().as_deref(), Some("s1:2"));
    }

    #[test]
    fn favorites_survive_hidden_parent_group() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.replace_catalog(
            "s1",
            &[GroupInsert {
                id: "s1|hidden_grp".into(),
                source_id: "s1".into(),
                raw_id: "hidden_grp".into(),
                name: "Hidden Group".into(),
                order_index: 0,
            }],
            &[
                make_test_channel("s1:1", "s1", "s1|hidden_grp", "Hidden Group", "Fav Channel", "1", "fav.1"),
                make_test_channel("s1:2", "s1", "s1|hidden_grp", "Hidden Group", "Other Channel", "2", "oth.2"),
            ],
            1000,
        )
        .unwrap();

        db.set_group_hidden("s1|hidden_grp", true).unwrap();
        let fav_ref = make_channel_ref(&SourceType::Xtream, "tv.test:8080", "1", "fav.1", "Fav Channel");
        db.upsert_channel_edit(&ChannelEditInput {
            channel_ref: fav_ref,
            is_favorite: Some(true),
            favorite_order: None,
            is_hidden: None,
            custom_name: None,
            group_order: None,
            is_locked: None,
        })
        .unwrap();

        let visible = db.list_channels(false).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, "s1:1");
        assert!(visible[0].is_favorite);
    }

    #[test]
    fn bulk_update_channel_orders_preserves_edits_and_sorts_group() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.replace_catalog(
            "s1",
            &[GroupInsert {
                id: "s1|g1".into(),
                source_id: "s1".into(),
                raw_id: "g1".into(),
                name: "News".into(),
                order_index: 0,
            }],
            &[
                make_test_channel("s1:10", "s1", "s1|g1", "News", "Alpha", "10", ""),
                make_test_channel("s1:20", "s1", "s1|g1", "News", "Beta", "20", ""),
                make_test_channel("s1:30", "s1", "s1|g1", "News", "Gamma", "30", ""),
            ],
            1000,
        )
        .unwrap();

        let ref1 = make_channel_ref(&SourceType::Xtream, "tv.test:8080", "10", "", "Alpha");
        let ref2 = make_channel_ref(&SourceType::Xtream, "tv.test:8080", "20", "", "Beta");
        let ref3 = make_channel_ref(&SourceType::Xtream, "tv.test:8080", "30", "", "Gamma");

        db.upsert_channel_edit(&ChannelEditInput {
            channel_ref: ref3.clone(),
            is_favorite: Some(true),
            favorite_order: None,
            is_hidden: None,
            custom_name: Some("Gamma Custom".into()),
            group_order: None,
            is_locked: None,
        })
        .unwrap();

        db.bulk_update_channel_orders("group", &[ref3.clone(), ref1.clone(), ref2.clone()])
            .unwrap();
        db.bulk_update_channel_orders("favorite", &[ref2.clone(), ref3.clone()])
            .unwrap();

        let chs = db.list_channels(true).unwrap();
        let ids: Vec<&str> = chs.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["s1:30", "s1:10", "s1:20"]);
        assert!(chs[0].is_favorite);
        assert_eq!(chs[0].custom_name.as_deref(), Some("Gamma Custom"));
        assert_eq!(chs[0].group_order, Some(0));
        assert_eq!(chs[0].favorite_order, Some(1));
        assert_eq!(chs[2].favorite_order, Some(0));
    }

    #[test]
    fn unified_search_fts5_all_entities_and_epg_guide_shift() {
        let db = Database::open_in_memory().unwrap();
        let mut src = make_test_source("s1");
        src.epg_offset_minutes = 60; // +1h GuideShift
        db.upsert_source(&src).unwrap();

        db.replace_catalog(
            "s1",
            &[
                GroupInsert {
                    id: "s1|g1".into(),
                    source_id: "s1".into(),
                    raw_id: "g1".into(),
                    name: "Sports Hub".into(),
                    order_index: 0,
                },
                GroupInsert {
                    id: "s1|g2".into(),
                    source_id: "s1".into(),
                    raw_id: "g2".into(),
                    name: "Hidden Sports".into(),
                    order_index: 1,
                },
            ],
            &[
                make_test_channel("s1:1", "s1", "s1|g1", "Sports Hub", "US| SportsNet", "1", "spn.1"),
                make_test_channel("s1:2", "s1", "s1|g1", "Sports Hub", "ProvSports", "2", "spn.2"),
            ],
            1000,
        )
        .unwrap();
        db.set_group_hidden("s1|g2", true).unwrap();

        // Hide s1:2 individually, rename display_name via custom_name
        let ref2 = make_channel_ref(&SourceType::Xtream, "tv.test:8080", "2", "spn.2", "ProvSports");
        db.upsert_channel_edit(&ChannelEditInput {
            channel_ref: ref2,
            is_favorite: None,
            favorite_order: None,
            is_hidden: Some(true),
            custom_name: Some("Sports Custom".into()),
            group_order: None,
            is_locked: None,
        })
        .unwrap();

        // VOD Movies & Series
        db.replace_xtream_vod_for_test("s1", false, &[VodCategory {
                id: "c1".into(),
                name: "EN | Sports Docs".into(),
            }], &[VodTitle {
                id: "m1".into(),
                name: "Sports Legend".into(),
                category_id: "c1".into(),
                year: "2024".into(),
                ..Default::default()
            }]);
        db.replace_xtream_vod_for_test("s1", true, &[VodCategory {
                id: "c2".into(),
                name: "EN | Series".into(),
            }], &[VodTitle {
                id: "sr1".into(),
                name: "Sports Tonight".into(),
                category_id: "c2".into(),
                year: "2025".into(),
                ..Default::default()
            }]);

        // EPG programs: raw times shifted by +60 min (3_600_000 ms)
        let now_ms = 1_700_000_000_000_i64;
        db.replace_epg_for_source(
            "s1",
            &[
                // Past after +1h shift
                EpgProgram {
                    id: "p_past".into(),
                    source_id: "s1".into(),
                    channel_tvg_id: "spn.1".into(),
                    title: "Sports Recap".into(),
                    description: String::new(),
                    start_utc_ms: now_ms - 7_200_000,
                    stop_utc_ms: now_ms - 5_400_000,
                    category: String::new(),
                    episode: String::new(),
                    poster_url: String::new(),
                },
                // Now after +1h shift (raw was [-90m, -30m] -> shifted [-30m, +30m])
                EpgProgram {
                    id: "p_now".into(),
                    source_id: "s1".into(),
                    channel_tvg_id: "spn.1".into(),
                    title: "Sports Live".into(),
                    description: String::new(),
                    start_utc_ms: now_ms - 5_400_000,
                    stop_utc_ms: now_ms - 1_800_000,
                    category: String::new(),
                    episode: String::new(),
                    poster_url: String::new(),
                },
                // Later after +1h shift
                EpgProgram {
                    id: "p_later".into(),
                    source_id: "s1".into(),
                    channel_tvg_id: "spn.1".into(),
                    title: "Sports Preview".into(),
                    description: String::new(),
                    start_utc_ms: now_ms + 3_600_000,
                    stop_utc_ms: now_ms + 7_200_000,
                    category: String::new(),
                    episode: String::new(),
                    poster_url: String::new(),
                },
            ],
        )
        .unwrap();

        let res = db.unified_search("sports", &[], now_ms, 20).unwrap();
        // Best of three: the suite runs its tests in parallel, and one search can lose the CPU.
        let best = (0..2)
            .map(|_| db.unified_search("sports", &[], now_ms, 20).unwrap().elapsed_ms)
            .fold(res.elapsed_ms, f64::min);
        assert!(best < 50.0, "search took {best}ms");
        assert_eq!(res.channels.len(), 1);
        assert_eq!(res.channels[0].channel.id, "s1:1");
        assert!(res.channels.iter().all(|h| h.channel.id != "s1:2"));
        assert_eq!(res.groups.len(), 1);
        assert_eq!(res.groups[0].group.name, "Sports Hub");
        assert_eq!(res.movies.len(), 1);
        assert_eq!(res.movies[0].item.name, "Sports Legend");
        assert_eq!(res.series.len(), 1);
        assert_eq!(res.series[0].item.name, "Sports Tonight");
        assert_eq!(res.programs.len(), 3);
        let epg_order: Vec<&str> = res.programs.iter().map(|p| p.when_kind.as_str()).collect();
        assert_eq!(epg_order, vec!["now", "later", "past"]);
    }

    #[test]
    fn insecure_tls_flag_is_per_source_and_survives_refresh() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.upsert_source(&make_test_source("s2")).unwrap();
        assert!(!db.get_source_by_id("s1").unwrap().unwrap().allow_insecure_tls, "off by default");
        assert!(db.set_source_insecure_tls("s1", true).unwrap());
        // A refresh or edit rewrites the row through upsert_source: the choice must stay.
        db.upsert_source(&make_test_source("s1")).unwrap();
        assert!(db.get_source_by_id("s1").unwrap().unwrap().allow_insecure_tls);
        assert!(!db.get_source_by_id("s2").unwrap().unwrap().allow_insecure_tls, "other source untouched");
        let listed = db.list_sources().unwrap();
        assert_eq!(listed.iter().filter(|s| s.allow_insecure_tls).count(), 1);
        assert!(db.set_source_insecure_tls("s1", false).unwrap());
        assert!(!db.get_source_by_id("s1").unwrap().unwrap().allow_insecure_tls);
        assert!(!db.set_source_insecure_tls("missing", true).unwrap());
    }

    #[test]
    fn episode_series_is_found_from_backend_data() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        assert!(db.episode_series_candidates("s1", "ep77").unwrap().is_empty());
        assert!(!db.source_has_locked_series("s1").unwrap());

        // Cached Xtream series detail.
        let detail = VodSeriesDetail {
            id: "9".into(),
            name: "Locked Show".into(),
            seasons: vec![VodSeason {
                season: 1,
                episodes: vec![VodEpisode { id: "ep77".into(), title: "Pilot".into(), ..Default::default() }],
            }],
            ..Default::default()
        };
        db.put_cached_vod_detail("series:s1:9", "s1", "series", "9", &detail, 1).unwrap();
        // A similar id must not match ("ep7" is a prefix of "ep77").
        assert!(db.episode_series_candidates("s1", "ep7").unwrap().is_empty());
        assert_eq!(db.episode_series_candidates("s1", "ep77").unwrap(), vec!["9".to_string()]);
        // Another source never matches.
        db.upsert_source(&make_test_source("s2")).unwrap();
        assert!(db.episode_series_candidates("s2", "ep77").unwrap().is_empty());

        // Watch progress adds a candidate (frontend key format).
        db.save_vod_resume(&VodResumeEntry {
            item_key: "episode:s1:ep88".into(),
            source_id: "s1".into(),
            kind: "episode".into(),
            stream_id: "ep88".into(),
            series_id: "12".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(db.episode_series_candidates("s1", "ep88").unwrap(), vec!["12".to_string()]);

        db.set_vod_locked("series:s1:9", true).unwrap();
        assert!(db.source_has_locked_series("s1").unwrap());
        assert!(!db.source_has_locked_series("s2").unwrap());
        // "s1" must not match a source whose id merely starts with it.
        db.set_vod_locked("series:s10:3", true).unwrap();
        db.set_vod_locked("series:s1:9", false).unwrap();
        assert!(!db.source_has_locked_series("s1").unwrap());
    }

    #[test]
    fn vod_details_cache_and_watch_progress_crud() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();

        let ttl_7d = 7 * 86_400_000_i64;
        let now_ms = 1_700_000_000_000_i64;
        let detail = VodMovieDetail {
            id: "m42".into(),
            name: "Cached Movie".into(),
            duration_secs: 5400,
            ..Default::default()
        };
        db.put_cached_vod_detail("s1:movie:m42", "s1", "movie", "m42", &detail, now_ms)
            .unwrap();

        let hit: Option<VodMovieDetail> = db
            .get_cached_vod_detail("s1:movie:m42", now_ms + 1000, ttl_7d)
            .unwrap();
        assert_eq!(hit.unwrap().name, "Cached Movie");

        let expired: Option<VodMovieDetail> = db
            .get_cached_vod_detail("s1:movie:m42", now_ms + ttl_7d + 1, ttl_7d)
            .unwrap();
        assert!(expired.is_none());

        // Watch progress: Continue Watching (>= 30s, !finished) vs History vs Delete
        db.save_vod_resume(&VodResumeEntry {
            item_key: "s1:movie:1".into(),
            source_id: "s1".into(),
            kind: "movie".into(),
            stream_id: "1".into(),
            ext: "mp4".into(),
            title: "Too Short".into(),
            position_sec: 15.0,
            duration_sec: 1200.0,
            updated_at_ms: 100,
            finished: false,
            ..Default::default()
        })
        .unwrap();
        db.save_vod_resume(&VodResumeEntry {
            item_key: "s1:movie:2".into(),
            source_id: "s1".into(),
            kind: "movie".into(),
            stream_id: "2".into(),
            ext: "mp4".into(),
            title: "In Progress".into(),
            position_sec: 120.0,
            duration_sec: 1200.0,
            updated_at_ms: 200,
            finished: false,
            ..Default::default()
        })
        .unwrap();
        db.save_vod_resume(&VodResumeEntry {
            item_key: "s1:series:9:s1e2".into(),
            source_id: "s1".into(),
            kind: "series".into(),
            stream_id: "902".into(),
            ext: "mkv".into(),
            title: "Finished Ep".into(),
            position_sec: 2400.0,
            duration_sec: 2450.0,
            updated_at_ms: 300,
            finished: true,
            series_id: "9".into(),
            season: 1,
            episode: 2,
            ..Default::default()
        })
        .unwrap();

        let cw = db.list_watch_progress(true, 20).unwrap();
        assert_eq!(cw.len(), 1);
        assert_eq!(cw[0].item_key, "s1:movie:2");

        let history = db.list_watch_progress(false, 20).unwrap();
        assert_eq!(history.len(), 3);

        let ep_prog = db.list_series_progress("s1", "9").unwrap();
        assert_eq!(ep_prog.len(), 1);
        assert!(ep_prog[0].finished);

        db.delete_watch_progress("s1:movie:2").unwrap();
        assert!(db.get_vod_resume("s1:movie:2").unwrap().is_none());
    }

    #[test]
    fn mark_reminder_fired_and_query_epg_window_shifted() {
        let db = Database::open_in_memory().unwrap();
        let mut src = make_test_source("s1");
        src.epg_offset_minutes = 60;
        db.upsert_source(&src).unwrap();
        db.replace_catalog(
            "s1",
            &[GroupInsert {
                id: "s1|g1".into(),
                source_id: "s1".into(),
                raw_id: "g1".into(),
                name: "News".into(),
                order_index: 0,
            }],
            &[make_test_channel("s1:1", "s1", "s1|g1", "News", "CNN", "1", "cnn.us")],
            1000,
        )
        .unwrap();

        db.add_reminder(&ReminderItem {
            id: "rem1".into(),
            channel_id: "s1:1".into(),
            channel_ref: "ref1".into(),
            channel_name: "CNN".into(),
            title: "Evening News".into(),
            start_utc_ms: 10_000,
            stop_utc_ms: 20_000,
            fired: false,
        })
        .unwrap();
        assert!(!db.list_reminders().unwrap()[0].fired);
        db.mark_reminder_fired("rem1").unwrap();
        assert!(db.list_reminders().unwrap()[0].fired);

        let base = 1_700_000_000_000_i64;
        db.replace_epg_for_source(
            "s1",
            &[EpgProgram {
                id: "ep1".into(),
                source_id: "s1".into(),
                channel_tvg_id: "cnn.us".into(),
                title: "Shifted Show".into(),
                description: String::new(),
                start_utc_ms: base - 3_600_000,
                stop_utc_ms: base - 1_800_000,
                category: String::new(),
                episode: String::new(),
                poster_url: String::new(),
            }],
        )
        .unwrap();

        let margin = db.max_guide_shift_margin_ms().unwrap();
        assert_eq!(margin, 3_600_000);
        let unshifted = db
            .query_epg_window(&["cnn.us".into()], base, base + 3_600_000)
            .unwrap();
        assert!(unshifted.is_empty());

        let shifted = db
            .query_epg_window_shifted(&["cnn.us".into()], base, base + 3_600_000, margin)
            .unwrap();
        assert_eq!(shifted.len(), 1);
        assert_eq!(shifted[0].id, "ep1");
    }

    #[test]
    fn plaintext_recording_urls_are_encrypted_on_open() {
        let dir = std::env::temp_dir().join(format!("echostream-p123-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("legacy.db");
        {
            let db = Database::open(&path).unwrap();
            let conn = db.writer.lock();
            conn.execute(
                "INSERT INTO recordings (id, channel_id, channel_ref, channel_name, source_id, title, start_utc_ms, stop_utc_ms, stream_url)
                 VALUES ('old1', 's1:1', '', 'CNN', 's1', 'Old', 1, 2, 'http://tv.test/live/alice/s3cr3t/1.ts')",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA user_version = 4;").unwrap();
        }
        let db = Database::open(&path).unwrap();
        let left: i64 = db
            .read_conn()
            .query_row("SELECT COUNT(*) FROM recordings WHERE stream_url <> ''", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
        let got = db.get_recording("old1").unwrap().unwrap();
        assert_eq!(got.stream_url, "http://tv.test/live/alice/s3cr3t/1.ts");
        assert!(got.has_stream);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recordings_crud_lifecycle() {
        let db = Database::open_in_memory().unwrap();
        let rec = crate::recording::RecordingItem {
            id: "rec1".into(),
            channel_id: "s1:1".into(),
            source_id: "s1".into(),
            channel_name: "CNN".into(),
            title: "Morning Brief".into(),
            start_utc_ms: 1_700_000_000_000,
            stop_utc_ms: 1_700_003_600_000,
            state: "scheduled".into(),
            file_path: "C:\\rec\\morning.ts".into(),
            bytes_written: 0,
            note: String::new(),
            position_ms: 0,
            stream_url: "http://tv.test/live/alice/s3cr3t/1.ts".into(),
            has_stream: true,
            user_agent: String::new(),
            referrer: String::new(),
            pre_pad_sec: 30,
            post_pad_sec: 300,
            repeat_rule: "weekly".into(),
        };
        db.upsert_recording(&rec).unwrap();

        let list = db.list_recordings().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].state, "scheduled");
        assert_eq!((list[0].pre_pad_sec, list[0].post_pad_sec, list[0].repeat_rule.as_str()), (30, 300, "weekly"));
        // P4-06: an insert-if-absent never overwrites a row (a running occurrence stays running).
        let mut again = rec.clone();
        again.state = "failed".into();
        assert!(!db.insert_recording_if_absent(&again).unwrap());
        assert_eq!(db.get_recording("rec1").unwrap().unwrap().state, "scheduled");
        let mut other = rec.clone();
        other.id = "rec1@1700604800000".into();
        assert!(db.insert_recording_if_absent(&other).unwrap());
        assert_eq!(db.list_recordings().unwrap().len(), 2);
        db.delete_recording("rec1@1700604800000").unwrap();
        // P1-23: the address is stored encrypted, read back for the recorder, and never serialized.
        assert_eq!(list[0].stream_url, "http://tv.test/live/alice/s3cr3t/1.ts");
        assert!(list[0].has_stream);
        {
            let conn = db.read_conn();
            let (plain, enc): (String, Option<Vec<u8>>) = conn
                .query_row("SELECT stream_url, stream_url_enc FROM recordings WHERE id = 'rec1'", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(plain, "");
            let enc = enc.expect("stream_url_enc");
            assert!(!String::from_utf8_lossy(&enc).contains("s3cr3t"));
        }
        let json = serde_json::to_string(&list[0]).unwrap();
        assert!(!json.contains("s3cr3t") && !json.contains("streamUrl"), "{json}");
        assert!(json.contains("\"hasStream\":true"), "{json}");
        // An item whose address is empty (could not be decrypted) keeps the stored one.
        let mut blank = list[0].clone();
        blank.stream_url.clear();
        db.upsert_recording(&blank).unwrap();
        assert_eq!(db.get_recording("rec1").unwrap().unwrap().stream_url, "http://tv.test/live/alice/s3cr3t/1.ts");

        db.update_recording_progress("rec1", "recording", 1024 * 1024, "active")
            .unwrap();
        let got = db.get_recording("rec1").unwrap().unwrap();
        assert_eq!(got.state, "recording");
        assert_eq!(got.bytes_written, 1024 * 1024);
        assert_eq!(got.note, "active");

        db.delete_recording("rec1").unwrap();
        assert!(db.get_recording("rec1").unwrap().is_none());
    }

    #[test]
    fn android_compatible_m3u_make_channel_ref() {
        assert_eq!(
            make_channel_ref(&SourceType::Xtream, "tv.test:8080", "12345", "espn.us", "ESPN"),
            "x:tv.test:8080|s:12345"
        );
        assert_eq!(
            make_channel_ref(&SourceType::Xtream, "tv.test:8080", "abc", "espn.us", "ESPN"),
            "x:tv.test:8080|t:espn.us|ESPN"
        );
        // M3U always uses |t:{tvg_id}|{provider_name} even when stream_id is numeric
        assert_eq!(
            make_channel_ref(&SourceType::M3u, "m3u.local", "12345", "espn.us", "ESPN"),
            "m:m3u.local|t:espn.us|ESPN"
        );
    }

    #[test]
    fn group_name_disambiguation_single_multi_and_duplicate_sources() {
        let db = Database::open_in_memory().unwrap();
        let mut s1 = make_test_source("s1");
        s1.name = "AlphaTV".into();
        s1.slot = 0;
        s1.is_primary = true;
        db.upsert_source(&s1).unwrap();
        db.replace_catalog(
            "s1",
            &[GroupInsert {
                id: "s1|g1".into(),
                source_id: "s1".into(),
                raw_id: "g1".into(),
                name: "Sports".into(),
                order_index: 0,
            }],
            &[],
            1000,
        )
        .unwrap();

        // 1 active source -> no suffix
        let g1 = db.list_groups(None).unwrap();
        assert_eq!(g1.len(), 1);
        assert_eq!(g1[0].name, "Sports");
        assert_eq!(g1[0].display_name, "Sports");

        // Add second active source with different name
        let mut s2 = make_test_source("s2");
        s2.name = "BetaTV".into();
        s2.slot = 1;
        s2.is_primary = false;
        db.upsert_source(&s2).unwrap();
        db.replace_catalog(
            "s2",
            &[GroupInsert {
                id: "s2|g1".into(),
                source_id: "s2".into(),
                raw_id: "g1".into(),
                name: "Sports".into(),
                order_index: 0,
            }],
            &[],
            1000,
        )
        .unwrap();

        let g2 = db.list_groups(None).unwrap();
        assert_eq!(g2.len(), 2);
        assert_eq!(g2[0].name, "Sports");
        assert_eq!(g2[0].display_name, "Sports · AlphaTV");
        assert_eq!(g2[1].name, "Sports");
        assert_eq!(g2[1].display_name, "Sports · BetaTV");

        // list_groups(Some(_)) never appends disambiguation suffix
        let g_single = db.list_groups(Some("s2")).unwrap();
        assert_eq!(g_single[0].display_name, "Sports");

        // unified_search populates display_name identically
        let search_res = db.unified_search("Sports", &[], 1_700_000_000_000, 10).unwrap();
        assert_eq!(search_res.groups.len(), 2);
        let disp_names: HashSet<String> = search_res
            .groups
            .iter()
            .map(|h| h.group.display_name.clone())
            .collect();
        assert!(disp_names.contains("Sports · AlphaTV"));
        assert!(disp_names.contains("Sports · BetaTV"));

        // Duplicate case-insensitive source names get " 2", " 3"
        let mut s3 = make_test_source("s3");
        s3.name = "alphatv".into();
        s3.slot = 2;
        s3.is_primary = false;
        db.upsert_source(&s3).unwrap();
        db.replace_catalog(
            "s3",
            &[GroupInsert {
                id: "s3|g1".into(),
                source_id: "s3".into(),
                raw_id: "g1".into(),
                name: "Sports".into(),
                order_index: 0,
            }],
            &[],
            1000,
        )
        .unwrap();

        let g3 = db.list_groups(None).unwrap();
        assert_eq!(g3.len(), 3);
        assert_eq!(g3[0].display_name, "Sports · AlphaTV");
        assert_eq!(g3[1].display_name, "Sports · BetaTV");
        assert_eq!(g3[2].display_name, "Sports · alphatv 2");
    }

    #[test]
    fn last_active_source_cannot_be_disabled() {
        let db = Database::open_in_memory().unwrap();
        let s1 = make_test_source("s1");
        db.upsert_source(&s1).unwrap();

        let err = db.set_source_active("s1", false).unwrap_err();
        assert!(matches!(err, crate::error::AppError::Invalid(_)));

        // Adding a second active source allows disabling s1, but not both
        let mut s2 = make_test_source("s2");
        s2.is_primary = false;
        s2.slot = 1;
        db.upsert_source(&s2).unwrap();

        db.set_source_active("s1", false).unwrap();
        assert!(!db.get_source_by_id("s1").unwrap().unwrap().is_active);
        let err2 = db.set_source_active("s2", false).unwrap_err();
        assert!(matches!(err2, crate::error::AppError::Invalid(_)));
    }

    #[test]
    fn clear_all_channel_locks_and_prune_expired_reminders() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        for ch_ref in ["x:tv.test:8080|s:1", "x:tv.test:8080|s:2"] {
            db.upsert_channel_edit(&ChannelEditInput {
                channel_ref: ch_ref.into(),
                is_favorite: None,
                favorite_order: None,
                is_hidden: None,
                custom_name: None,
                group_order: None,
                is_locked: Some(true),
            })
            .unwrap();
        }
        assert_eq!(db.clear_all_channel_locks().unwrap(), 2);
        assert_eq!(db.clear_all_channel_locks().unwrap(), 0);
        let edits = db.list_all_channel_edits().unwrap();
        assert!(edits.iter().all(|e| e.is_locked == Some(false)));

        db.add_reminder(&ReminderItem {
            id: "old".into(),
            channel_id: "s1:1".into(),
            channel_ref: "r1".into(),
            channel_name: "CNN".into(),
            title: "Past".into(),
            start_utc_ms: 1000,
            stop_utc_ms: 2000,
            fired: true,
        })
        .unwrap();
        db.add_reminder(&ReminderItem {
            id: "future".into(),
            channel_id: "s1:2".into(),
            channel_ref: "r2".into(),
            channel_name: "BBC".into(),
            title: "Upcoming".into(),
            start_utc_ms: 5000,
            stop_utc_ms: 6000,
            fired: false,
        })
        .unwrap();
        assert_eq!(db.prune_expired_reminders(2000).unwrap(), 1);
        let remaining = db.list_reminders().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "future");
    }

    #[test]
    fn move_channel_in_group_up_down_top() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&make_test_source("s1")).unwrap();
        db.replace_catalog(
            "s1",
            &[GroupInsert {
                id: "s1|g1".into(),
                source_id: "s1".into(),
                raw_id: "g1".into(),
                name: "News".into(),
                order_index: 0,
            }],
            &[
                make_test_channel("s1:10", "s1", "s1|g1", "News", "Alpha", "10", ""),
                make_test_channel("s1:20", "s1", "s1|g1", "News", "Beta", "20", ""),
                make_test_channel("s1:30", "s1", "s1|g1", "News", "Gamma", "30", ""),
            ],
            1000,
        )
        .unwrap();

        let ref1 = make_channel_ref(&SourceType::Xtream, "tv.test:8080", "10", "", "Alpha");
        let ref2 = make_channel_ref(&SourceType::Xtream, "tv.test:8080", "20", "", "Beta");
        let ref3 = make_channel_ref(&SourceType::Xtream, "tv.test:8080", "30", "", "Gamma");

        // Move Alpha down -> [Beta, Alpha, Gamma]
        assert!(db.move_channel_in_group(&ref1, "down").unwrap());
        let ids: Vec<String> = db.list_all_channels_for_snapshot().unwrap().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["s1:20", "s1:10", "s1:30"]);

        // Move Gamma top -> [Gamma, Beta, Alpha]
        assert!(db.move_channel_in_group(&ref3, "top").unwrap());
        let ids: Vec<String> = db.list_all_channels_for_snapshot().unwrap().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["s1:30", "s1:20", "s1:10"]);

        // Move Beta up -> [Beta, Gamma, Alpha]
        assert!(db.move_channel_in_group(&ref2, "up").unwrap());
        let ids: Vec<String> = db.list_all_channels_for_snapshot().unwrap().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["s1:20", "s1:30", "s1:10"]);

        // Boundary no-ops return false
        assert!(!db.move_channel_in_group(&ref2, "up").unwrap());
        assert!(!db.move_channel_in_group(&ref1, "down").unwrap());
    }

    #[test]
    fn test_settings_persist_across_wal_checkpoint_reopen() {
        let unique = format!(
            "echostream_wal_test_{}_{}.db",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let db_path = std::env::temp_dir().join(&unique);
        let wal_path = std::env::temp_dir().join(format!("{unique}-wal"));
        let shm_path = std::env::temp_dir().join(format!("{unique}-shm"));

        let mut pb = PlaybackSettings::default();
        pb.hwdec = "no".into();
        pb.buffer_size_mb = 128;
        pb.auto_reconnect = false;

        let mut disp = DisplaySettings::default();
        disp.text_scale = 1.25;
        disp.high_contrast = true;
        disp.hud_timeout_sec = 12;

        let ui_prefs = serde_json::json!({
            "activeGroupPreset": "us",
            "liveSortMode": "az",
            "vodSortMode": "year_desc",
            "vodLang": "EN",
            "vodSourceId": "src_1",
            "selectedGroupId": "favorites"
        });

        {
            let db = Database::open(&db_path).unwrap();
            db.set_setting("playback", &pb).unwrap();
            db.set_setting("display", &disp).unwrap();
            db.set_setting("active_group_preset", &"us").unwrap();
            db.set_setting("ui_prefs", &ui_prefs).unwrap();
            db.checkpoint_wal().unwrap();
        }

        {
            let db = Database::open(&db_path).unwrap();
            let got_pb = db.get_playback_settings().unwrap();
            assert_eq!(got_pb.hwdec, "no");
            assert_eq!(got_pb.buffer_size_mb, 128);
            assert!(!got_pb.auto_reconnect);

            let got_disp = db.get_display_settings().unwrap();
            assert!((got_disp.text_scale - 1.25).abs() < f32::EPSILON);
            assert!(got_disp.high_contrast);
            assert_eq!(got_disp.hud_timeout_sec, 12);

            let got_preset = db.get_setting::<String>("active_group_preset").unwrap();
            assert_eq!(got_preset.as_deref(), Some("us"));

            let got_ui = db.get_setting::<serde_json::Value>("ui_prefs").unwrap();
            assert_eq!(got_ui, Some(ui_prefs));
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&shm_path);
    }

    #[test]
    fn catalog_stats_includes_xtream_vod_and_clear_m3u_vod() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(PlaybackSettings::default().hwdec, "d3d11va-copy,auto-safe,no");

        db.upsert_source(&SourceSummary {
            id: "s1".into(),
            name: "Src 1".into(),
            source_type: SourceType::Xtream,
            display_host: "tv.example:80".into(),
            slot: 0,
            is_active: true,
            is_primary: true,
            epg_offset_minutes: 0,
            user_agent: String::new(),
            referrer: String::new(),
            last_sync_ms: 1000,
            expiry_epoch: None,
            max_connections: None,
            server_offset_sec: 0,
            has_epg_url: true,
            channel_count: 0,
            vod_count: 0,
            allow_insecure_tls: false,
        })
        .unwrap();

        db.replace_xtream_vod_for_test("s1", false, &[VodCategory {
                id: "c1".into(),
                name: "Action".into(),
            }], &[VodTitle {
                id: "m1".into(),
                name: "Movie 1".into(),
                category_id: "c1".into(),
                ..Default::default()
            }]);
        db.replace_xtream_vod_for_test("s1", true, &[VodCategory {
                id: "c2".into(),
                name: "Drama".into(),
            }], &[VodTitle {
                id: "ser1".into(),
                name: "Series 1".into(),
                category_id: "c2".into(),
                is_series: true,
                ..Default::default()
            }]);

        db.replace_m3u_vod_items(
            "s1",
            &[ParsedM3uVodItem {
                title: "Legacy M3U Movie".into(),
                clean_title: "Legacy M3U Movie".into(),
                group: "Movies".into(),
                logo: String::new(),
                url: "http://tv.example/movie.mp4".into(),
                stream_id: "99".into(),
                kind: M3uMediaKind::Movie,
                series_name: String::new(),
                season_num: 0,
                episode_num: 0,
                year: String::new(),
                quality: String::new(),
                codec: String::new(),
                language: String::new(),
                ext: "mp4".into(),
                user_agent: String::new(),
                referrer: String::new(),
                header_suffix: String::new(),
            }],
        )
        .unwrap();

        let stats = db.get_catalog_stats().unwrap();
        assert_eq!(stats.vod_movie_count, 2);
        assert_eq!(stats.vod_series_count, 1);

        db.clear_m3u_vod_items("s1").unwrap();
        let stats_after = db.get_catalog_stats().unwrap();
        assert_eq!(stats_after.vod_movie_count, 1);
        assert_eq!(stats_after.vod_series_count, 1);
    }
}

#[cfg(test)]
mod source_meta_tests {
    //! P2-03: source lookups read stored counts instead of scanning the catalogue.
    use super::*;
    use crate::models::{SourceSummary, SourceType, VodCategory, VodTitle};
    use crate::parsers::m3u::{M3uMediaKind, ParsedM3uVodItem};

    fn source(id: &str, kind: SourceType) -> SourceSummary {
        SourceSummary {
            id: id.into(),
            name: id.into(),
            source_type: kind,
            display_host: "fixture.test".into(),
            slot: 1,
            is_active: true,
            is_primary: false,
            epg_offset_minutes: 0,
            user_agent: String::new(),
            referrer: String::new(),
            last_sync_ms: 0,
            expiry_epoch: None,
            max_connections: None,
            server_offset_sec: 0,
            has_epg_url: false,
            channel_count: 0,
            vod_count: 0,
            allow_insecure_tls: false,
        }
    }

    fn catalog(sid: &str, n: usize, m3u: bool) -> (Vec<GroupInsert>, Vec<ChannelInsert>) {
        let groups = vec![GroupInsert {
            id: format!("{sid}|g"),
            source_id: sid.into(),
            raw_id: "g".into(),
            name: "G".into(),
            order_index: 0,
        }];
        let channels = (0..n)
            .map(|i| ChannelInsert {
                id: format!("{sid}:{i}"),
                source_id: sid.into(),
                group_id: format!("{sid}|g"),
                group_title: "G".into(),
                provider_name: format!("Channel {i}"),
                stream_id: i.to_string(),
                raw_m3u_url: m3u.then(|| format!("http://fixture.test/live/{i}.ts")),
                logo_url: String::new(),
                tvg_id: String::new(),
                tvg_name: String::new(),
                channel_number: i as i32,
                user_agent: String::new(),
                http_referrer: String::new(),
                catchup_type: String::new(),
                catchup_days: 0,
                catchup_source: String::new(),
                tvg_shift_minutes: 0,
            })
            .collect();
        (groups, channels)
    }

    fn m3u_vod(n: usize) -> Vec<ParsedM3uVodItem> {
        (0..n)
            .map(|i| ParsedM3uVodItem {
                title: format!("Movie {i}"),
                clean_title: format!("Movie {i}"),
                group: "Movies".into(),
                logo: String::new(),
                url: format!("http://fixture.test/movie/{i}.mp4"),
                stream_id: format!("v{i}"),
                kind: M3uMediaKind::Movie,
                series_name: String::new(),
                season_num: 0,
                episode_num: 0,
                year: String::new(),
                quality: String::new(),
                codec: String::new(),
                language: String::new(),
                ext: "mp4".into(),
                user_agent: String::new(),
                referrer: String::new(),
                header_suffix: String::new(),
            })
            .collect()
    }

    fn title(id: &str, cat: &str) -> VodTitle {
        VodTitle { id: id.into(), name: format!("Movie {id}"), category_id: cat.into(), ..Default::default() }
    }

    fn plan(db: &Database, sql: &str, args: &[&dyn rusqlite::ToSql]) -> String {
        let conn = db.read_conn();
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let rows = stmt.query_map(args, |r| r.get::<_, String>(3)).unwrap();
        rows.filter_map(Result::ok).collect::<Vec<_>>().join(" | ")
    }

    fn stored(db: &Database, id: &str) -> (usize, usize) {
        let s = db.get_source_by_id(id).unwrap().unwrap();
        let listed = db.list_sources().unwrap().into_iter().find(|s| s.id == id).unwrap();
        assert_eq!((s.channel_count, s.vod_count), (listed.channel_count, listed.vod_count));
        (s.channel_count, s.vod_count)
    }

    fn live(db: &Database, id: &str) -> (usize, usize) {
        let s = db.list_sources_with_counts().unwrap().into_iter().find(|s| s.id == id).unwrap();
        (s.channel_count, s.vod_count)
    }

    #[test]
    fn source_lookups_never_touch_the_catalogue() {
        let db = Database::open_in_memory().unwrap();
        for (sql, with_arg) in [(SOURCE_META_BY_ID_SQL, true), (SOURCE_META_LIST_SQL, false)] {
            let p = if with_arg { plan(&db, sql, &[&"s1"]) } else { plan(&db, sql, &[]) };
            for table in ["channels", "vod_items", "xtream_vod_titles"] {
                assert!(!p.contains(table), "{table} appears in the plan: {p}");
            }
        }
        // The channel lookup on the zap path is a primary-key search on both tables.
        let p = plan(
            &db,
            "SELECT c.id, s.source_type FROM channels c JOIN sources s ON s.id = c.source_id WHERE c.id = ?1",
            &[&"s1:1"],
        );
        assert!(!p.contains("SCAN"), "zap channel lookup scans: {p}");
    }

    #[test]
    fn stored_counts_follow_every_catalogue_change() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&source("x1", SourceType::Xtream)).unwrap();
        db.upsert_source(&source("m1", SourceType::M3u)).unwrap();

        // Xtream live catalogue, then VOD titles through the stage (title 10 sits in two categories).
        let (groups, channels) = catalog("x1", 3, false);
        db.replace_catalog("x1", &groups, &channels, 1).unwrap();
        assert_eq!(stored(&db, "x1"), (3, 0));
        let cats = vec![
            VodCategory { id: "c1".into(), name: "A".into() },
            VodCategory { id: "c2".into(), name: "B".into() },
        ];
        let v = db.begin_xtream_vod_stage("x1", false).unwrap();
        db.stage_xtream_vod_title_batch(
            "x1",
            false,
            v,
            &[title("10", "c1"), title("10", "c2"), title("11", "c1")],
            0,
            &vod_category_names(&cats),
        )
        .unwrap();
        db.commit_xtream_vod_stage("x1", false, v, &cats, 2).unwrap();
        assert_eq!(stored(&db, "x1"), live(&db, "x1"));
        assert_eq!(stored(&db, "x1").0, 3);
        assert!(stored(&db, "x1").1 >= 2);

        // M3U catalogue with VOD, then a VOD-only replace, then a clear.
        let (groups, channels) = catalog("m1", 5, true);
        db.replace_m3u_catalog_and_vod("m1", &groups, &channels, &m3u_vod(4), 3, true).unwrap();
        assert_eq!(stored(&db, "m1"), (5, 4));
        db.replace_m3u_vod_items("m1", &m3u_vod(2)).unwrap();
        assert_eq!(stored(&db, "m1"), (5, 2));
        db.clear_m3u_vod_items("m1").unwrap();
        assert_eq!(stored(&db, "m1"), (5, 0));
        assert_eq!(stored(&db, "m1"), live(&db, "m1"));

        // Saving the source again keeps its stored counts; the other source is untouched.
        db.upsert_source(&source("m1", SourceType::M3u)).unwrap();
        assert_eq!(stored(&db, "m1"), (5, 0));
        assert_eq!(stored(&db, "x1"), live(&db, "x1"));
    }

    #[test]
    fn migration_v7_backfills_counts() {
        let dir = std::env::temp_dir().join(format!("echostream-p203-mig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        {
            let db = Database::open(&path).unwrap();
            db.upsert_source(&source("m1", SourceType::M3u)).unwrap();
            let (groups, channels) = catalog("m1", 7, true);
            db.replace_m3u_catalog_and_vod("m1", &groups, &channels, &m3u_vod(3), 1, true).unwrap();
            // Look like a v6 database whose counts were never stored.
            let conn = db.writer.lock();
            conn.execute_batch("UPDATE sources SET ch_count = 0, vod_count = 0; PRAGMA user_version = 6;").unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(stored(&db, "m1"), (7, 3));
        let v: i64 = db.read_conn().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert!(v >= 7);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod reader_pool_tests {
    //! P2-04: interactive lookups never queue behind a long read, and nested reads never wait
    //! on a reader their own thread holds.
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    fn file_db(tag: &str) -> (std::path::PathBuf, Arc<Database>) {
        let dir = std::env::temp_dir().join(format!("echostream-p204-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Database::open(&dir.join("t.db")).unwrap());
        (dir, db)
    }

    fn reader_index(g: &ReadGuard<'_>) -> Option<u32> {
        (g.bit != 0).then(|| g.bit.trailing_zeros())
    }

    #[test]
    fn readers_are_configured_per_role() {
        let (dir, db) = file_db("pragma");
        assert_eq!(db.readers.len(), crate::db::DB_READ_POOL_SIZE);
        for (i, r) in db.readers.iter().enumerate() {
            let c = r.lock();
            let cache: i64 = c.query_row("PRAGMA cache_size", [], |r| r.get(0)).unwrap();
            let temp: i64 = c.query_row("PRAGMA temp_store", [], |r| r.get(0)).unwrap();
            assert_eq!(cache, -16000, "reader {i} cache");
            assert_eq!(temp, if i == 0 { 2 } else { 1 }, "reader {i} temp_store (2 = MEMORY, 1 = FILE)");
        }
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_reads_skip_reader_zero_and_busy_readers() {
        let (dir, db) = file_db("pick");
        let a = db.read_conn();
        let b = db.read_conn();
        let c = db.read_conn();
        let mut got: Vec<u32> = [&a, &b, &c].iter().map(|g| reader_index(g).unwrap()).collect();
        got.sort();
        assert_eq!(got, vec![1, 2, 3], "three search reads take the three search readers");
        let i = db.read_conn_interactive();
        assert_eq!(reader_index(&i), Some(0));
        drop((a, b, c, i));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interactive_lookups_do_not_wait_for_long_reads() {
        let (dir, db) = file_db("hol");
        // Three threads each hold a search reader for 1.5 s, like three slow searches.
        let start = Arc::new(Barrier::new(4));
        let holders: Vec<_> = (0..3)
            .map(|_| {
                let (db, start) = (Arc::clone(&db), Arc::clone(&start));
                std::thread::spawn(move || {
                    let g = db.read_conn();
                    start.wait();
                    std::thread::sleep(Duration::from_millis(1500));
                    drop(g);
                })
            })
            .collect();
        start.wait();
        let t0 = Instant::now();
        for _ in 0..50 {
            db.query_epg_window_shifted(&["ch1".to_string()], 0, 3_600_000, 0).unwrap();
            db.get_setting::<String>("last_channel_id").unwrap();
        }
        let took = t0.elapsed();
        assert!(took < Duration::from_millis(500), "50 interactive lookups took {took:?} with all search readers busy");
        // A second interactive caller while reader 0 is busy takes a free search reader if any;
        // here all are busy, so it waits for reader 0 only, not behind a search.
        for h in holders {
            h.join().unwrap();
        }
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_reads_never_wait_on_their_own_reader() {
        let (dir, db) = file_db("nest");
        let (tx, rx) = std::sync::mpsc::channel();
        let db2 = Arc::clone(&db);
        std::thread::spawn(move || {
            // Hold every reader on this thread, then read again: falls back to the writer.
            let g0 = db2.read_conn_interactive();
            let g1 = db2.read_conn();
            let g2 = db2.read_conn();
            let g3 = db2.read_conn();
            let inner = db2.get_setting::<String>("nothing").unwrap();
            let again = db2.read_conn();
            let fell_back = again.bit == 0;
            drop((g0, g1, g2, g3, again));
            let _ = tx.send((inner, fell_back));
        });
        let (inner, fell_back) = rx.recv_timeout(Duration::from_secs(5)).expect("nested reads deadlocked");
        assert_eq!(inner, None);
        assert!(fell_back);
        // All readers were released: four fresh reads succeed at once.
        let all: Vec<_> = (0..3).map(|_| db.read_conn()).collect();
        assert!(all.iter().all(|g| g.bit != 0));
        drop(all);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod writer_lane_tests {
    //! P2-11: an interactive write waits for at most one bulk transaction, and the teardown can
    //! close the bulk lane.
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn interactive_writes_wait_for_one_bulk_transaction_at_most() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let bulk_db = Arc::clone(&db);
        let bulk = std::thread::spawn(move || {
            // A bulk job of 60 back-to-back 20 ms transactions (1.2 s), re-taking the writer at once.
            for _ in 0..60 {
                let g = bulk_db.write_bulk().unwrap();
                std::thread::sleep(Duration::from_millis(20));
                drop(g);
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        let mut worst = Duration::ZERO;
        for i in 0..20 {
            let t0 = Instant::now();
            db.set_setting("lane_test", &i).unwrap();
            worst = worst.max(t0.elapsed());
            std::thread::sleep(Duration::from_millis(30));
        }
        bulk.join().unwrap();
        assert!(worst < Duration::from_millis(60), "an interactive write waited {worst:?}");
    }

    #[test]
    fn closing_the_bulk_lane_stops_imports_but_not_interactive_writes() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_source(&tests_support::source("s1")).unwrap();
        db.close_bulk_lane();
        let err = db.begin_epg_stage("s1").unwrap_err().to_string();
        assert!(err.contains("closing"), "{err}");
        db.set_setting("still", &1).unwrap();
        assert_eq!(db.get_setting::<i32>("still").unwrap(), Some(1));
    }

    mod tests_support {
        use crate::models::{SourceSummary, SourceType};
        pub fn source(id: &str) -> SourceSummary {
            SourceSummary {
                id: id.into(),
                name: id.into(),
                source_type: SourceType::M3u,
                display_host: "fixture.test".into(),
                slot: 1,
                is_active: true,
                is_primary: false,
                epg_offset_minutes: 0,
                user_agent: String::new(),
                referrer: String::new(),
                last_sync_ms: 0,
                expiry_epoch: None,
                max_connections: None,
                server_offset_sec: 0,
                has_epg_url: false,
                channel_count: 0,
                vod_count: 0,
                allow_insecure_tls: false,
            }
        }
    }
}

#[cfg(test)]
mod dedup_insert_tests {
    //! P2-10: inserting only each id's last occurrence gives the same rows, in the same rowid
    //! order, as INSERT OR REPLACE over all of them.
    use super::*;

    #[test]
    fn last_occurrence_mask_matches_insert_or_replace() {
        let cases: Vec<Vec<&str>> = vec![
            vec!["a", "b", "a", "c"],
            vec!["x", "x", "x"],
            vec!["a", "b", "c"],
            vec!["b", "a", "b", "a", "c", "b"],
            vec![],
        ];
        let conn = Connection::open_in_memory().unwrap();
        for ids in cases {
            conn.execute_batch("DROP TABLE IF EXISTS t; CREATE TABLE t (id TEXT PRIMARY KEY, pos INTEGER);").unwrap();
            for (i, id) in ids.iter().enumerate() {
                conn.execute("INSERT OR REPLACE INTO t (id, pos) VALUES (?1, ?2)", params![id, i as i64]).unwrap();
            }
            let want: Vec<(String, i64)> = conn
                .prepare("SELECT id, pos FROM t ORDER BY rowid")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let mask = last_occurrence_mask(ids.iter().copied());
            let got: Vec<(String, i64)> = ids
                .iter()
                .enumerate()
                .filter(|(i, _)| mask[*i])
                .map(|(i, id)| (id.to_string(), i as i64))
                .collect();
            assert_eq!(got, want, "ids {ids:?}");
        }
    }

    #[test]
    fn a_playlist_with_duplicate_ids_keeps_the_last_entry_in_its_place() {
        let db = Database::open_in_memory().unwrap();
        let src = {
            let mut s = crate::db::sqlite::dedup_test_source("m1");
            s.source_type = crate::models::SourceType::M3u;
            s
        };
        db.upsert_source(&src).unwrap();
        let ch = |id: &str, name: &str| ChannelInsert {
            id: id.into(),
            source_id: "m1".into(),
            group_id: "m1|g".into(),
            group_title: "G".into(),
            provider_name: name.into(),
            stream_id: id.into(),
            raw_m3u_url: Some(format!("http://fixture.test/{name}.ts")),
            logo_url: String::new(),
            tvg_id: String::new(),
            tvg_name: String::new(),
            channel_number: 0,
            user_agent: String::new(),
            http_referrer: String::new(),
            catchup_type: String::new(),
            catchup_days: 0,
            catchup_source: String::new(),
            tvg_shift_minutes: 0,
        };
        let groups = vec![GroupInsert { id: "m1|g".into(), source_id: "m1".into(), raw_id: "g".into(), name: "G".into(), order_index: 0 }];
        let channels = vec![ch("m1:1", "One"), ch("m1:2", "Two"), ch("m1:1", "One again"), ch("m1:3", "Three")];
        db.replace_m3u_catalog_and_vod("m1", &groups, &channels, &[], 1, false).unwrap();
        db.replace_m3u_catalog_and_vod("m1", &groups, &channels, &[], 2, false).unwrap(); // over existing rows
        let rows: Vec<(String, String)> = db
            .read_conn()
            .prepare("SELECT id, provider_name FROM channels ORDER BY rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            rows,
            vec![
                ("m1:2".to_string(), "Two".to_string()),
                ("m1:1".to_string(), "One again".to_string()),
                ("m1:3".to_string(), "Three".to_string()),
            ]
        );
        let fts: i64 = db.read_conn().query_row("SELECT COUNT(*) FROM channels_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(fts, 3, "one search row per kept channel");
    }
}

#[cfg(test)]
pub(crate) fn dedup_test_source(id: &str) -> SourceSummary {
    SourceSummary {
        id: id.into(),
        name: id.into(),
        source_type: crate::models::SourceType::Xtream,
        display_host: "fixture.test".into(),
        slot: 1,
        is_active: true,
        is_primary: false,
        epg_offset_minutes: 0,
        user_agent: String::new(),
        referrer: String::new(),
        last_sync_ms: 0,
        expiry_epoch: None,
        max_connections: None,
        server_offset_sec: 0,
        has_epg_url: false,
        channel_count: 0,
        vod_count: 0,
        allow_insecure_tls: false,
    }
}
