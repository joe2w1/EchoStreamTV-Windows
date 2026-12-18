use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const CHANNEL_MEMORY_MAX: usize = 200;
pub const CHANNEL_MEMORY_SETTINGS_KEY: &str = "channel_memory_v1";

pub const BUSY_SLOT_DELAYS_SEC: [u64; 4] = [3, 6, 10, 15];

/// Reconnect budget for one playback session, shared by stream drops and busy-slot waits (P1-12).
pub const RECONNECT_MAX_ATTEMPTS: u32 = 6;
pub const RECONNECT_DELAYS_SEC: [u64; RECONNECT_MAX_ATTEMPTS as usize] = [2, 4, 8, 16, 30, 30];

/// The mpv log line of a connection that never reached the server: refused, unreachable or no
/// DNS answer (P4-13). The bundled libmpv fetches HTTP through libcurl, which logs
/// `curl_easy_strerror`: "Could not connect to server" (CURLE_COULDNT_CONNECT) and "Could not
/// resolve hostname" (older curl: "Couldn't ..."). FFmpeg's own tcp protocol, used by builds
/// without curl, logs "Connection to tcp://host:port failed: ..." and "Failed to resolve
/// hostname ...". curl's "Timeout was reached" is left out: it is the same text after the
/// connection as before it.
pub fn is_host_down_log(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("could not connect to server")
        || lower.contains("couldn't connect to server")
        || lower.contains("could not resolve host")
        || lower.contains("couldn't resolve host")
        || (lower.contains("connection to tcp://") && lower.contains("failed"))
        || lower.contains("failed to resolve hostname")
}

/// Whether a log line is evidence that the stream's server is down: a failed connection
/// (`is_host_down_log`), or curl's "Timeout was reached" before anything played since the stream
/// was opened. After playback starts the same text is a stall, not a dead server; before it, the
/// connection or the server's answer never came, as from a blackholed host, which counted for
/// nothing until Sprint 13.
pub fn is_host_down_evidence(text: &str, played_since_open: bool) -> bool {
    is_host_down_log(text) || (!played_since_open && is_timeout_log(text))
}

/// curl's CURLE_OPERATION_TIMEDOUT text, the same before and after the connection.
pub fn is_timeout_log(text: &str) -> bool {
    text.to_ascii_lowercase().contains("timeout was reached")
}

/// Delay before reconnect attempt `attempt` (1-based), or `None` once the budget is spent.
pub fn reconnect_delay_sec(attempt: u32) -> Option<u64> {
    if attempt == 0 || attempt > RECONNECT_MAX_ATTEMPTS {
        return None;
    }
    Some(RECONNECT_DELAYS_SEC[(attempt - 1) as usize])
}

/// A dropped stream is reconnected only if this session played and auto-reconnect is on; a
/// stream that never started fails with a Retry action instead (P1-12).
pub fn should_reconnect(has_played_this_session: bool, auto_reconnect: bool) -> bool {
    has_played_this_session && auto_reconnect
}

/// A VOD "end of file" more than 15 s before the known duration is a dropped connection, not
/// the end of the movie (P1-12).
pub fn vod_eof_is_premature(last_pos_sec: f64, duration_sec: f64) -> bool {
    duration_sec > 0.0 && last_pos_sec >= 0.0 && last_pos_sec < duration_sec - 15.0
}
pub const OWN_STREAM_RELEASE_SEC: u64 = 480;
pub const OWN_STREAM_RETRY_MIN_SEC: u64 = 20;

/// Long actionable hint from `specs/problem_hints.json`.
pub fn problem_hint_long(kind: &str) -> &'static str {
    match kind {
        "loginRejected" => "Check the username and password in Settings → Account & URLs",
        "inactive" => "Your plan may have expired: check with your provider",
        "connectionLimit" => "Another device may be using your plan: stop it, then try again",
        "channelRefused" => "Your account works: try another channel",
        "noSignal" => "This channel may be off air: try another channel",
        "unreachable" => {
            "Check the internet connection, then the server address in Settings → Account & URLs"
        }
        "unplayable" => "Try another Playback Mode in Settings, or another channel",
        "busySlot" => "Your provider still counts the previous stream: wait a moment, then try again",
        "networkOffline" => "Check the internet connection, then try again",
        "streamDropped" => "The stream stopped: try again, or try another channel",
        "certUntrusted" => {
            "The connection to this provider can't be verified. Use Trust anyway only for a provider you trust"
        }
        _ => "",
    }
}

