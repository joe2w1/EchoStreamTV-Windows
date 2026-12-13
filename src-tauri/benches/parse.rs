//! Parser benchmarks (P2-01): M3U and XMLTV, from memory, no database.

mod common;

use std::collections::HashSet;
use std::time::Duration;

use common::gen;
use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use echostream_tv_lib::parsers::{m3u, xmltv};

fn m3u_parse(c: &mut Criterion) {
    let mut g = c.benchmark_group("m3u_parse");
    g.sample_size(10).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(4));
    for size in [gen::S, gen::M] {
        let text = gen::m3u(size, gen::SEED);
        g.throughput(Throughput::Elements((size.channels + size.vod) as u64));
        g.bench_function(size.name, |b| b.iter(|| m3u::parse_m3u(&text).channels.len()));
    }
    g.finish();
}

fn xmltv_parse(c: &mut Criterion) {
    let mut g = c.benchmark_group("xmltv_parse");
    g.sample_size(10).warm_up_time(Duration::from_secs(1)).measurement_time(Duration::from_secs(4));
    for size in [gen::S, gen::M] {
        let xml = gen::xmltv(size, gen::SEED);
        let allowed: HashSet<String> = gen::tvg_ids(size).into_iter().collect();
        g.throughput(Throughput::Elements(size.epg as u64));
        g.bench_function(size.name, |b| {
            b.iter_batched(
                || (),
                |_| {
                    xmltv::parse_xmltv_stream(
                        "src_bench",
                        xml.as_slice(),
                        &allowed,
                        gen::T0_MS - 7 * 86_400_000,
                        gen::T0_MS + 30 * 86_400_000,
                        5000,
                        |_batch| Ok(()),
                    )
                    .expect("parse")
                },
                BatchSize::PerIteration,
            )
        });
    }
    g.finish();
}

criterion_group!(benches, m3u_parse, xmltv_parse);
criterion_main!(benches);
