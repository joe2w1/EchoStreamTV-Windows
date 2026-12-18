//! Tail-latency benchmarks (Sprint 5): Criterion reports medians, while the zap, write and
//! guide-window budgets are p95/p99 figures under load. Each case runs an operation repeatedly
//! while a background job loads the database, records every duration, and writes p50/p95/p99 to
//! target/bench-tails.json, which scripts/bench.ps1 gates like the Criterion medians.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{gen, SID};
use echostream_tv_lib::db::sqlite::Database;
use echostream_tv_lib::models::VodWatchlistEntry;

fn pct(sorted: &[f64], p: f64) -> f64 {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

fn report(out: &mut serde_json::Map<String, serde_json::Value>, name: &str, mut ms: Vec<f64>, note: String) {
    ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let (p50, p95, p99, max) = (pct(&ms, 0.50), pct(&ms, 0.95), pct(&ms, 0.99), *ms.last().unwrap());
    println!("{name:<44} n={:<6} p50 {p50:>9.3} ms  p95 {p95:>9.3} ms  p99 {p99:>9.3} ms  max {max:>9.3} ms  ({note})", ms.len());
    for (k, v) in [("p50", p50), ("p95", p95), ("p99", p99)] {
        out.insert(format!("tail/{name}/{k}"), ((v * 1e4).round() / 1e4).into());
    }
}

/// Runs `bg` in a loop on its own thread while `fg` is timed `n` times (or for `max_time`),
/// pausing `pace` between calls so a fast operation spans the whole load, not just its start.
/// The load pauses for a moment about every gigabyte of WAL (`WalCap::settle_if_large`).
fn under_load(
    wal: common::WalCap,
    bg: impl Fn() + Send + 'static,
    n: usize,
    max_time: Duration,
    pace: Duration,
    mut fg: impl FnMut(usize),
) -> (Vec<f64>, u32) {
    let stop = Arc::new(AtomicBool::new(false));
    let loader = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut runs = 0u32;
            while !stop.load(Ordering::Relaxed) {
                bg();
                wal.settle_if_large();
                runs += 1;
            }
            runs
        })
    };
    std::thread::sleep(Duration::from_millis(300)); // let the load start
    let t_end = Instant::now() + max_time;
    let mut ms = Vec::with_capacity(n);
    for i in 0..n {
        let t0 = Instant::now();
        fg(i);
        ms.push(t0.elapsed().as_secs_f64() * 1e3);
        if Instant::now() > t_end {
            break;
        }
        if !pace.is_zero() {
            std::thread::sleep(pace);
        }
    }
    stop.store(true, Ordering::Relaxed);
    (ms, loader.join().expect("loader"))
}