/// Every problem kind the player reports. Each must have a long and a short hint (tested).
pub const PROBLEM_KINDS: &[&str] = &[
    "loginRejected",
    "inactive",
    "connectionLimit",
    "channelRefused",
    "noSignal",
    "unreachable",
    "unplayable",
    "busySlot",
    "networkOffline",
    "streamDropped",
    "certUntrusted",
];

/// Short actionable hint for one-line HUD banners from `specs/problem_hints.json`.
pub fn problem_hint_short(kind: &str) -> &'static str {
    match kind {
        "loginRejected" => "check the login in Account & URLs",
        "inactive" => "plan may have expired",
        "connectionLimit" => "another device is using your plan",
        "channelRefused" => "try another channel",
        "noSignal" => "try another channel",
        "unreachable" => "check the internet connection",
        "unplayable" => "try another Playback Mode",
        "busySlot" => "previous stream still closing",
        "networkOffline" => "check the internet connection",
        "streamDropped" => "try again or another channel",
        "certUntrusted" => "certificate not trusted",
        _ => "",
    }
}

/// Appends the long problem hint to `message` when `kind` is known.
pub fn with_problem_hint(message: &str, kind: &str) -> String {
    let hint = problem_hint_long(kind);
    if hint.is_empty() {
        return message.to_string();
    }
    if message.trim().is_empty() {
        return hint.to_string();
    }
    format!("{message} — {hint}")
}

#[derive(Debug, Clone, Default)]
pub struct StreamInfoInput {
    pub width: i64,
    pub height: i64,
    pub fps: f64,
    pub video_codec: String,
    pub video_bitrate: i64,
    pub audio_codec: String,
    pub channels: i32,
    pub bandwidth: i64,
    pub dropped: i64,
}

/// Normalizes player-reported video/audio codec names per `specs/stream_info.json`.
pub fn format_codec_name(raw: &str, is_video: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let s = trimmed.to_ascii_lowercase();
    if is_video {
        if s.starts_with("avc1") || s.contains("avc") || s.contains("h264") || s.contains("h.264") {
            return "H.264".to_string();
        }
        if s.starts_with("hev1")
            || s.starts_with("hvc1")
            || s.contains("hevc")
            || s.contains("h265")
            || s.contains("h.265")
        {
            return "H.265".to_string();
        }
        if s.contains("mpeg2") || s.contains("mpeg-2") || s == "mp2v" {
            return "MPEG-2".to_string();
        }
        if s.starts_with("vp09") || s.contains("vp9") {
            return "VP9".to_string();
        }
        if s.starts_with("vp08") || s.contains("vp8") {
            return "VP8".to_string();
        }
        if s.starts_with("av01") || s == "av1" {
            return "AV1".to_string();
        }
        return trimmed.to_ascii_uppercase();
    }

    if s.contains("eac3") || s.contains("ec-3") || s.contains("e-ac-3") {
        return "Dolby Digital Plus".to_string();
    }
    if s.contains("ac3") || s.contains("ac-3") {
        return "Dolby Digital".to_string();
    }
    if s.contains("mp4a") || s == "aac" {
        return "AAC".to_string();
    }
    if s.contains("dts") {
        return "DTS".to_string();
    }
    if s == "audio/mpeg" || s == "mp3" || s == "mp2" {
        return "MPEG audio".to_string();
    }
    if s.contains("opus") {
        return "Opus".to_string();
    }
    if s.contains("flac") {
        return "FLAC".to_string();
    }
    if s.contains("vorbis") {
        return "Vorbis".to_string();
    }
    trimmed.to_ascii_uppercase()
}

fn format_bitrate(bps: i64) -> Option<String> {
    if bps <= 0 {
        return None;
    }
    if bps >= 1_000_000 {
        Some(format!("{:.1} Mbps", bps as f64 / 1_000_000.0))
    } else {
        Some(format!("{} kbps", (bps as f64 / 1_000.0).round() as i64))
    }
}

