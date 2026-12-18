//! The copyable playback report (P4-13), after IPTVnator's diagnostic report: what was playing,
//! how it failed, what the player and the server said, a recommendation, and the last 50 log
//! lines. Built to be pasted into a support message, so it carries no credentials: every line is
//! scrubbed (`scrub_log_line`), every credential of the stream's source is replaced wherever it
//! appears, and no URL is printed by this module itself.

use crate::net::host_guard::HostStatus;
use crate::player::manager::PlayerTelemetry;
use crate::player::resilience::problem_hint_long;
use crate::security::log_scrub::scrub_log_line;

pub const REPORT_LOG_LINES: usize = 50;
const REDACTED: &str = "<redacted>";

pub struct ReportInput<'a> {
    pub app_version: &'a str,
    pub mpv_version: &'a str,
    pub telemetry: &'a PlayerTelemetry,
    pub http_status: Option<u16>,
    pub is_live: Option<bool>,
    pub vo_fallback_level: u32,
    pub host: Option<HostStatus>,
    /// Newest last.
    pub logs: &'a [String],
    /// The stream's source credentials (username, password, playlist URL parts...).
    pub secrets: &'a [String],
}

/// Replaces every secret of 3+ characters, longest first, then scrubs the line.
pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut sorted: Vec<&str> = secrets.iter().map(|s| s.trim()).filter(|s| s.chars().count() >= 3).collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.len()));
    sorted.dedup();
    let mut out = text.to_string();
    for s in sorted {
        if out.contains(s) {
            out = out.replace(s, REDACTED);
        }
        // The URL-encoded form too, as it appears in request URLs.
        let enc = crate::parsers::catchup::urlencoding_component(s);
        if enc != s && out.contains(enc.as_str()) {
            out = out.replace(enc.as_str(), REDACTED);
        }
    }
    scrub_log_line(&out)
}

/// The secrets of a stream's source, for `redact`.
pub fn source_secrets(creds: &crate::models::SourceCredentials) -> Vec<String> {
    use crate::models::SourceCredentials;
    let mut out = Vec::new();
    match creds {
        SourceCredentials::Xtream(x) => {
            out.push(x.username.clone());
            out.push(x.password.clone());
        }
        SourceCredentials::M3u(m) => {
            out.extend(url_secrets(&m.playlist_url));
            for url in crate::parsers::m3u::split_guide_urls(&m.epg_url) {
                out.extend(url_secrets(&url));
            }
        }
    }
    out.retain(|s| s.trim().chars().count() >= 3);
    out
}

/// The parts of a URL that can carry a credential: user info, every query value, and the path
/// segments after the first that are not file names (`/tok/AbC123/stream.m3u8`).
pub fn url_secrets(raw: &str) -> Vec<String> {
    let Ok(u) = reqwest::Url::parse(raw.trim()) else {
        return Vec::new();
    };
    let mut out = vec![u.username().to_string()];
    if let Some(p) = u.password() {
        out.push(p.to_string());
    }
    out.extend(u.query_pairs().map(|(_, v)| v.into_owned()));
    out.extend(u.path_segments().into_iter().flatten().skip(1).filter(|s| !s.contains('.')).map(str::to_string));
    out.retain(|s| s.trim().chars().count() >= 3);
    out
}

/// The full player log as Settings › About & Diagnostics shows, copies and exports it (Sprint
/// 13): every URL masked (`mask_urls`), then `redact` with every saved source's secrets. The
/// log was only regex-scrubbed before, which kept a token under an unknown query key or in a
/// path.
pub fn redact_diagnostics(lines: &[String], secrets: &[String]) -> Vec<String> {
    lines.iter().map(|l| redact(&mask_urls(l), secrets)).collect()
}

/// Masks the parts of every URL in `text` that can carry a credential: the user info, every
/// query value, and the token-like path segments after the first (`token_like`). The scheme,
/// host, port and file name stay, so the line still says which server and stream it was.
pub fn mask_urls(text: &str) -> String {
    static URL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)\b(?:https?|rtmps?|rtsp|udp|rtp)://[^\s"'<>]+"#).unwrap()
    });
    URL.replace_all(text, |c: &regex::Captures| mask_url(&c[0])).into_owned()
}

