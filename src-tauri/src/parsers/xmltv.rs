use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Read};

use chrono::{FixedOffset, NaiveDateTime, TimeZone};
use quick_xml::events::Event;
use quick_xml::Reader;

use crate::error::{AppError, AppResult};
use crate::models::EpgProgram;

/// The importing source's channels as the guide import matches them (P2-23).
#[derive(Debug, Default, Clone)]
pub struct ChannelKeys {
    /// Every channel's tvg-id, tvg-name and provider name, as stored: a programme is kept when
    /// its XMLTV channel id or one of that channel's display names matches one of them.
    pub allowed: HashSet<String>,
    /// For each of those keys in lower case, the lower-cased tvg-id of every channel holding it
    /// ("" for a channel without one). A programme is stored again under a display name only
    /// for a channel that would not find it under its own tvg-id. Empty when unknown: then
    /// every matching display name gets its copy, as before P2-23.
    pub ids_by_key: HashMap<String, Vec<String>>,
}

/// A channel the guide lists, for the guide-channel search (P4-12): its id and up to
/// `MAX_CHANNEL_NAMES` display names, as the guide writes them.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct XmltvChannel {
    pub id: String,
    pub names: Vec<String>,
}

/// Display names kept per guide channel, and guide channels kept per import (P4-12).
pub const MAX_CHANNEL_NAMES: usize = 4;
pub const MAX_GUIDE_CHANNELS: usize = 200_000;

impl ChannelKeys {
    pub fn add_channel(&mut self, tvg_id: &str, tvg_name: &str, provider_name: &str) {
        let id_lower = tvg_id.trim().to_lowercase();
        for key in [tvg_id, tvg_name, provider_name] {
            let trimmed = key.trim();
            if trimmed.is_empty() {
                continue;
            }
            self.allowed.insert(key.to_string());
            let owners = self.ids_by_key.entry(trimmed.to_lowercase()).or_default();
            if !owners.contains(&id_lower) {
                owners.push(id_lower.clone());
            }
        }
    }

    /// Keys without their channels: every matching display name gets its copy.
    pub fn from_allowed(allowed: HashSet<String>) -> Self {
        Self { allowed, ids_by_key: HashMap::new() }
    }
}

pub fn parse_xmltv_time(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let dt_part = s.get(..14)?;
    let naive = NaiveDateTime::parse_from_str(dt_part, "%Y%m%d%H%M%S").ok()?;
    let tz_raw = s.get(14..)?.trim();
    let offset_sec = if tz_raw.is_empty()
        || tz_raw.eq_ignore_ascii_case("Z")
        || tz_raw.eq_ignore_ascii_case("UTC")
    {
        0
    } else {
        let tz_clean: String = tz_raw.chars().filter(|&c| c != ':').collect();
        if tz_clean.starts_with('+') || tz_clean.starts_with('-') {
            if tz_clean.len() < 5 {
                return None;
            }
            let sign = if tz_clean.starts_with('-') { -1 } else { 1 };
            let hh_str = tz_clean.get(1..3)?;
            let mm_str = tz_clean.get(3..5)?;
            if !hh_str.bytes().all(|b| b.is_ascii_digit())
                || !mm_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let hh: i32 = hh_str.parse().ok()?;
            let mm: i32 = mm_str.parse().ok()?;
            if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) {
                return None;
            }
            sign * (hh * 3600 + mm * 60)
        } else {
            0
        }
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
    parse_xmltv_reader(
        source_id,
        bytes,
        allowed_tvg_ids,
        window_start_ms,
        window_end_ms,
    )
}

pub fn parse_xmltv_reader<R: Read>(
    source_id: &str,
    reader: R,
    allowed_tvg_ids: &HashSet<String>,
    window_start_ms: i64,
    window_end_ms: i64,
) -> AppResult<Vec<EpgProgram>> {
    let mut out = Vec::new();
    parse_xmltv_stream(
        source_id,
        reader,
        allowed_tvg_ids,
        window_start_ms,
        window_end_ms,
        5000,
        |batch| {
            out.extend_from_slice(batch);
            Ok(())
        },
    )?;
    Ok(out)
}

