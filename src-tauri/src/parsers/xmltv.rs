use std::collections::HashSet;
use std::io::{BufReader, Read};

use chrono::{FixedOffset, NaiveDateTime, TimeZone};
use flate2::read::GzDecoder;
use quick_xml::events::Event;
use quick_xml::Reader;

use crate::error::AppResult;
use crate::models::EpgProgram;

pub fn parse_xmltv_time(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 14 {
        return None;
    }
    let dt_part = &s[..14];
    let naive = NaiveDateTime::parse_from_str(dt_part, "%Y%m%d%H%M%S").ok()?;
    let tz_part = s[14..].trim();
    let offset_sec = if tz_part.len() >= 5 && (tz_part.starts_with('+') || tz_part.starts_with('-')) {
        let sign = if tz_part.starts_with('-') { -1 } else { 1 };
        let hh: i32 = tz_part[1..3].parse().ok()?;
        let mm: i32 = tz_part[3..5].parse().ok()?;
        sign * (hh * 3600 + mm * 60)
    } else {
        0
    };
    let offset = FixedOffset::east_opt(offset_sec)?;
    let dt = offset.from_local_datetime(&naive).single()?;
    Some(dt.timestamp_millis())
}

pub fn parse_xmltv_bytes(
    source_id: &str,
    bytes: &[u8],
    allowed_tvg_ids: &HashSet<String>,
    window_start_ms: i64,
    window_end_ms: i64,
) -> AppResult<Vec<EpgProgram>> {
    if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        let dec = GzDecoder::new(bytes);
        parse_xmltv_reader(source_id, dec, allowed_tvg_ids, window_start_ms, window_end_ms)
    } else {
        parse_xmltv_reader(source_id, bytes, allowed_tvg_ids, window_start_ms, window_end_ms)
    }
}

pub fn parse_xmltv_reader<R: Read>(
    source_id: &str,
    reader: R,
    allowed_tvg_ids: &HashSet<String>,
    window_start_ms: i64,
    window_end_ms: i64,
) -> AppResult<Vec<EpgProgram>> {
    let buf_reader = BufReader::new(reader);
    let mut xml = Reader::from_reader(buf_reader);
    xml.config_mut().trim_text(true);

    let mut buf = Vec::with_capacity(4096);
    let mut out = Vec::new();

    #[derive(Default)]
    struct ProgBuilder {
        channel: String,
        start_ms: i64,
        stop_ms: i64,
        title: String,
        desc: String,
        category: String,
        episode: String,
        poster_url: String,
    }

    let mut cur: Option<ProgBuilder> = None;
    let mut cur_tag = String::new();
    let mut seq = 0usize;

    loop {
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "programme" {
                    let mut pb = ProgBuilder::default();
                    for attr in e.attributes().flatten() {
                        let k = attr.key.as_ref();
                        let v = String::from_utf8_lossy(&attr.value);
                        match k {
                            b"channel" => pb.channel = v.trim().to_string(),
                            b"start" => pb.start_ms = parse_xmltv_time(&v).unwrap_or(0),
                            b"stop" => pb.stop_ms = parse_xmltv_time(&v).unwrap_or(0),
                            _ => {}
                        }
                    }
                    if pb.stop_ms == 0 && pb.start_ms > 0 {
                        pb.stop_ms = pb.start_ms + 3600_000;
                    }
                    let in_channels = allowed_tvg_ids.is_empty() || allowed_tvg_ids.contains(&pb.channel);
                    let in_window = pb.stop_ms > window_start_ms && pb.start_ms < window_end_ms;
                    if in_channels && in_window && !pb.channel.is_empty() {
                        cur = Some(pb);
                    } else {
                        cur = None;
                    }
                } else if name == "icon" {
                    if let Some(ref mut pb) = cur {
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"src" {
                                pb.poster_url = String::from_utf8_lossy(&attr.value).trim().to_string();
                            }
                        }
                    }
                } else if cur.is_some() {
                    cur_tag = name;
                }
            }
            Ok(Event::Empty(e)) => {
                if e.name().as_ref() == b"icon" {
                    if let Some(ref mut pb) = cur {
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"src" {
                                pb.poster_url = String::from_utf8_lossy(&attr.value).trim().to_string();
                            }
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if let Some(ref mut pb) = cur {
                    let txt = e.unescape().map(|c| c.into_owned()).unwrap_or_default();
                    match cur_tag.as_str() {
                        "title" if pb.title.is_empty() => pb.title = txt,
                        "desc" if pb.desc.is_empty() => pb.desc = txt,
                        "category" if pb.category.is_empty() => pb.category = txt,
                        "episode-num" if pb.episode.is_empty() => pb.episode = normalize_episode(&txt),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "programme" {
                    if let Some(pb) = cur.take() {
                        if !pb.title.is_empty() {
                            seq += 1;
                            out.push(EpgProgram {
                                id: format!("{source_id}:{}:{}:{}", pb.channel, pb.start_ms, seq),
                                source_id: source_id.to_string(),
                                channel_tvg_id: pb.channel,
                                title: pb.title,
                                description: pb.desc,
                                start_utc_ms: pb.start_ms,
                                stop_utc_ms: pb.stop_ms,
                                category: pb.category,
                                episode: pb.episode,
                                poster_url: pb.poster_url,
                            });
                        }
                    }
                }
                cur_tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    Ok(out)
}

fn normalize_episode(raw: &str) -> String {
    let t = raw.trim();
    // xmltv_ns format: "0.15.0/1" -> "S1E16"
    if t.contains('.') {
        let parts: Vec<&str> = t.split('.').collect();
        if parts.len() >= 2 {
            let s_str = parts[0].split('/').next().unwrap_or("").trim();
            let e_str = parts[1].split('/').next().unwrap_or("").trim();
            if let (Ok(s), Ok(ep)) = (s_str.parse::<u32>(), e_str.parse::<u32>()) {
                return format!("S{}E{}", s + 1, ep + 1);
            }
        }
    }
    t.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xmltv_with_episode_and_window() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <tv>
          <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="cnn.us">
            <title>Live News</title>
            <desc>Breaking updates</desc>
            <category>News</category>
            <episode-num system="xmltv_ns">0.4.</episode-num>
          </programme>
        </tv>"#;
        let mut allowed = HashSet::new();
        allowed.insert("cnn.us".to_string());
        let start = parse_xmltv_time("20261203110000 +0000").unwrap();
        let stop = parse_xmltv_time("20261203140000 +0000").unwrap();
        let progs = parse_xmltv_bytes("s1", xml.as_bytes(), &allowed, start, stop).unwrap();
        assert_eq!(progs.len(), 1);
        assert_eq!(progs[0].title, "Live News");
        assert_eq!(progs[0].episode, "S1E5");
    }
}
