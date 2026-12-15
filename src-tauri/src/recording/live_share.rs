use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use parking_lot::{Condvar, Mutex, RwLock};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::player::timeshift::TimeshiftBuffer;

pub const BACKLOG_BYTES: usize = 1_500_000;
pub const MAX_LAG_BYTES: usize = 16 * 1024 * 1024;
pub const IDLE_END_MS: u64 = 20_000;
/// A client that stops reading (or sends its request too slowly) is dropped after this (P4-05).
pub const IO_TIMEOUT: Duration = Duration::from_secs(15);
/// The most request head (request line and headers) read before the request is refused.
const MAX_REQUEST_HEAD: usize = 16 * 1024;

/// One published chunk, shared by the backlog and every viewer without copying (P4-05).
pub type Chunk = Arc<[u8]>;

struct ViewerQueue {
    chunks: VecDeque<Option<Chunk>>, // None = END sentinel
    queued_bytes: usize,
    ended: bool,
}

pub struct Viewer {
    max_lag: usize,
    state: Mutex<ViewerQueue>,
    cv: Condvar,
    dropped: AtomicBool,
}

impl Viewer {
    pub fn new(max_lag: usize) -> Self {
        Self {
            max_lag,
            state: Mutex::new(ViewerQueue {
                chunks: VecDeque::new(),
                queued_bytes: 0,
                ended: false,
            }),
            cv: Condvar::new(),
            dropped: AtomicBool::new(false),
        }
    }

    fn offer(&self, chunk: Chunk) -> bool {
        let mut g = self.state.lock();
        if g.ended {
            return false;
        }
        if g.queued_bytes + chunk.len() > self.max_lag {
            return false;
        }
        g.queued_bytes += chunk.len();
        g.chunks.push_back(Some(chunk));
        self.cv.notify_one();
        true
    }

    fn end(&self, clear: bool) {
        let mut g = self.state.lock();
        if clear {
            g.chunks.clear();
            g.queued_bytes = 0;
        }
        g.ended = true;
        g.chunks.push_back(None);
        self.cv.notify_all();
    }

    pub fn is_dropped(&self) -> bool {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Returns `Ok(Some(bytes))` for a chunk, `Ok(None)` on stream END, or `Err(())` on timeout.
    pub fn next(&self, wait: Duration) -> Result<Option<Chunk>, ()> {
        let mut g = self.state.lock();
        let deadline = Instant::now() + wait;
        while g.chunks.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                return Err(());
            }
            let timeout_res = self.cv.wait_for(&mut g, deadline - now);
            if timeout_res.timed_out() && g.chunks.is_empty() {
                return Err(());
            }
        }
        match g.chunks.pop_front() {
            Some(Some(bytes)) => {
                g.queued_bytes = g.queued_bytes.saturating_sub(bytes.len());
                Ok(Some(bytes))
            }
            Some(None) | None => Ok(None),
        }
    }
}

struct FeedInner {
    backlog: VecDeque<Chunk>,
    backlog_size: usize,
    viewers: Vec<Arc<Viewer>>,
    ended: bool,
}

struct Feed {
    backlog_limit: usize,
    inner: Mutex<FeedInner>,
}

/// Loopback-only HTTP media broadcaster for sharing active recordings (`/rec/<id>`),
/// live streams (`/live/<id>`), and timeshift HLS (`/ts/index.m3u8`, `/ts/seg<N>.ts`).
/// Every path starts with `/s/<token>`, a random token of this process (P4-05): a web page or
/// another program that finds the port gets 403.
pub struct LiveShare {
    token: String,
    io_timeout: Duration,
    backlog_bytes: usize,
    max_lag_bytes: usize,
    feeds: RwLock<HashMap<String, Arc<Feed>>>,
    timeshift: RwLock<Option<Arc<TimeshiftBuffer>>>,
    port_state: Mutex<Option<u16>>,
    active_flag: Arc<AtomicBool>,
}

