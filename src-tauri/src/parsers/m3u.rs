use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::sync::OnceLock;

use regex::Regex;

use crate::error::AppResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum M3uMediaKind {
    Live,
    Movie,
    Series,
}

#[derive(Debug, Clone)]
pub struct ParsedM3uChannel {
    pub name: String,
    pub group: String,
    pub logo: String,
    pub tvg_id: String,
    pub tvg_name: String,
    pub channel_number: i32,
    pub url: String,
    pub stream_id: String,
    pub user_agent: String,
    pub referrer: String,
    pub catchup_type: String,
    pub catchup_days: i32,
    pub catchup_source: String,
    pub tvg_shift_minutes: i32,
}

#[derive(Debug, Clone)]
pub struct ParsedM3uVodItem {
    pub title: String,
    pub clean_title: String,
    pub group: String,
    pub logo: String,
    pub url: String,
    pub stream_id: String,
    pub kind: M3uMediaKind,
    pub series_name: String,
    pub season_num: i32,
    pub episode_num: i32,
    pub year: String,
    pub quality: String,
    pub codec: String,
    pub language: String,
    pub ext: String,
    pub user_agent: String,
    pub referrer: String,
}

#[derive(Debug, Clone)]
pub struct ParsedM3u {
    pub guide_url: String,
    pub header_tvg_shift_minutes: i32,
    pub channels: Vec<ParsedM3uChannel>,
    pub vod_items: Vec<ParsedM3uVodItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedStreamUrl {
    pub url: String,
    pub user_agent: String,
    pub referrer: String,
    pub extra_headers: Vec<(String, String)>,
}

fn decode_pipe_value(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    if !trimmed.contains('%') {
        return trimmed.to_string();
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| trimmed.to_string())
}

fn canonical_header_name(key: &str) -> String {
    match key.to_ascii_lowercase().as_str() {
        "origin" | "http-origin" => "Origin".to_string(),
        "cookie" | "http-cookie" => "Cookie".to_string(),
        "authorization" => "Authorization".to_string(),
        _ => key.trim().to_string(),
    }
}

/// Strips Kodi/IPTV `|Key=Value&Key2=Value2` header suffix from a stream URL.
pub fn parse_pipe_headers(raw_url: &str) -> ParsedStreamUrl {
    let trimmed = raw_url.trim();
    let Some((base, suffix)) = trimmed.split_once('|') else {
        return ParsedStreamUrl {
            url: trimmed.to_string(),
            ..Default::default()
        };
    };

    let mut out = ParsedStreamUrl {
        url: base.trim().to_string(),
        ..Default::default()
    };

    for pair in suffix.split('&') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let Some((k_raw, v_raw)) = pair.split_once('=') else {
            continue;
        };
        let key = k_raw.trim();
        let val = decode_pipe_value(v_raw);
        if key.is_empty() || val.is_empty() {
            continue;
        }
        match key.to_ascii_lowercase().as_str() {
            "user-agent" | "http-user-agent" => out.user_agent = val,
            "referer" | "referrer" | "http-referrer" | "http-referer" => out.referrer = val,
            _ => out.extra_headers.push((canonical_header_name(key), val)),
        }
    }

    out
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .map(|s| s.eq_ignore_ascii_case(prefix))
        .unwrap_or(false)
}

fn strip_prefix_ignore_ascii_case<'a>(haystack: &'a str, prefix: &str) -> Option<&'a str> {
    if starts_with_ignore_ascii_case(haystack, prefix) {
        Some(&haystack[prefix.len()..])
    } else {
        None
    }
}

fn has_attr_boundary(line: &str, pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    let prev = line.as_bytes()[pos - 1];
    prev.is_ascii_whitespace() || prev == b',' || prev == b';'
}

fn find_attr_quoted(line: &str, lower_line: &str, lower_attr: &str, quote: char) -> Option<String> {
    let needle = format!("{lower_attr}={quote}");
    let mut start = 0;
    while let Some(rel) = lower_line[start..].find(&needle) {
        let pos = start + rel;
        if has_attr_boundary(line, pos) {
            let val_start = pos + needle.len();
            if let Some(end) = line[val_start..].find(quote) {
                return Some(line[val_start..val_start + end].trim().to_string());
            }
        }
        start = pos + needle.len();
    }
    None
}

fn extract_attr(line: &str, attr: &str) -> String {
    let lower_line = line.to_ascii_lowercase();
    let lower_attr = attr.to_ascii_lowercase();
    find_attr_quoted(line, &lower_line, &lower_attr, '"')
        .or_else(|| find_attr_quoted(line, &lower_line, &lower_attr, '\''))
        .unwrap_or_default()
}

