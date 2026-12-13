//! Seeded synthetic catalogues for benchmarks (P2-01). The same seed always gives the same bytes.
//!
//! Sizes (Audit section 2.6): S = 5k channels / 10k VOD / 100k EPG; M = 50k / 100k / 500k;
//! L = 50k / 100k / 1M. Names mix Latin, Japanese, Arabic and Hebrew (RTL), Cyrillic, Greek,
//! Chinese and emoji, with provider prefixes and quality tags; one channel in 25 repeats an earlier
//! name; one EPG channel in 20 gets a second, overlapping feed (+15 min). All URLs point at
//! `fixture.test`, so no request can leave the machine.
//!
//! Included by the benches and the `gen_fixtures` example with `#[path]`; not a test target.

#![allow(dead_code)]

use std::fmt::Write as _;
use std::io::{self, Write};

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

pub const SEED: u64 = 0x5EED_2026;

/// 2026-01-01 00:00:00 UTC: every programme is placed relative to this, never to "now".
pub const T0_MS: i64 = 1_767_225_600_000;
const SLOT_MS: i64 = 30 * 60_000;

#[derive(Clone, Copy, Debug)]
pub struct Size {
    pub name: &'static str,
    pub channels: usize,
    pub vod: usize,
    pub epg: usize,
}

pub const S: Size = Size { name: "S", channels: 5_000, vod: 10_000, epg: 100_000 };
pub const M: Size = Size { name: "M", channels: 50_000, vod: 100_000, epg: 500_000 };
pub const L: Size = Size { name: "L", channels: 50_000, vod: 100_000, epg: 1_000_000 };

pub fn by_name(name: &str) -> Option<Size> {
    match name.to_ascii_uppercase().as_str() {
        "S" => Some(S),
        "M" => Some(M),
        "L" => Some(L),
        _ => None,
    }
}

const PREFIXES: &[&str] = &["UK: ", "US| ", "|AR| ", "FR - ", "DE: ", "", "", "", "JP ", "IL: ", "RU: ", "GR: "];
const WORDS: &[&str] = &[
    "News", "Sport", "Movies", "Kids", "Music", "Discovery", "Cinema", "Drama", "Comedy", "Docs",
    "Live", "World", "Action", "Nature", "Science", "History", "Travel", "Food", "Arena", "Prime",
    "ニュース", "映画", "スポーツ", "アニメ", "أخبار", "رياضة", "أفلام", "חדשות", "ספורט",
    "Новости", "Кино", "Спорт", "Ειδήσεις", "Ταινίες", "新闻", "体育", "电影", "Çocuk", "Müzik",
    "Fútbol", "Série", "⚽ Goal", "🎬 Max",
];
const SUFFIXES: &[&str] = &["", "", " HD", " FHD", " 4K", " SD", " +1"];
const GENRES: &[&str] = &["Action", "Comedy", "Drama", "Horror", "Family", "Анимация", "دراما", "ドラマ", "Documentary", "Sci-Fi"];

/// Share of channels that carry a tvg-id (and so get programmes).
const EPG_EVERY: usize = 5; // 4 in 5 channels; channel i has EPG unless i % 5 == 4

fn pick<'a>(rng: &mut ChaCha8Rng, list: &[&'a str]) -> &'a str {
    list[rng.gen_range(0..list.len())]
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

pub fn has_epg(i: usize) -> bool {
    i % EPG_EVERY != EPG_EVERY - 1
}

pub fn tvg_id(i: usize) -> String {
    format!("ch{i}.fx")
}

/// Channel names, duplicates included (one in 25 repeats channel i/2).
pub fn channel_names(size: Size, seed: u64) -> Vec<String> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut names: Vec<String> = Vec::with_capacity(size.channels);
    for i in 0..size.channels {
        if i > 0 && i % 25 == 0 {
            let dup = names[i / 2].clone();
            names.push(dup);
            continue;
        }
        names.push(format!(
            "{}{} {} {}{}",
            pick(&mut rng, PREFIXES),
            pick(&mut rng, WORDS),
            pick(&mut rng, WORDS),
            i % 997,
            pick(&mut rng, SUFFIXES)
        ));
    }
    names
}

/// tvg-ids of the channels that have programmes.
pub fn tvg_ids(size: Size) -> Vec<String> {
    (0..size.channels).filter(|&i| has_epg(i)).map(tvg_id).collect()
}

