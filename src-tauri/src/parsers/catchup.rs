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

    // Pass 1: formatted date/time placeholders like {utc:Y-m-d H:M:S}, ${end:H-M}, {lutc:YmdHMS}
    static FORMATTED_RE: OnceLock<Regex> = OnceLock::new();
    let formatted_re = FORMATTED_RE.get_or_init(|| {
        Regex::new(r"\$?\{(utc|start|utcend|end|lutc|now|timestamp):([^}]*)\}").unwrap()
    });
    let mut s = formatted_re
        .replace_all(template, |caps: &regex::Captures| {
            let key = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let fmt = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let at = match key {
                "utc" | "start" => start_sec,
                "utcend" | "end" => stop_sec,
                _ => now_sec,
            };
            fmt_utc_parts(at, fmt)
        })
        .into_owned();

    // Pass 2: divided duration placeholders like {duration:60} or ${duration:60}
    static DIVIDED_RE: OnceLock<Regex> = OnceLock::new();
    let divided_re = DIVIDED_RE.get_or_init(|| Regex::new(r"\$?\{duration:(\d+)\}").unwrap());
    s = divided_re
        .replace_all(&s, |caps: &regex::Captures| {
            let div = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<i64>().ok())
                .unwrap_or(1)
                .max(1);
            (duration / div).to_string()
        })
        .into_owned();

    // Pass 3: exact string replacements
    let start_s = start_sec.to_string();
    let stop_s = stop_sec.to_string();
    let now_s = now_sec.to_string();
    let dur_s = duration.to_string();
    let off_s = offset.to_string();

    for (key, val) in [
        ("utcend", stop_s.as_str()),
        ("utc", start_s.as_str()),
        ("start", start_s.as_str()),
        ("end", stop_s.as_str()),
        ("lutc", now_s.as_str()),
        ("now", now_s.as_str()),
        ("timestamp", now_s.as_str()),
        ("duration", dur_s.as_str()),
        ("offset", off_s.as_str()),
    ] {
        s = s
            .replace(&format!("${{{key}}}"), val)
            .replace(&format!("{{{key}}}"), val);
    }

    for letter in ["Y", "m", "d", "H", "M", "S"] {
        s = s.replace(&format!("{{{letter}}}"), &fmt_utc_parts(start_sec, letter));
    }

    s
}

pub fn normalize_catchup_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "flussonic" | "flussonic-hls" | "flussonic-ts" | "fs" => "flussonic",
        "default" => "default",
        "append" => "append",
        "shift" => "shift",
        "xc" => "xc",
        _ => "",
    }
}

pub fn parse_xtream_live_url(live_url: &str) -> Option<(String, String, String, String)> {
    static XTREAM_LIVE_RE: OnceLock<Regex> = OnceLock::new();
    let re = XTREAM_LIVE_RE.get_or_init(|| {
        Regex::new(r"(?i)^(https?://[^/?#]+)/(?:live/)?([^/?#]+)/([^/?#]+)/(\d+)(?:\.[A-Za-z0-9]+)?(?:[?#].*)?$").unwrap()
    });
    let caps = re.captures(live_url.trim())?;
    Some((
        caps.get(1)?.as_str().to_string(),
        caps.get(2)?.as_str().to_string(),
        caps.get(3)?.as_str().to_string(),
        caps.get(4)?.as_str().to_string(),
    ))
}

pub fn build_m3u_catchup_url(
    catchup_type: &str,
    live_url: &str,
    source_template: &str,
    start_sec: i64,
    stop_sec: i64,
    now_sec: i64,
) -> String {
    build_m3u_catchup_url_with_offset(
        catchup_type,
        live_url,
        source_template,
        start_sec,
        stop_sec,
        now_sec,
        0,
    )
}