impl LiveShare {
    pub fn new() -> Arc<Self> {
        Self::with_limits(BACKLOG_BYTES, MAX_LAG_BYTES)
    }

    pub fn with_limits(backlog_bytes: usize, max_lag_bytes: usize) -> Arc<Self> {
        Self::build(backlog_bytes, max_lag_bytes, IO_TIMEOUT)
    }

    fn build(backlog_bytes: usize, max_lag_bytes: usize, io_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            token: uuid::Uuid::new_v4().simple().to_string(),
            io_timeout,
            backlog_bytes,
            max_lag_bytes,
            feeds: RwLock::new(HashMap::new()),
            timeshift: RwLock::new(None),
            port_state: Mutex::new(None),
            active_flag: Arc::new(AtomicBool::new(true)),
        })
    }

    pub fn set_timeshift(&self, buffer: Option<Arc<TimeshiftBuffer>>) {
        *self.timeshift.write() = buffer;
    }

    pub fn open(&self, id: &str) {
        let feed = Arc::new(Feed {
            backlog_limit: self.backlog_bytes,
            inner: Mutex::new(FeedInner {
                backlog: VecDeque::new(),
                backlog_size: 0,
                viewers: Vec::new(),
                ended: false,
            }),
        });
        self.feeds.write().insert(id.to_string(), feed);
    }

    pub fn is_open(&self, id: &str) -> bool {
        self.feeds
            .read()
            .get(id)
            .map(|f| !f.inner.lock().ended)
            .unwrap_or(false)
    }

    pub fn publish(&self, id: &str, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let feed = {
            let g = self.feeds.read();
            g.get(id).cloned()
        };
        let Some(feed) = feed else {
            return;
        };

        let chunk: Chunk = Arc::from(data);
        let mut inner = feed.inner.lock();
        if inner.ended {
            return;
        }
        inner.backlog_size += chunk.len();
        inner.backlog.push_back(Arc::clone(&chunk));
        while inner.backlog_size > feed.backlog_limit && inner.backlog.len() > 1 {
            if let Some(old) = inner.backlog.pop_front() {
                inner.backlog_size = inner.backlog_size.saturating_sub(old.len());
            }
        }

        let mut i = 0;
        while i < inner.viewers.len() {
            if !inner.viewers[i].offer(Arc::clone(&chunk)) {
                let v = inner.viewers.remove(i);
                v.dropped.store(true, Ordering::Relaxed);
                v.end(true);
            } else {
                i += 1;
            }
        }
    }

    pub fn close(&self, id: &str) {
        let feed = self.feeds.write().remove(id);
        if let Some(feed) = feed {
            let mut inner = feed.inner.lock();
            inner.ended = true;
            for v in inner.viewers.drain(..) {
                v.end(false);
            }
        }
    }

    pub fn join(&self, id: &str) -> Option<Arc<Viewer>> {
        let feed = self.feeds.read().get(id).cloned()?;
        let mut inner = feed.inner.lock();
        if inner.ended {
            return None;
        }
        let viewer = Arc::new(Viewer::new(self.max_lag_bytes));
        for chunk in &inner.backlog {
            let _ = viewer.offer(Arc::clone(chunk));
        }
        inner.viewers.push(Arc::clone(&viewer));
        Some(viewer)
    }

    pub fn leave(&self, id: &str, viewer: &Arc<Viewer>) {
        if let Some(feed) = self.feeds.read().get(id).cloned() {
            let mut inner = feed.inner.lock();
            inner.viewers.retain(|v| !Arc::ptr_eq(v, viewer));
        }
    }

    pub fn viewer_count(&self, id: &str) -> usize {
        self.feeds
            .read()
            .get(id)
            .map(|f| f.inner.lock().viewers.len())
            .unwrap_or(0)
    }

    pub fn port(self: &Arc<Self>) -> u16 {
        let mut g = self.port_state.lock();
        if let Some(p) = *g {
            return p;
        }
        let addr = SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 0);
        let listener = TcpListener::bind(addr).expect("bind loopback LiveShare listener");
        let port = listener.local_addr().unwrap().port();
        *g = Some(port);

        let me = Arc::clone(self);
        let active = Arc::clone(&self.active_flag);
        std::thread::Builder::new()
            .name("LiveShare".to_string())
            .spawn(move || {
                for stream in listener.incoming() {
                    if !active.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Ok(sock) = stream {
                        let me_conn = Arc::clone(&me);
                        std::thread::Builder::new()
                            .name("LiveShare-viewer".to_string())
                            .spawn(move || {
                                me_conn.serve(sock);
                            })
                            .ok();
                    }
                }
            })
            .ok();

        port
    }

    pub fn url(self: &Arc<Self>, id: &str) -> String {
        format!("http://127.0.0.1:{}/s/{}/rec/{id}", self.port(), self.token)
    }

    pub fn live_url(self: &Arc<Self>, id: &str) -> String {
        format!("http://127.0.0.1:{}/s/{}/live/{id}", self.port(), self.token)
    }

    pub fn timeshift_url(self: &Arc<Self>) -> String {
        format!("http://127.0.0.1:{}/s/{}/ts/index.m3u8", self.port(), self.token)
    }

    /// The request's path without its `/s/<token>` prefix, if the token is this process's.
    fn authorized_path<'a>(&self, path: &'a str) -> Option<&'a str> {
        let rest = path.strip_prefix("/s/")?;
        let (token, tail) = rest.split_once('/')?;
        // Compare every byte, so the time taken says nothing about how much matched.
        let same = token.len() == self.token.len()
            && token.bytes().zip(self.token.bytes()).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0;
        same.then(|| &rest[token.len()..]).filter(|_| !tail.is_empty())
    }

    fn serve(&self, mut stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(self.io_timeout));
        let _ = stream.set_write_timeout(Some(self.io_timeout));
        let mut reader = BufReader::new(match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        });
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).is_err() {
            return;
        }
        // Read the rest of the request head before answering (P4-05): a socket closed with
        // unread data makes Windows send RST, which can destroy the response.
        let mut head = request_line.len();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(n) => {
                    head += n;
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    if head > MAX_REQUEST_HEAD {
                        let _ = stream.write_all(
                            b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        return;
                    }
                }
                Err(_) => return,
            }
        }
        let raw_path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("");
        let Some(path) = self.authorized_path(raw_path) else {
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        };

        if path.starts_with("/ts/") {
            self.serve_timeshift(path, &mut stream);
            return;
        }

        let feed_id = path
            .strip_prefix("/rec/")
            .or_else(|| path.strip_prefix("/live/"))
            .filter(|id| !id.is_empty() && !id.contains('/'));

        let Some(id) = feed_id else {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        };

        let Some(viewer) = self.join(id) else {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        };

        let header = b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
        if stream.write_all(header).is_ok() && stream.flush().is_ok() {
            let mut idle_ms = 0u64;
            loop {
                match viewer.next(Duration::from_secs(1)) {
                    Ok(Some(chunk)) => {
                        idle_ms = 0;
                        if stream.write_all(&chunk).is_err() || stream.flush().is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(()) => {
                        idle_ms += 1000;
                        if idle_ms >= IDLE_END_MS {
                            break;
                        }
                    }
                }
            }
        }
        self.leave(id, &viewer);
    }

    fn serve_timeshift(&self, path: &str, stream: &mut TcpStream) {
        let buf = self.timeshift.read().clone();
        let body_opt: Option<(Vec<u8>, &str)> = match buf {
            None => None,
            Some(ref b) if path == "/ts/index.m3u8" => {
                Some((b.playlist().into_bytes(), "application/vnd.apple.mpegurl"))
            }
            Some(ref b) => path
                .strip_prefix("/ts/seg")
                .and_then(|rest| rest.strip_suffix(".ts"))
                .and_then(|num| num.parse::<u64>().ok())
                .and_then(|idx| b.segment_file(idx))
                .and_then(|f| std::fs::read(f).ok())
                .map(|bytes| (bytes, "video/mp2t")),
        };

        let Some((body, content_type)) = body_opt else {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        };

        let resp_hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(resp_hdr.as_bytes());
        let _ = stream.write_all(&body);
        let _ = stream.flush();
    }
}