fn format_fps(fps: f64) -> Option<String> {
    if !fps.is_finite() || fps <= 0.0 {
        return None;
    }
    if (fps - fps.round()).abs() < 0.005 {
        Some(format!("{} fps", fps.round() as i64))
    } else {
        let formatted = format!("{fps:.2}");
        let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
        Some(format!("{trimmed} fps"))
    }
}

fn format_channels(channels: i32) -> Option<String> {
    match channels {
        c if c <= 0 => None,
        1 => Some("mono".to_string()),
        2 => Some("stereo".to_string()),
        6 => Some("5.1".to_string()),
        8 => Some("7.1".to_string()),
        c => Some(format!("{c} ch")),
    }
}

/// Formats Video/Audio/Network stream info lines per `specs/stream_info.json`.
pub fn format_stream_info_lines(input: &StreamInfoInput) -> Vec<String> {
    let mut lines = Vec::new();

    let mut video_parts = Vec::new();
    if input.width > 0 && input.height > 0 {
        video_parts.push(format!("{}×{}", input.width, input.height));
    }
    if let Some(fps_str) = format_fps(input.fps) {
        video_parts.push(fps_str);
    }
    let v_codec = format_codec_name(&input.video_codec, true);
    if !v_codec.is_empty() {
        video_parts.push(v_codec);
    }
    if let Some(br) = format_bitrate(input.video_bitrate) {
        video_parts.push(br);
    }
    if !video_parts.is_empty() {
        lines.push(format!("Video: {}", video_parts.join(" · ")));
    }

    let mut audio_parts = Vec::new();
    let a_codec = format_codec_name(&input.audio_codec, false);
    if !a_codec.is_empty() {
        audio_parts.push(a_codec);
    }
    if let Some(ch_str) = format_channels(input.channels) {
        audio_parts.push(ch_str);
    }
    if !audio_parts.is_empty() {
        lines.push(format!("Audio: {}", audio_parts.join(" · ")));
    }

    let mut net_parts = Vec::new();
    if let Some(bw) = format_bitrate(input.bandwidth) {
        net_parts.push(bw);
    }
    if input.dropped == 1 {
        net_parts.push("dropped 1 frame".to_string());
    } else if input.dropped > 1 {
        net_parts.push(format!("dropped {} frames", input.dropped));
    }
    if !net_parts.is_empty() {
        lines.push(format!("Network: {}", net_parts.join(" · ")));
    }

    lines
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ChannelMemoryEntry {
    key: String,
    fields: BTreeMap<String, String>,
}

/// Per-channel memory of viewer choices (audio, subtitles, picture shape) per `specs/channel_memory.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChannelMemory {
    entries: Vec<ChannelMemoryEntry>,
}

impl ChannelMemory {
    pub fn remember(&mut self, key: &str, field: &str, value: &str) {
        if key.is_empty() || field.is_empty() || value.is_empty() {
            return;
        }
        let mut fields = if let Some(pos) = self.entries.iter().position(|e| e.key == key) {
            self.entries.remove(pos).fields
        } else {
            BTreeMap::new()
        };
        fields.insert(field.to_string(), value.to_string());
        self.entries.insert(
            0,
            ChannelMemoryEntry {
                key: key.to_string(),
                fields,
            },
        );
        if self.entries.len() > CHANNEL_MEMORY_MAX {
            self.entries.truncate(CHANNEL_MEMORY_MAX);
        }
    }