fn parse_shift_minutes(s: &str) -> i32 {
    let trimmed = s.trim().replace(',', ".");
    if trimmed.is_empty() {
        return 0;
    }
    // tvg-shift in M3U is typically hours (e.g. "+1", "-2", "1.5")
    if let Ok(hours) = trimmed.parse::<f64>() {
        if hours.is_nan() || !(-24.0..=24.0).contains(&hours) {
            return 0;
        }
        return (hours * 60.0).round() as i32;
    }
    0
}

pub fn extract_stream_id(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let last_seg = no_query.rsplit('/').next().unwrap_or("");
    let stem = last_seg
        .split('.')
        .next()
        .unwrap_or(last_seg)
        .trim();
    if !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()) {
        return stem.to_string();
    }
    // Deterministic FNV-1a hash prefixed with "h"
    let mut hash: u32 = 0x811c9dc5;
    for b in url.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(0x01000193);
    }
    format!("h{hash:08x}")
}

const VOD_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "m4v", "wmv", "flv", "webm", "divx", "mpg", "mpeg",
];

fn extract_url_ext(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let last_seg = no_query.rsplit('/').next().unwrap_or("");
    if let Some((_, ext)) = last_seg.rsplit_once('.') {
        let lower = ext.trim().to_ascii_lowercase();
        if !lower.is_empty() && lower.len() <= 5 && lower.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return lower;
        }
    }
    String::new()
}

fn re_s_e() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bS(\d{1,2})\s*E(\d{1,3})\b").unwrap())
}

fn re_season_ep() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bSeason\s*(\d{1,2})\b.*?\bEpisode\s*(\d{1,3})\b").unwrap())
}

fn re_x_ep() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(\d{1,2})x(\d{2})\b").unwrap())
}

fn re_year() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\(((?:19|20)\d{2})\)").unwrap())
}

fn extract_episode_info(title: &str) -> Option<(String, i32, i32)> {
    let matched = re_s_e()
        .captures(title)
        .or_else(|| re_season_ep().captures(title))
        .or_else(|| re_x_ep().captures(title))?;

    let full = matched.get(0)?;
    let season = matched.get(1)?.as_str().parse::<i32>().unwrap_or(1);
    let episode = matched.get(2)?.as_str().parse::<i32>().unwrap_or(1);

    let before = title[..full.start()].trim();
    let cleaned = before
        .trim_end_matches(|c: char| c == '-' || c == ':' || c == '|' || c == '/' || c.is_whitespace())
        .trim();
    let series_name = if cleaned.is_empty() {
        title.trim().to_string()
    } else {
        cleaned.to_string()
    };

    Some((series_name, season, episode))
}

fn extract_year(title: &str) -> String {
    static RE_ANY_YEAR: OnceLock<Regex> = OnceLock::new();
    let re_any = RE_ANY_YEAR.get_or_init(|| Regex::new(r"[\[(]((?:19|20)\d{2})[\])]").unwrap());
    re_year()
        .captures(title)
        .or_else(|| re_any.captures(title))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

fn extract_vod_metadata(raw_title: &str, group: &str) -> (String, String, String, String, String) {
    static QUALITY_RE: OnceLock<Regex> = OnceLock::new();
    static CODEC_RE: OnceLock<Regex> = OnceLock::new();
    static PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    static BRACKET_TAG_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_TAG_RE: OnceLock<Regex> = OnceLock::new();

    let quality_re = QUALITY_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(4K|UHD|2160p|1080p|FHD|720p|HD|HDR10\+|HDR|DV)\b").unwrap()
    });
    let codec_re = CODEC_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(HEVC|H\.?265|x265|H\.?264|x264|AV1|Atmos|DTS|EAC3|AC3|5\.1)\b").unwrap()
    });
    let prefix_re = PREFIX_RE.get_or_init(|| {
        Regex::new(r"^(?:\[[A-Za-z0-9\s\-]{1,12}\]|\([A-Za-z]{2,4}\)|[A-Za-z]{2,4}\s*[|:\-])\s*").unwrap()
    });
    let bracket_tag_re = BRACKET_TAG_RE.get_or_init(|| {
        Regex::new(r"[\[(]\s*(?:4K|UHD|2160p|1080p|FHD|720p|HD|HDR10\+|HDR|DV|HEVC|H\.?265|x265|H\.?264|x264|AV1|Atmos|DTS|EAC3|AC3|5\.1|MULTI(?:[\s\-]?(?:SUB|SUBS|LANG|AUDIO))?|(?:19|20)\d{2})\s*[\])]").unwrap()
    });
    let year_tag_re = YEAR_TAG_RE.get_or_init(|| {
        Regex::new(r"[\[(](?:19|20)\d{2}[\])]").unwrap()
    });

    let year = extract_year(raw_title);
    let quality = quality_re
        .find(raw_title)
        .or_else(|| quality_re.find(group))
        .map(|m| m.as_str().to_ascii_uppercase())
        .unwrap_or_default();
    let codec = codec_re
        .find(raw_title)
        .map(|m| m.as_str().to_ascii_uppercase())
        .unwrap_or_default();

    let lang_code = {
        let c1 = crate::parsers::vod_languages::language_of(raw_title);
        if c1 != crate::parsers::vod_languages::NONE {
            c1
        } else {
            crate::parsers::vod_languages::language_of(group)
        }
    };
    let language = if lang_code != crate::parsers::vod_languages::NONE {
        crate::parsers::vod_languages::label(lang_code)
    } else {
        String::new()
    };

    let mut clean = raw_title.trim().to_string();
    for _ in 0..3 {
        let stripped = prefix_re.replace(&clean, "").trim().to_string();
        if stripped.is_empty() || stripped == clean {
            break;
        }
        clean = stripped;
    }
    clean = bracket_tag_re.replace_all(&clean, " ").into_owned();
    clean = year_tag_re.replace_all(&clean, " ").into_owned();
    clean = quality_re.replace_all(&clean, " ").into_owned();
    clean = codec_re.replace_all(&clean, " ").into_owned();
    let collapsed = clean
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| c == '-' || c == '|' || c == ':' || c == '/' || c.is_whitespace())
        .trim()
        .to_string();
    let clean_title = if collapsed.is_empty() {
        raw_title.trim().to_string()
    } else {
        collapsed
    };

    (clean_title, year, quality, codec, language)
}