fn main() {
    let b = common::build_db(gen::M, true);
    let path = b.dir.path().join("bench.db");
    let db: Arc<Database> = Arc::new(Database::open(&path).expect("shared handle"));
    let mut out = serde_json::Map::new();

    // play_channel's database part while the M catalogue is being replaced (P2-02/P2-03 target:
    // p95 <= 5 ms, p99 <= 10 ms).
    let cat = Arc::new(common::catalog(gen::M));
    let ids = [b.channel_ids[b.channel_ids.len() / 2].clone(), b.channel_ids[b.channel_ids.len() / 3].clone()];
    let book = echostream_tv_lib::bookkeeping::ZapBookkeeper::start(Arc::clone(&db));
    let (ms, runs) = {
        let (db_bg, cat) = (Arc::clone(&db), Arc::clone(&cat));
        let (db, book) = (Arc::clone(&db), Arc::clone(&book));
        under_load(
            b.wal(),
            move || {
                db_bg.replace_m3u_catalog_and_vod(SID, &cat.groups, &cat.channels, &cat.vod, gen::T0_MS, true).expect("replace");
            },
            3000,
            Duration::from_secs(20),
            Duration::from_millis(3), // about 10 s of zaps across several replaces
            move |i| {
                // The same reads as play_channel before play_primary; bookkeeping is in memory.
                let ch = db.get_channel_by_id(&ids[i % 2]).expect("channel").expect("exists");
                let _src = db.get_source_by_id(SID).expect("source");
                let _hdr = db.get_channel_headers(&ch.id).expect("headers");
                let _url = db.get_channel_raw_m3u_url(&ch.id).expect("url");
                book.note_zap(&ch.id, gen::T0_MS + i as i64);
            },
        )
    };
    report(&mut out, "zap_db_during_replace_M", ms, format!("{runs} catalogue replaces alongside; {} bookkeeping writes", book.writes()));
    book.flush();

    // 50 threads toggling the watchlist while an S guide import loops (P2-11 target: p99 <= 30 ms).
    // Each thread toggles every 25 ms for about 2.5 s, so the toggles span whole imports,
    // including the final commit, not just the staging batches.
    let xml = common::xmltv_file(&b.dir.path().to_path_buf(), gen::S);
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
    std::thread::sleep(Duration::from_millis(300));
    let workers: Vec<_> = (0..50)
        .map(|w| {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                let entry = VodWatchlistEntry {
                    item_key: format!("m3u:bench:{w}"),
                    source_id: SID.into(),
                    kind: "movie".into(),
                    title: format!("Bench Movie {w}"),
                    poster_url: String::new(),
                    year: "2020".into(),
                    rating: String::new(),
                    added_at_ms: gen::T0_MS,
                };
                let mut ms = Vec::with_capacity(100);
                for _ in 0..100 {
                    let t0 = Instant::now();
                    db.toggle_watchlist(&entry).expect("toggle");
                    ms.push(t0.elapsed().as_secs_f64() * 1e3);
                    std::thread::sleep(Duration::from_millis(25));
                }
                ms
            })
        })
        .collect();
    let ms: Vec<f64> = workers.into_iter().flat_map(|w| w.join().expect("worker")).collect();
    stop.store(true, Ordering::Relaxed);
    let runs = importer.join().expect("importer");
    report(&mut out, "toggle_50_parallel_during_import", ms, format!("{runs} S guide imports alongside, commits included"));

    // The same toggles while the importer only stages batches (no final commit): what the
    // writer lanes bound (P2-11). The commit's single transaction is P2-08's.
    let stop = Arc::new(AtomicBool::new(false));
    let stager = {
        let (db, stop, xml, wal) = (Arc::clone(&db), Arc::clone(&stop), xml.clone(), b.wal());
        std::thread::spawn(move || {
            let mut batches = 0u32;
            let allowed: std::collections::HashSet<String> = gen::tvg_ids(gen::S).into_iter().collect();
            while !stop.load(Ordering::Relaxed) {
                let g = db.begin_epg_stage(SID).expect("begin");
                let _ = echostream_tv_lib::parsers::xmltv::parse_xmltv_stream(
                    SID,
                    std::io::BufReader::new(std::fs::File::open(&xml).expect("xml")),
                    &allowed,
                    gen::T0_MS - 7 * 86_400_000,
                    gen::T0_MS + 30 * 86_400_000,
                    5000,
                    |progs| {
                        if stop.load(Ordering::Relaxed) {
                            return Err(echostream_tv_lib::error::AppError::Invalid("stop".into()));
                        }
                        db.stage_epg_batch(g, progs)?;
                        batches += 1;
                        Ok(())
                    },
                );
                db.discard_epg_stage(SID, g).expect("discard");
                wal.settle_if_large();
            }
            batches
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    let workers: Vec<_> = (0..50)
        .map(|w| {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                let entry = VodWatchlistEntry {
                    item_key: format!("m3u:stage:{w}"),
                    source_id: SID.into(),
                    kind: "movie".into(),
                    title: format!("Stage Movie {w}"),
                    poster_url: String::new(),
                    year: "2020".into(),
                    rating: String::new(),
                    added_at_ms: gen::T0_MS,
                };
                let mut ms = Vec::with_capacity(100);
                for _ in 0..100 {
                    let t0 = Instant::now();
                    db.toggle_watchlist(&entry).expect("toggle");
                    ms.push(t0.elapsed().as_secs_f64() * 1e3);
                    std::thread::sleep(Duration::from_millis(25));
                }
                ms
            })
        })
        .collect();
    let ms: Vec<f64> = workers.into_iter().flat_map(|w| w.join().expect("worker")).collect();
    stop.store(true, Ordering::Relaxed);
    let batches = stager.join().expect("stager");
    report(&mut out, "toggle_50_parallel_during_staging", ms, format!("{batches} 5,000-row staging batches alongside"));

    // The same toggles while the M catalogue (50k channels, 100k VOD items) is replaced in a loop
    // (P2-22 target: p99 <= 30 ms, no writer transaction over 250 ms). Each replace stages a new
    // generation in short transactions, switches it in one, then removes the old one.
    let stop = Arc::new(AtomicBool::new(false));
    let replacer = {
        let (db, stop, cat, wal) = (Arc::clone(&db), Arc::clone(&stop), Arc::clone(&cat), b.wal());
        std::thread::spawn(move || {
            let (mut runs, mut longest, mut txs, mut shown, mut total) = (0u32, 0f64, 0u32, 0f64, 0f64);
            while !stop.load(Ordering::Relaxed) {
                let s = db
                    .replace_m3u_catalog_and_vod(SID, &cat.groups, &cat.channels, &cat.vod, gen::T0_MS, true)
                    .expect("replace");
                wal.settle_if_large();
                longest = longest.max(s.longest_tx_ms);
                txs += s.transactions;
                shown += s.shown_after_ms;
                total += s.total_ms;
                runs += 1;
            }
            (runs, longest, txs, shown / runs.max(1) as f64, total / runs.max(1) as f64)
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    let workers: Vec<_> = (0..50)
        .map(|w| {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                let entry = VodWatchlistEntry {
                    item_key: format!("m3u:replace:{w}"),
                    source_id: SID.into(),
                    kind: "movie".into(),
                    title: format!("Replace Movie {w}"),
                    poster_url: String::new(),
                    year: "2020".into(),
                    rating: String::new(),
                    added_at_ms: gen::T0_MS,
                };
                let mut ms = Vec::with_capacity(200);
                for _ in 0..200 {
                    let t0 = Instant::now();
                    db.toggle_watchlist(&entry).expect("toggle");
                    ms.push(t0.elapsed().as_secs_f64() * 1e3);
                    std::thread::sleep(Duration::from_millis(25));
                }
                ms
            })
        })
        .collect();
    let ms: Vec<f64> = workers.into_iter().flat_map(|w| w.join().expect("worker")).collect();
    stop.store(true, Ordering::Relaxed);
    let (runs, longest, txs, shown, total) = replacer.join().expect("replacer");
    report(
        &mut out,
        "toggle_50_parallel_during_catalog_replace_M",
        ms,
        format!(
            "{runs} M catalogue replaces alongside, {txs} writer transactions, longest {longest:.1} ms; \
             each shown after {shown:.0} ms, done in {total:.0} ms on average"
        ),
    );

    // The guide window while searches run back to back (P2-04 target: p99 <= 20 ms).
    let tvg: Vec<String> = gen::tvg_ids(gen::M).into_iter().skip(1000).take(30).collect();
    let now = gen::T0_MS + 3_600_000;
    let (ms, runs) = {
        let db_bg = Arc::clone(&db);
        let db = Arc::clone(&db);
        under_load(
            b.wal(),
            move || {
                for q in ["a", "news", "zzqxv"] {
                    db_bg.unified_search(q, &[], now, 40).expect("search");
                }
            },
            2000,
            Duration::from_secs(15),
            Duration::from_millis(5), // spans many search rounds
            move |_| {
                db.query_epg_window_shifted(&tvg, now, now + 4 * 3_600_000, 0).expect("window");
            },
        )
    };
    report(&mut out, "epg_window_during_search_M", ms, format!("{runs} search rounds alongside"));

    // Resume saves while the M catalogue is replaced (P2-10 criterion: p99 <= 50 ms). A replace is
    // one transaction, so a direct write waits for all of it; `save_vod_resume` now hands the
    // change to the bookkeeper and reads overlay it. Both are measured: the direct write shows
    // what the command used to cost, the bookkeeper case what it costs now (save plus the overlay
    // read `get_vod_resume` does).
    let resume = |i: usize| echostream_tv_lib::models::VodResumeEntry {
        item_key: format!("m3u:resume:{}", i % 20),
        position_sec: i as f64,
        duration_sec: 3600.0,
        updated_at_ms: gen::T0_MS + i as i64,
        ..Default::default()
    };
    let (ms, runs) = {
        let (db_bg, cat) = (Arc::clone(&db), Arc::clone(&cat));
        let db = Arc::clone(&db);
        under_load(
            b.wal(),
            move || {
                db_bg.replace_m3u_catalog_and_vod(SID, &cat.groups, &cat.channels, &cat.vod, gen::T0_MS, true).expect("replace");
            },
            400,
            Duration::from_secs(10),
            Duration::from_millis(10),
            move |i| db.save_vod_resume(&resume(i)).expect("resume"),
        )
    };
    report(&mut out, "resume_write_direct_during_replace_M", ms, format!("{runs} catalogue replaces alongside (the old command path)"));

    let rbook = echostream_tv_lib::bookkeeping::ZapBookkeeper::start(Arc::clone(&db));
    let last_i = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (ms, runs) = {
        let (db_bg, cat) = (Arc::clone(&db), Arc::clone(&cat));
        let (db, rbook, last_i) = (Arc::clone(&db), Arc::clone(&rbook), Arc::clone(&last_i));
        under_load(
            b.wal(),
            move || {
                db_bg.replace_m3u_catalog_and_vod(SID, &cat.groups, &cat.channels, &cat.vod, gen::T0_MS, true).expect("replace");
            },
            1000,
            Duration::from_secs(20),
            Duration::from_millis(10),
            move |i| {
                let e = resume(i);
                let key = e.item_key.clone();
                rbook.note_progress(echostream_tv_lib::db::sqlite::WatchProgressOp::Save(e));
                let seen = rbook.read_progress(|ops| {
                    echostream_tv_lib::db::sqlite::apply_watch_progress_ops(db.get_vod_resume(&key).expect("read"), &key, ops)
                });
                assert_eq!(seen.map(|e| e.position_sec), Some(i as f64), "a save is visible at once");
                last_i.store(i, std::sync::atomic::Ordering::Relaxed);
            },
        )
    };
    assert!(rbook.flush());
    let i = last_i.load(std::sync::atomic::Ordering::Relaxed);
    let on_disk = db.get_vod_resume(&resume(i).item_key).expect("read").map(|e| e.position_sec);
    assert_eq!(on_disk, Some(i as f64), "the last save reached the database");
    report(
        &mut out,
        "resume_save_during_replace_M",
        ms,
        format!("{runs} catalogue replaces alongside; {} bookkeeping writes", rbook.writes()),
    );

    let target = std::env::var("CARGO_TARGET_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| std::path::PathBuf::from("target"));
    std::fs::create_dir_all(&target).ok();
    std::fs::write(target.join("bench-tails.json"), serde_json::to_string_pretty(&serde_json::Value::Object(out)).unwrap()).expect("write tails");
}
