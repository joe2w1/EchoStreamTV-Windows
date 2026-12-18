//! One HTTP transfer of a download into its `.part` file (P4-11), after IPTVnator's
//! `download-transfer.ts`, `download-overlap.ts` and `download-resume-validation.ts`.
//!
//! A resumed transfer asks for `Range: bytes=<offset - overlap>-`: the first `overlap` bytes
//! (256 KiB, or the whole partial if shorter) must match the end of the partial before anything
//! is appended. That proves the server is still sending the same file, with or without an ETag
//! or Last-Modified validator; when there is one it also goes in `If-Range`. A server that
//! answers 200 (Range ignored, or the validator no longer matches) restarts the file from byte
//! zero over the same `.part`.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE, REFERER, USER_AGENT};

use crate::recording::disk_writer::RecordingWriter;

/// Bytes re-requested before the end of a partial and compared with it.
pub const OVERLAP_BYTES: u64 = 256 * 1024;
/// No byte of the body for this long ends the attempt.
pub const INACTIVITY: Duration = Duration::from_secs(30);
/// Waiting for the response headers.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Free space kept on the drive.
pub const FREE_FLOOR_BYTES: u64 = 1 << 30;
/// The start of a file from byte zero, checked before anything is written (`media_head_problem`).
pub const HEAD_CHECK_BYTES: usize = 3 * TS_PACKET;
const TS_PACKET: usize = 188;

/// Why the first bytes of a download from byte zero are not the video (Sprint 13; downloads were
/// checked only by their overlaps and length before): a web page, a JSON or XML message, or an
/// HLS playlist sent with HTTP 200 instead of the file, or, for an MPEG-TS URL (`expect_ts`),
/// no packet structure (a 0x47 sync byte every 188 bytes from some offset in the first packet).
pub fn media_head_problem(head: &[u8], expect_ts: bool) -> Option<String> {
    let text = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
    let first = text.iter().position(|b| !b.is_ascii_whitespace()).map(|i| &text[i..]).unwrap_or(&[]);
    if first.starts_with(b"#EXTM3U") {
        return Some("the server sent an HLS playlist, which can't be downloaded as one file".into());
    }
    if first.starts_with(b"<") || first.starts_with(b"{") || first.starts_with(b"[{") {
        return Some("the server sent a web page or a message instead of the video".into());
    }
    if expect_ts && head.len() >= HEAD_CHECK_BYTES {
        let synced = (0..TS_PACKET).any(|o| (0..3).all(|k| head.get(o + k * TS_PACKET) == Some(&0x47)));
        if !synced {
            return Some("the server's data is not an MPEG-TS stream".into());
        }
    }
    None
}

/// Whether `url`'s path names an MPEG-TS file.
pub fn url_is_ts(url: &str) -> bool {
    url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase().ends_with(".ts")
}

/// The URL and headers of a download, resolved again for every attempt.
#[derive(Clone, Default)]
pub struct Resolved {
    pub url: String,
    pub user_agent: String,
    pub referrer: String,
    pub extra_headers: Vec<(String, String)>,
    pub allow_insecure_tls: bool,
}

/// What a response to a request from `offset` lets the transfer do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Append from `offset` after `verify` bytes that must match the partial's end.
    Append { verify: u64 },
    /// The body starts at byte zero: drop the partial and write this body.
    FromZero,
    /// The partial is already the whole file.
    Complete,
    /// The answer doesn't fit the partial: drop it and ask again from zero.
    Restart(String),
    /// The provider refuses the file.
    Refused(u16),
    /// A temporary answer: try again later.
    Retry(u16),
}

/// The start of `Content-Range: bytes <start>-<end>/<total>`.
pub fn content_range_start(v: &str) -> Option<u64> {
    let rest = v.trim().strip_prefix("bytes")?.trim_start();
    rest.split('-').next()?.trim().parse().ok()
}

