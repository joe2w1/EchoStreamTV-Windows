use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use std::sync::OnceLock;

fn fmt_utc_parts(epoch_sec: i64, pattern: &str) -> String {
    let dt = DateTime::<Utc>::from_timestamp(epoch_sec, 0).unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    let mut out = String::new();
    for ch in pattern.chars() {
        match ch {
            'Y' => out.push_str(&dt.format("%Y").to_string()),
            'm' => out.push_str(&dt.format("%m").to_string()),
            'd' => out.push_str(&dt.format("%d").to_string()),
            'H' => out.push_str(&dt.format("%H").to_string()),
            'M' => out.push_str(&dt.format("%M").to_string()),
            'S' => out.push_str(&dt.format("%S").to_string()),
            _ => out.push(ch),
        }
    }
    out
}

pub fn fill_template(template: &str, start_sec: i64, stop_sec: i64, now_sec: i64) -> String {
    let duration = (stop_sec - start_sec).max(0);
    let offset = (now_sec - start_sec).max(0);

    static PLACEHOLDER_RE: OnceLock<Regex> = OnceLock::new();
    let re = PLACEHOLDER_RE.get_or_init(|| {
        Regex::new(r"\$\{([a-zA-Z0-9_:\/\-]+)\}|\{([a-zA-Z0-9_:\/\-]+)\}").unwrap()
    });

    re.replace_all(template, |caps: &regex::Captures| {
        let token = caps
            .get(1)
            .or_else(|| caps.get(2))
            .map(|m| m.as_str())
            .unwrap_or("");
        match token {
            "utc" | "start" => start_sec.to_string(),
            "utcend" | "end" => stop_sec.to_string(),
            "lutc" | "now" | "timestamp" => now_sec.to_string(),
            "duration" => duration.to_string(),
            "offset" => offset.to_string(),
            "Y" => fmt_utc_parts(start_sec, "Y"),
            "m" => fmt_utc_parts(start_sec, "m"),
            "d" => fmt_utc_parts(start_sec, "d"),
            "H" => fmt_utc_parts(start_sec, "H"),
            "M" => fmt_utc_parts(start_sec, "M"),
            "S" => fmt_utc_parts(start_sec, "S"),
            _ => {
                if let Some((key, arg)) = token.split_once(':') {
                    match key {
                        "duration" => {
                            let div = arg.parse::<i64>().unwrap_or(1).max(1);
                            (duration / div).to_string()
                        }
                        "utc" | "start" => fmt_utc_parts(start_sec, arg),
                        "utcend" | "end" => fmt_utc_parts(stop_sec, arg),
                        "lutc" | "now" => fmt_utc_parts(now_sec, arg),
                        _ => caps[0].to_string(),
                    }
                } else {
                    caps[0].to_string()
                }
            }
        }
    })
    .into_owned()
}

pub fn build_m3u_catchup_url(
    catchup_type: &str,
    live_url: &str,
    source_template: &str,
    start_sec: i64,
    stop_sec: i64,
    now_sec: i64,
) -> String {
    let t = catchup_type.trim().to_lowercase();
    match t.as_str() {
        "default" => {
            if source_template.trim().is_empty() {
                return String::new();
            }
            let filled = fill_template(source_template.trim(), start_sec, stop_sec, now_sec);
            if filled.starts_with("http://") || filled.starts_with("https://") {
                filled
            } else {
                let sep = if live_url.contains('?') { "&" } else { "?" };
                format!("{live_url}{sep}{}", filled.trim_start_matches(['?', '&']))
            }
        }
        "append" => {
            if source_template.trim().is_empty() {
                return String::new();
            }
            let filled = fill_template(source_template.trim(), start_sec, stop_sec, now_sec);
            let sep = if live_url.contains('?') { "&" } else { "?" };
            format!("{live_url}{sep}{}", filled.trim_start_matches(['?', '&']))
        }
        "shift" => {
            let sep = if live_url.contains('?') { "&" } else { "?" };
            format!("{live_url}{sep}utc={start_sec}&lutc={now_sec}")
        }
        "flussonic" => {
            let (base_part, query_part) = match live_url.split_once('?') {
                Some((b, q)) => (b, Some(q)),
                None => (live_url, None),
            };
            let duration = (stop_sec - start_sec).max(1);
            let rewritten = if let Some(prefix) = base_part.strip_suffix("/index.m3u8") {
                format!("{prefix}/index-{start_sec}-{duration}.m3u8")
            } else if let Some(prefix) = base_part.strip_suffix("/mpegts") {
                format!("{prefix}/timeshift_abs-{start_sec}.ts")
            } else {
                return String::new();
            };
            match query_part {
                Some(q) if !q.is_empty() => format!("{rewritten}?{q}"),
                _ => rewritten,
            }
        }
        _ => String::new(),
    }
}