pub fn build_m3u_catchup_url_with_offset(
    catchup_type: &str,
    live_url: &str,
    source_template: &str,
    start_sec: i64,
    stop_sec: i64,
    now_sec: i64,
    offset_sec: i32,
) -> String {
    match normalize_catchup_type(catchup_type) {
        "default" => {
            if source_template.trim().is_empty() {
                return String::new();
            }
            let filled = fill_template(source_template.trim(), start_sec, stop_sec, now_sec);
            let lower = filled.to_ascii_lowercase();
            if lower.starts_with("http://") || lower.starts_with("https://") {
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
            let split_idx = live_url.find(['?', '#']).unwrap_or(live_url.len());
            let path = &live_url[..split_idx];
            let suffix = &live_url[split_idx..];
            let Some(slash) = path.rfind('/') else {
                return String::new();
            };
            let base = &path[..slash + 1];
            let last = path[slash + 1..].to_ascii_lowercase();
            let duration = (stop_sec - start_sec).max(1);
            let file = if last.ends_with(".m3u8") {
                format!("index-{start_sec}-{duration}.m3u8")
            } else if last.ends_with(".ts") || last == "mpegts" {
                format!("timeshift_abs-{start_sec}.ts")
            } else {
                return String::new();
            };
            format!("{base}{file}{suffix}")
        }
        "xc" => {
            let Some((server, username, password, stream_id)) = parse_xtream_live_url(live_url)
            else {
                return String::new();
            };
            build_xtream_catchup_url(
                &server,
                &username,
                &password,
                live_url,
                &stream_id,
                start_sec,
                stop_sec,
                offset_sec,
            )
        }
        _ => String::new(),
    }
}

/// The URL forms Xtream panels serve catch-up archives under (P4-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XtreamCatchupVariant {
    /// `/timeshift/USER/PASS/MINUTES/START/ID.ts`, the form used before P4-02.
    RestTs,
    RestM3u8,
    /// `/streaming/timeshift.php?username=...&stream=ID&start=...&duration=...&extension=ts`
    LegacyTs,
    LegacyM3u8,
    /// The legacy form with no `extension`.
    Legacy,
}

impl XtreamCatchupVariant {
    /// The order the forms are tried in.
    pub const PROBE_ORDER: [Self; 5] =
        [Self::RestTs, Self::RestM3u8, Self::LegacyTs, Self::LegacyM3u8, Self::Legacy];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RestTs => "rest:ts",
            Self::RestM3u8 => "rest:m3u8",
            Self::LegacyTs => "legacy:ts",
            Self::LegacyM3u8 => "legacy:m3u8",
            Self::Legacy => "legacy",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::PROBE_ORDER.into_iter().find(|v| v.as_str() == s)
    }
}