/// The total of `Content-Range: bytes <a>-<b>/<total>` or `bytes */<total>`; `None` for `/*`.
pub fn content_range_total(v: &str) -> Option<u64> {
    v.rsplit('/').next()?.trim().parse().ok()
}

pub fn plan_response(offset: u64, range_start: u64, status: u16, content_range: Option<&str>) -> Plan {
    match status {
        200 if offset == 0 => Plan::Append { verify: 0 },
        200 => Plan::FromZero,
        206 => match content_range.and_then(content_range_start) {
            Some(s) if s == range_start => Plan::Append { verify: offset - range_start },
            Some(0) if offset == 0 => Plan::Append { verify: 0 },
            _ => Plan::Restart("the server sent another part of the file than asked".into()),
        },
        416 if offset > 0 => match content_range.and_then(content_range_total) {
            Some(total) if total == offset => Plan::Complete,
            _ => Plan::Restart("the server's file no longer matches the partial".into()),
        },
        408 | 425 | 429 | 500..=599 => Plan::Retry(status),
        _ => Plan::Refused(status),
    }
}

/// The whole file's size from a response that starts at `start`.
pub fn total_bytes(status: u16, start: u64, content_range: Option<&str>, content_length: Option<u64>) -> Option<u64> {
    if let Some(cr) = content_range {
        return content_range_total(cr);
    }
    match status {
        200 => content_length,
        _ => content_length.map(|l| start + l),
    }
}

/// A strong validator for `If-Range`: an ETag that isn't weak, else Last-Modified.
pub fn validator_of(headers: &HeaderMap) -> String {
    let etag = headers.get(ETAG).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !etag.is_empty() && !etag.starts_with("W/") {
        return etag.to_string();
    }
    headers.get(LAST_MODIFIED).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

/// How an attempt ended.
#[derive(Debug)]
pub enum Outcome {
    Complete { bytes: u64 },
    /// Paused, canceled or the app closing.
    Stopped,
    /// The partial was dropped; ask again from zero at once.
    Restart(String),
    /// Try again after a delay; `streamed` is how long data came in before it stopped.
    Retry { reason: String, streamed: Duration },
    LowSpace,
    Fatal(String),
}

/// Live numbers of a transfer, shared with the progress events.
pub trait Progress: Send + Sync {
    fn set_bytes(&self, bytes: u64);
    fn set_total(&self, total: u64);
    /// True once the transfer is asked to stop.
    fn stopping(&self) -> bool;
    /// Resolves once the transfer is asked to stop.
    fn stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
}

pub fn build_client(allow_insecure_tls: bool) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .danger_accept_invalid_certs(allow_insecure_tls)
        // The body is compared and counted byte for byte: no transparent decompression.
        .no_gzip()
        .no_deflate()
        .build()
        .unwrap_or_default()
}

fn request_headers(r: &Resolved, offset: u64, range_start: u64, validator: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    if !r.user_agent.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&r.user_agent) {
            h.insert(USER_AGENT, v);
        }
    }
    if !r.referrer.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&r.referrer) {
            h.insert(REFERER, v);
        }
    }
    for (k, v) in &r.extra_headers {
        if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            h.insert(k, v);
        }
    }
    if offset > 0 {
        if let Ok(v) = HeaderValue::from_str(&format!("bytes={range_start}-")) {
            h.insert(RANGE, v);
        }
        if !validator.is_empty() {
            if let Ok(v) = HeaderValue::from_str(validator) {
                h.insert(IF_RANGE, v);
            }
        }
    }
    h
}

/// The error of a request without its URL, which can carry credentials.
pub fn short_error(e: reqwest::Error) -> String {
    let kind = if e.is_connect() {
        "could not connect"
    } else if e.is_timeout() {
        "timed out"
    } else if e.is_body() || e.is_decode() {
        "the connection broke"
    } else {
        "the request failed"
    };
    let cause = std::error::Error::source(&e).map(|c| c.to_string()).unwrap_or_default();
    if cause.is_empty() {
        kind.to_string()
    } else {
        format!("{kind}: {cause}")
    }
}