    pub fn value<'a>(&'a self, key: &str, field: &str, fallback: &'a str) -> &'a str {
        self.entries
            .iter()
            .find(|e| e.key == key)
            .and_then(|e| e.fields.get(field))
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback)
    }

    pub fn keys(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.key.as_str()).collect()
    }

    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn decode(text: &str) -> Self {
        let mut mem: Self = serde_json::from_str(text).unwrap_or_default();
        if mem.entries.len() > CHANNEL_MEMORY_MAX {
            mem.entries.truncate(CHANNEL_MEMORY_MAX);
        }
        mem
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotRetryDecision {
    FastFail(&'static str),
    RetryAfterSec {
        delay_sec: u64,
        is_reconnecting: bool,
    },
    Exhausted,
}

/// Decides whether a failed/refused stream attempt should fast-fail, wait on the busy-slot ladder,
/// or give up as exhausted.
pub fn decide_busy_slot_retry(
    http_status: u16,
    provider_status: &str,
    in_own_release_window: bool,
    has_played_this_session: bool,
    refused_with_free_slot_count: u32,
    slot_retry_count: u32,
    slot_wait_elapsed_sec: u64,
) -> SlotRetryDecision {
    if provider_status == "loginRejected" {
        return SlotRetryDecision::FastFail("loginRejected");
    }
    if provider_status == "inactive" {
        return SlotRetryDecision::FastFail("inactive");
    }
    if (http_status == 401 || http_status == 403) && provider_status != "connectionLimit" {
        return SlotRetryDecision::FastFail("loginRejected");
    }
    if http_status == 404 || http_status == 410 {
        return SlotRetryDecision::FastFail("channelRefused");
    }
    if provider_status.is_empty() && refused_with_free_slot_count >= 2 {
        return SlotRetryDecision::FastFail("channelRefused");
    }

    if in_own_release_window {
        if slot_wait_elapsed_sec >= OWN_STREAM_RELEASE_SEC {
            return SlotRetryDecision::Exhausted;
        }
        let idx = (slot_retry_count as usize).min(BUSY_SLOT_DELAYS_SEC.len() - 1);
        let delay_sec = BUSY_SLOT_DELAYS_SEC[idx].max(OWN_STREAM_RETRY_MIN_SEC);
        return SlotRetryDecision::RetryAfterSec {
            delay_sec,
            is_reconnecting: has_played_this_session,
        };
    }

    let idx = slot_retry_count as usize;
    if idx >= BUSY_SLOT_DELAYS_SEC.len() {
        return SlotRetryDecision::Exhausted;
    }
    SlotRetryDecision::RetryAfterSec {
        delay_sec: BUSY_SLOT_DELAYS_SEC[idx],
        is_reconnecting: has_played_this_session,
    }
}

/// Extracts an HTTP 3-digit status code (100..=599) from an mpv/ffmpeg log line.
/// A certificate verification failure in an mpv/curl/ffmpeg log line (P1-31).
pub fn is_tls_cert_error(text: &str) -> bool {
    let l = text.to_ascii_lowercase();
    l.contains("tls certificate verification failed")
        || l.contains("ssl peer certificate or ssh remote key was not ok")
        || l.contains("certificate verify failed")
        || l.contains("sec_e_untrusted_root")
        || l.contains("unable to get local issuer certificate")
        || l.contains("self-signed certificate")
        || l.contains("self signed certificate")
}

pub fn parse_http_status_from_mpv_log(text: &str) -> Option<u16> {
    let lower = text.to_ascii_lowercase();
    for marker in [
        "http error ",
        "server returned ",
        "status code ",
        "http/1.1 ",
        "http/1.0 ",
        "http/2 ",
    ] {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(marker) {
            let after = &lower[search_from + rel + marker.len()..];
            let digits: String = after
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if digits.len() == 3 {
                if let Ok(code) = digits.parse::<u16>() {
                    if (100..=599).contains(&code) {
                        return Some(code);
                    }
                }
            }
            search_from += rel + marker.len();
        }
    }
    None
}

/// Resolves the stream URL to try for a given format preference and retry attempt.
/// `auto` tries HLS first, then falls back to MPEG-TS.
pub fn resolve_auto_format_url(
    default_format: &str,
    hls_audio_fallback: bool,
    retry_count: u32,
    ts_url: &str,
    hls_url: &str,
) -> String {
    let prefer_hls = if hls_audio_fallback {
        true
    } else if default_format.eq_ignore_ascii_case("m3u8") {
        retry_count == 0
    } else if default_format.eq_ignore_ascii_case("ts") {
        retry_count > 0
    } else {
        // "auto" (HLS -> MPEG-TS) or unknown
        retry_count == 0
    };

    if prefer_hls {
        if !hls_url.trim().is_empty() {
            hls_url.to_string()
        } else {
            ts_url.to_string()
        }
    } else if !ts_url.trim().is_empty() {
        ts_url.to_string()
    } else {
        hls_url.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_down_log_lines_are_only_failed_connections() {
        for line in [
            "error: Could not connect to server",
            "error: Couldn't connect to server",
            "error: Could not resolve hostname",
            "error: Couldn't resolve host name",
            "tcp: Connection to tcp://127.0.0.1:8799 failed: Connection refused",
            "tcp: Failed to resolve hostname dead.invalid: No such host is known.",
        ] {
            assert!(is_host_down_log(line), "{line}");
        }
        for line in [
            "error: Timeout was reached",
            "hls: Failed to reload playlist 0",
            "Failed to open http://127.0.0.1:8799/hls/live.m3u8",
            "HTTP error 404 Not Found",
            "error: SSL peer certificate or SSH remote key was not OK",
            "error: Recv failure: Connection was reset",
        ] {
            assert!(!is_host_down_log(line), "{line}");
        }
    }

    #[test]
    fn a_timeout_is_a_down_host_only_before_anything_played() {
        assert!(is_host_down_evidence("error: Timeout was reached", false), "a blackholed host");
        assert!(!is_host_down_evidence("error: Timeout was reached", true), "a stall after playing");
        assert!(is_host_down_evidence("error: Could not connect to server", true));
        assert!(!is_host_down_evidence("HTTP error 404 Not Found", false));
    }

    #[test]
    fn certificate_failures_are_recognised() {
        // Lines from the bundled libmpv's curl backend against a self-signed server.
        assert!(is_tls_cert_error("error: SSL peer certificate or SSH remote key was not OK"));
        assert!(is_tls_cert_error("TLS certificate verification failed."));
        // ffmpeg/OpenSSL and Schannel wordings.
        assert!(is_tls_cert_error("error:0A000086:SSL routines::certificate verify failed"));
        assert!(is_tls_cert_error("schannel: SEC_E_UNTRUSTED_ROOT (0x80090325)"));
        for benign in ["HTTP error 404 Not Found", "Opening done: https://example.com/a.ts", "tls: handshake ok", ""] {
            assert!(!is_tls_cert_error(benign), "{benign}");
        }
    }

    #[test]
    fn every_problem_kind_the_player_reports_has_hints() {
        for kind in PROBLEM_KINDS {
            assert!(!problem_hint_long(kind).is_empty(), "{kind}: no long hint");
            assert!(!problem_hint_short(kind).is_empty(), "{kind}: no short hint");
        }
        // Kinds are camelCase string literals in manager.rs (set_problem_telemetry calls, the
        // reconnect kind, busy_kind) and FastFail(..) values here. A new one must be listed in
        // PROBLEM_KINDS, which the loop above then checks for hints (P1-14).
        let literal = regex::Regex::new(r#""([a-z]+[A-Z][A-Za-z]*)""#).unwrap();
        let fast_fail = regex::Regex::new(r#"FastFail\("([A-Za-z]+)"\)"#).unwrap();
        let mut emitted: Vec<String> = literal
            .captures_iter(include_str!("manager.rs"))
            .map(|c| c[1].to_string())
            .filter(|k| k != "camelCase")
            .collect();
        emitted.extend(fast_fail.captures_iter(include_str!("resilience.rs")).map(|c| c[1].to_string()));
        assert!(emitted.len() >= 6, "the scan found too few kinds: {emitted:?}");
        for kind in emitted {
            assert!(PROBLEM_KINDS.contains(&kind.as_str()), "{kind} is reported but not in PROBLEM_KINDS");
        }
    }

    #[test]
    fn reconnect_budget_is_six_attempts_capped_at_30_s() {
        let delays: Vec<u64> = (1..=6).map(|a| reconnect_delay_sec(a).unwrap()).collect();
        assert_eq!(delays, vec![2, 4, 8, 16, 30, 30]);
        assert_eq!(delays.iter().sum::<u64>(), 90);
        assert_eq!(reconnect_delay_sec(0), None);
        assert_eq!(reconnect_delay_sec(7), None);
        assert!(should_reconnect(true, true));
        assert!(!should_reconnect(false, true), "a first-load failure is terminal");
        assert!(!should_reconnect(true, false));
    }

    #[test]
    fn premature_vod_eof() {
        assert!(vod_eof_is_premature(300.0, 600.0));
        assert!(!vod_eof_is_premature(590.0, 600.0));
        assert!(!vod_eof_is_premature(300.0, 0.0), "unknown duration: trust the EOF");
        assert!(!vod_eof_is_premature(-1.0, 600.0));
    }

    #[test]
    fn busy_slot_decision_for_404_410_and_free_slots() {
        assert_eq!(decide_busy_slot_retry(404, "", false, false, 0, 0, 0), SlotRetryDecision::FastFail("channelRefused"));
        assert_eq!(decide_busy_slot_retry(410, "free", false, true, 0, 0, 0), SlotRetryDecision::FastFail("channelRefused"));
        assert_eq!(decide_busy_slot_retry(401, "free", false, false, 0, 0, 0), SlotRetryDecision::FastFail("loginRejected"));
        assert_eq!(decide_busy_slot_retry(403, "loginRejected", false, false, 0, 0, 0), SlotRetryDecision::FastFail("loginRejected"));
        assert!(matches!(decide_busy_slot_retry(403, "connectionLimit", false, false, 0, 0, 0), SlotRetryDecision::RetryAfterSec { .. }));
    }

    #[test]
    fn problem_hints_spec_cases() {
        let cases = [
            (
                "loginRejected",
                "Check the username and password in Settings → Account & URLs",
                "check the login in Account & URLs",
            ),
            (
                "inactive",
                "Your plan may have expired: check with your provider",
                "plan may have expired",
            ),
            (
                "connectionLimit",
                "Another device may be using your plan: stop it, then try again",
                "another device is using your plan",
            ),
            (
                "channelRefused",
                "Your account works: try another channel",
                "try another channel",
            ),
            (
                "noSignal",
                "This channel may be off air: try another channel",
                "try another channel",
            ),
            (
                "unreachable",
                "Check the internet connection, then the server address in Settings → Account & URLs",
                "check the internet connection",
            ),
            (
                "unplayable",
                "Try another Playback Mode in Settings, or another channel",
                "try another Playback Mode",
            ),
            ("unknownKind", "", ""),
            ("", "", ""),
        ];

        for (kind, expected_long, expected_short) in cases {
            assert_eq!(problem_hint_long(kind), expected_long, "long for {kind}");
            assert_eq!(problem_hint_short(kind), expected_short, "short for {kind}");
        }

        assert_eq!(
            with_problem_hint("Stream failed", "noSignal"),
            "Stream failed — This channel may be off air: try another channel"
        );
        assert_eq!(with_problem_hint("Stream failed", "unknown"), "Stream failed");
        assert_eq!(
            with_problem_hint("", "inactive"),
            "Your plan may have expired: check with your provider"
        );
    }

    #[test]
    fn stream_info_codec_spec_cases() {
        let cases = [
            ("avc1.640028", true, "H.264"),
            ("video/avc", true, "H.264"),
            ("H264", true, "H.264"),
            ("hev1.1.6.L120.90", true, "H.265"),
            ("HEVC", true, "H.265"),
            ("video/mpeg2", true, "MPEG-2"),
            ("MPEG2", true, "MPEG-2"),
            ("vp09.00.10.08", true, "VP9"),
            ("av01.0.05M.08", true, "AV1"),
            ("mp4a.40.2", false, "AAC"),
            ("audio/mp4a-latm", false, "AAC"),
            ("AC3", false, "Dolby Digital"),
            ("ec-3", false, "Dolby Digital Plus"),
            ("audio/eac3", false, "Dolby Digital Plus"),
            ("DTS", false, "DTS"),
            ("audio/mpeg", false, "MPEG audio"),
            ("opus", false, "Opus"),
            ("xyz9", true, "XYZ9"),
            ("", false, ""),
        ];
        for (raw, is_video, expected) in cases {
            assert_eq!(
                format_codec_name(raw, is_video),
                expected,
                "codec {raw} (video={is_video})"
            );
        }
    }

    #[test]
    fn stream_info_line_spec_cases() {
        assert_eq!(
            format_stream_info_lines(&StreamInfoInput {
                width: 1920,
                height: 1080,
                fps: 59.94,
                video_codec: "avc1.640028".into(),
                video_bitrate: 6_200_000,
                audio_codec: "mp4a.40.2".into(),
                channels: 2,
                bandwidth: 12_400_000,
                dropped: 3,
            }),
            vec![
                "Video: 1920×1080 · 59.94 fps · H.264 · 6.2 Mbps",
                "Audio: AAC · stereo",
                "Network: 12.4 Mbps · dropped 3 frames",
            ]
        );

        assert_eq!(
            format_stream_info_lines(&StreamInfoInput {
                width: 1280,
                height: 720,
                fps: 50.0,
                video_codec: "HEVC".into(),
                video_bitrate: 850_000,
                audio_codec: "AC3".into(),
                channels: 6,
                bandwidth: 0,
                dropped: 0,
            }),
            vec![
                "Video: 1280×720 · 50 fps · H.265 · 850 kbps",
                "Audio: Dolby Digital · 5.1",
            ]
        );

        assert_eq!(
            format_stream_info_lines(&StreamInfoInput {
                width: 0,
                height: 0,
                fps: 0.0,
                video_codec: String::new(),
                video_bitrate: 0,
                audio_codec: "audio/eac3".into(),
                channels: 8,
                bandwidth: 3_000_000,
                dropped: 1,
            }),
            vec![
                "Audio: Dolby Digital Plus · 7.1",
                "Network: 3.0 Mbps · dropped 1 frame",
            ]
        );

        assert_eq!(
            format_stream_info_lines(&StreamInfoInput {
                width: 720,
                height: 576,
                fps: 25.0,
                video_codec: "MPEG2".into(),
                video_bitrate: 0,
                audio_codec: String::new(),
                channels: 1,
                bandwidth: 0,
                dropped: 0,
            }),
            vec!["Video: 720×576 · 25 fps · MPEG-2", "Audio: mono"]
        );

        assert_eq!(
            format_stream_info_lines(&StreamInfoInput::default()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn channel_memory_spec_cases() {
        // Case 1: a choice is remembered for its channel only
        let mut m1 = ChannelMemory::default();
        m1.remember("ch1", "audio", "spa");
        assert_eq!(m1.value("ch1", "audio", "eng"), "spa");
        assert_eq!(m1.value("ch2", "audio", "eng"), "eng");

        // Case 2: fields are kept apart; a later choice replaces an earlier one
        let mut m2 = ChannelMemory::default();
        m2.remember("ch1", "audio", "spa");
        m2.remember("ch1", "text", "off");
        m2.remember("ch1", "audio", "fre");
        assert_eq!(m2.value("ch1", "audio", "eng"), "fre");
        assert_eq!(m2.value("ch1", "text", "eng"), "off");
        assert_eq!(m2.value("ch1", "shape", "fit"), "fit");

        // Case 3: the newest channel comes first
        let mut m3 = ChannelMemory::default();
        m3.remember("a", "audio", "x");
        m3.remember("b", "audio", "y");
        m3.remember("a", "shape", "zoom");
        assert_eq!(m3.keys(), vec!["a", "b"]);

        // Case 4: an empty key or value is ignored
        let mut m4 = ChannelMemory::default();
        m4.remember("", "audio", "spa");
        m4.remember("ch1", "audio", "");
        m4.remember("ch1", "", "spa");
        assert!(m4.keys().is_empty());

        // Encode/decode roundtrip
        let encoded = m3.encode();
        let decoded = ChannelMemory::decode(&encoded);
        assert_eq!(decoded.keys(), vec!["a", "b"]);
        assert_eq!(decoded.value("a", "shape", "fit"), "zoom");

        // capCase: 201 items -> c200 kept newest, c0 dropped oldest
        let mut m_cap = ChannelMemory::default();
        for i in 0..201 {
            m_cap.remember(&format!("c{i}"), "audio", "eng");
        }
        let keys = m_cap.keys();
        assert_eq!(keys.len(), CHANNEL_MEMORY_MAX);
        assert_eq!(keys[0], "c200");
        assert!(!keys.contains(&"c0"));
    }

    #[test]
    fn busy_slot_retry_ladder_cases() {
        assert_eq!(
            decide_busy_slot_retry(200, "loginRejected", false, false, 0, 0, 0),
            SlotRetryDecision::FastFail("loginRejected")
        );
        assert_eq!(
            decide_busy_slot_retry(200, "inactive", false, false, 0, 0, 0),
            SlotRetryDecision::FastFail("inactive")
        );
        assert_eq!(
            decide_busy_slot_retry(401, "", false, false, 0, 0, 0),
            SlotRetryDecision::FastFail("loginRejected")
        );
        assert_eq!(
            decide_busy_slot_retry(404, "", false, false, 0, 0, 0),
            SlotRetryDecision::FastFail("channelRefused")
        );
        assert_eq!(
            decide_busy_slot_retry(500, "", false, false, 2, 0, 0),
            SlotRetryDecision::FastFail("channelRefused")
        );

        // Normal ladder: 3, 6, 10, 15, then Exhausted
        for (i, &expected_delay) in BUSY_SLOT_DELAYS_SEC.iter().enumerate() {
            assert_eq!(
                decide_busy_slot_retry(403, "connectionLimit", false, false, 0, i as u32, 0),
                SlotRetryDecision::RetryAfterSec {
                    delay_sec: expected_delay,
                    is_reconnecting: false
                }
            );
        }
        assert_eq!(
            decide_busy_slot_retry(403, "connectionLimit", false, false, 0, 4, 0),
            SlotRetryDecision::Exhausted
        );

        // Own stream release window: at least 20s, up to 480s
        assert_eq!(
            decide_busy_slot_retry(403, "connectionLimit", true, true, 0, 0, 10),
            SlotRetryDecision::RetryAfterSec {
                delay_sec: OWN_STREAM_RETRY_MIN_SEC,
                is_reconnecting: true
            }
        );
        assert_eq!(
            decide_busy_slot_retry(
                403,
                "connectionLimit",
                true,
                true,
                0,
                3,
                OWN_STREAM_RELEASE_SEC
            ),
            SlotRetryDecision::Exhausted
        );
    }

    #[test]
    fn mpv_log_http_status_parsing() {
        assert_eq!(
            parse_http_status_from_mpv_log("[ffmpeg] HTTP error 403 Forbidden"),
            Some(403)
        );
        assert_eq!(
            parse_http_status_from_mpv_log("Server returned 401 Unauthorized"),
            Some(401)
        );
        assert_eq!(
            parse_http_status_from_mpv_log("HTTP/1.1 503 Service Unavailable"),
            Some(503)
        );
        assert_eq!(
            parse_http_status_from_mpv_log("status code 429 too many requests"),
            Some(429)
        );
        assert_eq!(
            parse_http_status_from_mpv_log("Server returned 5XX Server Error"),
            None
        );
        assert_eq!(parse_http_status_from_mpv_log("EOF reached"), None);
    }

    #[test]
    fn auto_format_url_resolution() {
        let ts = "http://host/live/u/p/1.ts";
        let hls = "http://host/live/u/p/1.m3u8";

        assert_eq!(resolve_auto_format_url("auto", false, 0, ts, hls), hls);
        assert_eq!(resolve_auto_format_url("auto", false, 1, ts, hls), ts);
        assert_eq!(resolve_auto_format_url("ts", false, 0, ts, hls), ts);
        assert_eq!(resolve_auto_format_url("ts", false, 1, ts, hls), hls);
        assert_eq!(resolve_auto_format_url("m3u8", false, 0, ts, hls), hls);
        assert_eq!(resolve_auto_format_url("m3u8", false, 1, ts, hls), ts);
        assert_eq!(resolve_auto_format_url("ts", true, 0, ts, hls), hls);
        // P1-11: once a channel falls back to HLS for audio, every format and retry stays on HLS
        for fmt in ["ts", "m3u8", "auto"] {
            for retry in [0, 1, 5] {
                assert_eq!(resolve_auto_format_url(fmt, true, retry, ts, hls), hls, "{fmt} retry {retry}");
            }
        }
        assert_eq!(resolve_auto_format_url("auto", false, 5, ts, hls), ts);
        assert_eq!(resolve_auto_format_url("ts", true, 1, ts, ""), ts, "no HLS URL: fall back to TS");
        assert_eq!(resolve_auto_format_url("auto", false, 0, ts, ""), ts);
    }
}