/// The `app_settings` key holding the archive form that worked for a source (P4-02).
pub fn catchup_variant_setting_key(source_id: &str) -> String {
    format!("catchup_variant:v1:{source_id}")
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
    build_xtream_catchup_url_variant(
        server,
        username,
        password,
        stream_id,
        start_sec,
        stop_sec,
        offset_sec,
        XtreamCatchupVariant::RestTs,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_xtream_catchup_url_variant(
    server: &str,
    username: &str,
    password: &str,
    stream_id: &str,
    start_sec: i64,
    stop_sec: i64,
    offset_sec: i32,
    variant: XtreamCatchupVariant,
) -> String {
    let base = server.trim_end_matches('/');
    let mins = ((stop_sec - start_sec).max(1) + 59) / 60;
    let fixed =
        FixedOffset::east_opt(offset_sec).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
    let utc_dt = DateTime::<Utc>::from_timestamp(start_sec, 0).unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    let local_dt = utc_dt.with_timezone(&fixed);
    let stamp = local_dt.format("%Y-%m-%d:%H-%M").to_string();
    let u = urlencoding_component(username);
    let p = urlencoding_component(password);
    let sid = urlencoding_component(stream_id);
    match variant {
        XtreamCatchupVariant::RestTs => format!("{base}/timeshift/{u}/{p}/{mins}/{stamp}/{sid}.ts"),
        XtreamCatchupVariant::RestM3u8 => format!("{base}/timeshift/{u}/{p}/{mins}/{stamp}/{sid}.m3u8"),
        legacy => {
            let st = urlencoding_component(&stamp);
            let ext = match legacy {
                XtreamCatchupVariant::LegacyTs => "&extension=ts",
                XtreamCatchupVariant::LegacyM3u8 => "&extension=m3u8",
                _ => "",
            };
            format!("{base}/streaming/timeshift.php?username={u}&password={p}&stream={sid}&start={st}&duration={mins}{ext}")
        }
    }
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
    ((raw_diff as f64) / 900.0).round() as i32 * 900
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

pub fn unshift_epoch_sec(displayed_sec: i64, total_shift_minutes: i32) -> i64 {
    displayed_sec - (total_shift_minutes as i64) * 60
}

pub fn in_archive(catchup_type: &str, catchup_days: i32, start_ms: i64, now_ms: i64) -> bool {
    if normalize_catchup_type(catchup_type).is_empty() || start_ms > now_ms {
        return false;
    }
    let days = if catchup_days > 0 {
        catchup_days as i64
    } else {
        3
    };
    let keep_ms = days * 24 * 3_600_000;
    now_ms - start_ms <= keep_ms
}

pub fn aligned_start_ms(catchup_type: &str, ms: i64) -> i64 {
    if normalize_catchup_type(catchup_type) == "xc" {
        ms - ms.rem_euclid(60_000)
    } else {
        ms - ms.rem_euclid(1_000)
    }
}

/// The archive start for a catch-up seek, in absolute Unix ms (P4-01). Archives start on whole
/// minutes (`xc`) or seconds (other types), so the target is rounded to that step: up when seeking
/// forward, so the stream never starts before the requested time; down when seeking back. The
/// result is kept inside the programme, and at least 60 s before its end.
pub fn align_catchup_target_abs_ms(
    target_ms: i64,
    current_ms: i64,
    minute_aligned: bool,
    prog_start_ms: i64,
    prog_end_ms: i64,
) -> i64 {
    let step = if minute_aligned { 60_000 } else { 1_000 };
    let aligned = if target_ms > current_ms {
        target_ms.div_euclid(step) * step + if target_ms.rem_euclid(step) > 0 { step } else { 0 }
    } else {
        target_ms.div_euclid(step) * step
    };
    let max_start = (prog_end_ms - 60_000).max(prog_start_ms);
    aligned.clamp(prog_start_ms, max_start)
}

pub fn parse_gmt_offset_sec(tz: &str) -> Option<i32> {
    let s = tz.trim().to_ascii_uppercase();
    if s.is_empty() {
        return None;
    }
    if s == "UTC" || s == "GMT" || s == "Z" {
        return Some(0);
    }
    let rest = s
        .strip_prefix("GMT")
        .or_else(|| s.strip_prefix("UTC"))
        .unwrap_or(&s)
        .trim();
    if rest.is_empty() {
        return Some(0);
    }
    let (sign, digits) = if let Some(r) = rest.strip_prefix('+') {
        (1, r)
    } else if let Some(r) = rest.strip_prefix('-') {
        (-1, r)
    } else {
        return None;
    };
    let (hours, mins) = if let Some((h, m)) = digits.split_once(':') {
        (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?)
    } else if digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_digit()) {
        (
            digits[..2].parse::<i32>().ok()?,
            digits[2..].parse::<i32>().ok()?,
        )
    } else if digits.bytes().all(|b| b.is_ascii_digit()) {
        (digits.parse::<i32>().ok()?, 0)
    } else {
        return None;
    };
    if hours > 24 || mins >= 60 {
        return None;
    }
    Some(sign * (hours * 3600 + mins * 60))
}

pub fn urlencoding_component(input: &str) -> String {
    url::form_urlencoded::byte_serialize(input.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn catchup_spec_file_100_percent() {
        let spec_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("EchoStreamTV")
            .join("specs")
            .join("catchup_urls.json");
        let raw = std::fs::read_to_string(&spec_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", spec_path.display()));
        let spec: Value = serde_json::from_str(&raw).expect("parse catchup_urls.json");

        let start = spec["start"].as_i64().unwrap();
        let stop = spec["stop"].as_i64().unwrap();
        let now = spec["now"].as_i64().unwrap();

        for case in spec["fillCases"].as_array().unwrap() {
            let template = case["template"].as_str().unwrap();
            let expected = case["expected"].as_str().unwrap();
            assert_eq!(
                fill_template(template, start, stop, now),
                expected,
                "fillCase: {template}"
            );
        }

        for case in spec["buildCases"].as_array().unwrap() {
            let typ = case["type"].as_str().unwrap();
            let live_url = case["liveUrl"].as_str().unwrap();
            let source = case["source"].as_str().unwrap();
            let expected = case["expected"].as_str().unwrap();
            assert_eq!(
                build_m3u_catchup_url(typ, live_url, source, start, stop, now),
                expected,
                "buildCase: {typ} {live_url}"
            );
        }

        let acct = &spec["xtreamAccount"];
        let server = acct["server"].as_str().unwrap();
        let user = acct["username"].as_str().unwrap();
        let pass = acct["password"].as_str().unwrap();

        for case in spec["xtreamCases"].as_array().unwrap() {
            let live_url = case["liveUrl"].as_str().unwrap();
            let stream_id = case["streamId"].as_str().unwrap();
            let case_stop = case["stop"].as_i64().unwrap();
            let offset_sec = case["offsetSec"].as_i64().unwrap() as i32;
            let expected = case["expected"].as_str().unwrap();
            assert_eq!(
                build_xtream_catchup_url(
                    server, user, pass, live_url, stream_id, start, case_stop, offset_sec
                ),
                expected,
                "xtreamCase: {live_url}"
            );
        }

        for case in spec["serverOffsetCases"].as_array().unwrap() {
            let time_now = case["timeNow"].as_str().unwrap();
            let timestamp_now = case["timestampNow"].as_i64().unwrap();
            let expected = case["expected"].as_i64().unwrap() as i32;
            assert_eq!(
                compute_server_offset_sec(time_now, timestamp_now),
                expected,
                "serverOffsetCase: {time_now}"
            );
        }

        for case in spec["archiveDaysCases"].as_array().unwrap() {
            let tv_archive = case["tvArchive"]
                .as_i64()
                .or_else(|| case["tvArchive"].as_str().and_then(|s| s.parse().ok()))
                .unwrap() as i32;
            let duration = case["duration"]
                .as_i64()
                .or_else(|| case["duration"].as_str().and_then(|s| s.parse().ok()))
                .unwrap() as i32;
            let expected = case["expected"].as_i64().unwrap() as i32;
            assert_eq!(
                archive_days(tv_archive, duration),
                expected,
                "archiveDaysCase: {tv_archive} {duration}"
            );
        }
    }

    #[test]
    fn catchup_extended_cases() {
        let start = 1795636800;
        let stop = 1795642200;
        let now = 1795650000;

        // Spaces and arbitrary separators inside {utc:...}
        assert_eq!(
            fill_template("{utc:Y-m-d H:M:S}", start, stop, now),
            "2026-11-25 20:00:00"
        );
        assert_eq!(
            fill_template("${end:Y/m/d H:M}", start, stop, now),
            "2026/11/25 21:30"
        );

        // flussonic-hls / flussonic-ts / fs and .ts Flussonic URLs
        for typ in ["flussonic", "flussonic-hls", "flussonic-ts", "fs"] {
            assert_eq!(normalize_catchup_type(typ), "flussonic");
            assert_eq!(
                build_m3u_catchup_url(
                    typ,
                    "http://f/ch1/playlist.m3u8?token=x#frag",
                    "",
                    start,
                    stop,
                    now
                ),
                "http://f/ch1/index-1795636800-5400.m3u8?token=x#frag"
            );
            assert_eq!(
                build_m3u_catchup_url(typ, "http://f/ch1/stream.ts?k=1", "", start, stop, now),
                "http://f/ch1/timeshift_abs-1795636800.ts?k=1"
            );
        }

        // xc mode via build_m3u_catchup_url_with_offset
        assert_eq!(
            build_m3u_catchup_url_with_offset(
                "xc",
                "http://srv:8080/live/user/pass/123.ts",
                "",
                start,
                stop,
                now,
                3600
            ),
            "http://srv:8080/timeshift/user/pass/90/2026-11-25:21-00/123.ts"
        );
        assert_eq!(
            build_m3u_catchup_url("xc", "http://srv:8080/user/pass/123", "", start, stop, now),
            "http://srv:8080/timeshift/user/pass/90/2026-11-25:20-00/123.ts"
        );

        // unshift_epoch_sec
        assert_eq!(unshift_epoch_sec(1795636800 + 3600, 60), 1795636800);
        assert_eq!(unshift_epoch_sec(1795636800 - 1800, -30), 1795636800);

        // aligned_start_ms
        assert_eq!(aligned_start_ms("xc", 125_432), 120_000);
        assert_eq!(aligned_start_ms("shift", 125_432), 125_000);

        // build_xtream_catchup_url_variant (P4-02): every form, same programme.
        use XtreamCatchupVariant as V;
        let form = |v| build_xtream_catchup_url_variant("http://srv:8080/", "us er", "p&ss", "123", start, stop, 0, v);
        assert_eq!(form(V::RestTs), build_xtream_catchup_url("http://srv:8080/", "us er", "p&ss", "", "123", start, stop, 0));
        assert_eq!(form(V::RestTs), "http://srv:8080/timeshift/us%20er/p%26ss/90/2026-11-25:20-00/123.ts");
        assert_eq!(form(V::RestM3u8), "http://srv:8080/timeshift/us%20er/p%26ss/90/2026-11-25:20-00/123.m3u8");
        assert_eq!(
            form(V::LegacyTs),
            "http://srv:8080/streaming/timeshift.php?username=us%20er&password=p%26ss&stream=123&start=2026-11-25%3A20-00&duration=90&extension=ts"
        );
        assert!(form(V::LegacyM3u8).ends_with("&duration=90&extension=m3u8"));
        assert!(form(V::Legacy).ends_with("&duration=90"));
        for v in V::PROBE_ORDER {
            assert_eq!(V::parse(v.as_str()), Some(v));
        }
        assert_eq!(V::parse("rest"), None);

        // align_catchup_target_abs_ms (P4-01): the spec's cases, on a 10:00-11:00 programme.
        let t = |h: i64, m: i64, s: i64| ((h * 60 + m) * 60 + s) * 1000;
        let (p0, p1) = (t(10, 0, 0), t(11, 0, 0));
        // Forward +30 s from 10:00:10 -> 10:01:00 (never before the requested 10:00:40).
        assert_eq!(align_catchup_target_abs_ms(t(10, 0, 40), t(10, 0, 10), true, p0, p1), t(10, 1, 0));
        // Backward -30 s from 10:00:50 -> 10:00:00.
        assert_eq!(align_catchup_target_abs_ms(t(10, 0, 20), t(10, 0, 50), true, p0, p1), t(10, 0, 0));
        // Already on a minute: unchanged both ways.
        assert_eq!(align_catchup_target_abs_ms(t(10, 5, 0), t(10, 4, 0), true, p0, p1), t(10, 5, 0));
        assert_eq!(align_catchup_target_abs_ms(t(10, 5, 0), t(10, 6, 0), true, p0, p1), t(10, 5, 0));
        // Second steps for other archive types.
        assert_eq!(align_catchup_target_abs_ms(t(10, 0, 40) + 400, t(10, 0, 10), false, p0, p1), t(10, 0, 41));
        assert_eq!(align_catchup_target_abs_ms(t(10, 0, 40) + 400, t(10, 0, 50), false, p0, p1), t(10, 0, 40));
        // Clamped to the programme, and to 60 s before its end.
        assert_eq!(align_catchup_target_abs_ms(t(9, 59, 0), t(10, 0, 30), true, p0, p1), p0);
        assert_eq!(align_catchup_target_abs_ms(t(10, 59, 30), t(10, 50, 0), true, p0, p1), t(10, 59, 0));
        // Any forward seek inside the programme starts at or after the requested time.
        for cur in (0..3_000_000).step_by(37_123) {
            for d in [1_000, 10_000, 30_000, 59_999, 60_000, 61_000, 300_000] {
                let (c, want) = (p0 + cur, p0 + cur + d);
                if want <= p1 - 120_000 {
                    let got = align_catchup_target_abs_ms(want, c, true, p0, p1);
                    assert!(got >= want && got - want < 60_000, "cur {cur} d {d}: {got} vs {want}");
                }
            }
        }

        // in_archive & parse_gmt_offset_sec
        assert!(in_archive("xc", 0, now * 1000 - 2 * 86_400_000, now * 1000));
        assert!(!in_archive("xc", 0, now * 1000 - 4 * 86_400_000, now * 1000));
        assert!(!in_archive("", 7, now * 1000 - 1000, now * 1000));
        assert_eq!(parse_gmt_offset_sec("GMT+01:00"), Some(3600));
        assert_eq!(parse_gmt_offset_sec("GMT-05:00"), Some(-18000));
        assert_eq!(parse_gmt_offset_sec("UTC"), Some(0));
    }
}
