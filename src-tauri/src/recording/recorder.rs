use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, REFERER, USER_AGENT};
use url::Url;

use crate::recording::disk_writer::RecordingWriter;
use crate::recording::live_share::LiveShare;

pub const MIN_START_FREE_BYTES: u64 = 400 * 1024 * 1024;
pub const STOP_FLOOR_BYTES: u64 = 200 * 1024 * 1024;
pub const PRE_PAD_SEC: i64 = 60;
pub const POST_PAD_SEC: i64 = 120;
pub const GAP_MS: i64 = 5_000;
pub const GAP_TOLERANCE_MS: i64 = 45_000;
const RETRY_DELAYS_MS: [u64; 5] = [1500, 3000, 5000, 10_000, 15_000];

/// Runs `fut` unless the recording is stopped first (the flag is polled every 100 ms), so a stop
/// never waits for a stalled read, a segment download or a retry delay (P1-20).
async fn unless_stopped<T>(stop: &AtomicBool, fut: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::select! {
        v = fut => Some(v),
        _ = async {
            while !stop.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        } => None,
    }
}

#[derive(Debug, Clone)]
pub struct RecordResult {
    pub bytes: u64,
    pub gap_ms: i64,
    pub stopped_early: bool,
    pub note: String,
}

#[derive(Debug, Clone, Default)]
pub struct HlsPlaylist {
    pub variants: Vec<(u64, String)>,
    pub media_sequence: u64,
    pub target_duration_s: u64,
    pub segments: Vec<String>,
    /// Per segment: an #EXT-X-DISCONTINUITY comes before it.
    pub discontinuity: Vec<bool>,
    pub ended: bool,
    pub unsupported: Option<String>,
}

impl HlsPlaylist {
    pub fn is_master(&self) -> bool {
        !self.variants.is_empty()
    }

    pub fn best_variant(&self) -> Option<&str> {
        self.variants
            .iter()
            .max_by_key(|(bw, _)| *bw)
            .map(|(_, u)| u.as_str())
    }

    pub fn looks_like_hls(url: &str, content_type: &str) -> bool {
        if content_type.to_ascii_lowercase().contains("mpegurl") {
            return true;
        }
        static HLS_RE: OnceLock<Regex> = OnceLock::new();
        let re = HLS_RE.get_or_init(|| Regex::new(r"(?i)\.m3u8?(\?.*)?$").unwrap());
        re.is_match(url.trim())
    }

    pub fn parse(text: &str, base_url: &str) -> Self {
        static BW_RE: OnceLock<Regex> = OnceLock::new();
        let bw_re = BW_RE.get_or_init(|| Regex::new(r"(?i)BANDWIDTH=(\d+)").unwrap());

        let mut variants = Vec::new();
        let mut segments = Vec::new();
        let mut discontinuity = Vec::new();
        let mut discontinuity_next = false;
        let mut media_sequence = 0u64;
        let mut target_duration_s = 6u64;
        let mut ended = false;
        let mut unsupported: Option<String> = None;
        let mut pending_bw: Option<u64> = None;

        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("#EXT-X-STREAM-INF") {
                let bw = bw_re
                    .captures(line)
                    .and_then(|c| c.get(1))
                    .and_then(|m| m.as_str().parse::<u64>().ok())
                    .unwrap_or(0);
                pending_bw = Some(bw);
            } else if upper.starts_with("#EXT-X-MEDIA-SEQUENCE:") {
                if let Some((_, val)) = line.split_once(':') {
                    media_sequence = val.trim().parse::<u64>().unwrap_or(0);
                }
            } else if upper.starts_with("#EXT-X-TARGETDURATION:") {
                if let Some((_, val)) = line.split_once(':') {
                    target_duration_s = val
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .map(|v| (v as u64).max(1))
                        .unwrap_or(6);
                }
            } else if upper == "#EXT-X-DISCONTINUITY" {
                discontinuity_next = true;
            } else if upper.starts_with("#EXT-X-ENDLIST") {
                ended = true;
            } else if upper.starts_with("#EXT-X-MAP") {
                unsupported =
                    Some("this channel's stream format (fMP4 HLS) can't be recorded".to_string());
            } else if upper.starts_with("#EXT-X-KEY") && !upper.contains("METHOD=NONE") {
                unsupported =
                    Some("this channel's stream is encrypted and can't be recorded".to_string());
            } else if line.starts_with('#') {
                continue;
            } else if let Some(bw) = pending_bw.take() {
                variants.push((bw, Self::resolve(base_url, line)));
            } else {
                segments.push(Self::resolve(base_url, line));
                discontinuity.push(std::mem::take(&mut discontinuity_next));
            }
        }