pub fn parse_xmltv_stream<R: Read, F: FnMut(&[EpgProgram]) -> AppResult<()>>(
    source_id: &str,
    reader: R,
    allowed_tvg_ids: &HashSet<String>,
    window_start_ms: i64,
    window_end_ms: i64,
    batch_size: usize,
    on_batch: F,
) -> AppResult<usize> {
    parse_stream(source_id, "", reader, allowed_tvg_ids, &HashMap::new(), window_start_ms, window_end_ms, batch_size, None, on_batch)
}

/// The app's guide import: like `parse_xmltv_stream`, and a programme is stored under a
/// display name only for channels that would not find it under their own tvg-id (P2-23).
#[allow(clippy::too_many_arguments)]
pub fn parse_xmltv_stream_keyed<R: Read, F: FnMut(&[EpgProgram]) -> AppResult<()>>(
    source_id: &str,
    reader: R,
    keys: &ChannelKeys,
    window_start_ms: i64,
    window_end_ms: i64,
    batch_size: usize,
    on_batch: F,
) -> AppResult<usize> {
    parse_stream(source_id, "", reader, &keys.allowed, &keys.ids_by_key, window_start_ms, window_end_ms, batch_size, None, on_batch)
}

/// One guide URL of a source's import (P4-12): `parse_xmltv_stream_keyed`, with `id_tag` in
/// every programme id, so two guide URLs of one source never give two programmes the same id,
/// and the guide's channels collected into `channels` for the guide-channel search.
#[allow(clippy::too_many_arguments)]
pub fn parse_xmltv_feed<R: Read, F: FnMut(&[EpgProgram]) -> AppResult<()>>(
    source_id: &str,
    id_tag: &str,
    reader: R,
    keys: &ChannelKeys,
    window_start_ms: i64,
    window_end_ms: i64,
    batch_size: usize,
    channels: &mut Vec<XmltvChannel>,
    on_batch: F,
) -> AppResult<usize> {
    parse_stream(
        source_id,
        id_tag,
        reader,
        &keys.allowed,
        &keys.ids_by_key,
        window_start_ms,
        window_end_ms,
        batch_size,
        Some(channels),
        on_batch,
    )
}

#[allow(clippy::too_many_arguments)]
fn parse_stream<R: Read, F: FnMut(&[EpgProgram]) -> AppResult<()>>(
    source_id: &str,
    id_tag: &str,
    reader: R,
    allowed_tvg_ids: &HashSet<String>,
    ids_by_key: &HashMap<String, Vec<String>>,
    window_start_ms: i64,
    window_end_ms: i64,
    batch_size: usize,
    channels_out: Option<&mut Vec<XmltvChannel>>,
    on_batch: F,
) -> AppResult<usize> {
    // A guide served as a plain .xml.gz, .xml.xz or .xml.bz2 file (P4-14).
    let decoded = crate::parsers::compression::decoded_reader(reader)?;
    parse_xmltv_inner(
        source_id,
        id_tag,
        decoded,
        allowed_tvg_ids,
        ids_by_key,
        window_start_ms,
        window_end_ms,
        batch_size,
        channels_out,
        on_batch,
    )
}