pub fn classify_m3u_entry(url: &str, group: &str, title: &str) -> M3uMediaKind {
    let no_query = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    let ext = extract_url_ext(url);
    let is_vod_ext = VOD_EXTENSIONS.contains(&ext.as_str());

    // 1. Explicit path checks
    if no_query.contains("/series/") {
        return M3uMediaKind::Series;
    }
    if no_query.contains("/movie/") || no_query.contains("/movies/") || no_query.contains("/vod/") {
        return M3uMediaKind::Movie;
    }
    if no_query.contains("/live/") && !is_vod_ext {
        return M3uMediaKind::Live;
    }

    // 2. VOD extensions
    if is_vod_ext {
        if extract_episode_info(title).is_some() {
            return M3uMediaKind::Series;
        }
        return M3uMediaKind::Movie;
    }

    // 3. Group checks BEFORE .m3u8/.ts live extension heuristics
    let g_upper = group.trim().to_ascii_uppercase();
    let has_live_hint = g_upper.contains("LIVE")
        || g_upper.contains("24/7")
        || g_upper.contains("NEWS")
        || g_upper.contains("SPORTS")
        || (g_upper.contains("TV")
            && !g_upper.contains("SERIES")
            && !g_upper.contains("MOVIES")
            && !g_upper.contains("MOVIE")
            && !g_upper.contains("VOD"));

    if !has_live_hint {
        let mut is_series_group = false;
        let mut is_vod_group = false;
        for word in g_upper
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
        {
            match word {
                "SERIES" | "SHOWS" | "EPISODES" => is_series_group = true,
                "VOD" | "MOVIES" | "MOVIE" | "FILMS" | "CINEMA" => is_vod_group = true,
                _ => {}
            }
        }
        if is_series_group {
            return M3uMediaKind::Series;
        }
        if is_vod_group {
            return if extract_episode_info(title).is_some() {
                M3uMediaKind::Series
            } else {
                M3uMediaKind::Movie
            };
        }
    }

    // 4. Episode pattern fallback for non-.ts, non-/live/ streams
    if ext != "ts" && !no_query.contains("/live/") && extract_episode_info(title).is_some() {
        return M3uMediaKind::Series;
    }

    // 5. Default
    M3uMediaKind::Live
}

pub fn parse_m3u(input: &str) -> ParsedM3u {
    parse_m3u_reader(input.as_bytes()).unwrap()
}

#[derive(Debug, Clone, Default)]
struct HeaderCatchup {
    catchup: String,
    catchup_source: String,
    catchup_days: i32,
}

fn resolve_catchup(
    own_type: &str,
    own_source: &str,
    own_days: &str,
    own_timeshift: &str,
    own_tvg_rec: &str,
    header: &HeaderCatchup,
    stream_url: &str,
) -> (String, String, i32) {
    let raw = {
        let t = own_type.trim().to_ascii_lowercase();
        if t.is_empty() {
            header.catchup.trim().to_ascii_lowercase()
        } else {
            t
        }
    };
    let source = if own_source.is_empty() {
        header.catchup_source.clone()
    } else {
        own_source.to_string()
    };
    let days = own_days
        .trim()
        .parse::<i32>()
        .ok()
        .or_else(|| own_timeshift.trim().parse::<i32>().ok().filter(|&d| d > 0))
        .or_else(|| own_tvg_rec.trim().parse::<i32>().ok().filter(|&d| d > 0))
        .unwrap_or(header.catchup_days);

    let is_xtream = crate::parsers::catchup::parse_xtream_live_url(stream_url).is_some();
    let resolved_type = if raw.is_empty() {
        if days > 0 {
            if is_xtream { "xc" } else { "shift" }
        } else {
            ""
        }
    } else if raw == "default" && source.trim().is_empty() {
        if is_xtream { "xc" } else { "shift" }
    } else {
        crate::parsers::catchup::normalize_catchup_type(&raw)
    };

    let final_source = if resolved_type == "default" || resolved_type == "append" {
        source
    } else {
        String::new()
    };
    let final_days = if resolved_type.is_empty() { 0 } else { days };
    (resolved_type.to_string(), final_source, final_days)
}

