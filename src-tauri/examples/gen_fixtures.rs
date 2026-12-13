//! Writes the seeded fixtures to disk for the fixture server (P2-01):
//!   cargo run --release --features perf-fixtures --example gen_fixtures -- <S|M|L> <out-dir>
//! Produces `<size>.m3u` and `<size>.xml`.

#[path = "../tests/fixtures/gen.rs"]
mod gen;

fn main() {
    let mut args = std::env::args().skip(1);
    let size = args.next().and_then(|s| gen::by_name(&s)).unwrap_or_else(|| {
        eprintln!("usage: gen_fixtures <S|M|L> <out-dir>");
        std::process::exit(2)
    });
    let out = std::path::PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&out).expect("out dir");
    std::fs::write(out.join(format!("{}.m3u", size.name)), gen::m3u(size, gen::SEED)).expect("m3u");
    let mut f = std::io::BufWriter::new(std::fs::File::create(out.join(format!("{}.xml", size.name))).expect("xml"));
    let n = gen::write_xmltv(&mut f, size, gen::SEED).expect("xmltv");
    println!("{}: {} channels, {} VOD, {n} programmes -> {}", size.name, size.channels, size.vod, out.display());
}
