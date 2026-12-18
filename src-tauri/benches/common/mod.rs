//! Shared set-up for the benchmarks (P2-01): fixtures from `tests/fixtures/gen.rs`, a database in a
//! temporary folder, built through the same functions the app uses.

#![allow(dead_code)]

#[path = "../../tests/fixtures/gen.rs"]
pub mod gen;

use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use echostream_tv_lib::commands::m3u_catalog_inserts;
use echostream_tv_lib::db::sqlite::{ChannelInsert, Database, GroupInsert};
use echostream_tv_lib::models::{SourceSummary, SourceType};
use echostream_tv_lib::parsers::{m3u, xmltv};

pub const SID: &str = "src_bench";

/// The database key is a throwaway one (feature `perf-fixtures`); the Credential Manager is never
/// used. Must run before anything encrypts.
pub fn ephemeral_key() {
    std::env::set_var("ECHOSTREAM_EPHEMERAL_DB_KEY", "1");
}

pub fn source() -> SourceSummary {
    SourceSummary {
        id: SID.into(),
        name: "Bench".into(),
        source_type: SourceType::M3u,
        display_host: "fixture.test".into(),
        slot: 1,
        is_active: true,
        is_primary: true,
        epg_offset_minutes: 0,
        user_agent: String::new(),
        referrer: String::new(),
        last_sync_ms: 0,
        expiry_epoch: None,
        max_connections: None,
        server_offset_sec: 0,
        has_epg_url: true,
        channel_count: 0,
        vod_count: 0,
        allow_insecure_tls: false,
    }
}

pub struct Catalog {
    pub groups: Vec<GroupInsert>,
    pub channels: Vec<ChannelInsert>,
    pub vod: Vec<m3u::ParsedM3uVodItem>,
}

pub fn catalog(size: gen::Size) -> Catalog {
    let parsed = m3u::parse_m3u(&gen::m3u(size, gen::SEED));
    let (groups, channels) = m3u_catalog_inserts(SID, &parsed.channels, "", "");
    Catalog { groups, channels, vod: parsed.vod_items }
}

pub struct BenchDb {
    pub db: Database,
    pub dir: tempfile::TempDir,
    pub channel_ids: Vec<String>,
}

impl BenchDb {
    pub fn wal(&self) -> WalCap {
        WalCap::new(&self.dir.path().join("bench.db"))
    }
}

/// WAL size past which a background load pauses until the checkpoints catch up (`settle_if_large`).
pub const LOAD_WAL_LIMIT: u64 = 1 << 30;

/// Keeps a benchmark's WAL from growing without bound. The app's checkpointer copies the WAL into
/// the database every 250 ms, and the next write starts the WAL again from the beginning once
/// it has all been copied, which needs a moment with no write going on. The app's writes always
/// leave one; a benchmark's back-to-back bulk writes never do, so its WAL grew by every write: past
/// 5 GB within a minute of `replace_catalog/M`, and a CI runner's disk filled up in `epg_import`.
/// `settle` waits, on its own connection, until the WAL has all been copied in: a PASSIVE
/// checkpoint, like the app's, which never blocks the writer or the readers.
#[derive(Clone)]
pub struct WalCap {
    path: PathBuf,
}

impl WalCap {
    pub fn new(db_path: &Path) -> Self {
        Self { path: db_path.to_path_buf() }
    }

    /// Before a timed iteration (untimed): the WAL as the app's idle time leaves it.
    pub fn settle(&self) {
        let conn = rusqlite::Connection::open(&self.path).expect("checkpoint connection");
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            // (busy, frames in the WAL, frames copied in); another checkpoint running makes it busy.
            let r = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
            });
            if matches!(r, Ok((0, log, done)) if log >= 0 && log == done) || Instant::now() > until {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// In a background load: `settle` once the WAL file is over `LOAD_WAL_LIMIT`, so the load
    /// pauses for a moment about every gigabyte it writes.
    pub fn settle_if_large(&self) {
        let mut wal = self.path.clone().into_os_string();
        wal.push("-wal");
        if std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0) > LOAD_WAL_LIMIT {
            self.settle();
        }
    }
}

