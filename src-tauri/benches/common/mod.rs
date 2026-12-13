//! Shared set-up for the benchmarks (P2-01): fixtures from `tests/fixtures/gen.rs`, a database in a
//! temporary folder, built through the same functions the app uses.

#![allow(dead_code)]

#[path = "../../tests/fixtures/gen.rs"]
pub mod gen;

use std::collections::HashSet;
use std::io::BufReader;
use std::path::PathBuf;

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
    let channel_ids = cat.channels.iter().map(|c| c.id.clone()).collect();
    BenchDb { db, dir, channel_ids }
}

/// Writes the size's XMLTV guide into `dir` and returns its path.
pub fn xmltv_file(dir: &PathBuf, size: gen::Size) -> PathBuf {
    let path = dir.join(format!("guide-{}.xml", size.name));
    let mut f = std::io::BufWriter::new(std::fs::File::create(&path).expect("guide file"));
    gen::write_xmltv(&mut f, size, gen::SEED).expect("write guide");
    path
}

/// The app's import path: batches of 5,000 into a new generation, then the flip (P1-01, P2-08).
pub fn import_epg(db: &Database, xml: &PathBuf, size: gen::Size) -> usize {
    let allowed: HashSet<String> = gen::tvg_ids(size).into_iter().collect();
    let reader = BufReader::new(std::fs::File::open(xml).expect("open guide"));
    let g = db.begin_epg_stage(SID).expect("stage");
    xmltv::parse_xmltv_stream(
        SID,
        reader,
        &allowed,
        gen::T0_MS - 7 * 86_400_000,
        gen::T0_MS + 30 * 86_400_000,
        5000,
        |batch| db.stage_epg_batch(g, batch),
    )
    .expect("parse guide");
    db.commit_epg_stage(SID, g).expect("commit guide")
}