#[allow(clippy::too_many_arguments)]
fn parse_xmltv_inner<B: BufRead, F: FnMut(&[EpgProgram]) -> AppResult<()>>(
    source_id: &str,
    id_tag: &str,
    buf_reader: B,
    allowed_tvg_ids: &HashSet<String>,
    ids_by_key: &HashMap<String, Vec<String>>,
    window_start_ms: i64,
    window_end_ms: i64,
    batch_size: usize,
    mut channels_out: Option<&mut Vec<XmltvChannel>>,
    mut on_batch: F,
) -> AppResult<usize> {
    let mut xml = Reader::from_reader(buf_reader);
    xml.config_mut().trim_text(true);
    xml.config_mut().check_end_names = false;

    let effective_batch = batch_size.max(1);
    let mut buf = Vec::with_capacity(4096);
    let mut batch = Vec::with_capacity(effective_batch.min(5000));
    let mut total = 0usize;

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
        targets: std::rc::Rc<Vec<String>>,
    }

    let mut allowed_map: HashMap<String, String> = HashMap::new();
    for raw in allowed_tvg_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();
        allowed_map.entry(lower).or_insert_with(|| trimmed.to_string());
        let collapsed = collapse_ws_lower(trimmed);
        if !collapsed.is_empty() {
            allowed_map
                .entry(collapsed)
                .or_insert_with(|| trimmed.to_string());
        }
        let norm = crate::parsers::search::normalize(trimmed);
        if !norm.is_empty() {
            allowed_map
                .entry(norm)
                .or_insert_with(|| trimmed.to_string());
        }
        let bare = crate::parsers::search::bare(trimmed);
        if !bare.is_empty() {
            allowed_map
                .entry(bare)
                .or_insert_with(|| trimmed.to_string());
        }
    }

    let mut cur: Option<ProgBuilder> = None;
    let mut cur_channel_id: Option<String> = None;
    // The current `<channel>` was added to `channels_out` (its display names go there too).
    let mut collecting_channel = false;
    let mut channel_display_names: HashMap<String, Vec<String>> = HashMap::new();
    // Each programme's `channel` attribute resolved once: whether the source has that channel,
    // and the ids its programmes are stored under. Programmes come grouped by channel, and
    // resolving cost a few allocations each (P2-23 took `xmltv_parse/M` 15% past the baseline).
    // Cleared whenever a channel's display names change.
    let mut channel_cache: HashMap<String, Option<std::rc::Rc<Vec<String>>>> = HashMap::new();
    let mut cur_tag = String::new();
    let mut seq = 0usize;
    let mut consecutive_errors = 0usize;

    loop {
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                consecutive_errors = 0;
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "channel" {
                    cur_channel_id = None;
                    collecting_channel = false;
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"id" {
                            let raw_id = String::from_utf8_lossy(&attr.value);
                            let id = raw_id.trim().to_lowercase();
                            if !id.is_empty() {
                                cur_channel_id = Some(id);
                                if let Some(out) = channels_out.as_deref_mut() {
                                    if out.len() < MAX_GUIDE_CHANNELS {
                                        out.push(XmltvChannel { id: raw_id.trim().to_string(), names: Vec::new() });
                                        collecting_channel = true;
                                    }
                                }
                            }
                        }
                    }
                    cur_tag = name;
                } else if name == "programme" {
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
                    let targets = match channel_cache.get(&pb.channel) {
                        Some(t) => t.clone(),
                        None => {
                            let t = channel_targets(&pb.channel, &allowed_map, &channel_display_names, ids_by_key);
                            channel_cache.insert(pb.channel.clone(), t.clone());
                            t
                        }
                    };
                    let in_window = pb.stop_ms > window_start_ms && pb.start_ms < window_end_ms;
                    cur = match targets {
                        Some(t) if in_window && !pb.channel.is_empty() => {
                            pb.targets = t;
                            Some(pb)
                        }
                        _ => None,
                    };
                } else if name == "icon" {
                    if let Some(ref mut pb) = cur {
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"src" {
                                pb.poster_url = String::from_utf8_lossy(&attr.value).trim().to_string();
                            }
                        }
                    }
                } else if cur.is_some() || cur_channel_id.is_some() {
                    cur_tag = name;
                }
            }
            Ok(Event::Empty(e)) => {
                consecutive_errors = 0;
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
                consecutive_errors = 0;
                let txt = e
                    .unescape()
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).into_owned());
                if let Some(ref cid) = cur_channel_id {
                    if cur_tag == "display-name" {
                        let entry = channel_display_names.entry(cid.clone()).or_default();
                        push_display_name_variants(entry, &txt);
                        channel_cache.clear();
                        if collecting_channel {
                            push_listed_name(channels_out.as_deref_mut(), &txt);
                        }
                    }
                }
                if let Some(ref mut pb) = cur {
                    match cur_tag.as_str() {
                        "title" if pb.title.is_empty() => pb.title = txt,
                        "desc" if pb.desc.is_empty() => pb.desc = txt,
                        "category" if pb.category.is_empty() => pb.category = txt,
                        "episode-num" if pb.episode.is_empty() => pb.episode = normalize_episode(&txt),
                        _ => {}
                    }
                }
            }
            Ok(Event::CData(e)) => {
                consecutive_errors = 0;
                let txt = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                if let Some(ref cid) = cur_channel_id {
                    if cur_tag == "display-name" {
                        let entry = channel_display_names.entry(cid.clone()).or_default();
                        push_display_name_variants(entry, &txt);
                        channel_cache.clear();
                        if collecting_channel {
                            push_listed_name(channels_out.as_deref_mut(), &txt);
                        }
                    }
                }
                if let Some(ref mut pb) = cur {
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
                consecutive_errors = 0;
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "channel" {
                    cur_channel_id = None;
                    collecting_channel = false;
                } else if name == "programme" {
                    if let Some(pb) = cur.take() {
                        if !pb.title.is_empty() {
                            for target_id in pb.targets.iter() {
                                seq += 1;
                                batch.push(EpgProgram {
                                    id: format!("{source_id}:{target_id}:{}:{id_tag}{seq}", pb.start_ms),
                                    source_id: source_id.to_string(),
                                    channel_tvg_id: target_id.clone(),
                                    title: pb.title.clone(),
                                    description: pb.desc.clone(),
                                    start_utc_ms: pb.start_ms,
                                    stop_utc_ms: pb.stop_ms,
                                    category: pb.category.clone(),
                                    episode: pb.episode.clone(),
                                    poster_url: pb.poster_url.clone(),
                                });
                                if batch.len() >= effective_batch {
                                    on_batch(&batch)?;
                                    total += batch.len();
                                    batch.clear();
                                }
                            }
                        }
                    }
                }
                cur_tag.clear();
            }
            Ok(Event::Eof) => break,
            // A failed download must fail the import, not end it early with half a guide (P1-01).
            Err(quick_xml::Error::Io(e)) => {
                return Err(AppError::Invalid(format!("EPG download failed: {e}")));
            }
            Err(_) => {
                consecutive_errors += 1;
                if consecutive_errors > 64 {
                    break;
                }
            }
            _ => {}
        }
        buf.clear();
    }

    if !batch.is_empty() {
        on_batch(&batch)?;
        total += batch.len();
        batch.clear();
    }

    Ok(total)
}

