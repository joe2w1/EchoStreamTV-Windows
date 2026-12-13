//! L-fixture benchmarks (P2-01): unified_search (five query shapes plus a multibyte one) and the
//! guide window query.

mod common;

use std::time::Duration;

use common::gen;
use criterion::{criterion_group, criterion_main, Criterion};

fn unified_search(c: &mut Criterion) {
    let b = common::build_db(gen::L, true);
    let now = gen::T0_MS + 3_600_000;
    let mut g = c.benchmark_group("unified_search_L");
    g.sample_size(20).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(3));
    for (shape, q) in [
        ("1char", "a"),
        ("2char", "ne"),
        ("word", "news"),
        ("multiword", "sport news"),
        ("nohit", "zzqxv"),
        ("multibyte", "ニュース"),
    ] {
        g.bench_function(shape, |bn| bn.iter(|| b.db.unified_search(q, &[], now, 40).expect("search")));
    }
    g.finish();

    // One guide screen: 30 channels, 4 hours.
    let ids: Vec<String> = gen::tvg_ids(gen::L).into_iter().skip(1000).take(30).collect();
    let mut g = c.benchmark_group("epg_window_L");
    g.sample_size(30).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(3));
    g.bench_function("30ch_4h", |bn| {
        bn.iter(|| b.db.query_epg_window_shifted(&ids, now, now + 4 * 3_600_000, 0).expect("window"))
    });
    g.finish();
}

criterion_group!(benches, unified_search);
criterion_main!(benches);