fn mask_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_string() };
    let (rest, fragment) = match rest.split_once('#') {
        Some((r, f)) => (r, Some(f)),
        None => (rest, None),
    };
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let mut out = format!("{scheme}://");
    match authority.rsplit_once('@') {
        Some((_, host)) => {
            out.push_str(REDACTED);
            out.push('@');
            out.push_str(host);
        }
        None => out.push_str(authority),
    }
    let mut seen_first = false;
    for (i, seg) in path.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        if seg.is_empty() {
            continue;
        }
        if seen_first && token_like(seg) {
            out.push_str(REDACTED);
        } else {
            out.push_str(seg);
        }
        seen_first = true;
    }
    if let Some(q) = query {
        out.push('?');
        let parts: Vec<String> = q
            .split('&')
            .map(|p| match p.split_once('=') {
                Some((k, v)) if !v.is_empty() => format!("{k}={REDACTED}"),
                Some(_) => p.to_string(),
                None if p.chars().count() >= 3 => REDACTED.to_string(),
                None => p.to_string(),
            })
            .collect();
        out.push_str(&parts.join("&"));
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// A path segment that looks like a key rather than a name: no file extension, and either 20+
/// characters or 8+ mixing letters and digits (`a8f3c9e1b2`, not `live`, `hls`, `ch1` or `12345`).
fn token_like(seg: &str) -> bool {
    if seg.contains('.') {
        return false;
    }
    let n = seg.chars().count();
    n >= 20 || (n >= 8 && seg.chars().any(|c| c.is_ascii_digit()) && seg.chars().any(|c| c.is_alphabetic()))
}

/// One line saying what to try next, from the problem, the HTTP status, the server's breaker
/// and the decoder.
pub fn recommendation(t: &PlayerTelemetry, http_status: Option<u16>, host: Option<&HostStatus>, vo_fallback_level: u32) -> String {
    let failing = matches!(t.state.as_str(), "error" | "reconnecting");
    if failing {
        if matches!(host, Some(HostStatus::Open { .. } | HostStatus::HalfOpen)) {
            return "The server is not answering at all. Check the internet connection; if other sites work, the provider's server is down. The app tries it again every 30 s.".into();
        }
        match http_status {
            Some(401 | 403) if t.problem_kind != "busySlot" => {
                return "The server refused this stream (HTTP 401/403). Check the login in Settings › Accounts & Sources, and whether the plan is still active.".into()
            }
            Some(404 | 410) => {
                return "The server says this stream no longer exists. Refresh the source in Settings › Accounts & Sources, or try another channel.".into()
            }
            Some(429) => {
                return "The provider limits connections. Stop playback on other devices, wait a minute, then Retry.".into()
            }
            Some(code @ 500..=599) => {
                return format!("The provider's server had an error (HTTP {code}). Try again later, or another channel.")
            }
            _ => {}
        }
        if t.problem_kind == "streamDropped" {
            return "The stream stopped. Retry, or try another channel; if it keeps stopping, choose Buffer Preset › Steady in Settings › Playback Engine.".into();
        }
        let hint = problem_hint_long(&t.problem_kind);
        if !hint.is_empty() {
            return format!("{hint}.");
        }
        if vo_fallback_level > 0 {
            return "The video output failed. Change Hardware Video Decode in Settings › Playback Engine, then Retry.".into();
        }
        return "Retry, or try another channel. If other channels fail too, check the internet connection.".into();
    }
    if t.dropped_frames > 50 {
        return "Frames are being dropped. Change Hardware Video Decode in Settings › Playback Engine, or close other programs using the graphics card.".into();
    }
    if t.state == "playing" || t.state == "paused" {
        return "Playback looks healthy.".into();
    }
    "Nothing is playing.".into()
}

fn or_dash(s: &str) -> &str {
    if s.trim().is_empty() {
        "—"
    } else {
        s
    }
}

pub fn build_report(input: &ReportInput<'_>) -> String {
    let t = input.telemetry;
    let r = |s: &str| redact(s, input.secrets);
    let mut out = Vec::new();
    out.push("EchoStreamTV playback report".to_string());
    out.push(format!(
        "App {} · libmpv {} · {} {}",
        input.app_version,
        or_dash(input.mpv_version),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    let what = if t.timeshift_active {
        "live channel (paused / timeshift)"
    } else if t.is_catchup {
        "catch-up"
    } else {
        match input.is_live {
            Some(true) => "live channel",
            Some(false) => "movie or episode",
            None => "nothing",
        }
    };
    out.push(format!("Playing: {what} · format {}", or_dash(&t.format_label)));
    let mut state = format!("State: {}", or_dash(&t.state));
    if !t.problem_kind.is_empty() {
        state.push_str(&format!(" ({})", t.problem_kind));
    }
    if t.reconnect_attempt > 0 {
        state.push_str(&format!(" · reconnect attempt {} of {}", t.reconnect_attempt, t.reconnect_max));
    }
    out.push(state);
    if !t.error_message.is_empty() {
        out.push(format!("Problem: {}", r(&t.error_message)));
    }
    out.push(format!(
        "HTTP status: {}",
        input.http_status.map_or("—".to_string(), |c| c.to_string())
    ));
    out.push(format!(
        "Server: {}",
        match &input.host {
            None => "—".to_string(),
            Some(HostStatus::Answering) => "answering".to_string(),
            Some(HostStatus::Failing { failures }) => format!("failed to connect {failures} time(s) recently"),
            Some(HostStatus::Open { retry_after }) => format!(
                "not answering (requests fail fast; next try in {} s)",
                retry_after.as_secs_f64().ceil() as u64
            ),
            Some(HostStatus::HalfOpen) => "not answering (the next request is a trial)".to_string(),
        }
    ));
    let res = if t.width > 0 && t.height > 0 { format!("{}×{}", t.width, t.height) } else { "—".into() };
    let fps = if t.fps > 0.0 { format!("{:.2} fps", t.fps) } else { "— fps".into() };
    out.push(format!("Video: {} · {res} · {fps}", or_dash(&t.video_codec)));
    out.push(format!("Audio: {} · {}", or_dash(&t.audio_codec), or_dash(&t.audio_channels)));
    out.push(format!(
        "Decoder: hwdec {} · video output {}{}",
        or_dash(&t.hwdec),
        or_dash(&t.active_vo),
        if input.vo_fallback_level > 0 { format!(" (fallback level {})", input.vo_fallback_level) } else { String::new() }
    ));
    let mbps = |bps: i64| if bps > 0 { format!("{:.1} Mb/s", bps as f64 / 1_000_000.0) } else { "—".into() };
    out.push(format!(
        "Dropped frames: {} · video bitrate {} · download {}",
        t.dropped_frames,
        mbps(t.video_bitrate),
        mbps(t.bandwidth)
    ));
    out.push(format!(
        "Recommendation: {}",
        recommendation(t, input.http_status, input.host.as_ref(), input.vo_fallback_level)
    ));
    let start = input.logs.len().saturating_sub(REPORT_LOG_LINES);
    let lines = &input.logs[start..];
    out.push(String::new());
    out.push(format!("Log (last {} lines, credentials removed):", lines.len()));
    out.extend(lines.iter().map(|l| r(l)));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{M3uCredentials, SourceCredentials, XtreamCredentials};

    #[test]
    fn urls_in_the_diagnostics_lose_every_part_that_can_carry_a_credential() {
        let m = |s: &str| mask_urls(s);
        // A token under a key the scrubber doesn't know, and one in the path (Sprint 12 finding).
        assert_eq!(
            m("Opening stream: http://cdn.test:8080/live/stream.ts?k=Zx81Qq&ch=7"),
            "Opening stream: http://cdn.test:8080/live/stream.ts?k=<redacted>&ch=<redacted>"
        );
        assert_eq!(m("GET https://cdn.test/play/a8f3c9e1b2d4/index.m3u8 failed"), "GET https://cdn.test/play/<redacted>/index.m3u8 failed");
        assert_eq!(m("rtmp://joe:hunter2@media.test/app/feed"), "rtmp://<redacted>@media.test/app/feed");
        // Names, ids and file names stay, so the line still says what played.
        assert_eq!(m("http://127.0.0.1:8765/hls/ch1/12345/live.m3u8"), "http://127.0.0.1:8765/hls/ch1/12345/live.m3u8");
        assert_eq!(m("no url here, a/b?c=d"), "no url here, a/b?c=d");
        assert_eq!(m("http://h.test/x?flag&=&a="), "http://h.test/x?<redacted>&=&a=");
        // A 20+ character segment is a key whatever it holds.
        assert_eq!(m("http://h.test/tok/abcdefghijklmnopqrstu/s.ts"), "http://h.test/tok/<redacted>/s.ts");
    }

    #[test]
    fn the_diagnostics_also_lose_every_saved_sources_secrets() {
        let lines = vec![
            "Xtream sync failed for 'Home': login p4ssw0rd-x rejected".to_string(),
            "Opening stream: http://m.test/get?token=t0k3n".to_string(),
        ];
        let out = redact_diagnostics(&lines, &["p4ssw0rd-x".to_string()]);
        assert_eq!(out[0], "Xtream sync failed for 'Home': login <redacted> rejected");
        assert_eq!(out[1], "Opening stream: http://m.test/get?token=<redacted>");
    }

    fn telemetry(state: &str, kind: &str) -> PlayerTelemetry {
        PlayerTelemetry {
            state: state.into(),
            problem_kind: kind.into(),
            ..Default::default()
        }
    }

    #[test]
    fn no_credential_survives_in_any_form() {
        let x = SourceCredentials::Xtream(XtreamCredentials {
            server: "http://prov.test:8080".into(),
            username: "alice77".into(),
            password: "s3cr3t+pw/x".into(),
            epg_url: String::new(),
        });
        let secrets = source_secrets(&x);
        let t = PlayerTelemetry {
            state: "error".into(),
            problem_kind: "streamDropped".into(),
            error_message: "Stream dropped at http://prov.test:8080/alice77/s3cr3t+pw/x/42.ts".into(),
            ..Default::default()
        };
        let logs = vec![
            "[ffmpeg:error] tcp: Connection to tcp://prov.test:8080 failed: refused".to_string(),
            "Opening http://prov.test:8080/live/alice77/s3cr3t+pw/x/42.m3u8".to_string(),
            "GET /player_api.php?username=alice77&password=s3cr3t%2Bpw%2Fx&action=get_short_epg".to_string(),
            "user alice77 said s3cr3t+pw/x".to_string(),
        ];
        let report = build_report(&ReportInput {
            app_version: "1.7.0",
            mpv_version: "mpv v0.42",
            telemetry: &t,
            http_status: Some(503),
            is_live: Some(true),
            vo_fallback_level: 0,
            host: Some(HostStatus::Answering),
            logs: &logs,
            secrets: &secrets,
        });
        for bad in ["alice77", "s3cr3t", "s3cr3t%2Bpw%2Fx"] {
            assert!(!report.contains(bad), "{bad} in:\n{report}");
        }
        assert!(report.contains("HTTP status: 503"), "{report}");
        assert!(report.contains("had an error (HTTP 503)"), "{report}");

        let m = SourceCredentials::M3u(M3uCredentials {
            playlist_url: "http://list.test/get.php?user=bob99&tok=f00dcafe1234".into(),
            epg_url: "http://bob99:pa55@epg.test/k/AbCdEf123/guide.xml".into(),
        });
        let secrets = source_secrets(&m);
        let line = "fetch http://list.test/get.php?user=bob99&tok=f00dcafe1234 and http://epg.test/k/AbCdEf123/guide.xml as pa55".to_string();
        let out = redact(&line, &secrets);
        for bad in ["bob99", "f00dcafe1234", "AbCdEf123", "pa55"] {
            assert!(!out.contains(bad), "{bad} in {out}");
        }
        assert!(out.contains("guide.xml"), "{out}");
    }

    #[test]
    fn keeps_only_the_last_fifty_lines() {
        let logs: Vec<String> = (0..80).map(|i| format!("line {i}")).collect();
        let t = telemetry("playing", "");
        let report = build_report(&ReportInput {
            app_version: "1.7.0",
            mpv_version: "",
            telemetry: &t,
            http_status: None,
            is_live: Some(true),
            vo_fallback_level: 0,
            host: None,
            logs: &logs,
            secrets: &[],
        });
        assert!(report.contains("Log (last 50 lines"), "{report}");
        assert!(!report.contains("line 29\n") && report.contains("line 30\n") && report.ends_with("line 79"), "{report}");
    }

    #[test]
    fn recommends_from_the_server_the_status_and_the_problem() {
        let open = HostStatus::Open { retry_after: std::time::Duration::from_secs(12) };
        let err = telemetry("error", "streamDropped");
        assert!(recommendation(&err, None, Some(&open), 0).contains("not answering at all"));
        assert!(recommendation(&err, Some(404), None, 0).contains("no longer exists"));
        assert!(recommendation(&err, Some(403), None, 0).contains("refused this stream"));
        assert!(recommendation(&err, Some(429), None, 0).contains("limits connections"));
        assert!(recommendation(&err, None, None, 0).contains("Buffer Preset › Steady"));
        assert!(recommendation(&telemetry("error", "certUntrusted"), None, None, 0).contains("Trust anyway"));
        let mut playing = telemetry("playing", "");
        assert_eq!(recommendation(&playing, None, None, 0), "Playback looks healthy.");
        playing.dropped_frames = 120;
        assert!(recommendation(&playing, None, None, 0).contains("Hardware Video Decode"));
        assert_eq!(recommendation(&telemetry("", ""), None, None, 0), "Nothing is playing.");
    }
}
