use std::collections::HashMap;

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
pub struct ParsedM3u {
    pub guide_url: String,
    pub header_tvg_shift_minutes: i32,
    pub channels: Vec<ParsedM3uChannel>,
}

fn extract_attr(line: &str, attr: &str) -> String {
    let needle = format!("{attr}=\"");
    if let Some(pos) = line.find(&needle) {
        let rest = &line[pos + needle.len()..];
        if let Some(end) = rest.find('"') {
            return rest[..end].trim().to_string();
        }
    }
    let needle_sq = format!("{attr}='");
    if let Some(pos) = line.find(&needle_sq) {
        let rest = &line[pos + needle_sq.len()..];
        if let Some(end) = rest.find('\'') {
            return rest[..end].trim().to_string();
        }
    }
    String::new()
}

fn parse_shift_minutes(s: &str) -> i32 {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return 0;
    }
    // tvg-shift in M3U is typically hours (e.g. "+1", "-2", "1.5")
    if let Ok(hours) = trimmed.parse::<f64>() {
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

pub fn parse_m3u(input: &str) -> ParsedM3u {
    let mut guide_url = String::new();
    let mut header_shift = 0i32;
    let mut channels = Vec::new();

    struct Pending {
        name: String,
        group: String,
        logo: String,
        tvg_id: String,
        tvg_name: String,
        channel_number: i32,
        user_agent: String,
        referrer: String,
        catchup_type: String,
        catchup_days: i32,
        catchup_source: String,
        tvg_shift_minutes: i32,
    }

    let mut pending: Option<Pending> = None;

    for raw_line in input.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }

        if line.starts_with("#EXTM3U") {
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
            continue;
        }

        if line.starts_with("#EXTINF:") {
            let tvg_id = extract_attr(line, "tvg-id");
            let tvg_name = extract_attr(line, "tvg-name");
            let logo = extract_attr(line, "tvg-logo");
            let group = extract_attr(line, "group-title");
            let chno = extract_attr(line, "tvg-chno").parse::<i32>().unwrap_or(0);
            let catchup_type = extract_attr(line, "catchup").to_lowercase();
            let catchup_days = extract_attr(line, "catchup-days").parse::<i32>().unwrap_or(0);
            let catchup_source = extract_attr(line, "catchup-source");
            let shift_str = extract_attr(line, "tvg-shift");
            let tvg_shift_minutes = if shift_str.is_empty() {
                header_shift
            } else {
                parse_shift_minutes(&shift_str)
            };

            let after_comma = line.rsplit_once(',').map(|(_, n)| n.trim()).unwrap_or("");
            let next_idx = channels.len() + 1;
            let name = if !after_comma.is_empty() {
                after_comma.to_string()
            } else if !tvg_name.is_empty() {
                tvg_name.clone()
            } else {
                format!("Channel {next_idx}")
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
                catchup_type,
                catchup_days,
                catchup_source,
                tvg_shift_minutes,
            });
            continue;
        }

        if let Some(grp) = line.strip_prefix("#EXTGRP:") {
            if let Some(ref mut p) = pending {
                let g = grp.trim();
                if !g.is_empty() {
                    p.group = g.to_string();
                }
            }
            continue;
        }

        if let Some(opt) = line.strip_prefix("#EXTVLCOPT:") {
            if let Some(ref mut p) = pending {
                if let Some(ua) = opt.strip_prefix("http-user-agent=") {
                    p.user_agent = ua.trim().to_string();
                } else if let Some(rf) = opt.strip_prefix("http-referrer=") {
                    p.referrer = rf.trim().to_string();
                }
            }
            continue;
        }

        if line.starts_with('#') {
            continue;
        }

        // Stream URL line
        if let Some(p) = pending.take() {
            let group = if p.group.is_empty() {
                "General".to_string()
            } else {
                p.group
            };
            let tvg_id = if p.tvg_id.is_empty() {
                p.name.clone()
            } else {
                p.tvg_id
            };
            let stream_id = extract_stream_id(line);
            channels.push(ParsedM3uChannel {
                name: p.name,
                group,
                logo: p.logo,
                tvg_id,
                tvg_name: p.tvg_name,
                channel_number: p.channel_number,
                url: line.to_string(),
                stream_id,
                user_agent: p.user_agent,
                referrer: p.referrer,
                catchup_type: p.catchup_type,
                catchup_days: p.catchup_days,
                catchup_source: p.catchup_source,
                tvg_shift_minutes: p.tvg_shift_minutes,
            });
        }
    }

    ParsedM3u {
        guide_url,
        header_tvg_shift_minutes: header_shift,
        channels,
    }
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
        assert_eq!(parsed.channels.len(), 4);

        assert_eq!(parsed.channels[0].name, "CNN");
        assert_eq!(parsed.channels[0].group, "US| NEWS");
        assert_eq!(parsed.channels[0].logo, "http://logo.example/cnn.png");
        assert_eq!(parsed.channels[0].tvg_id, "cnn.us");
        assert_eq!(parsed.channels[0].stream_id, "1234");

        assert_eq!(parsed.channels[1].name, "Only Tvg Name");
        assert_eq!(parsed.channels[1].group, "Sports");
        assert_eq!(parsed.channels[1].tvg_id, "Only Tvg Name");
        assert_eq!(parsed.channels[1].stream_id, "77");

        assert_eq!(parsed.channels[2].name, "With Comma");
        assert_eq!(parsed.channels[2].group, "Movies");
        assert!(parsed.channels[2].stream_id.starts_with('h'));

        assert_eq!(parsed.channels[3].name, "Channel 4");
        assert_eq!(parsed.channels[3].group, "Kids");
        assert!(parsed.channels[3].stream_id.starts_with('h'));

        assert_eq!(extract_stream_id("http://h/live/u/p/1234.ts"), "1234");
        assert_eq!(extract_stream_id("http://h/live/u/p/1234"), "1234");
        assert_eq!(extract_stream_id("http://h/live/u/p/1234.m3u8?x=1"), "1234");
        assert!(extract_stream_id("http://h/hls/live.m3u8").starts_with('h'));
    }
}