pub fn build_xtream_catchup_url(
    server: &str,
    username: &str,
    password: &str,
    _live_url: &str,
    stream_id: &str,
    start_sec: i64,
    stop_sec: i64,
    offset_sec: i32,
) -> String {
    let base = server.trim_end_matches('/');
    let ext = "ts";
    let mins = ((stop_sec - start_sec).max(60) + 30) / 60;
    let fixed = FixedOffset::east_opt(offset_sec).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
    let utc_dt = DateTime::<Utc>::from_timestamp(start_sec, 0).unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    let local_dt = utc_dt.with_timezone(&fixed);
    let stamp = local_dt.format("%Y-%m-%d:%H-%M").to_string();
    let u = urlencoding_component(username);
    let p = urlencoding_component(password);
    let sid = urlencoding_component(stream_id);
    format!("{base}/timeshift/{u}/{p}/{mins}/{stamp}/{sid}.{ext}")
}

pub fn compute_server_offset_sec(time_now: &str, timestamp_now: i64) -> i32 {
    if time_now.trim().is_empty() || timestamp_now <= 0 {
        return 0;
    }
    let Ok(naive) = NaiveDateTime::parse_from_str(time_now.trim(), "%Y-%m-%d %H:%M:%S") else {
        return 0;
    };
    let server_wall_as_utc = Utc.from_utc_datetime(&naive).timestamp();
    let raw_diff = server_wall_as_utc - timestamp_now;
    // Round to nearest 15 minutes (900 seconds)
    let rounded = ((raw_diff as f64) / 900.0).round() as i32 * 900;
    rounded
}

pub fn archive_days(tv_archive: i32, duration: i32) -> i32 {
    if tv_archive <= 0 {
        0
    } else if duration > 0 {
        duration
    } else {
        3
    }
}

pub fn urlencoding_component(input: &str) -> String {
    url::form_urlencoded::byte_serialize(input.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catchup_spec_cases() {
        let start = 1795636800;
        let stop = 1795642200;
        let now = 1795650000;

        assert_eq!(
            fill_template("http://h/arch?utc={utc}&end={utcend}&now={lutc}", start, stop, now),
            "http://h/arch?utc=1795636800&end=1795642200&now=1795650000"
        );
        assert_eq!(
            fill_template("{Y}-{m}-{d} {H}:{M}:{S}", start, stop, now),
            "2026-11-25 20:00:00"
        );
        assert_eq!(
            fill_template("${start}-${end}-${duration}-${offset}", start, stop, now),
            "1795636800-1795642200-5400-13200"
        );
        assert_eq!(fill_template("{duration:60}min", start, stop, now), "90min");
        assert_eq!(fill_template("{utc:Y/m/d-H:M}", start, stop, now), "2026/11/25-20:00");
        assert_eq!(fill_template("{lutc:YmdHMS}", start, stop, now), "20261125234000");

        assert_eq!(
            build_m3u_catchup_url("default", "http://h/live/ch1.m3u8", "http://h/arch/{utc}/{duration}.m3u8", start, stop, now),
            "http://h/arch/1795636800/5400.m3u8"
        );
        assert_eq!(
            build_m3u_catchup_url("append", "http://h/ch.ts?token=abc", "?utc={utc}&lutc={lutc}", start, stop, now),
            "http://h/ch.ts?token=abc&utc=1795636800&lutc=1795650000"
        );
        assert_eq!(
            build_m3u_catchup_url("flussonic", "http://f/ch1/index.m3u8?token=x", "", start, stop, now),
            "http://f/ch1/index-1795636800-5400.m3u8?token=x"
        );
        assert_eq!(
            build_m3u_catchup_url("flussonic", "http://f/ch1/mpegts", "", start, stop, now),
            "http://f/ch1/timeshift_abs-1795636800.ts"
        );
        assert_eq!(
            build_m3u_catchup_url("flussonic", "http://f/ch1/video.mp4", "", start, stop, now),
            ""
        );

        assert_eq!(
            build_xtream_catchup_url("http://srv:8080", "user", "pass", "http://srv:8080/live/user/pass/123.ts", "123", start, stop, 0),
            "http://srv:8080/timeshift/user/pass/90/2026-11-25:20-00/123.ts"
        );
        assert_eq!(
            build_xtream_catchup_url("http://srv:8080", "user", "pass", "http://srv:8080/live/user/pass/123.m3u8", "123", start, stop, 3600),
            "http://srv:8080/timeshift/user/pass/90/2026-11-25:21-00/123.ts"
        );

        assert_eq!(compute_server_offset_sec("2026-11-25 21:00:07", 1795636800), 3600);
        assert_eq!(compute_server_offset_sec("2026-11-25 15:00:00", 1795636800), -18000);
        assert_eq!(compute_server_offset_sec("2026-11-25 20:07:00", 1795636800), 0);
        assert_eq!(compute_server_offset_sec("2026-11-25 20:07:30", 1795636800), 900);
        assert_eq!(compute_server_offset_sec("", 1795636800), 0);

        assert_eq!(archive_days(1, 7), 7);
        assert_eq!(archive_days(1, 0), 3);
        assert_eq!(archive_days(0, 7), 0);
    }
}
