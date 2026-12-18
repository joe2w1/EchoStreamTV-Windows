//! Database benchmarks on the M fixture (P2-01): catalogue replace, guide import, VOD pages, the
//! zap path's database work, and a watchlist toggle while a guide import runs.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{gen, SID};
use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use echostream_tv_lib::db::sqlite::Database;
use echostream_tv_lib::models::VodWatchlistEntry;

fn replace_catalog(c: &mut Criterion) {
    let mut g = c.benchmark_group("replace_catalog");
    g.sample_size(10).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(6));
    for size in [gen::S, gen::M] {
        let b = common::build_db(size, false);
        let cat = common::catalog(size);
        let wal = b.wal();
        g.throughput(Throughput::Elements((size.channels + size.vod) as u64));
        g.bench_function(size.name, |bn| {
            bn.iter_batched(
                || wal.settle(),
                |()| {
                    b.db.replace_m3u_catalog_and_vod(SID, &cat.groups, &cat.channels, &cat.vod, gen::T0_MS, true)
                        .expect("replace")
                },
                BatchSize::PerIteration,
            )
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
        let wal = b.wal();
        g.throughput(Throughput::Elements(size.epg as u64));
        g.bench_function(size.name, |bn| {
            bn.iter_batched(|| wal.settle(), |()| common::import_epg(&b.db, &xml, size), BatchSize::PerIteration)
        });
        if size.name == gen::M.name {
            // The matching before P2-23: a programme also stored under each matching display name.
            let keys = b.db.epg_channel_keys_for_source(common::SID).expect("keys");
            let before = echostream_tv_lib::parsers::xmltv::ChannelKeys::from_allowed(keys.allowed);
            g.bench_function("M_name_copies", |bn| {
                bn.iter_batched(|| wal.settle(), |()| common::import_epg_with(&b.db, &xml, size, &before), BatchSize::PerIteration)
            });
            // P4-12: the app's path, with the guide's channels listed and saved.
            g.bench_function("M_listed", |bn| {
                bn.iter_batched(|| wal.settle(), |()| common::import_epg_listed(&b.db, &xml), BatchSize::PerIteration)
            });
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
            bn.iter(|| b.db.list_m3u_vod_titles_filtered(SID, "all", false, &[], "az", 50, offset, "").expect("page"))
        });
    }
    // The list's own page size (200, VodView PAGE_LIMIT): page 50 of 70,000 movies (P2-14).
    for (name, sort, is_series, offset) in [
        ("page50_200_az", "az", false, 49 * 200),
        ("page50_200_default", "default", false, 49 * 200),
        ("page50_200_year_desc", "year_desc", false, 49 * 200),
        ("series_page1_200", "default", true, 0),
    ] {
        g.bench_function(name, |bn| {
            bn.iter(|| b.db.list_m3u_vod_titles_filtered(SID, "all", is_series, &[], sort, 200, offset, "").expect("page"))
        });
    }
    g.finish();
    vod_xtream_100k(c);

    // The channel list the app loads at launch and after a catalogue change (P3-05): the
    // database part, the same plus the JSON the IPC layer sends, and one category's own list.
    let mut g = c.benchmark_group("channel_list_M");
    g.sample_size(10).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(5));
    g.bench_function("list_channels", |bn| bn.iter(|| b.db.list_channels(false).expect("list")));
    g.bench_function("list_channels_json", |bn| {
        bn.iter(|| serde_json::to_vec(&b.db.list_channels(false).expect("list")).expect("json").len())
    });
    let group = b.db.list_channels(false).expect("list")[777].group_id.clone();
    g.bench_function("list_group_channels", |bn| bn.iter(|| b.db.list_group_channels(&group).expect("group")));
    g.bench_function("list_channels_head_200", |bn| bn.iter(|| b.db.list_channels_head(200).expect("head")));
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
        let (db, stop, xml, wal) = (Arc::clone(&db), Arc::clone(&stop), xml.clone(), b.wal());
        std::thread::spawn(move || {
            let mut runs = 0u32;
            while !stop.load(Ordering::Relaxed) {
                common::import_epg(&db, &xml, gen::S);
                wal.settle_if_large();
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

/// Page 50 (200 a page) of an Xtream category of 100,000 titles, in each order the list offers,
/// across all categories, and with a language filter (P2-14).
fn vod_xtream_100k(c: &mut Criterion) {
    use echostream_tv_lib::models::{VodCategory, VodTitle};
    let b = common::build_db(gen::S, false);
    let cats = vec![
        VodCategory { id: "c1".into(), name: "EN | Movies".into() },
        VodCategory { id: "c2".into(), name: "DE | Filme".into() },
    ];
    let words = ["Night", "River", "Station", "Ωmega", "Éclair", "Garden", "Signal", "Harbor", "Atlas", "Zero"];
    let mut x: u64 = gen::SEED;
    let mut next = move || {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (x >> 33) as usize
    };
    let titles: Vec<VodTitle> = (0..102_000)
        .map(|i| VodTitle {
            // 100,000 in c1, 2,000 in c2 of which half repeat a c1 title
            id: if i >= 101_000 { format!("{}", i - 101_000) } else { format!("{i}") },
            name: format!("{} {} {}", words[next() % words.len()], words[next() % words.len()], next() % 1000),
            category_id: if i < 100_000 { "c1".into() } else { "c2".into() },
            year: if next() % 10 == 0 { String::new() } else { format!("{}", 1950 + next() % 75) },
            rating: if next() % 5 == 0 { String::new() } else { format!("{}.{}", next() % 10, next() % 10) },
            added: format!("{}", 1_600_000_000 + next() % 100_000_000),
            plot: "A plot of a few words.".into(),
            ..Default::default()
        })
        .collect();
    let names = echostream_tv_lib::db::sqlite::vod_category_names(&cats);
    let t = std::time::Instant::now();
    let g0 = b.db.begin_xtream_vod_stage(SID, false).expect("begin");
    for (i, chunk) in titles.chunks(5_000).enumerate() {
        b.db.stage_xtream_vod_title_batch(SID, false, g0, chunk, i * 5_000, &names).expect("stage");
    }
    let staged = t.elapsed().as_secs_f64();
    b.db.commit_xtream_vod_stage(SID, false, g0, &cats, gen::T0_MS).expect("commit");
    common::maybe_analyze(&b.db);
    eprintln!(
        "vod_xtream_100k: 102,000 titles stored in {:.2} s (staged {:.2} s, switched {:.2} s)",
        t.elapsed().as_secs_f64(),
        staged,
        t.elapsed().as_secs_f64() - staged
    );

    let mut g = c.benchmark_group("vod_xtream_100k");
    g.sample_size(20).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(3));
    let de = vec!["DE".to_string()];
    for (name, cat, sort, langs) in [
        ("page50_default", "c1", "default", &[][..]),
        ("page50_az", "c1", "az", &[][..]),
        ("page50_za", "c1", "za", &[][..]),
        ("page50_year_desc", "c1", "year_desc", &[][..]),
        ("page50_rating_desc", "c1", "rating_desc", &[][..]),
        ("page50_recent", "c1", "recent", &[][..]),
        ("page50_all_default", "all", "default", &[][..]),
        ("page50_all_az", "all", "az", &[][..]),
        ("page50_all_year_desc", "all", "year_desc", &[][..]),
        ("page50_year_asc", "c1", "year_asc", &[][..]),
        ("page5_all_lang_de", "all", "default", &de[..]),
    ] {
        let offset = if name.starts_with("page5_") { 4 * 200 } else { 49 * 200 };
        g.bench_function(name, |bn| {
            bn.iter(|| b.db.list_xtream_vod_titles_filtered(SID, cat, false, langs, sort, 200, offset, "").expect("page"))
        });
    }
    // Browse search (P3-07), first page of 200: a word in ~19% of the titles, two words
    // (~2%), a two-character word (LIKE), a non-ASCII word, and no match.
    for (name, cat, sort, q) in [
        ("search_riv_c1", "c1", "default", "riv"),
        ("search_riv_all_az", "all", "az", "riv"),
        ("search_two_words_all", "all", "default", "night harbor"),
        ("search_short_c1", "c1", "default", "42"),
        ("search_word_and_short_all", "all", "az", "atlas 7"),
        ("search_greek_all", "all", "default", "ωmeg"),
        ("search_none_all", "all", "default", "zzqx"),
    ] {
        g.bench_function(name, |bn| {
            bn.iter(|| b.db.list_xtream_vod_titles_filtered(SID, cat, false, &[], sort, 200, 0, q).expect("page"))
        });
    }
    g.finish();
}

criterion_group!(benches, replace_catalog, epg_import, vod_and_zap, toggle_during_import);
criterion_main!(benches);