pub fn parse_m3u_reader<R: Read>(reader: R) -> AppResult<ParsedM3u> {
    let mut guide_url = String::new();
    let mut header_shift = 0i32;
    let mut header_catchup = HeaderCatchup::default();
    let mut channels = Vec::new();
    let mut vod_items = Vec::new();
    let mut entry_count = 0usize;

    struct Pending {
        name: String,
        group: String,
        logo: String,
        tvg_id: String,
        tvg_name: String,
        channel_number: i32,
        user_agent: String,
        referrer: String,
        raw_catchup_type: String,
        raw_catchup_days: String,
        raw_catchup_source: String,
        raw_timeshift: String,
        raw_tvg_rec: String,
        tvg_shift_minutes: i32,
    }

    let mut pending: Option<Pending> = None;
    let mut buf_reader = BufReader::with_capacity(64 * 1024, reader);
    let mut raw_line = String::new();

    loop {
        raw_line.clear();
        let bytes_read = buf_reader.read_line(&mut raw_line)?;
        if bytes_read == 0 {
            break;
        }
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }

        if starts_with_ignore_ascii_case(line, "#EXTM3U") {
            let mut raw_tvg = extract_attr(line, "url-tvg");
            if raw_tvg.is_empty() {
                raw_tvg = extract_attr(line, "x-tvg-url");
            }
            if !raw_tvg.is_empty() && guide_url.is_empty() {
                guide_url = raw_tvg
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
            }
            let shift = extract_attr(line, "tvg-shift");
            if !shift.is_empty() {
                header_shift = parse_shift_minutes(&shift);
            }
            let h_cu = {
                let c = extract_attr(line, "catchup");
                if c.is_empty() {
                    extract_attr(line, "catchup-type")
                } else {
                    c
                }
            };
            let h_src = extract_attr(line, "catchup-source");
            let h_days = extract_attr(line, "catchup-days")
                .trim()
                .parse::<i32>()
                .ok()
                .or_else(|| {
                    extract_attr(line, "timeshift")
                        .trim()
                        .parse::<i32>()
                        .ok()
                        .filter(|&d| d > 0)
                })
                .or_else(|| {
                    extract_attr(line, "tvg-rec")
                        .trim()
                        .parse::<i32>()
                        .ok()
                        .filter(|&d| d > 0)
                })
                .unwrap_or(0);
            header_catchup = HeaderCatchup {
                catchup: h_cu,
                catchup_source: h_src,
                catchup_days: h_days,
            };
            continue;
        }

        if starts_with_ignore_ascii_case(line, "#EXTINF:") {
            let tvg_id = extract_attr(line, "tvg-id");
            let tvg_name = extract_attr(line, "tvg-name");
            let logo = extract_attr(line, "tvg-logo");
            let group = extract_attr(line, "group-title");
            let chno = extract_attr(line, "tvg-chno").parse::<i32>().unwrap_or(0);
            let raw_catchup_type = {
                let c = extract_attr(line, "catchup");
                if c.is_empty() {
                    extract_attr(line, "catchup-type")
                } else {
                    c
                }
            };
            let raw_catchup_days = extract_attr(line, "catchup-days");
            let raw_catchup_source = extract_attr(line, "catchup-source");
            let raw_timeshift = extract_attr(line, "timeshift");
            let raw_tvg_rec = extract_attr(line, "tvg-rec");
            let shift_str = extract_attr(line, "tvg-shift");
            let tvg_shift_minutes = if shift_str.is_empty() {
                header_shift
            } else {
                parse_shift_minutes(&shift_str)
            };

            let after_comma = line.rsplit_once(',').map(|(_, n)| n.trim()).unwrap_or("");
            entry_count += 1;
            let name = if !after_comma.is_empty() {
                after_comma.to_string()
            } else if !tvg_name.is_empty() {
                tvg_name.clone()
            } else {
                format!("Channel {entry_count}")
            };

            pending = Some(Pending {
                name,
                group,
                logo,
                tvg_id,
                tvg_name,
                channel_number: chno,
                user_agent: String::new(),
                referrer: String::new(),
                raw_catchup_type,
                raw_catchup_days,
                raw_catchup_source,
                raw_timeshift,
                raw_tvg_rec,
                tvg_shift_minutes,
            });
            continue;
        }

        if let Some(grp) = strip_prefix_ignore_ascii_case(line, "#EXTGRP:") {
            if let Some(ref mut p) = pending {
                let g = grp.trim();
                if !g.is_empty() {
                    p.group = g.to_string();
                }
            }
            continue;
        }

        if let Some(opt) = strip_prefix_ignore_ascii_case(line, "#EXTVLCOPT:") {
            if let Some(ref mut p) = pending {
                let opt_trimmed = opt.trim();
                if let Some(ua) = strip_prefix_ignore_ascii_case(opt_trimmed, "http-user-agent=") {
                    p.user_agent = ua.trim().to_string();
                } else if let Some(rf) =
                    strip_prefix_ignore_ascii_case(opt_trimmed, "http-referrer=")
                        .or_else(|| strip_prefix_ignore_ascii_case(opt_trimmed, "http-referer="))
                {
                    p.referrer = rf.trim().to_string();
                } else if let Some(_orig) =
                    strip_prefix_ignore_ascii_case(opt_trimmed, "http-origin=")
                {
                    // Recognized #EXTVLCOPT:http-origin= directive (kept for parser parity)
                }
            }
            continue;
        }

        if line.starts_with('#') {
            continue;
        }

        // Stream URL line
        if let Some(p) = pending.take() {
            let parsed_url = parse_pipe_headers(line);
            let clean_url = parsed_url.url;
            let final_ua = if !parsed_url.user_agent.is_empty() {
                parsed_url.user_agent
            } else {
                p.user_agent
            };
            let final_ref = if !parsed_url.referrer.is_empty() {
                parsed_url.referrer
            } else {
                p.referrer
            };

            let group = if p.group.is_empty() {
                "General".to_string()
            } else {
                p.group
            };
            let tvg_id = if !p.tvg_id.is_empty() {
                p.tvg_id
            } else if !p.tvg_name.is_empty() {
                p.tvg_name.clone()
            } else {
                p.name.clone()
            };
            let stream_id = extract_stream_id(&clean_url);
            let kind = classify_m3u_entry(&clean_url, &group, &p.name);
            match kind {
                M3uMediaKind::Live => {
                    let (catchup_type, catchup_source, catchup_days) = resolve_catchup(
                        &p.raw_catchup_type,
                        &p.raw_catchup_source,
                        &p.raw_catchup_days,
                        &p.raw_timeshift,
                        &p.raw_tvg_rec,
                        &header_catchup,
                        &clean_url,
                    );
                    channels.push(ParsedM3uChannel {
                        name: p.name,
                        group,
                        logo: p.logo,
                        tvg_id,
                        tvg_name: p.tvg_name,
                        channel_number: p.channel_number,
                        url: clean_url,
                        stream_id,
                        user_agent: final_ua,
                        referrer: final_ref,
                        catchup_type,
                        catchup_days,
                        catchup_source,
                        tvg_shift_minutes: p.tvg_shift_minutes,
                    });
                }
                M3uMediaKind::Movie | M3uMediaKind::Series => {
                    let ext = {
                        let e = extract_url_ext(&clean_url);
                        if e.is_empty() { "mp4".to_string() } else { e }
                    };
                    let (clean_title, year, quality, codec, language) =
                        extract_vod_metadata(&p.name, &group);
                    let (series_name, season_num, episode_num) = if kind == M3uMediaKind::Series {
                        extract_episode_info(&p.name).unwrap_or_else(|| (clean_title.clone(), 1, 1))
                    } else {
                        (String::new(), 0, 0)
                    };
                    vod_items.push(ParsedM3uVodItem {
                        title: p.name,
                        clean_title,
                        group,
                        logo: p.logo,
                        url: clean_url,
                        stream_id,
                        kind,
                        series_name,
                        season_num,
                        episode_num,
                        year,
                        quality,
                        codec,
                        language,
                        ext,
                        user_agent: final_ua,
                        referrer: final_ref,
                    });
                }
            }
        }
    }

    Ok(ParsedM3u {
        guide_url,
        header_tvg_shift_minutes: header_shift,
        channels,
        vod_items,
    })
}