        Self {
            variants,
            media_sequence,
            target_duration_s,
            segments,
            discontinuity,
            ended,
            unsupported,
        }
    }

    pub fn resolve(base: &str, reference: &str) -> String {
        let cleaned = reference.replace(' ', "%20");
        if let Ok(base_url) = Url::parse(base) {
            if let Ok(joined) = base_url.join(&cleaned) {
                return joined.to_string();
            }
        }
        reference.to_string()
    }
}

#[cfg(windows)]
pub fn free_space_bytes(path: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    // GetDiskFreeSpaceExW takes a directory: given the recording file itself it fails, which used
    // to read as 0 bytes free and stopped every recording at once with "low disk space".
    let existing = path
        .ancestors()
        .find(|p| p.is_dir())
        .unwrap_or_else(|| Path::new("."));
    let wide: Vec<u16> = existing
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut avail: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut avail,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        avail
    } else {
        0
    }
}

#[cfg(not(windows))]
pub fn free_space_bytes(_path: &Path) -> u64 {
    u64::MAX
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn build_headers(
    user_agent: &str,
    referrer: &str,
    extra_headers: &[(String, String)],
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let ua = if user_agent.trim().is_empty() {
        "EchoStreamTV/1.7.0"
    } else {
        user_agent.trim()
    };
    if let Ok(v) = HeaderValue::from_str(ua) {
        headers.insert(USER_AGENT, v);
    }
    if !referrer.trim().is_empty() {
        if let Ok(v) = HeaderValue::from_str(referrer.trim()) {
            headers.insert(REFERER, v);
        }
    }
    for (k, v) in extra_headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            headers.insert(name, val);
        }
    }
    headers
}

/// Shared with a running recording: `stop` ends it; `bytes` is what it has received so far,
/// updated with every chunk, for the 1 Hz progress event (P4-06).
#[derive(Clone, Default)]
pub struct RecordingControl {
    pub stop: Arc<AtomicBool>,
    pub bytes: Arc<AtomicU64>,
}

