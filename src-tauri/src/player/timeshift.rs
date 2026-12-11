use std::collections::{HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, REFERER, USER_AGENT};

use crate::recording::live_share::LiveShare;

/// Reads presentation times (PTS, 90 kHz) from MPEG-TS as it passes: the first stream that
/// carries PES headers with a PTS is the clock.
pub struct TsClock {
    carry: [u8; 188],
    carried: usize,
    clock_pid: i32,
    /// The latest PTS seen on the clock stream, unwrapped (90 kHz ticks); -1 before one.
    pub last_pts: i64,
    wraps: i64,
    raw_last: i64,
}

impl TsClock {
    pub const SYNC: u8 = 0x47;
    pub const WRAP: i64 = 1i64 << 33;
    pub const TICKS_PER_MS: i64 = 90;

    pub fn new() -> Self {
        Self {
            carry: [0u8; 188],
            carried: 0,
            clock_pid: -1,
            last_pts: -1,
            wraps: 0,
            raw_last: -1,
        }
    }

    /// Feeds `data`; calls `on_pts(pts, Some(packet_start))` for each new PTS of the clock stream
    /// (with `None` if the packet spanned across the previous buffer boundary).
    pub fn feed<F>(&mut self, data: &[u8], mut on_pts: F)
    where
        F: FnMut(i64, Option<usize>),
    {
        let mut i = 0usize;
        let end = data.len();

        if self.carried > 0 {
            let need = 188 - self.carried;
            if end < need {
                self.carry[self.carried..self.carried + end].copy_from_slice(data);
                self.carried += end;
                return;
            }
            self.carry[self.carried..188].copy_from_slice(&data[..need]);
            self.carried = 0;
            let carry_copy = self.carry;
            self.packet(&carry_copy, None, &mut on_pts);
            i += need;
        }

        while i < end {
            if data[i] != Self::SYNC {
                i += 1;
                continue;
            }
            if end - i < 188 {
                let rem = end - i;
                self.carry[..rem].copy_from_slice(&data[i..end]);
                self.carried = rem;
                return;
            }
            self.packet(&data[i..i + 188], Some(i), &mut on_pts);
            i += 188;
        }
    }

    fn packet<F>(&mut self, b: &[u8], packet_start: Option<usize>, on_pts: &mut F)
    where
        F: FnMut(i64, Option<usize>),
    {
        if b.len() < 188 || b[0] != Self::SYNC {
            return;
        }
        let pusi = (b[1] & 0x40) != 0;
        let pid = (((b[1] & 0x1F) as i32) << 8) | (b[2] as i32);
        let afc = (b[3] >> 4) & 0x03;
        if !pusi || pid == 0 || afc == 0 || afc == 2 {
            return;
        }
        let mut q = 4usize;
        if afc == 3 {
            q += 1 + (b[q] as usize);
        }
        if q + 14 > 188 {
            return;
        }
        // PES start code 00 00 01, then stream id; PTS present when flags say so.
        if b[q] != 0 || b[q + 1] != 0 || b[q + 2] != 1 {
            return;
        }
        let stream_id = b[q + 3];
        if !(0xC0..=0xEF).contains(&stream_id) {
            return;
        }
        if self.clock_pid >= 0 && pid != self.clock_pid {
            return;
        }
        let pts_flag = (b[q + 7] & 0x80) != 0;
        if !pts_flag {
            return;
        }
        let x = q + 9;
        let pts = (((b[x] as i64) & 0x0E) << 29)
            | (((b[x + 1] as i64) & 0xFF) << 22)
            | (((b[x + 2] as i64) & 0xFE) << 14)
            | (((b[x + 3] as i64) & 0xFF) << 7)
            | (((b[x + 4] as i64) & 0xFE) >> 1);
        if self.clock_pid < 0 {
            self.clock_pid = pid;
        }
        // 33-bit wrap (about every 26.5 hours).
        if self.raw_last >= 0 && pts < self.raw_last - Self::WRAP / 2 {
            self.wraps += 1;
        }
        self.raw_last = pts;
        self.last_pts = pts + self.wraps * Self::WRAP;
        on_pts(self.last_pts, packet_start);
    }
}