fn read_tail(part: &Path, len: u64) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(part)?;
    let size = f.metadata()?.len();
    f.seek(SeekFrom::Start(size - len))?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// What a transfer reports about the response it got, before the body.
pub struct Opened {
    pub total: Option<u64>,
    /// The validator to keep for the next resume, when the response gave one.
    pub validator: Option<String>,
}

/// One attempt: request from the partial's end, check the answer, stream the body into the
/// partial. `on_open` runs once the response is accepted; `on_flushed(bytes)` runs on the
/// writer's thread after a flush, at most every 5 s.
pub async fn transfer_once<O, F>(
    resolved: &Resolved,
    part: &Path,
    validator: &str,
    progress: &dyn Progress,
    on_open: O,
    on_flushed: F,
) -> Outcome
where
    O: FnOnce(&Opened),
    F: FnMut(u64) + Send + 'static,
{
    let offset = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    let overlap = offset.min(OVERLAP_BYTES);
    let range_start = offset - overlap;
    let client = build_client(resolved.allow_insecure_tls);
    let headers = request_headers(resolved, offset, range_start, validator);
    let send = client.get(&resolved.url).headers(headers).send();
    let resp = tokio::select! {
        _ = progress.stopped() => return Outcome::Stopped,
        r = tokio::time::timeout(RESPONSE_TIMEOUT, send) => r,
    };
    let mut resp = match resp {
        Err(_) => return Outcome::Retry { reason: "the server did not answer within 30 s".into(), streamed: Duration::ZERO },
        Ok(Err(e)) => return Outcome::Retry { reason: short_error(e), streamed: Duration::ZERO },
        Ok(Ok(r)) => r,
    };
    let status = resp.status().as_u16();
    let content_type = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    if resp.status().is_success() && content_type.contains("mpegurl") {
        return Outcome::Fatal("the stream is an HLS playlist, which can't be downloaded as one file".into());
    }
    let cr = resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).map(str::to_string);
    let cl = resp.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
    let plan = plan_response(offset, range_start, status, cr.as_deref());
    let (start, verify) = match plan {
        Plan::Append { verify } => (offset, verify),
        Plan::FromZero => (0, 0),
        Plan::Complete => {
            progress.set_bytes(offset);
            progress.set_total(offset);
            return Outcome::Complete { bytes: offset };
        }
        Plan::Restart(why) => {
            let _ = std::fs::remove_file(part);
            return Outcome::Restart(why);
        }
        Plan::Refused(s) => return Outcome::Fatal(format!("the provider refused the download (HTTP {s})")),
        Plan::Retry(s) => return Outcome::Retry { reason: format!("the server answered HTTP {s}"), streamed: Duration::ZERO },
    };
    let body_start = if verify > 0 { range_start } else { start };
    let total = total_bytes(status, body_start, cr.as_deref(), cl);
    let fresh_validator = validator_of(resp.headers());
    on_open(&Opened {
        total,
        validator: (!fresh_validator.is_empty()).then_some(fresh_validator),
    });
    if let Some(t) = total {
        progress.set_total(t);
        if t < start {
            let _ = std::fs::remove_file(part);
            return Outcome::Restart("the server's file is now smaller than the partial".into());
        }
        let need = t - start;
        let dir = part.parent().unwrap_or(Path::new("."));
        let free = crate::recording::recorder::free_space_bytes(dir);
        if free < need.saturating_add(FREE_FLOOR_BYTES) {
            return Outcome::Fatal(format!(
                "not enough disk space: {} more needed and 1 GB kept free, {} free",
                human(need),
                human(free)
            ));
        }
    }

    let expected = if verify > 0 {
        match read_tail(part, verify) {
            Ok(b) => b,
            Err(e) => return Outcome::Fatal(format!("could not read the partial file: {e}")),
        }
    } else {
        Vec::new()
    };
    if start == 0 {
        let _ = std::fs::remove_file(part);
    }
    let writer = match RecordingWriter::open(PathBuf::from(part), start, FREE_FLOOR_BYTES, on_flushed).await {
        Ok(w) => w,
        Err(e) => return Outcome::Fatal(format!("could not open the file: {e}")),
    };

    let mut verified = 0u64;
    let mut bytes = start;
    progress.set_bytes(bytes);
    let mut first_at: Option<Instant> = None;
    let mut end: Option<Outcome> = None;
    let mut eof = false;
    // From byte zero, the first bytes are held until `media_head_problem` has seen enough.
    let expect_ts = url_is_ts(&resolved.url);
    let mut head: Option<Vec<u8>> = (start == 0).then(Vec::new);
    loop {
        let next = tokio::select! {
            _ = progress.stopped() => { end = Some(Outcome::Stopped); break; }
            r = tokio::time::timeout(INACTIVITY, resp.chunk()) => r,
        };
        let mut chunk: Bytes = match next {
            Err(_) => {
                end = Some(Outcome::Retry { reason: "no data for 30 s".into(), streamed: first_at.map(|t| t.elapsed()).unwrap_or_default() });
                break;
            }
            Ok(Err(e)) => {
                end = Some(Outcome::Retry { reason: short_error(e), streamed: first_at.map(|t| t.elapsed()).unwrap_or_default() });
                break;
            }
            Ok(Ok(None)) => {
                eof = true;
                break;
            }
            Ok(Ok(Some(c))) => c,
        };
        first_at.get_or_insert_with(Instant::now);
        if verified < verify {
            let n = (verify - verified).min(chunk.len() as u64) as usize;
            let want = &expected[verified as usize..verified as usize + n];
            if &chunk[..n] != want {
                end = Some(Outcome::Restart("the server's file no longer matches the partial".into()));
                break;
            }
            verified += n as u64;
            chunk = chunk.slice(n..);
            if chunk.is_empty() {
                continue;
            }
        }
        if let Some(h) = head.as_mut() {
            h.extend_from_slice(&chunk);
            if h.len() < HEAD_CHECK_BYTES {
                continue;
            }
            if let Some(why) = media_head_problem(h, expect_ts) {
                end = Some(Outcome::Fatal(why));
                break;
            }
            chunk = Bytes::from(head.take().unwrap_or_default());
        }
        bytes += chunk.len() as u64;
        if let Some(t) = total {
            if bytes > t {
                end = Some(Outcome::Fatal("the server sent more data than it announced".into()));
                break;
            }
        }
        if !writer.write(chunk).await {
            break;
        }
        progress.set_bytes(bytes);
        if writer.low_space() {
            end = Some(Outcome::LowSpace);
            break;
        }
    }
    // A body shorter than the check: judged on what came.
    if let (true, Some(h)) = (eof, head.take()) {
        match media_head_problem(&h, expect_ts) {
            Some(why) => end = Some(Outcome::Fatal(why)),
            None if !h.is_empty() => {
                bytes += h.len() as u64;
                if writer.write(Bytes::from(h)).await {
                    progress.set_bytes(bytes);
                }
            }
            None => {}
        }
    }
    let write_failed = writer.failed();
    let write_error = writer.error();
    let written = writer.finish().await;
    if write_failed {
        return Outcome::Fatal(format!("could not write the file: {write_error}"));
    }
    if let Some(Outcome::Restart(why)) = end {
        let _ = std::fs::remove_file(part);
        return Outcome::Restart(why);
    }
    if let Some(o) = end {
        return o;
    }
    debug_assert!(eof);
    if verified < verify {
        return Outcome::Retry { reason: "the connection ended early".into(), streamed: Duration::ZERO };
    }
    match total {
        Some(t) if written < t => Outcome::Retry {
            reason: format!("the transfer ended at {} of {}", human(written), human(t)),
            streamed: first_at.map(|t| t.elapsed()).unwrap_or_default(),
        },
        _ => Outcome::Complete { bytes: written },
    }
}