/// An M3U playlist: live channels first, then movies (70%) and series episodes (30%).
pub fn m3u(size: Size, seed: u64) -> String {
    let names = channel_names(size, seed);
    let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 0xA5A5);
    let groups = (size.channels / 50).max(1);
    let mut out = String::with_capacity(size.channels * 190 + size.vod * 170);
    out.push_str("#EXTM3U url-tvg=\"http://fixture.test/epg.xml\"\n");
    for (i, name) in names.iter().enumerate() {
        let g = i % groups;
        let tvg = if has_epg(i) { tvg_id(i) } else { String::new() };
        let _ = write!(
            out,
            "#EXTINF:-1 tvg-id=\"{tvg}\" tvg-name=\"{name}\" tvg-logo=\"http://fixture.test/logo/{i}.png\" group-title=\"Group {g} {}\",{name}\nhttp://fixture.test/live/u/p/{i}.ts\n",
            WORDS[g % WORDS.len()]
        );
    }
    for v in 0..size.vod {
        let genre = pick(&mut rng, GENRES);
        if v % 10 < 7 {
            let year = 1960 + (v % 66);
            let _ = write!(
                out,
                "#EXTINF:-1 tvg-logo=\"http://fixture.test/poster/{v}.jpg\" group-title=\"Movies {genre}\",{} {} ({year})\nhttp://fixture.test/movie/u/p/{}.mkv\n",
                pick(&mut rng, WORDS),
                pick(&mut rng, WORDS),
                100_000 + v
            );
        } else {
            let show = v / 30;
            let _ = write!(
                out,
                "#EXTINF:-1 group-title=\"Series {genre}\",{} Show {show} S{:02}E{:02}\nhttp://fixture.test/series/u/p/{}.mkv\n",
                WORDS[show % WORDS.len()],
                1 + (v / 10) % 5,
                1 + v % 10,
                500_000 + v
            );
        }
    }
    out
}

fn xmltv_time(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .expect("valid time")
        .format("%Y%m%d%H%M%S +0000")
        .to_string()
}

/// Writes an XMLTV guide with `size.epg` programmes spread over the channels that have a tvg-id.
/// Returns the number of programmes written.
pub fn write_xmltv<W: Write>(w: &mut W, size: Size, seed: u64) -> io::Result<usize> {
    let names = channel_names(size, seed);
    let ids: Vec<usize> = (0..size.channels).filter(|&i| has_epg(i)).collect();
    let per = (size.epg / ids.len()).max(1);
    let mut extra = size.epg.saturating_sub(per * ids.len());
    let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 0x3C3C);
    writeln!(w, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv generator-info-name=\"echostream-fixtures\">")?;
    for &i in &ids {
        writeln!(w, "<channel id=\"{}\"><display-name>{}</display-name></channel>", tvg_id(i), xml_escape(&names[i]))?;
    }
    let mut written = 0usize;
    for (k, &i) in ids.iter().enumerate() {
        let mut n = per;
        if extra > 0 {
            n += 1;
            extra -= 1;
        }
        // One channel in 20 has a second feed: half its programmes shifted by 15 minutes.
        let overlap = k % 20 == 0;
        for p in 0..n {
            let shift = if overlap && p % 2 == 1 { 15 * 60_000 } else { 0 };
            let start = T0_MS - 6 * 3_600_000 + p as i64 * SLOT_MS + shift;
            let title = format!("{} {} {}", pick(&mut rng, WORDS), pick(&mut rng, WORDS), p % 50);
            writeln!(
                w,
                "<programme start=\"{}\" stop=\"{}\" channel=\"{}\"><title lang=\"en\">{}</title><desc>{} episode {} of the {} series.</desc><category>{}</category><episode-num system=\"onscreen\">S{}E{}</episode-num></programme>",
                xmltv_time(start),
                xmltv_time(start + SLOT_MS),
                tvg_id(i),
                xml_escape(&title),
                xml_escape(&title),
                p,
                pick(&mut rng, GENRES),
                pick(&mut rng, GENRES),
                1 + p / 10,
                1 + p % 10
            )?;
            written += 1;
        }
    }
    writeln!(w, "</tv>")?;
    Ok(written)
}

pub fn xmltv(size: Size, seed: u64) -> Vec<u8> {
    let mut buf = Vec::with_capacity(size.epg * 260);
    write_xmltv(&mut buf, size, seed).expect("in-memory write");
    buf
}