impl Default for TsClock {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct TimeshiftSegment {
    pub index: u64,
    pub file: PathBuf,
    pub duration_ms: i64,
}

struct BufferInner {
    dir: PathBuf,
    segment_ms: i64,
    window_ms: i64,
    segments: VecDeque<TimeshiftSegment>,
    next_index: u64,
    out: Option<File>,
    current_file: Option<PathBuf>,
    seg_start_pts: i64,
    last_pts: i64,
    clock: TsClock,
    closed: bool,
    discontinuity_next: bool,
    discontinuities: HashSet<u64>,
    skip_until_pts: i64,
}

impl BufferInner {
    fn write(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.out.is_none() {
            let f = self.dir.join(format!("seg{}.ts", self.next_index));
            match File::create(&f) {
                Ok(file) => {
                    self.current_file = Some(f);
                    self.out = Some(file);
                    if self.discontinuity_next {
                        self.discontinuities.insert(self.next_index);
                        self.discontinuity_next = false;
                    }
                }
                Err(_) => {
                    self.closed = true;
                    return;
                }
            }
        }
        if let Some(ref mut file) = self.out {
            if file.write_all(data).is_err() {
                self.closed = true;
            }
        }
    }

    fn finish_segment(&mut self, end_pts: i64) {
        let Some(f) = self.current_file.take() else {
            return;
        };
        if let Some(mut file) = self.out.take() {
            let _ = file.flush();
        }
        let ms = if self.seg_start_pts >= 0 && end_pts > self.seg_start_pts {
            (end_pts - self.seg_start_pts) / TsClock::TICKS_PER_MS
        } else {
            self.segment_ms
        };
        self.segments.push_back(TimeshiftSegment {
            index: self.next_index,
            file: f,
            duration_ms: ms.max(1),
        });
        self.next_index += 1;
        self.seg_start_pts = -1;

        while self.segments.len() > 2 {
            let total: i64 = self.segments.iter().map(|s| s.duration_ms).sum();
            let first_dur = self.segments.front().map(|s| s.duration_ms).unwrap_or(0);
            if total - first_dur > self.window_ms {
                if let Some(old) = self.segments.pop_front() {
                    self.discontinuities.remove(&old.index);
                    let _ = fs::remove_file(&old.file);
                }
            } else {
                break;
            }
        }
    }
}

/// Disk-backed 2s PES-aligned `.ts` segments up to 60 min (`WINDOW_MS = 3_600_000`),
/// served as a local live HLS playlist.
pub struct TimeshiftBuffer {
    inner: Mutex<BufferInner>,
}

impl TimeshiftBuffer {
    pub const SEGMENT_MS: i64 = 2_000;
    pub const WINDOW_MS: i64 = 3_600_000;
    const JUMP_BACK_TICKS: i64 = 90_000;
    const SKIP_WINDOW_TICKS: i64 = 120 * 90_000;
    const JUMP_AHEAD_TICKS: i64 = 10 * 90_000;

    pub fn new(dir: PathBuf) -> std::io::Result<Self> {
        Self::with_config(dir, Self::SEGMENT_MS, Self::WINDOW_MS)
    }

    pub fn with_config(dir: PathBuf, segment_ms: i64, window_ms: i64) -> std::io::Result<Self> {
        fs::create_dir_all(&dir)?;
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(Self {
            inner: Mutex::new(BufferInner {
                dir,
                segment_ms,
                window_ms,
                segments: VecDeque::new(),
                next_index: 0,
                out: None,
                current_file: None,
                seg_start_pts: -1,
                last_pts: -1,
                clock: TsClock::new(),
                closed: false,
                discontinuity_next: false,
                discontinuities: HashSet::new(),
                skip_until_pts: -1,
            }),
        })
    }

    pub fn segments_now(&self) -> Vec<TimeshiftSegment> {
        self.inner
            .lock()
            .unwrap()
            .segments
            .iter()
            .cloned()
            .collect()
    }

    pub fn duration_ms(&self) -> i64 {
        self.inner
            .lock()
            .unwrap()
            .segments
            .iter()
            .map(|s| s.duration_ms)
            .sum()
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock().unwrap().closed
    }

    pub fn stream_restarted(&self) {
        let mut g = self.inner.lock().unwrap();
        if g.out.is_some() {
            let last = g.last_pts;
            g.finish_segment(last);
        }
        g.discontinuity_next = true;
        g.skip_until_pts = g.last_pts;
    }

