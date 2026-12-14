//! Database benchmarks on the M fixture (P2-01): catalogue replace, guide import, VOD pages, the
//! zap path's database work, and a watchlist toggle while a guide import runs.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{gen, SID};
use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use echostream_tv_lib::db::sqlite::Database;
use echostream_tv_lib::models::VodWatchlistEntry;

fn replace_catalog(c: &mut Criterion) {
    let mut g = c.benchmark_group("replace_catalog");
    g.sample_size(10).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(6));
    for size in [gen::S, gen::M] {
        let b = common::build_db(size, false);
        let cat = common::catalog(size);
        g.throughput(Throughput::Elements((size.channels + size.vod) as u64));
        g.bench_function(size.name, |bn| {
            bn.iter(|| {
                b.db.replace_m3u_catalog_and_vod(SID, &cat.groups, &cat.channels, &cat.vod, gen::T0_MS, true)
                    .expect("replace")
            })
        });
    }
    g.finish();
}

fn epg_import(c: &mut Criterion) {
    let mut g = c.benchmark_group("epg_import");
    g.sample_size(10).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(8));
    for size in [gen::S, gen::M] {
        let b = common::build_db(size, false);
        let xml = common::xmltv_file(&b.dir.path().to_path_buf(), size);
        g.throughput(Throughput::Elements(size.epg as u64));
        g.bench_function(size.name, |bn| bn.iter(|| common::import_epg(&b.db, &xml, size)));
        if size.name == gen::M.name {
            // The matching before P2-23: a programme also stored under each matching display name.
            let keys = b.db.epg_channel_keys_for_source(common::SID).expect("keys");
            let before = echostream_tv_lib::parsers::xmltv::ChannelKeys::from_allowed(keys.allowed);
            g.bench_function("M_name_copies", |bn| bn.iter(|| common::import_epg_with(&b.db, &xml, size, &before)));
        }
    }
    g.finish();
}

fn vod_and_zap(c: &mut Criterion) {
    let b = common::build_db(gen::M, true);
    let mut g = c.benchmark_group("vod_page_M");
    g.sample_size(30).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(3));
    for (name, offset) in [("page1", 0usize), ("page50", 49 * 50)] {
        g.bench_function(name, |bn| {
            bn.iter(|| b.db.list_m3u_vod_titles_filtered(SID, "all", false, &[], "az", 50, offset).expect("page"))
        });
    }
    g.finish();

    // play_channel's database work before the player is called (P2-02/P2-03 target): the
    // channel, its source row, its headers and stream URL, then the in-memory bookkeeping.
    let ids = [b.channel_ids[b.channel_ids.len() / 2].clone(), b.channel_ids[b.channel_ids.len() / 3].clone()];
    let shared = std::sync::Arc::new(echostream_tv_lib::db::sqlite::Database::open(&b.dir.path().join("bench.db")).expect("shared handle"));
    let book = echostream_tv_lib::bookkeeping::ZapBookkeeper::start(std::sync::Arc::clone(&shared));
    let mut turn = 0usize;
    let mut g = c.benchmark_group("zap_db_M");
    g.sample_size(50).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(3));
    g.bench_function("play_channel_db_part", |bn| {
        bn.iter(|| {
            turn += 1;
            let ch = b.db.get_channel_by_id(&ids[turn % 2]).expect("channel").expect("exists");
            let _src = b.db.get_source_by_id(SID).expect("source");
            let _hdr = b.db.get_channel_headers(&ch.id).expect("headers");
            let _url = b.db.get_channel_raw_m3u_url(&ch.id).expect("url");
            book.note_zap(&ch.id, gen::T0_MS + turn as i64);
        })
    });
    g.finish();
    book.flush();
}

fn toggle_during_import(c: &mut Criterion) {
    let b = common::build_db(gen::M, false);
    let xml = common::xmltv_file(&b.dir.path().to_path_buf(), gen::S);
    let db: Arc<Database> = Arc::new(Database::open(&b.dir.path().join("bench.db")).expect("second handle"));
    let stop = Arc::new(AtomicBool::new(false));
    let importer = {
        let (db, stop, xml) = (Arc::clone(&db), Arc::clone(&stop), xml.clone());
        std::thread::spawn(move || {
            let mut runs = 0u32;
            while !stop.load(Ordering::Relaxed) {
                common::import_epg(&db, &xml, gen::S);
                runs += 1;
            }
            runs
        })
    };
    let entry = VodWatchlistEntry {
        item_key: "m3u:bench:1".into(),
        source_id: SID.into(),
        kind: "movie".into(),
        title: "Bench Movie (2020)".into(),
        poster_url: String::new(),
        year: "2020".into(),
        rating: String::new(),
        added_at_ms: gen::T0_MS,
    };
    let mut g = c.benchmark_group("toggle_watchlist");
    g.sample_size(30).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(5));
    g.bench_function("add_remove_during_epg_import", |bn| {
        bn.iter(|| {
            db.toggle_watchlist(&entry).expect("add");
            db.toggle_watchlist(&entry).expect("remove");
        })
    });
    g.finish();
    stop.store(true, Ordering::Relaxed);
    let runs = importer.join().expect("importer");
    eprintln!("toggle_watchlist: {runs} S guide imports ran alongside");
}

criterion_group!(benches, replace_catalog, epg_import, vod_and_zap, toggle_during_import);
criterion_main!(benches);