/// Adds a display name to the channel `parse_xmltv_inner` is reading (the last one listed).
fn push_listed_name(out: Option<&mut Vec<XmltvChannel>>, raw: &str) {
    let name = raw.trim();
    if name.is_empty() {
        return;
    }
    if let Some(ch) = out.and_then(|o| o.last_mut()) {
        if ch.names.len() < MAX_CHANNEL_NAMES && !ch.names.iter().any(|n| n == name) {
            ch.names.push(name.to_string());
        }
    }
}

fn collapse_ws_lower(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn push_display_name_variants(out: &mut Vec<String>, raw: &str) {
    let dn_raw = raw.trim().to_lowercase();
    if !dn_raw.is_empty() && !out.contains(&dn_raw) {
        out.push(dn_raw);
    }
    let dn_collapsed = collapse_ws_lower(raw);
    if !dn_collapsed.is_empty() && !out.contains(&dn_collapsed) {
        out.push(dn_collapsed);
    }
    let dn_norm = crate::parsers::search::normalize(raw);
    if !dn_norm.is_empty() && !out.contains(&dn_norm) {
        out.push(dn_norm);
    }
    let dn_bare = crate::parsers::search::bare(raw);
    if !dn_bare.is_empty() && !out.contains(&dn_bare) {
        out.push(dn_bare);
    }
}

/// `None` if the source has no channel for a programme's `channel` attribute; otherwise the ids
/// its programmes are stored under.
fn channel_targets(
    channel: &str,
    allowed_map: &HashMap<String, String>,
    channel_display_names: &HashMap<String, Vec<String>>,
    ids_by_key: &HashMap<String, Vec<String>>,
) -> Option<std::rc::Rc<Vec<String>>> {
    let ch_lower = channel.to_lowercase();
    let ch_collapsed = collapse_ws_lower(channel);
    let ch_norm = crate::parsers::search::normalize(channel);
    let ch_bare = crate::parsers::search::bare(channel);
    let in_channels = allowed_map.is_empty()
        || allowed_map.contains_key(&ch_lower)
        || allowed_map.contains_key(&ch_collapsed)
        || (!ch_norm.is_empty() && allowed_map.contains_key(&ch_norm))
        || (!ch_bare.is_empty() && allowed_map.contains_key(&ch_bare))
        || channel_display_names
            .get(&ch_lower)
            .is_some_and(|dns| dns.iter().any(|dn| allowed_map.contains_key(dn)));
    in_channels.then(|| {
        std::rc::Rc::new(resolve_target_channel_ids(channel, allowed_map, channel_display_names, ids_by_key))
    })
}

fn resolve_target_channel_ids(
    channel_raw: &str,
    allowed_map: &HashMap<String, String>,
    channel_display_names: &HashMap<String, Vec<String>>,
    ids_by_key: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let trimmed = channel_raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if allowed_map.is_empty() {
        return vec![trimmed.to_string()];
    }

    let mut targets = Vec::new();
    let mut seen_lower = HashSet::new();
    let ch_lower = trimmed.to_lowercase();
    let ch_collapsed = collapse_ws_lower(trimmed);
    let ch_norm = crate::parsers::search::normalize(trimmed);
    let ch_bare = crate::parsers::search::bare(trimmed);

    if allowed_map.contains_key(&ch_lower) || allowed_map.contains_key(&ch_collapsed) {
        if seen_lower.insert(ch_lower.clone()) {
            targets.push(trimmed.to_string());
        }
    } else if let Some(canonical) = allowed_map
        .get(&ch_norm)
        .or_else(|| allowed_map.get(&ch_bare))
    {
        if seen_lower.insert(canonical.to_lowercase()) {
            targets.push(canonical.clone());
        }
    }

    // The ids matched so far: a channel whose own tvg-id is one of them finds the programme
    // there first (the guide views ask tvg-id, then tvg-name, provider name, display name).
    let by_id: HashSet<String> = targets.iter().map(|t| t.trim().to_lowercase()).collect();
    if let Some(dns) = channel_display_names.get(&ch_lower) {
        for dn in dns {
            if let Some(canonical) = allowed_map.get(dn) {
                let key = canonical.trim().to_lowercase();
                // A copy under this name is read only by a channel holding the name whose
                // tvg-id is not already a target (P2-23).
                let served = ids_by_key
                    .get(&key)
                    .is_some_and(|owners| !owners.is_empty() && owners.iter().all(|o| !o.is_empty() && by_id.contains(o)));
                if served {
                    continue;
                }
                if seen_lower.insert(canonical.to_lowercase()) {
                    targets.push(canonical.clone());
                }
            }
        }
    }

    targets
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

    #[test]
    fn parses_cdata_and_case_insensitive_display_name_matching() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <tv>
          <channel id="CNN.US">
            <display-name><![CDATA[CNN International]]></display-name>
          </channel>
          <channel id="BBC.UK">
            <display-name>BBC One</display-name>
          </channel>
          <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="cnn.us">
            <title><![CDATA[World Report]]></title>
            <desc><![CDATA[Top stories & headlines]]></desc>
            <category><![CDATA[News]]></category>
            <episode-num system="xmltv_ns"><![CDATA[1.2.]]></episode-num>
          </programme>
          <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="bbc.uk">
            <title><![CDATA[Evening News]]></title>
          </programme>
        </tv>"#;
        let mut allowed = HashSet::new();
        allowed.insert("  cnn international  ".to_string());
        allowed.insert("BBC.UK".to_string());
        let start = parse_xmltv_time("20261203110000 +0000").unwrap();
        let stop = parse_xmltv_time("20261203140000 +0000").unwrap();
        let progs = parse_xmltv_bytes("s1", xml.as_bytes(), &allowed, start, stop).unwrap();
        assert_eq!(progs.len(), 2);
        assert_eq!(progs[0].title, "World Report");
        assert_eq!(progs[0].description, "Top stories & headlines");
        assert_eq!(progs[0].category, "News");
        assert_eq!(progs[0].episode, "S2E3");
        assert_eq!(progs[1].title, "Evening News");
    }

    #[test]
    fn an_xz_or_bzip2_guide_imports_like_a_plain_one() {
        use std::io::Write;
        let xml = r#"<tv><channel id="ch1"><display-name>One</display-name></channel>
          <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="ch1"><title>Show A</title></programme>
          <programme start="20261203130000 +0000" stop="20261203140000 +0000" channel="ch1"><title>Show B</title></programme></tv>"#;
        let mut xz = xz2::write::XzEncoder::new(Vec::new(), 6);
        xz.write_all(xml.as_bytes()).unwrap();
        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        bz.write_all(xml.as_bytes()).unwrap();
        let start = parse_xmltv_time("20261203100000 +0000").unwrap();
        let stop = parse_xmltv_time("20261203160000 +0000").unwrap();
        for bytes in [xml.as_bytes().to_vec(), xz.finish().unwrap(), bz.finish().unwrap()] {
            let mut titles = Vec::new();
            parse_xmltv_stream("s1", std::io::Cursor::new(bytes), &HashSet::new(), start, stop, 10, |b| {
                titles.extend(b.iter().map(|p| p.title.clone()));
                Ok(())
            })
            .unwrap();
            assert_eq!(titles, ["Show A", "Show B"]);
        }
    }

    #[test]
    fn parses_colon_tz_and_gzip_streaming_batches() {
        assert_eq!(
            parse_xmltv_time("20261203120000 +01:00"),
            parse_xmltv_time("20261203120000 +0100")
        );
        assert_eq!(
            parse_xmltv_time("20261203120000 -05:00"),
            parse_xmltv_time("20261203120000 -0500")
        );

        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <tv>
          <programme start="20261203120000 +01:00" stop="20261203130000 +01:00" channel="ch1">
            <title>Show A</title>
          </programme>
          <programme start="20261203130000 +01:00" stop="20261203140000 +01:00" channel="ch1">
            <title>Show B</title>
          </programme>
          <programme start="20261203140000 +01:00" stop="20261203150000 +01:00" channel="ch1">
            <title>Show C</title>
          </programme>
        </tv>"#;

        use flate2::{write::GzEncoder, Compression};
        use std::io::Write;
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(xml.as_bytes()).unwrap();
        let gz_bytes = enc.finish().unwrap();

        let start = parse_xmltv_time("20261203100000 +0000").unwrap();
        let stop = parse_xmltv_time("20261203160000 +0000").unwrap();
        let allowed = HashSet::new();

        let mut batch_sizes = Vec::new();
        let total = parse_xmltv_stream(
            "s1",
            std::io::Cursor::new(gz_bytes),
            &allowed,
            start,
            stop,
            2,
            |batch| {
                batch_sizes.push(batch.len());
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(total, 3);
        assert_eq!(batch_sizes, vec![2, 1]);
    }

    #[test]
    fn canonicalizes_channel_id_from_display_name() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <tv>
          <channel id="CNN.US">
            <display-name>CNN International</display-name>
          </channel>
          <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="CNN.US">
            <title>Global Briefing</title>
          </programme>
        </tv>"#;
        let mut allowed = HashSet::new();
        allowed.insert("CNN International".to_string());
        let start = parse_xmltv_time("20261203110000 +0000").unwrap();
        let stop = parse_xmltv_time("20261203140000 +0000").unwrap();
        let progs = parse_xmltv_bytes("s1", xml.as_bytes(), &allowed, start, stop).unwrap();
        assert_eq!(progs.len(), 1);
        assert_eq!(progs[0].channel_tvg_id.to_lowercase(), "cnn international");
        assert_eq!(progs[0].channel_tvg_id, "CNN International");
    }

    #[test]
    fn parses_timezone_variants_and_rejects_invalid_offsets() {
        let t_plus1_colon = parse_xmltv_time("20261203120000 +01:00").unwrap();
        let t_plus1_nospace = parse_xmltv_time("20261203120000+01:00").unwrap();
        let t_plus1_compact = parse_xmltv_time("20261203120000 +0100").unwrap();
        assert_eq!(t_plus1_colon, t_plus1_nospace);
        assert_eq!(t_plus1_colon, t_plus1_compact);

        let t_minus5_colon = parse_xmltv_time("20261203120000 -05:00").unwrap();
        let t_minus5_compact = parse_xmltv_time("20261203120000 -0500").unwrap();
        assert_eq!(t_minus5_colon, t_minus5_compact);
        assert_eq!(t_minus5_colon - t_plus1_colon, 6 * 3600 * 1000);

        let t_z = parse_xmltv_time("20261203120000Z").unwrap();
        let t_utc = parse_xmltv_time("20261203120000 UTC").unwrap();
        let t_plus0 = parse_xmltv_time("20261203120000 +0000").unwrap();
        assert_eq!(t_z, t_plus0);
        assert_eq!(t_utc, t_plus0);

        assert_eq!(parse_xmltv_time("20261203120000 +25:00"), None);
        assert_eq!(parse_xmltv_time("20261203120000 +01:99"), None);
        assert_eq!(parse_xmltv_time("20261203120000 +01"), None);
    }

    #[test]
    fn matches_normalized_tvg_name_and_channel_name_fallback() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <tv>
          <channel id="cowboy.ch">
            <display-name>The Cowboy Channel</display-name>
          </channel>
          <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="cowboy.ch">
            <title>Rodeo Today</title>
          </programme>
        </tv>"#;
        let mut allowed = HashSet::new();
        allowed.insert("US | The Cowboy Channel".to_string());
        let start = parse_xmltv_time("20261203110000 +0000").unwrap();
        let stop = parse_xmltv_time("20261203140000 +0000").unwrap();
        let progs = parse_xmltv_bytes("s1", xml.as_bytes(), &allowed, start, stop).unwrap();
        assert_eq!(progs.len(), 1);
        assert_eq!(progs[0].channel_tvg_id, "US | The Cowboy Channel");
        assert_eq!(progs[0].title, "Rodeo Today");
    }

    #[test]
    fn handles_unescaped_ampersand_and_mismatched_end_tag() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <tv>
          <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="cnn.us">
            <title>News & Weather</title>
            <desc>Live coverage & updates</wrong_desc>
          </programme>
          <programme start="20261203130000 +0000" stop="20261203140000 +0000" channel="cnn.us">
            <title>Evening Show</title>
          </programme>
        </tv>"#;
        let mut allowed = HashSet::new();
        allowed.insert("cnn.us".to_string());
        let start = parse_xmltv_time("20261203110000 +0000").unwrap();
        let stop = parse_xmltv_time("20261203150000 +0000").unwrap();
        let progs = parse_xmltv_bytes("s1", xml.as_bytes(), &allowed, start, stop).unwrap();
        assert_eq!(progs.len(), 2);
        assert_eq!(progs[0].title, "News & Weather");
        assert_eq!(progs[0].description, "Live coverage & updates");
        assert_eq!(progs[1].title, "Evening Show");
    }

    fn keyed(xml: &str, keys: &ChannelKeys) -> Vec<(String, String)> {
        let mut out = Vec::new();
        parse_xmltv_stream_keyed("s1", xml.as_bytes(), keys, 0, i64::MAX, 100, |b| {
            out.extend(b.iter().map(|p| (p.channel_tvg_id.clone(), p.title.clone())));
            Ok(())
        })
        .unwrap();
        out.sort();
        out
    }

    const TWO_CHANNELS: &str = r#"<?xml version="1.0"?><tv>
      <channel id="n1.tv"><display-name>News One</display-name></channel>
      <channel id="f1.tv"><display-name>Film One</display-name></channel>
      <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="n1.tv"><title>Headlines</title></programme>
      <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="f1.tv"><title>Matinee</title></programme>
    </tv>"#;

    #[test]
    fn a_channel_described_after_its_first_programmes_matches_from_then_on() {
        // The per-channel cache must not keep "no such channel" once the display name arrives.
        let xml = r#"<?xml version="1.0"?><tv>
          <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="a.tv"><title>Early</title></programme>
          <programme start="20261203130000 +0000" stop="20261203140000 +0000" channel="a.tv"><title>Early 2</title></programme>
          <channel id="a.tv"><display-name><![CDATA[Alpha]]></display-name></channel>
          <programme start="20261203140000 +0000" stop="20261203150000 +0000" channel="a.tv"><title>Late</title></programme>
          <channel id="b.tv"><display-name>Bravo</display-name></channel>
          <programme start="20261203150000 +0000" stop="20261203160000 +0000" channel="a.tv"><title>Later</title></programme>
          <programme start="20261203150000 +0000" stop="20261203160000 +0000" channel="b.tv"><title>Bravo show</title></programme>
        </tv>"#;
        let mut keys = ChannelKeys::default();
        keys.add_channel("", "Alpha", "");
        keys.add_channel("", "Bravo", "");
        assert_eq!(
            keyed(xml, &keys),
            vec![
                ("Alpha".into(), "Late".into()),
                ("Alpha".into(), "Later".into()),
                ("Bravo".into(), "Bravo show".into()),
            ]
        );
    }

    #[test]
    fn a_programme_is_stored_once_when_its_channel_matches_by_id_and_name() {
        let mut keys = ChannelKeys::default();
        keys.add_channel("n1.tv", "News One", "");
        keys.add_channel("f1.tv", "Film One", "Film One");
        assert_eq!(
            keyed(TWO_CHANNELS, &keys),
            vec![("f1.tv".into(), "Matinee".into()), ("n1.tv".into(), "Headlines".into())]
        );
        // Before P2-23 (keys without their channels) each also got a copy under its name.
        let before = ChannelKeys::from_allowed(keys.allowed.clone());
        assert_eq!(keyed(TWO_CHANNELS, &before).len(), 4);
    }

    #[test]
    fn a_channel_matching_only_by_name_keeps_its_copy() {
        let mut keys = ChannelKeys::default();
        keys.add_channel("", "News One", "");
        keys.add_channel("f9.tv", "Film One", "");
        assert_eq!(
            keyed(TWO_CHANNELS, &keys),
            vec![("Film One".into(), "Matinee".into()), ("News One".into(), "Headlines".into())]
        );
    }

    #[test]
    fn a_name_shared_with_a_channel_whose_id_did_not_match_keeps_the_copy() {
        let mut keys = ChannelKeys::default();
        keys.add_channel("n1.tv", "News One", "");
        keys.add_channel("n9.tv", "News One", "");
        keys.add_channel("f1.tv", "Film One", "");
        keys.add_channel("", "Film One", "");
        assert_eq!(
            keyed(TWO_CHANNELS, &keys),
            vec![
                ("Film One".into(), "Matinee".into()),
                ("News One".into(), "Headlines".into()),
                ("f1.tv".into(), "Matinee".into()),
                ("n1.tv".into(), "Headlines".into()),
            ]
        );
    }

    #[test]
    fn a_feed_lists_the_guide_channels_and_tags_its_programme_ids() {
        // P4-12: the guide-channel search needs every channel the guide lists, matched or not,
        // with its names as written; a second guide URL tags its programme ids.
        let xml = r#"<tv>
          <channel id="Sky.Cinema.UK"><display-name>Sky Cinema Premiere</display-name>
            <display-name lang="de">Sky Cinema Premiere</display-name><display-name>SKY CIN 1</display-name></channel>
          <channel id="mapped.one"><display-name><![CDATA[Mapped One]]></display-name></channel>
          <channel id=""><display-name>No id</display-name></channel>
          <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="mapped.one"><title>Kept</title></programme>
          <programme start="20261203120000 +0000" stop="20261203130000 +0000" channel="Sky.Cinema.UK"><title>Not asked for</title></programme>
        </tv>"#;
        let mut keys = ChannelKeys::default();
        keys.add_channel("Mapped.One", "", "");
        let start = parse_xmltv_time("20261203110000 +0000").unwrap();
        let stop = parse_xmltv_time("20261203140000 +0000").unwrap();
        let mut channels = Vec::new();
        let mut progs = Vec::new();
        let n = parse_xmltv_feed("s1", "f1-", xml.as_bytes(), &keys, start, stop, 100, &mut channels, |b| {
            progs.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(progs[0].title, "Kept");
        // Stored under the guide's spelling of the id; lookups ignore case.
        assert_eq!(progs[0].channel_tvg_id, "mapped.one");
        assert!(progs[0].id.ends_with(":f1-1"), "{}", progs[0].id);
        assert_eq!(
            channels,
            vec![
                XmltvChannel {
                    id: "Sky.Cinema.UK".into(),
                    names: vec!["Sky Cinema Premiere".into(), "SKY CIN 1".into()],
                },
                XmltvChannel { id: "mapped.one".into(), names: vec!["Mapped One".into()] },
            ]
        );

        // The first guide URL keeps the ids an import has always written.
        let mut untagged = Vec::new();
        parse_xmltv_feed("s1", "", xml.as_bytes(), &keys, start, stop, 100, &mut Vec::new(), |b| {
            untagged.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        let mut plain = Vec::new();
        parse_xmltv_stream_keyed("s1", xml.as_bytes(), &keys, start, stop, 100, |b| {
            plain.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(untagged[0].id, plain[0].id);
    }
}