pub async fn record_stream_to_file<P>(
    rec_id: String,
    url: String,
    user_agent: String,
    referrer: String,
    extra_headers: Vec<(String, String)>,
    file_path: &Path,
    stop_ms: i64,
    already_written: u64,
    ctl: RecordingControl,
    live_share: Arc<LiveShare>,
    on_progress: P,
) -> RecordResult
where
    P: FnMut(u64) + Send + 'static,
{
    // File, free-space probe and progress writes run on the writer's thread (P2-19).
    let writer = match RecordingWriter::open(file_path.to_path_buf(), already_written, STOP_FLOOR_BYTES, on_progress).await {
        Ok(w) => w,
        Err(e) => {
            return RecordResult {
                bytes: already_written,
                gap_ms: 0,
                stopped_early: true,
                note: format!("could not open output file: {e}"),
            };
        }
    };

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_default();

    live_share.open(&rec_id);

    let stop_flag = ctl.stop;
    let live_bytes = ctl.bytes;
    live_bytes.store(already_written, Ordering::Relaxed);
    let mut bytes = already_written;
    let mut gap_ms = 0i64;
    let mut last_data_at = now_ms();
    let mut failures = 0usize;
    let mut note = String::new();
    let mut low_space_stop = false;
    let mut write_failed = false;
    // The HLS playlist said #EXT-X-ENDLIST and every segment was fetched (P4-03).
    let mut stream_ended = false;

    while !stop_flag.load(Ordering::Relaxed) && now_ms() < stop_ms {
        if writer.low_space() {
            low_space_stop = true;
            note = "stopped: low disk space".to_string();
            break;
        }

        let before = bytes;
        let headers = build_headers(&user_agent, &referrer, &extra_headers);
        match unless_stopped(&stop_flag, client.get(&url).headers(headers.clone()).send()).await {
            None => break,
            Some(Ok(mut resp)) => {
                if !resp.status().is_success() {
                    note = format!("the provider refused the stream (HTTP {})", resp.status().as_u16());
                } else {
                    let ct = resp
                        .headers()
                        .get(CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();

                    if HlsPlaylist::looks_like_hls(&url, &ct) {
                        if let Ok(first_text) = resp.text().await {
                            let mut playlist_url = url.clone();
                            let mut list = HlsPlaylist::parse(&first_text, &playlist_url);
                            if let Some(best) = list.best_variant().map(|s| s.to_string()) {
                                playlist_url = best;
                                if let Ok(r2) = client.get(&playlist_url).headers(headers.clone()).send().await {
                                    if let Ok(t2) = r2.text().await {
                                        list = HlsPlaylist::parse(&t2, &playlist_url);
                                    }
                                }
                            }
                            let mut next_seq: Option<u64> = None;
                            while !stop_flag.load(Ordering::Relaxed) && now_ms() < stop_ms {
                                if let Some(ref err_msg) = list.unsupported {
                                    note = err_msg.clone();
                                    break;
                                }
                                if writer.low_space() {
                                    low_space_stop = true;
                                    note = "stopped: low disk space".to_string();
                                    break;
                                }
                                let seg_count = list.segments.len() as u64;
                                if seg_count > 0 {
                                    // A live list starts at its newest segment; a finished one
                                    // (#EXT-X-ENDLIST) from its first, as it is all there (P4-03).
                                    let seq = next_seq.unwrap_or_else(|| {
                                        if list.ended {
                                            list.media_sequence
                                        } else {
                                            list.media_sequence + seg_count.saturating_sub(1)
                                        }
                                    });
                                    let mut cur = seq.max(list.media_sequence);
                                    let last = list.media_sequence + seg_count - 1;
                                    while cur <= last
                                        && !write_failed
                                        && !stop_flag.load(Ordering::Relaxed)
                                        && now_ms() < stop_ms
                                    {
                                        let idx = (cur - list.media_sequence) as usize;
                                        if let Some(seg_url) = list.segments.get(idx) {
                                            if let Some(Ok(mut seg_resp)) = unless_stopped(
                                                &stop_flag,
                                                client.get(seg_url).headers(headers.clone()).send(),
                                            )
                                            .await
                                            {
                                                if seg_resp.status().is_success() {
                                                    while let Some(Ok(Some(chunk))) =
                                                        unless_stopped(&stop_flag, seg_resp.chunk()).await
                                                    {
                                                        if chunk.is_empty() {
                                                            continue;
                                                        }
                                                        live_share.publish(&rec_id, &chunk);
                                                        let len = chunk.len() as u64;
                                                        match unless_stopped(&stop_flag, writer.write(chunk)).await {
                                                            Some(true) => {}
                                                            Some(false) => {
                                                                write_failed = true;
                                                                break;
                                                            }
                                                            None => break,
                                                        }
                                                        let t = now_ms();
                                                        if t - last_data_at > GAP_MS {
                                                            gap_ms += t - last_data_at;
                                                        }
                                                        last_data_at = t;
                                                        bytes += len;
                                                        live_bytes.store(bytes, Ordering::Relaxed);
                                                    }
                                                }
                                            }
                                        }
                                        cur += 1;
                                    }
                                    next_seq = Some(cur);
                                }
                                let fetched_all = seg_count == 0
                                    || next_seq.is_some_and(|n| n >= list.media_sequence + seg_count);
                                if list.ended && fetched_all && !low_space_stop && !write_failed && list.unsupported.is_none() {
                                    stream_ended = true;
                                }
                                if list.ended || low_space_stop || write_failed || list.unsupported.is_some() {
                                    break;
                                }
                                let wait_ms = ((list.target_duration_s * 1000) / 2).clamp(1000, 5000);
                                unless_stopped(&stop_flag, tokio::time::sleep(Duration::from_millis(wait_ms))).await;
                                match unless_stopped(&stop_flag, client.get(&playlist_url).headers(headers.clone()).send()).await {
                                    Some(Ok(r_next)) if r_next.status().is_success() => {
                                        if let Ok(t_next) = r_next.text().await {
                                            list = HlsPlaylist::parse(&t_next, &playlist_url);
                                        } else {
                                            break;
                                        }
                                    }
                                    _ => break,
                                }
                            }
                            // A finished list is done: requesting it again would record it again.
                            if list.unsupported.is_some() || low_space_stop || write_failed || stream_ended {
                                break;
                            }
                        }
                    } else {
                        while !stop_flag.load(Ordering::Relaxed) && now_ms() < stop_ms {
                            if writer.low_space() {
                                low_space_stop = true;
                                note = "stopped: low disk space".to_string();
                                break;
                            }
                            match unless_stopped(&stop_flag, resp.chunk()).await {
                                Some(Ok(Some(chunk))) if !chunk.is_empty() => {
                                    live_share.publish(&rec_id, &chunk);
                                    let len = chunk.len() as u64;
                                    match unless_stopped(&stop_flag, writer.write(chunk)).await {
                                        Some(true) => {}
                                        Some(false) => {
                                            write_failed = true;
                                            break;
                                        }
                                        None => break,
                                    }
                                    let t = now_ms();
                                    if t - last_data_at > GAP_MS {
                                        gap_ms += t - last_data_at;
                                    }
                                    last_data_at = t;
                                    bytes += len;
                                    live_bytes.store(bytes, Ordering::Relaxed);
                                }
                                Some(Ok(Some(_))) => {}
                                _ => break,
                            }
                        }
                    }
                }
            }
            Some(Err(e)) => {
                note = format!("stream dropped ({})", crate::error::describe_reqwest_error(e));
            }
        }

        if bytes > before {
            failures = 0;
        } else {
            failures += 1;
        }

        if stop_flag.load(Ordering::Relaxed) || now_ms() >= stop_ms || low_space_stop || write_failed {
            break;
        }
        let delay = RETRY_DELAYS_MS[failures.min(RETRY_DELAYS_MS.len() - 1)];
        unless_stopped(&stop_flag, tokio::time::sleep(Duration::from_millis(delay))).await;
    }

    if writer.failed() {
        write_failed = true;
        note = format!("disk write error: {}", writer.error());
    }
    // The file's length, not the bytes handed to the writer (P2-19).
    let bytes = writer.finish().await;
    live_share.close(&rec_id);

    // After the stream ended, the rest of the slot is not missing picture (P4-03).
    let end = if stream_ended { last_data_at } else { now_ms().min(stop_ms) };
    if end - last_data_at > GAP_MS {
        gap_ms += end - last_data_at;
    }

    let stopped_early = stop_flag.load(Ordering::Relaxed) || low_space_stop || write_failed;
    let final_note = if stopped_early && note.is_empty() {
        "stopped before the end".to_string()
    } else if bytes == 0 {
        if note.is_empty() {
            "no picture came from the provider".to_string()
        } else {
            note
        }
    } else if gap_ms > GAP_TOLERANCE_MS {
        let mins = (gap_ms + 30_000) / 60_000;
        if note.is_empty() {
            format!("about {mins} min missing")
        } else {
            format!("about {mins} min missing ({note})")
        }
    } else {
        String::new()
    };

    RecordResult {
        bytes,
        gap_ms,
        stopped_early,
        // Stored in recordings.note and shown in the UI (P1-24).
        note: crate::security::log_scrub::scrub_sensitive(&final_note),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn hls_playlist_detection_and_parsing() {
        assert!(HlsPlaylist::looks_like_hls("http://h/live/ch.m3u8?t=1", ""));
        assert!(HlsPlaylist::looks_like_hls(
            "http://h/live/stream",
            "application/vnd.apple.mpegurl"
        ));
        assert!(!HlsPlaylist::looks_like_hls("http://h/live/123.ts", "video/mp2t"));

        let master = concat!(
            "#EXTM3U\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=1500000\n",
            "low/index.m3u8\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=6000000\n",
            "high/index.m3u8\n"
        );
        let parsed_master = HlsPlaylist::parse(master, "http://cdn.example/live/master.m3u8");
        assert!(parsed_master.is_master());
        assert_eq!(
            parsed_master.best_variant(),
            Some("http://cdn.example/live/high/index.m3u8")
        );

        let media = concat!(
            "#EXTM3U\n",
            "#EXT-X-TARGETDURATION:4\n",
            "#EXT-X-MEDIA-SEQUENCE:42\n",
            "#EXT-X-KEY:METHOD=NONE\n",
            "#EXTINF:4.0,\n",
            "seg42.ts\n",
            "#EXTINF:4.0,\n",
            "seg43.ts\n",
            "#EXT-X-ENDLIST\n"
        );
        let parsed_media = HlsPlaylist::parse(media, "http://cdn.example/live/high/index.m3u8");
        assert!(!parsed_media.is_master());
        assert_eq!(parsed_media.media_sequence, 42);
        assert_eq!(parsed_media.target_duration_s, 4);
        assert!(parsed_media.ended);
        assert!(parsed_media.unsupported.is_none());
        assert_eq!(
            parsed_media.segments,
            vec![
                "http://cdn.example/live/high/seg42.ts",
                "http://cdn.example/live/high/seg43.ts",
            ]
        );

        let fmp4 = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\nseg1.m4s\n";
        assert!(HlsPlaylist::parse(fmp4, "http://h/a.m3u8")
            .unsupported
            .is_some());

        let enc = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://h/k\"\n#EXTINF:4.0,\nseg1.ts\n";
        assert!(HlsPlaylist::parse(enc, "http://h/a.m3u8")
            .unsupported
            .is_some());
    }

    #[test]
    fn hls_playlist_notes_discontinuities() {
        let list = HlsPlaylist::parse(
            "#EXTM3U\n#EXT-X-DISCONTINUITY-SEQUENCE:3\n#EXTINF:2,\na.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\nb.ts\n#EXTINF:2,\nc.ts\n",
            "http://h/x/list.m3u8",
        );
        assert_eq!(list.segments.len(), 3);
        assert_eq!(list.discontinuity, vec![false, true, false]);
    }

    #[test]
    fn free_space_bytes_returns_nonzero_for_temp_dir() {
        let tmp = std::env::temp_dir();
        let avail = free_space_bytes(&tmp);
        assert!(avail > 0);
    }

    /// A panel serving a finished HLS list (#EXT-X-ENDLIST) of three segments; counts requests.
    fn endlist_panel() -> (u16, Arc<parking_lot::Mutex<HashMap<String, usize>>>, u64) {
        use std::io::{Read, Write};
        let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = srv.local_addr().unwrap().port();
        let hits = Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let seen = Arc::clone(&hits);
        let sizes = [1_000usize, 2_000, 3_000];
        std::thread::spawn(move || {
            for s in srv.incoming() {
                let Ok(mut s) = s else { continue };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let path = String::from_utf8_lossy(&buf[..n]).split(' ').nth(1).unwrap_or("").to_string();
                *seen.lock().entry(path.clone()).or_insert(0) += 1;
                let (ct, body): (&str, Vec<u8>) = if path == "/vod/list.m3u8" {
                    let list = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5\n\
                                #EXTINF:4.0,\nseg5.ts\n#EXTINF:4.0,\nseg6.ts\n#EXTINF:4.0,\nseg7.ts\n#EXT-X-ENDLIST\n";
                    ("application/vnd.apple.mpegurl", list.as_bytes().to_vec())
                } else if let Some(i) = ["/vod/seg5.ts", "/vod/seg6.ts", "/vod/seg7.ts"].iter().position(|p| *p == path) {
                    ("video/mp2t", vec![0x47u8; sizes[i]])
                } else {
                    let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                    continue;
                };
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&body);
            }
        });
        (port, hits, sizes.iter().sum::<usize>() as u64)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_hls_list_is_recorded_whole_and_once() {
        let (port, hits, total) = endlist_panel();
        let dir = std::env::temp_dir().join(format!("echostream_p403_{}", uuid::Uuid::new_v4().simple()));
        let file = dir.join("rec.ts");
        let t0 = std::time::Instant::now();
        let res = record_stream_to_file(
            "p403".into(),
            format!("http://127.0.0.1:{port}/vod/list.m3u8"),
            String::new(),
            String::new(),
            Vec::new(),
            &file,
            now_ms() + 60_000,
            0,
            RecordingControl::default(),
            LiveShare::new(),
            |_| {},
        )
        .await;
        let took = t0.elapsed();
        let len = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&dir);
        // Every segment from the first, once; the job ends when the list does, not at the
        // scheduled stop a minute later, and the rest of the slot is not reported missing.
        assert_eq!((res.bytes, len), (total, total));
        assert!(took < Duration::from_secs(10), "took {took:?}");
        assert!(!res.stopped_early && res.gap_ms == 0 && res.note.is_empty(), "{res:?}");
        let hits = hits.lock();
        for p in ["/vod/list.m3u8", "/vod/seg5.ts", "/vod/seg6.ts", "/vod/seg7.ts"] {
            assert_eq!(hits.get(p), Some(&1), "{p}: {hits:?}");
        }
    }

    #[test]
    fn free_space_bytes_works_for_an_existing_file_and_a_new_one() {
        let dir = std::env::temp_dir();
        let file = dir.join(format!("echostream-free-space-{}.ts", std::process::id()));
        std::fs::write(&file, b"x").unwrap();
        let on_file = free_space_bytes(&file);
        let _ = std::fs::remove_file(&file);
        assert!(on_file > STOP_FLOOR_BYTES, "free space read through a file path: {on_file}");
        assert!(free_space_bytes(&dir.join("not-yet").join("rec.ts")) > STOP_FLOOR_BYTES);
    }
}