impl Drop for LiveShare {
    fn drop(&mut self) {
        self.active_flag.store(false, Ordering::Relaxed);
    }
}

static SHARED_INSTANCE: std::sync::OnceLock<Arc<LiveShare>> = std::sync::OnceLock::new();

pub fn shared_live_share() -> &'static Arc<LiveShare> {
    SHARED_INSTANCE.get_or_init(LiveShare::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn live_share_backlog_lag_and_close() {
        let share = LiveShare::with_limits(12, 25);
        share.open("rec1");
        assert!(share.is_open("rec1"));

        // Publish 3 chunks of 6 bytes (total 18 > 10 backlog -> oldest trimmed)
        share.publish("rec1", b"aaaaaa");
        share.publish("rec1", b"bbbbbb");
        share.publish("rec1", b"cccccc");

        let viewer = share.join("rec1").unwrap();
        assert_eq!(share.viewer_count("rec1"), 1);

        let c1 = viewer.next(Duration::from_millis(50)).unwrap().unwrap();
        let c2 = viewer.next(Duration::from_millis(50)).unwrap().unwrap();
        assert_eq!(&*c1, b"bbbbbb");
        assert_eq!(&*c2, b"cccccc");

        // Exceed max_lag (25 bytes)
        share.publish("rec1", &[1u8; 15]);
        share.publish("rec1", &[2u8; 15]);
        assert!(viewer.is_dropped());
        assert_eq!(share.viewer_count("rec1"), 0);

        share.close("rec1");
        assert!(!share.is_open("rec1"));
        assert!(share.join("rec1").is_none());
    }

    #[test]
    fn live_share_http_routes_rec_live_and_404() {
        let share = LiveShare::new();
        let port = share.port();
        assert!(port > 0);

        share.open("abc");
        share.publish("abc", b"TSDATA");
        share.close("abc"); // close removes feed, so let's test an open feed and a missing one

        share.open("live1");
        share.publish("live1", b"HELLO_TS");

        let mut conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
        conn.write_all(format!("GET /s/{}/live/live1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", share.token).as_bytes())
            .unwrap();
        // Wait until the server thread joins the feed before closing
        for _ in 0..100 {
            if share.viewer_count("live1") > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        share.close("live1");

        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 200 OK"));
        assert!(text.contains("HELLO_TS"));

        // 404 for unknown feed
        let mut conn404 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        conn404
            .write_all(format!("GET /s/{}/rec/missing HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", share.token).as_bytes())
            .unwrap();
        let mut resp404 = String::new();
        conn404.read_to_string(&mut resp404).unwrap();
        assert!(resp404.starts_with("HTTP/1.1 404 Not Found"));
    }

    /// Sends `request` and returns the whole response, or the read error (a reset). With
    /// `read_late`, reads only after the server has answered and closed, as a slow client would.
    fn exchange_late(port: u16, request: &[u8], read_late: bool) -> std::io::Result<Vec<u8>> {
        let mut conn = TcpStream::connect(("127.0.0.1", port))?;
        conn.set_read_timeout(Some(Duration::from_secs(5)))?;
        conn.write_all(request)?;
        if read_late {
            std::thread::sleep(Duration::from_millis(150));
        }
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp)?;
        Ok(resp)
    }

    fn exchange(port: u16, request: &[u8]) -> std::io::Result<Vec<u8>> {
        exchange_late(port, request, false)
    }

    #[test]
    fn a_request_without_this_processes_token_gets_403() {
        let share = LiveShare::new();
        let port = share.port();
        share.open("rec9");
        share.publish("rec9", b"SECRET_TS");
        let wrong = "0".repeat(share.token.len());
        for path in [
            "/rec/rec9".to_string(),
            "/live/rec9".into(),
            "/ts/index.m3u8".into(),
            format!("/s/{wrong}/rec/rec9"),
            format!("/s/{}x/rec/rec9", share.token),
            format!("/s/{}", share.token),
            format!("/s//rec/rec9"),
        ] {
            let resp = exchange(port, format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes()).unwrap();
            let text = String::from_utf8_lossy(&resp);
            assert!(text.starts_with("HTTP/1.1 403 Forbidden") && !text.contains("SECRET_TS"), "{path}: {text}");
        }
        assert!(share.url("rec9").contains(&format!("/s/{}/rec/rec9", share.token)));
        assert!(share.timeshift_url().ends_with(&format!("/s/{}/ts/index.m3u8", share.token)));
        share.close("rec9");
    }

    #[test]
    fn the_request_head_is_read_before_answering_so_the_answer_is_not_reset() {
        let share = LiveShare::new();
        let port = share.port();
        // 12 KiB of headers the server does not need (more than its 8 KiB read buffer): unread, closing would send RST.
        let filler: String = (0..200).map(|i| format!("X-Filler-{i}: {}\r\n", "y".repeat(48))).collect();
        for path in ["/rec/none".to_string(), format!("/s/{}/rec/none", share.token)] {
            for _ in 0..10 {
                let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{filler}\r\n");
                let resp = exchange_late(port, req.as_bytes(), true).expect("a clean end, not a reset");
                assert!(resp.starts_with(b"HTTP/1.1 40"), "{}", String::from_utf8_lossy(&resp));
            }
        }
        // A head over 16 KiB is refused.
        let huge: String = (0..400).map(|i| format!("X-Big-{i}: {}\r\n", "z".repeat(48))).collect();
        let resp = exchange(port, format!("GET /s/{}/rec/none HTTP/1.1\r\n{huge}\r\n", share.token).as_bytes());
        assert!(resp.map(|r| r.starts_with(b"HTTP/1.1 431")).unwrap_or(true));
    }

    #[test]
    fn a_stalled_viewer_is_dropped_without_affecting_others() {
        // A lag limit no test reaches, so only the write timeout can drop the stalled viewer.
        let share = LiveShare::build(BACKLOG_BYTES, 1 << 30, Duration::from_secs(1));
        let port = share.port();
        share.open("live7");
        let req = format!("GET /s/{}/live/live7 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", share.token);
        let mut stalled = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stalled.write_all(req.as_bytes()).unwrap();
        let mut healthy = TcpStream::connect(("127.0.0.1", port)).unwrap();
        healthy.write_all(req.as_bytes()).unwrap();
        let got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let g = Arc::clone(&got);
        let reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; 256 * 1024];
            while let Ok(n) = healthy.read(&mut buf) {
                if n == 0 {
                    break;
                }
                g.fetch_add(n, Ordering::Relaxed);
            }
        });
        for _ in 0..200 {
            if share.viewer_count("live7") == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(share.viewer_count("live7"), 2);
        let chunk = vec![0x47u8; 64 * 1024];
        let t0 = Instant::now();
        let mut dropped_after = None;
        let mut published = 0usize;
        while t0.elapsed() < Duration::from_secs(8) {
            share.publish("live7", &chunk);
            published += chunk.len();
            if dropped_after.is_none() && share.viewer_count("live7") == 1 {
                dropped_after = Some(t0.elapsed());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let at_drop = dropped_after.expect("the stalled viewer was never dropped");
        // Its socket buffers fill within a moment at ~12 MB/s, then the 1 s write timeout ends it.
        assert!(at_drop < Duration::from_secs(5), "dropped after {at_drop:?}");
        share.close("live7");
        reader.join().unwrap();
        let healthy_got = got.load(Ordering::Relaxed);
        assert!(healthy_got * 10 >= published * 9, "healthy viewer got {healthy_got} of {published}");
        drop(stalled);
    }
}