    pub fn append(&self, data: &[u8]) {
        let mut g = self.inner.lock().unwrap();
        if g.closed || data.is_empty() {
            return;
        }

        let mut pts_events: Vec<(i64, Option<usize>)> = Vec::new();
        g.clock.feed(data, |pts, pkt_start| {
            pts_events.push((pts, pkt_start));
        });

        let mut from = 0usize;
        let end = data.len();
        let mut skipping = g.skip_until_pts >= 0;

        for (pts, pkt_start_opt) in pts_events {
            if skipping {
                if pts > g.skip_until_pts || pts < g.skip_until_pts - Self::SKIP_WINDOW_TICKS {
                    if pts > g.skip_until_pts && pts - g.skip_until_pts < Self::JUMP_AHEAD_TICKS {
                        g.discontinuity_next = false;
                    }
                    skipping = false;
                    g.skip_until_pts = -1;
                    from = pkt_start_opt.unwrap_or(0).min(end);
                    g.last_pts = -1;
                    g.seg_start_pts = pts;
                } else {
                    continue;
                }
            }

            let jumped = g.last_pts >= 0
                && (pts < g.last_pts - Self::JUMP_BACK_TICKS
                    || pts > g.last_pts + Self::JUMP_AHEAD_TICKS);

            if let Some(packet_start) = pkt_start_opt {
                if jumped && (g.out.is_some() || packet_start > from) && packet_start >= from && packet_start < end {
                    g.write(&data[from..packet_start]);
                    let last = g.last_pts;
                    g.finish_segment(last);
                    g.discontinuity_next = true;
                    from = packet_start;
                }
            }

            if g.seg_start_pts < 0 || jumped {
                g.seg_start_pts = pts;
            }
            g.last_pts = pts;

            if let Some(packet_start) = pkt_start_opt {
                if (g.out.is_some() || packet_start > from)
                    && pts - g.seg_start_pts >= g.segment_ms * TsClock::TICKS_PER_MS
                    && packet_start >= from
                    && packet_start < end
                {
                    g.write(&data[from..packet_start]);
                    g.finish_segment(pts);
                    from = packet_start;
                    g.seg_start_pts = pts;
                }
            }
        }

        if skipping {
            return;
        }
        g.write(&data[from..end]);
    }

    pub fn playlist(&self) -> String {
        let g = self.inner.lock().unwrap();
        let max_dur = g
            .segments
            .iter()
            .map(|s| s.duration_ms)
            .max()
            .unwrap_or(g.segment_ms);
        let target = (max_dur + 999) / 1000;
        let media_seq = g.segments.front().map(|s| s.index).unwrap_or(g.next_index);

        let mut out = String::new();
        out.push_str("#EXTM3U\n#EXT-X-VERSION:3\n");
        out.push_str(&format!("#EXT-X-TARGETDURATION:{target}\n"));
        out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{media_seq}\n"));
        for s in &g.segments {
            if g.discontinuities.contains(&s.index) {
                out.push_str("#EXT-X-DISCONTINUITY\n");
            }
            out.push_str(&format!("#EXTINF:{:.3},\n", (s.duration_ms as f64) / 1000.0));
            out.push_str(&format!("seg{}.ts\n", s.index));
        }
        if g.closed {
            out.push_str("#EXT-X-ENDLIST\n");
        }
        out
    }

    pub fn segment_file(&self, index: u64) -> Option<PathBuf> {
        self.inner
            .lock()
            .unwrap()
            .segments
            .iter()
            .find(|s| s.index == index)
            .map(|s| s.file.clone())
    }

    pub fn close(&self) {
        let mut g = self.inner.lock().unwrap();
        if g.out.is_some() {
            let last = g.last_pts;
            g.finish_segment(last);
        }
        g.closed = true;
    }

    pub fn delete(&self) {
        let mut g = self.inner.lock().unwrap();
        g.closed = true;
        g.out = None;
        g.current_file = None;
        g.segments.clear();
        if let Ok(entries) = fs::read_dir(&g.dir) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Streams a single upstream HTTP MPEG-TS URL with auto-reconnect into a `TimeshiftBuffer`
/// (and optionally a `LiveShare` feed).
pub struct TimeshiftFeeder {
    cancelled: Arc<AtomicBool>,
    handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl TimeshiftFeeder {
    const RETRY_DELAYS_MS: [u64; 5] = [1500, 3000, 5000, 10_000, 15_000];

    pub fn start(
        buffer: Arc<TimeshiftBuffer>,
        url: String,
        user_agent: String,
        referrer: String,
        extra_headers: Vec<(String, String)>,
        live_share: Option<(Arc<LiveShare>, String)>,
    ) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancelled);

        let handle = tokio::spawn(async move {
            let client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(20))
                .build()
                .unwrap_or_default();

            let mut failures = 0usize;
            while !cancel_clone.load(Ordering::Relaxed) && !buffer.is_closed() {
                buffer.stream_restarted();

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
                for (k, v) in &extra_headers {
                    if let (Ok(name), Ok(val)) = (
                        HeaderName::from_bytes(k.as_bytes()),
                        HeaderValue::from_str(v),
                    ) {
                        headers.insert(name, val);
                    }
                }

                let mut got_bytes = false;
                if let Ok(mut resp) = client.get(&url).headers(headers).send().await {
                    if resp.status().is_success() {
                        while !cancel_clone.load(Ordering::Relaxed) && !buffer.is_closed() {
                            match resp.chunk().await {
                                Ok(Some(chunk)) if !chunk.is_empty() => {
                                    got_bytes = true;
                                    buffer.append(&chunk);
                                    if let Some((ref share, ref id)) = live_share {
                                        share.publish(id, &chunk);
                                    }
                                }
                                Ok(Some(_)) => {}
                                Ok(None) | Err(_) => break,
                            }
                        }
                    }
                }

                if got_bytes {
                    failures = 0;
                } else {
                    failures += 1;
                }

                if cancel_clone.load(Ordering::Relaxed) || buffer.is_closed() {
                    break;
                }
                let delay = Self::RETRY_DELAYS_MS[failures.min(Self::RETRY_DELAYS_MS.len() - 1)];
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }

            buffer.close();
            if let Some((ref share, ref id)) = live_share {
                share.close(id);
            }
        });

        Self {
            cancelled,
            handle: Mutex::new(Some(handle)),
        }
    }