/// A database with the size's catalogue, and its guide if `with_epg`.
pub fn build_db(size: gen::Size, with_epg: bool) -> BenchDb {
    ephemeral_key();
    let dir = tempfile::tempdir().expect("temp dir");
    let db = Database::open(&dir.path().join("bench.db")).expect("open db");
    db.upsert_source(&source()).expect("source");
    let cat = catalog(size);
    db.replace_m3u_catalog_and_vod(SID, &cat.groups, &cat.channels, &cat.vod, gen::T0_MS, true)
        .expect("catalog");
    if with_epg {
        let xml = xmltv_file(&dir.path().to_path_buf(), size);
        import_epg(&db, &xml, size);
    }
    maybe_analyze(&db);
    let channel_ids = cat.channels.iter().map(|c| c.id.clone()).collect();
    BenchDb { db, dir, channel_ids }
}

/// With ECHOSTREAM_BENCH_ANALYZE=1, gives the database full table statistics (P2-18).
pub fn maybe_analyze(db: &Database) {
    if std::env::var("ECHOSTREAM_BENCH_ANALYZE").as_deref() == Ok("1") {
        let t = std::time::Instant::now();
        db.analyze_for_bench().expect("analyze");
        eprintln!("ANALYZE: {:.2} s", t.elapsed().as_secs_f64());
    }
}

/// Writes the size's XMLTV guide into `dir` and returns its path.
pub fn xmltv_file(dir: &PathBuf, size: gen::Size) -> PathBuf {
    let path = dir.join(format!("guide-{}.xml", size.name));
    let mut f = std::io::BufWriter::new(std::fs::File::create(&path).expect("guide file"));
    gen::write_xmltv(&mut f, size, gen::SEED).expect("write guide");
    path
}

/// The app's import path: the source's channel keys, batches of 5,000 into a new generation,
/// then the flip (P1-01, P2-08, P2-23).
pub fn import_epg(db: &Database, xml: &PathBuf, size: gen::Size) -> usize {
    let keys = db.epg_channel_keys_for_source(SID).expect("channel keys");
    import_epg_with(db, xml, size, &keys)
}

/// The app's import of one guide URL since P4-12: `import_epg` with the guide's channels listed
/// while parsing, the programmes written under the URL's key, and the channel list saved after.
pub fn import_epg_listed(db: &Database, xml: &PathBuf) -> usize {
    let keys = db.epg_channel_keys_for_source(SID).expect("channel keys");
    let reader = BufReader::new(std::fs::File::open(xml).expect("open guide"));
    let g = db.begin_epg_stage(SID).expect("stage");
    let mut channels = Vec::new();
    xmltv::parse_xmltv_feed(
        SID,
        "",
        reader,
        &keys,
        gen::T0_MS - 7 * 86_400_000,
        gen::T0_MS + 30 * 86_400_000,
        5000,
        &mut channels,
        |batch| db.stage_epg_feed_batch(g, 7, batch),
    )
    .expect("parse guide");
    let listed: Vec<(i64, xmltv::XmltvChannel)> = channels.into_iter().map(|c| (7, c)).collect();
    db.replace_epg_channels(SID, &[], &listed).expect("channel list");
    db.commit_epg_stage(SID, g).expect("commit guide")
}

/// `import_epg` with the given keys (`ChannelKeys::from_allowed` gives the matching before
/// P2-23: every matching display name gets its own copy).
pub fn import_epg_with(db: &Database, xml: &PathBuf, _size: gen::Size, keys: &xmltv::ChannelKeys) -> usize {
    let reader = BufReader::new(std::fs::File::open(xml).expect("open guide"));
    let g = db.begin_epg_stage(SID).expect("stage");
    xmltv::parse_xmltv_stream_keyed(
        SID,
        reader,
        keys,
        gen::T0_MS - 7 * 86_400_000,
        gen::T0_MS + 30 * 86_400_000,
        5000,
        |batch| db.stage_epg_batch(g, batch),
    )
    .expect("parse guide");
    db.commit_epg_stage(SID, g).expect("commit guide")
}