pub fn human(bytes: u64) -> String {
    const GB: f64 = (1u64 << 30) as f64;
    const MB: f64 = (1u64 << 20) as f64;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

/// Moves the finished partial to `wanted`, or to `name (1).ext`, `name (2).ext`... when a file
/// is already there: an existing file is never replaced. A hard link is made first, which fails
/// when the name is taken; drives without hard links use a check and a rename.
pub fn finalize(part: &Path, wanted: &Path) -> std::io::Result<PathBuf> {
    for n in 0..1000u32 {
        let candidate = numbered(wanted, n);
        match std::fs::hard_link(part, &candidate) {
            Ok(()) => {
                std::fs::remove_file(part)?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                if candidate.exists() {
                    continue;
                }
                std::fs::rename(part, &candidate)?;
                return Ok(candidate);
            }
        }
    }
    Err(std::io::Error::other("no free file name"))
}

fn numbered(path: &Path, n: u32) -> PathBuf {
    if n == 0 {
        return path.to_path_buf();
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let name = match path.extension() {
        Some(ext) => format!("{stem} ({n}).{}", ext.to_string_lossy()),
        None => format!("{stem} ({n})"),
    };
    path.with_file_name(name)
}

/// A Windows-safe file name for `title`.
pub fn file_name_for(title: &str, ext: &str) -> String {
    let mut name: String = title
        .chars()
        .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    name = name.trim_matches(|c| c == '.' || c == ' ').to_string();
    if name.chars().count() > 120 {
        name = name.chars().take(120).collect::<String>().trim_end().to_string();
    }
    if name.is_empty() {
        name = "Download".into();
    }
    let upper = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&upper.as_str())
        || ((upper.starts_with("COM") || upper.starts_with("LPT")) && upper.len() == 4 && upper.as_bytes()[3].is_ascii_digit());
    if reserved {
        name = format!("_{name}");
    }
    let ext = clean_ext(ext);
    format!("{name}.{ext}")
}

pub fn clean_ext(ext: &str) -> String {
    let e = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if !e.is_empty() && e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()) {
        e
    } else {
        "mp4".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resume_appends_only_from_the_range_asked() {
        let (off, start) = (1_000_000, 1_000_000 - OVERLAP_BYTES);
        assert_eq!(
            plan_response(off, start, 206, Some(&format!("bytes {start}-1999999/2000000"))),
            Plan::Append { verify: OVERLAP_BYTES }
        );
        assert!(matches!(plan_response(off, start, 206, Some("bytes 0-1999999/2000000")), Plan::Restart(_)));
        assert!(matches!(plan_response(off, start, 206, None), Plan::Restart(_)));
        // Range ignored, or If-Range found another file: start over with this body.
        assert_eq!(plan_response(off, start, 200, None), Plan::FromZero);
        assert_eq!(plan_response(0, 0, 200, None), Plan::Append { verify: 0 });
        // A partial that is already the whole file.
        assert_eq!(plan_response(off, start, 416, Some("bytes */1000000")), Plan::Complete);
        assert!(matches!(plan_response(off, start, 416, Some("bytes */900000")), Plan::Restart(_)));
        assert_eq!(plan_response(off, start, 404, None), Plan::Refused(404));
        assert_eq!(plan_response(off, start, 503, None), Plan::Retry(503));
        assert_eq!(plan_response(off, start, 429, None), Plan::Retry(429));
    }

    #[test]
    fn the_total_comes_from_content_range_or_length() {
        assert_eq!(total_bytes(206, 500, Some("bytes 500-999/1000"), Some(500)), Some(1000));
        assert_eq!(total_bytes(206, 500, Some("bytes 500-999/*"), Some(500)), None);
        assert_eq!(total_bytes(200, 0, None, Some(1000)), Some(1000));
        assert_eq!(total_bytes(206, 500, None, Some(500)), Some(1000));
        assert_eq!(total_bytes(200, 0, None, None), None);
    }

    #[test]
    fn weak_etags_are_not_used_for_if_range() {
        let mut h = HeaderMap::new();
        h.insert(ETAG, HeaderValue::from_static("W/\"abc\""));
        h.insert(LAST_MODIFIED, HeaderValue::from_static("Tue, 15 Dec 2026 10:00:00 GMT"));
        assert_eq!(validator_of(&h), "Tue, 15 Dec 2026 10:00:00 GMT");
        h.insert(ETAG, HeaderValue::from_static("\"abc\""));
        assert_eq!(validator_of(&h), "\"abc\"");
    }

    #[test]
    fn file_names_are_safe_on_windows() {
        assert_eq!(file_name_for("Movie: Part 1/2 <cut>?", "MKV"), "Movie Part 1 2 cut.mkv");
        assert_eq!(file_name_for("  ..  ", "mp4"), "Download.mp4");
        assert_eq!(file_name_for("CON", "mp4"), "_CON.mp4");
        assert_eq!(file_name_for("com1.part", "mp4"), "_com1.part.mp4");
        assert_eq!(file_name_for("Film", "../exe"), "Film.mp4");
        assert_eq!(file_name_for("a\u{7}b", "ts"), "a b.ts");
    }

    #[test]
    fn finishing_never_replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let wanted = dir.path().join("Film.mkv");
        std::fs::write(&wanted, b"the user's own file").unwrap();
        let part = dir.path().join("x.part");
        std::fs::write(&part, b"download").unwrap();
        let got = finalize(&part, &wanted).unwrap();
        assert_eq!(got, dir.path().join("Film (1).mkv"));
        assert_eq!(std::fs::read(&wanted).unwrap(), b"the user's own file");
        assert_eq!(std::fs::read(&got).unwrap(), b"download");
        assert!(!part.exists());
    }

    struct Live {
        stop: tokio::sync::watch::Sender<bool>,
        bytes: std::sync::atomic::AtomicU64,
    }
    impl Progress for Live {
        fn set_bytes(&self, b: u64) {
            self.bytes.store(b, std::sync::atomic::Ordering::Relaxed);
        }
        fn set_total(&self, _: u64) {}
        fn stopping(&self) -> bool {
            *self.stop.borrow()
        }
        fn stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            let mut rx = self.stop.subscribe();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
            })
        }
    }

    /// A server with Range support over `body`, cutting each response after `cut` bytes.
    async fn serve(body: Vec<u8>, cut: Option<usize>, etag: Option<&'static str>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://127.0.0.1:{}/f.bin", listener.local_addr().unwrap().port());
        let h = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let range = req.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("range: bytes=").map(|r| r.trim_end_matches('-').parse::<usize>().unwrap()));
                seen.push(req.lines().filter(|l| l.starts_with("Range") || l.starts_with("range") || l.starts_with("if-range") || l.starts_with("If-Range")).collect::<Vec<_>>().join("; "));
                let from = range.unwrap_or(0);
                let mut head = if range.is_some() {
                    format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\nContent-Length: {}\r\n", body.len() - 1, body.len(), body.len() - from)
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n", body.len())
                };
                if let Some(e) = etag {
                    head.push_str(&format!("ETag: {e}\r\n"));
                }
                head.push_str("Connection: close\r\n\r\n");
                s.write_all(head.as_bytes()).await.unwrap();
                let end = match cut {
                    Some(c) if seen.len() == 1 => c,
                    _ => body.len(),
                };
                let _ = s.write_all(&body[from..end.max(from)]).await;
                let _ = s.shutdown().await;
            }
            seen
        });
        (url, h)
    }

    #[tokio::test]
    async fn a_cut_transfer_resumes_after_checking_the_overlap() {
        let body: Vec<u8> = (0..1_500_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let (url, srv) = serve(body.clone(), Some(700_000), Some("\"v1\"")).await;
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("x.part");
        let (stop, _) = tokio::sync::watch::channel(false);
        let live = Live { stop, bytes: Default::default() };
        let r = Resolved { url, ..Default::default() };
        let mut validator = String::new();
        let first = transfer_once(&r, &part, "", &live, |o| validator = o.validator.clone().unwrap_or_default(), |_| {}).await;
        assert!(matches!(first, Outcome::Retry { .. }), "{first:?}");
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 700_000);
        assert_eq!(validator, "\"v1\"");
        let second = transfer_once(&r, &part, &validator, &live, |_| {}, |_| {}).await;
        assert!(matches!(second, Outcome::Complete { bytes: 1_500_000 }), "{second:?}");
        assert_eq!(std::fs::read(&part).unwrap(), body);
        let seen = srv.await.unwrap();
        assert_eq!(seen[0], "");
        assert!(seen[1].contains(&format!("bytes={}-", 700_000 - OVERLAP_BYTES)) && seen[1].contains("\"v1\""), "{}", seen[1]);
    }

    #[test]
    fn the_first_bytes_must_look_like_the_video() {
        let mut ts = Vec::new();
        for i in 0..4u8 {
            ts.push(0x47);
            ts.extend(std::iter::repeat_n(i, TS_PACKET - 1));
        }
        assert_eq!(media_head_problem(&ts, true), None);
        assert_eq!(media_head_problem(&ts[5..], true), None, "a stream cut mid-packet still has the pattern");
        let noise: Vec<u8> = (0..600u32).map(|i| (i * 7 + 1) as u8 | 1).collect();
        assert!(media_head_problem(&noise, true).unwrap().contains("not an MPEG-TS"));
        assert_eq!(media_head_problem(&noise, false), None, "an .mkv or .mp4 is not checked for TS packets");
        assert!(media_head_problem(b"\xEF\xBB\xBF  <!DOCTYPE html><title>Account expired</title>", false).unwrap().contains("web page"));
        assert!(media_head_problem(br#"{"user_info":{"auth":0}}"#, true).unwrap().contains("web page"));
        assert!(media_head_problem(b"#EXTM3U\n#EXT-X-VERSION:3\n", false).unwrap().contains("HLS"));
        assert_eq!(media_head_problem(&ts[..100], true), None, "too short to tell");
        assert!(url_is_ts("http://h.test/timeshift/u/p/60/2026-12-18:09-00/42.ts?x=1"));
        assert!(!url_is_ts("http://h.test/movie/u/p/7.mkv"));
    }

    #[tokio::test]
    async fn a_web_page_sent_instead_of_the_file_is_not_saved() {
        let page = b"<html><body>Your subscription has expired</body></html>".repeat(40);
        let (url, _srv) = serve(page, None, None).await;
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("x.part");
        let (stop, _) = tokio::sync::watch::channel(false);
        let live = Live { stop, bytes: Default::default() };
        let r = Resolved { url, ..Default::default() };
        let out = transfer_once(&r, &part, "", &live, |_| {}, |_| {}).await;
        assert!(matches!(&out, Outcome::Fatal(why) if why.contains("web page")), "{out:?}");
        assert_eq!(std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0), 0, "nothing written");
    }

    #[tokio::test]
    async fn a_changed_file_is_not_appended_to() {
        let old: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
        let new: Vec<u8> = (0..900_000u32).map(|i| (i % 241) as u8).collect();
        let (url, _srv) = serve(new, None, None).await;
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("x.part");
        std::fs::write(&part, &old).unwrap();
        let (stop, _) = tokio::sync::watch::channel(false);
        let live = Live { stop, bytes: Default::default() };
        let r = Resolved { url, ..Default::default() };
        let out = transfer_once(&r, &part, "", &live, |_| {}, |_| {}).await;
        assert!(matches!(out, Outcome::Restart(_)), "{out:?}");
        assert!(!part.exists(), "the partial that didn't match is dropped, nothing appended");
    }
}