    pub fn stop(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.lock().unwrap().take() {
            h.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pes_ts_packet(pid: u16, pts_90k: i64) -> [u8; 188] {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = TsClock::SYNC;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F); // PUSI=1
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10; // payload only
        // PES header at offset 4
        pkt[4] = 0x00;
        pkt[5] = 0x00;
        pkt[6] = 0x01;
        pkt[7] = 0xE0; // video stream
        pkt[8] = 0x00;
        pkt[9] = 0x00;
        pkt[10] = 0x80;
        pkt[11] = 0x80; // PTS present
        pkt[12] = 0x05;
        let p = pts_90k as u64;
        pkt[13] = 0x21 | (((p >> 29) as u8) & 0x0E);
        pkt[14] = ((p >> 22) & 0xFF) as u8;
        pkt[15] = 0x01 | (((p >> 14) as u8) & 0xFE);
        pkt[16] = ((p >> 7) & 0xFF) as u8;
        pkt[17] = 0x01 | (((p << 1) as u8) & 0xFE);
        pkt
    }

    #[test]
    fn ts_clock_extracts_pts_across_split_buffers_and_wrap() {
        let mut clock = TsClock::new();
        let pkt1 = make_pes_ts_packet(0x100, 90_000);
        let pkt2 = make_pes_ts_packet(0x100, 180_000);

        // Feed pkt1 split across two calls
        let mut seen = Vec::new();
        clock.feed(&pkt1[..100], |pts, off| seen.push((pts, off)));
        assert!(seen.is_empty());
        let mut rest = Vec::from(&pkt1[100..]);
        rest.extend_from_slice(&pkt2);
        clock.feed(&rest, |pts, off| seen.push((pts, off)));

        assert_eq!(seen, vec![(90_000, None), (180_000, Some(88))]);
        assert_eq!(clock.last_pts, 180_000);

        // 33-bit wrap handling
        let mut wrap_clock = TsClock::new();
        let near_max = make_pes_ts_packet(0x100, TsClock::WRAP - 90_000);
        let wrapped = make_pes_ts_packet(0x100, 90_000);
        wrap_clock.feed(&near_max, |_, _| {});
        wrap_clock.feed(&wrapped, |_, _| {});
        assert_eq!(wrap_clock.last_pts, TsClock::WRAP + 90_000);
    }

    #[test]
    fn timeshift_buffer_segments_playlist_and_reconnect() {
        let dir = std::env::temp_dir().join(format!("echostream_ts_test_{}", uuid::Uuid::new_v4()));
        let buf = TimeshiftBuffer::with_config(dir.clone(), 2_000, 6_000).unwrap();

        // Feed 0s, 1s, 2s, 3s, 4s (at 2s and 4s should cut segments)
        for sec in 0..=4 {
            let pkt = make_pes_ts_packet(0x100, sec * 90_000);
            buf.append(&pkt);
        }
        assert_eq!(buf.segments_now().len(), 2);
        assert_eq!(buf.duration_ms(), 4_000);

        // Reconnect with burst overlapping last_pts (3s, 4s, 5s)
        buf.stream_restarted();
        for sec in 3..=5 {
            let pkt = make_pes_ts_packet(0x100, sec * 90_000);
            buf.append(&pkt);
        }

        buf.close();
        let m3u8 = buf.playlist();
        assert!(m3u8.contains("#EXTM3U"));
        assert!(m3u8.contains("#EXT-X-ENDLIST"));
        assert!(m3u8.contains("seg0.ts"));
        assert!(buf.segment_file(0).unwrap().exists());

        buf.delete();
        assert!(buf.segments_now().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
