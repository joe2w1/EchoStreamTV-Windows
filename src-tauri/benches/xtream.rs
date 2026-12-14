//! Xtream catalogue parsing (P2-20): a 50,000-stream `get_live_streams` body and a
//! 100,000-title `get_vod_streams` body, from memory, no database. A counting allocator reports
//! each parse's peak heap and the bytes it allocated in all (printed once per body).

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use echostream_tv_lib::parsers::xtream;

struct Counting;
static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static TOTAL: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            let now = CURRENT.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
            TOTAL.fetch_add(l.size(), Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        CURRENT.fetch_sub(l.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Runs `f` once and prints the heap it needed above what was in use before, and its total
/// allocations.
fn heap_report<T>(label: &str, f: impl FnOnce() -> T) -> T {
    let base = CURRENT.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let total0 = TOTAL.load(Ordering::Relaxed);
    let out = f();
    let peak = PEAK.load(Ordering::Relaxed) - base;
    let total = TOTAL.load(Ordering::Relaxed) - total0;
    println!("{label}: peak heap {:.1} MB, allocated {:.1} MB", peak as f64 / 1048576.0, total as f64 / 1048576.0);
    out
}

/// Deterministic provider-like bodies: ids and numbers sometimes as strings, sometimes as
/// numbers, the extra fields real panels send, and a few items without a name.
fn live_json(n: usize) -> Vec<u8> {
    let mut s = String::with_capacity(n * 360);
    s.push('[');
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        let sid = if i % 3 == 0 { format!("\"{}\"", 10_000 + i) } else { (10_000 + i).to_string() };
        let name = if i % 997 == 0 { String::new() } else { format!("UK: Channel {i} HD") };
        let arch = if i % 5 == 0 { "1" } else { "0" };
        s.push_str(&format!(
            r#"{{"num":{n1},"name":"{name}","stream_type":"live","stream_id":{sid},"stream_icon":"http://logos.example.net/{i}.png","epg_channel_id":"ch{i}.uk","added":"1609459200","is_adult":"0","category_id":"{cat}","category_ids":[{cat}],"custom_sid":"","tv_archive":{arch},"direct_source":"","tv_archive_duration":"{dur}"}}"#,
            n1 = i + 1,
            cat = i % 120,
            dur = if arch == "1" { 7 } else { 0 },
        ));
    }
    s.push(']');
    s.into_bytes()
}

fn vod_json(n: usize) -> Vec<u8> {
    let mut s = String::with_capacity(n * 330);
    s.push('[');
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        let sid = if i % 3 == 0 { format!("\"{}\"", 500_000 + i) } else { (500_000 + i).to_string() };
        let rating = if i % 4 == 0 { format!("\"{}.{}\"", i % 10, i % 7) } else { format!("{}.{}", i % 10, i % 7) };
        s.push_str(&format!(
            r#"{{"num":{n1},"name":"Movie {i} ({year})","stream_type":"movie","stream_id":{sid},"stream_icon":"http://posters.example.net/{i}.jpg","rating":{rating},"rating_5based":{r5},"added":"{added}","is_adult":"0","category_id":"{cat}","category_ids":[{cat}],"container_extension":"mkv","custom_sid":"","direct_source":""}}"#,
            n1 = i + 1,
            year = 1950 + i % 75,
            r5 = (i % 10) as f64 / 2.0,
            added = 1_600_000_000 + i,
            cat = i % 300,
        ));
    }
    s.push(']');
    s.into_bytes()
}

fn parse_live(body: &[u8]) -> usize {
    let (_, channels) = xtream::parse_live_streams(body, "src_bench", "", "", Vec::new(), HashSet::new(), HashMap::new())
        .expect("parse");
    channels.len()
}

fn parse_vod(body: &[u8]) -> usize {
    let mut n = 0usize;
    xtream::parse_vod_titles(body, false, |_t| {
        n += 1;
        Ok(())
    })
    .expect("parse");
    n
}

fn xtream_parse(c: &mut Criterion) {
    let live = live_json(50_000);
    let vod = vod_json(100_000);
    let nl = heap_report(&format!("live_50k ({:.1} MB body)", live.len() as f64 / 1048576.0), || parse_live(&live));
    let nv = heap_report(&format!("vod_100k ({:.1} MB body)", vod.len() as f64 / 1048576.0), || parse_vod(&vod));
    println!("live_50k: {nl} channels; vod_100k: {nv} titles");

    let mut g = c.benchmark_group("xtream_parse");
    g.sample_size(10).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(5));
    g.throughput(Throughput::Elements(50_000));
    g.bench_function("live_50k", |b| b.iter(|| parse_live(&live)));
    g.throughput(Throughput::Elements(100_000));
    g.bench_function("vod_100k", |b| b.iter(|| parse_vod(&vod)));
    g.finish();
}

criterion_group!(benches, xtream_parse);
criterion_main!(benches);