pub fn m3u_group_id(source_id: &str, group_name: &str) -> String {
    // Java-compatible hashCode so IDs stay consistent across platforms
    let mut h: i32 = 0;
    for unit in group_name.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(unit as i32);
    }
    format!("{source_id}|grp_{:x}", h as u32)
}

pub fn build_group_order(channels: &[ParsedM3uChannel]) -> Vec<String> {
    let mut order = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    for ch in channels {
        if !seen.contains_key(&ch.group) {
            seen.insert(ch.group.clone(), ());
            order.push(ch.group.clone());
        }
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m3u_parse_spec_cases() {
        let playlist = concat!(
            "#EXTM3U url-tvg=\"http://epg.example/guide.xml,http://epg.example/other.xml\"\n",
            "#EXTINF:-1 tvg-id=\"cnn.us\" tvg-name=\"CNN HD\" tvg-logo=\"http://logo.example/cnn.png\" group-title=\"US| NEWS\",CNN\n",
            "http://tv.example/live/u/p/1234.ts\n",
            "#EXTINF:-1 tvg-name=\"Only Tvg Name\" group-title=\"Sports\",\n",
            "http://tv.example/live/u/p/77\n",
            "#EXTINF:-1,No Group, With Comma\n",
            "#EXTGRP:Movies\n",
            "http://cdn.example/movies/stream.m3u8?token=abc\n\n",
            "#EXTINF:-1 group-title=\"Kids\"\n",
            "http://cdn.example/kids/live.m3u8\n",
            "#EXTINF:-1,Orphan without URL\n"
        );
        let parsed = parse_m3u(playlist);
        assert_eq!(parsed.guide_url, "http://epg.example/guide.xml");
        assert_eq!(parsed.channels.len(), 3);
        assert_eq!(parsed.vod_items.len(), 1);

        assert_eq!(parsed.channels[0].name, "CNN");
        assert_eq!(parsed.channels[0].group, "US| NEWS");
        assert_eq!(parsed.channels[0].logo, "http://logo.example/cnn.png");
        assert_eq!(parsed.channels[0].tvg_id, "cnn.us");
        assert_eq!(parsed.channels[0].stream_id, "1234");

        assert_eq!(parsed.channels[1].name, "Only Tvg Name");
        assert_eq!(parsed.channels[1].group, "Sports");
        assert_eq!(parsed.channels[1].tvg_id, "Only Tvg Name");
        assert_eq!(parsed.channels[1].stream_id, "77");

        assert_eq!(parsed.vod_items[0].title, "With Comma");
        assert_eq!(parsed.vod_items[0].group, "Movies");
        assert_eq!(parsed.vod_items[0].kind, M3uMediaKind::Movie);
        assert!(parsed.vod_items[0].stream_id.starts_with('h'));

        assert_eq!(parsed.channels[2].name, "Channel 4");
        assert_eq!(parsed.channels[2].group, "Kids");
        assert!(parsed.channels[2].stream_id.starts_with('h'));

        assert_eq!(extract_stream_id("http://h/live/u/p/1234.ts"), "1234");
        assert_eq!(extract_stream_id("http://h/live/u/p/1234"), "1234");
        assert_eq!(extract_stream_id("http://h/live/u/p/1234.m3u8?x=1"), "1234");
        assert!(extract_stream_id("http://h/hls/live.m3u8").starts_with('h'));
    }

    #[test]
    fn m3u_vod_classification_and_metadata() {
        let playlist = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 group-title=\"4K Movies\",Inception (2010)\n",
            "http://cdn.example/files/inception.mkv\n",
            "#EXTINF:-1 group-title=\"Drama\",Breaking Bad - S02E05\n",
            "http://cdn.example/files/bb_s02e05.mp4\n",
            "#EXTINF:-1 group-title=\"Sci-Fi\",The Expanse Season 3 Episode 11\n",
            "http://cdn.example/series/u/p/9001.mp4\n",
            "#EXTINF:-1 group-title=\"VOD Classics\",Casablanca (1942)\n",
            "http://cdn.example/stream/casablanca\n",
            "#EXTINF:-1 group-title=\"VOD Sports\",Live Match\n",
            "http://cdn.example/live/match.ts\n"
        );
        let parsed = parse_m3u(playlist);
        assert_eq!(parsed.channels.len(), 1);
        assert_eq!(parsed.channels[0].name, "Live Match");

        assert_eq!(parsed.vod_items.len(), 4);

        assert_eq!(parsed.vod_items[0].kind, M3uMediaKind::Movie);
        assert_eq!(parsed.vod_items[0].year, "2010");
        assert_eq!(parsed.vod_items[0].ext, "mkv");

        assert_eq!(parsed.vod_items[1].kind, M3uMediaKind::Series);
        assert_eq!(parsed.vod_items[1].series_name, "Breaking Bad");
        assert_eq!(parsed.vod_items[1].season_num, 2);
        assert_eq!(parsed.vod_items[1].episode_num, 5);
        assert_eq!(parsed.vod_items[1].ext, "mp4");

        assert_eq!(parsed.vod_items[2].kind, M3uMediaKind::Series);
        assert_eq!(parsed.vod_items[2].series_name, "The Expanse");
        assert_eq!(parsed.vod_items[2].season_num, 3);
        assert_eq!(parsed.vod_items[2].episode_num, 11);

        assert_eq!(parsed.vod_items[3].kind, M3uMediaKind::Movie);
        assert_eq!(parsed.vod_items[3].year, "1942");
    }

    #[test]
    fn case_insensitive_extvlcopt_and_pipe_headers() {
        let playlist = concat!(
            "#extm3u URL-TVG=\"http://epg.example/g.xml\"\n",
            "#extinf:-1 TVG-ID=\"ch1\" GROUP-TITLE=\"News\",News One\n",
            "#extvlcopt:HTTP-USER-AGENT=VLC/3.0\n",
            "#extvlcopt:HTTP-REFERER=https://ref.example/\n",
            "#extvlcopt:HTTP-ORIGIN=https://origin.example\n",
            "http://cdn.example/live/101.ts\n",
            "#EXTINF:-1 group-title=\"Sports\",Sports Pipe\n",
            "#EXTVLCOPT:http-user-agent=FallbackUA\n",
            "http://cdn.example/live/202.m3u8|User-Agent=PipeUA%2F1.0&Referer=https%3A%2F%2Fpipe.ref%2F&Origin=https://pipe.orig&Cookie=sid%3Dabc\n"
        );
        let parsed = parse_m3u(playlist);
        assert_eq!(parsed.guide_url, "http://epg.example/g.xml");
        assert_eq!(parsed.channels.len(), 2);

        assert_eq!(parsed.channels[0].tvg_id, "ch1");
        assert_eq!(parsed.channels[0].group, "News");
        assert_eq!(parsed.channels[0].user_agent, "VLC/3.0");
        assert_eq!(parsed.channels[0].referrer, "https://ref.example/");

        assert_eq!(parsed.channels[1].url, "http://cdn.example/live/202.m3u8");
        assert_eq!(parsed.channels[1].stream_id, "202");
        assert_eq!(parsed.channels[1].user_agent, "PipeUA/1.0");
        assert_eq!(parsed.channels[1].referrer, "https://pipe.ref/");

        let pipe = parse_pipe_headers(
            "http://cdn.example/live/202.m3u8|User-Agent=PipeUA%2F1.0&Referer=https%3A%2F%2Fpipe.ref%2F&Origin=https://pipe.orig&Cookie=sid%3Dabc",
        );
        assert_eq!(pipe.url, "http://cdn.example/live/202.m3u8");
        assert_eq!(pipe.user_agent, "PipeUA/1.0");
        assert_eq!(pipe.referrer, "https://pipe.ref/");
        assert_eq!(
            pipe.extra_headers,
            vec![
                ("Origin".to_string(), "https://pipe.orig".to_string()),
                ("Cookie".to_string(), "sid=abc".to_string()),
            ]
        );
    }

    #[test]
    fn region_prefixed_m3u_vod_groups_with_hls_and_reader() {
        let playlist = concat!(
            "\u{feff}#extm3u X-TVG-URL=\"http://epg.example/x.xml\" TVG-SHIFT=\"+1.5\"\n",
            "#EXTINF:-1 group-title=\"US | MOVIES\",The Matrix (1999)\n",
            "http://cdn.example/hls/matrix/index.m3u8\n",
            "#EXTINF:-1 group-title=\"TV SERIES\",Show One - S01E02\n",
            "http://cdn.example/hls/show1/ep2.m3u8\n",
            "#EXTINF:-1 group-title=\"US | TV SERIES\",Show Two\n",
            "http://cdn.example/hls/show2/ep1.m3u8\n",
            "#EXTINF:-1 group-title=\"US | LIVE TV\",CNN Live\n",
            "http://cdn.example/hls/cnn/live.m3u8\n",
            "#EXTINF:-1 group-title=\"VOD Sports\",Live Match\n",
            "http://cdn.example/live/match.ts\n",
            "#EXTINF:-1,Fallback Group\n",
            "#extgrp:US | CINEMA\n",
            "http://cdn.example/hls/indie/play.m3u8\n"
        );

        let parsed_str = parse_m3u(playlist);
        let parsed_reader = parse_m3u_reader(std::io::Cursor::new(playlist.as_bytes())).unwrap();

        assert_eq!(parsed_reader.guide_url, "http://epg.example/x.xml");
        assert_eq!(parsed_reader.header_tvg_shift_minutes, 90);
        assert_eq!(parsed_reader.channels.len(), parsed_str.channels.len());
        assert_eq!(parsed_reader.vod_items.len(), parsed_str.vod_items.len());

        assert_eq!(parsed_reader.channels.len(), 2);
        assert_eq!(parsed_reader.channels[0].name, "CNN Live");
        assert_eq!(parsed_reader.channels[1].name, "Live Match");

        assert_eq!(parsed_reader.vod_items.len(), 4);
        assert_eq!(parsed_reader.vod_items[0].title, "The Matrix (1999)");
        assert_eq!(parsed_reader.vod_items[0].kind, M3uMediaKind::Movie);
        assert_eq!(parsed_reader.vod_items[1].title, "Show One - S01E02");
        assert_eq!(parsed_reader.vod_items[1].kind, M3uMediaKind::Series);
        assert_eq!(parsed_reader.vod_items[1].season_num, 1);
        assert_eq!(parsed_reader.vod_items[1].episode_num, 2);
        assert_eq!(parsed_reader.vod_items[2].title, "Show Two");
        assert_eq!(parsed_reader.vod_items[2].kind, M3uMediaKind::Series);
        assert_eq!(parsed_reader.vod_items[3].title, "Fallback Group");
        assert_eq!(parsed_reader.vod_items[3].group, "US | CINEMA");
        assert_eq!(parsed_reader.vod_items[3].kind, M3uMediaKind::Movie);
    }

    #[test]
    fn catchup_inheritance_override_and_boundaries() {
        let playlist = concat!(
            "#EXTM3U catchup=\"append\" catchup-source=\"?utc={utc}\" catchup-days=\"5\" tvg-shift=\"1,5\"\n",
            "#EXTINF:-1 x-catchup=\"bogus\" x-timeshift=\"99\" group-title=\"News\",Inherited\n",
            "http://cdn.example/live/ch1.ts\n",
            "#EXTINF:-1 catchup-type=\"flussonic-hls\" catchup-days=\"7\",Flussonic Override\n",
            "http://f.example/ch2/index.m3u8\n",
            "#EXTINF:-1 catchup=\"fs\",Flussonic Short\n",
            "http://f.example/ch3/mpegts\n",
            "#EXTINF:-1 timeshift=\"3\",Xtream Inferred\n",
            "http://srv:8080/live/user/pass/100.ts\n",
            "#EXTINF:-1 tvg-rec=\"4\",Shift Inferred\n",
            "http://cdn.example/stream/ch5.m3u8\n",
            "#EXTINF:-1 catchup=\"default\" catchup-source=\"\",Empty Default Xtream\n",
            "http://srv:8080/live/user/pass/200.ts\n",
            "#EXTINF:-1 x-catchup=\"shift\" catchup=\"flussonic-ts\",Boundary Check\n",
            "http://f.example/ch7/stream.ts\n"
        );
        let parsed = parse_m3u(playlist);
        assert_eq!(parsed.header_tvg_shift_minutes, 90);
        assert_eq!(parsed.channels.len(), 7);

        // Inherited from header; x-catchup/x-timeshift ignored
        assert_eq!(parsed.channels[0].catchup_type, "append");
        assert_eq!(parsed.channels[0].catchup_source, "?utc={utc}");
        assert_eq!(parsed.channels[0].catchup_days, 5);

        // Per-channel override with flussonic-hls
        assert_eq!(parsed.channels[1].catchup_type, "flussonic");
        assert_eq!(parsed.channels[1].catchup_source, "");
        assert_eq!(parsed.channels[1].catchup_days, 7);

        // fs -> flussonic, inherits header days=5
        assert_eq!(parsed.channels[2].catchup_type, "flussonic");
        assert_eq!(parsed.channels[2].catchup_days, 5);

        // Note: header has catchup="append", so channels[3..5] inherit "append" unless header has no catchup!
        // Let's also test without header catchup in a separate playlist below.
        assert_eq!(parsed.channels[6].catchup_type, "flussonic");
        assert_eq!(parsed.channels[6].catchup_days, 5);

        let no_hdr_cu = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 timeshift=\"3\",Xtream Inferred\n",
            "http://srv:8080/live/user/pass/100.ts\n",
            "#EXTINF:-1 tvg-rec=\"4\",Shift Inferred\n",
            "http://cdn.example/stream/ch5.m3u8\n",
            "#EXTINF:-1 catchup=\"default\" catchup-source=\"\",Empty Default Xtream\n",
            "http://srv:8080/live/user/pass/200.ts\n",
            "#EXTINF:-1 catchup=\"default\" catchup-source=\"\",Empty Default Shift\n",
            "http://cdn.example/stream/ch6.m3u8\n"
        );
        let parsed2 = parse_m3u(no_hdr_cu);
        assert_eq!(parsed2.channels[0].catchup_type, "xc");
        assert_eq!(parsed2.channels[0].catchup_days, 3);
        assert_eq!(parsed2.channels[1].catchup_type, "shift");
        assert_eq!(parsed2.channels[1].catchup_days, 4);
        assert_eq!(parsed2.channels[2].catchup_type, "xc");
        assert_eq!(parsed2.channels[2].catchup_days, 0);
        assert_eq!(parsed2.channels[3].catchup_type, "shift");
        assert_eq!(parsed2.channels[3].catchup_days, 0);

        // parse_shift_minutes edge cases
        assert_eq!(parse_shift_minutes("-1,5"), -90);
        assert_eq!(parse_shift_minutes("25"), 0);
        assert_eq!(parse_shift_minutes("-25"), 0);
        assert_eq!(parse_shift_minutes("NaN"), 0);
    }
}
