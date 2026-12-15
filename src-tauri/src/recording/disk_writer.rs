//! The disk side of one recording, on its own thread (P2-19). The download task hands each chunk
//! over a bounded queue and never touches the file, the free-space probe or the database: on a
//! Tokio worker those calls waited for the disk and, every 512 KB, for the database writer (up to
//! 23 ms per poll during a playlist import).

use bytes::Bytes;
use parking_lot::Mutex;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Chunks queued for the writer before the download waits for it.
pub const QUEUE_CHUNKS: usize = 64;
pub const BUFFER_BYTES: usize = 1 << 20;
pub const SPACE_CHECK_EVERY: Duration = Duration::from_secs(30);
pub const PROGRESS_EVERY: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Status {
    failed: AtomicBool,
    low_space: AtomicBool,
    written: AtomicU64,
    error: Mutex<String>,
}

impl Status {
    fn fail(&self, e: std::io::Error) {
        let mut err = self.error.lock();
        if err.is_empty() {
            *err = e.to_string();
        }
        self.failed.store(true, Ordering::Release);
    }
}

pub struct RecordingWriter {
    tx: tokio::sync::mpsc::Sender<Bytes>,
    status: Arc<Status>,
    done: tokio::sync::oneshot::Receiver<u64>,
}

impl RecordingWriter {
    /// Opens `path` for appending on a new thread. `on_progress(bytes)` runs on that thread at
    /// most every [`PROGRESS_EVERY`], after a flush, so the file holds at least `bytes`.
    /// `low_space()` turns true when the disk has less than `floor` bytes free, checked at open
    /// and every [`SPACE_CHECK_EVERY`] while data arrives.
    pub async fn open<P>(path: PathBuf, already_written: u64, floor: u64, on_progress: P) -> std::io::Result<Self>
    where
        P: FnMut(u64) + Send + 'static,
    {
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(QUEUE_CHUNKS);
        let (open_tx, open_rx) = tokio::sync::oneshot::channel::<std::io::Result<()>>();
        let (done_tx, done) = tokio::sync::oneshot::channel::<u64>();
        let status = Arc::new(Status::default());
        let st = Arc::clone(&status);
        std::thread::Builder::new()
            .name("recording-writer".into())
            .spawn(move || run(path, already_written, floor, on_progress, rx, st, open_tx, done_tx))?;
        match open_rx.await {
            Ok(Ok(())) => Ok(Self { tx, status, done }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(std::io::Error::other("the recording writer thread ended")),
        }
    }

    /// Queues a chunk; waits only while [`QUEUE_CHUNKS`] chunks are already queued. False once a
    /// write has failed.
    pub async fn write(&self, chunk: Bytes) -> bool {
        !self.failed() && self.tx.send(chunk).await.is_ok()
    }

    pub fn failed(&self) -> bool {
        self.status.failed.load(Ordering::Acquire)
    }

    pub fn low_space(&self) -> bool {
        self.status.low_space.load(Ordering::Relaxed)
    }

    pub fn error(&self) -> String {
        self.status.error.lock().clone()
    }

    /// Writes what is queued, flushes and closes the file. Returns its length.
    pub async fn finish(self) -> u64 {
        let Self { tx, status, done } = self;
        drop(tx);
        done.await.unwrap_or_else(|_| status.written.load(Ordering::Relaxed))
    }
}

#[allow(clippy::too_many_arguments)]
fn run<P: FnMut(u64)>(
    path: PathBuf,
    already_written: u64,
    floor: u64,
    mut on_progress: P,
    mut rx: tokio::sync::mpsc::Receiver<Bytes>,
    st: Arc<Status>,
    open_tx: tokio::sync::oneshot::Sender<std::io::Result<()>>,
    done_tx: tokio::sync::oneshot::Sender<u64>,
) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // A new recording never adds to an existing file (P4-04); only a resumed one appends.
    let opened = if already_written == 0 {
        OpenOptions::new().write(true).create_new(true).open(&path)
    } else {
        OpenOptions::new().append(true).open(&path)
    };
    let file = match opened {
        Ok(f) => f,
        Err(e) => {
            let _ = open_tx.send(Err(e));
            return;
        }
    };
    st.low_space.store(super::recorder::free_space_bytes(&path) < floor, Ordering::Relaxed);
    let _ = open_tx.send(Ok(()));

    let mut out = BufWriter::with_capacity(BUFFER_BYTES, file);
    let mut total = already_written;
    let mut reported = total;
    let (mut space_at, mut progress_at) = (Instant::now(), Instant::now());
    while let Some(chunk) = rx.blocking_recv() {
        if st.failed.load(Ordering::Relaxed) {
            continue; // drain: the download stops at its next chunk
        }
        if let Err(e) = out.write_all(&chunk) {
            st.fail(e);
            continue;
        }
        total += chunk.len() as u64;
        st.written.store(total, Ordering::Relaxed);
        if space_at.elapsed() >= SPACE_CHECK_EVERY {
            space_at = Instant::now();
            st.low_space.store(super::recorder::free_space_bytes(&path) < floor, Ordering::Relaxed);
        }
        if progress_at.elapsed() >= PROGRESS_EVERY && total != reported {
            progress_at = Instant::now();
            match out.flush() {
                Ok(()) => {
                    reported = total;
                    on_progress(total);
                }
                Err(e) => st.fail(e),
            }
        }
    }
    if let Err(e) = out.flush() {
        st.fail(e);
    }
    drop(out);
    // The file's own length: after a failed write it holds less than `total`, and a resumed
    // recording's file can hold more than the stored count it resumed from.
    let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(total);
    let _ = done_tx.send(len);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("echostream_rw_{}", uuid::Uuid::new_v4().simple()));
        dir.join(name)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn writes_every_chunk_in_order_and_reports_the_files_length() {
        let path = temp_file("a.ts");
        let reports = Arc::new(Mutex::new(Vec::new()));
        let r = Arc::clone(&reports);
        let w = RecordingWriter::open(path.clone(), 0, 0, move |n| r.lock().push(n)).await.unwrap();
        let mut expected = Vec::new();
        for i in 0..2_000u32 {
            let chunk: Vec<u8> = (0..1_000u32).map(|k| ((i * 7 + k) % 251) as u8).collect();
            expected.extend_from_slice(&chunk);
            assert!(w.write(Bytes::from(chunk)).await);
        }
        assert!(!w.low_space() && !w.failed());
        assert_eq!(w.finish().await, 2_000_000);
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        assert!(reports.lock().is_empty(), "no progress report within 5 s");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_resumed_file_appends_and_low_space_shows_at_open() {
        let path = temp_file("b.ts");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![1u8; 300]).unwrap();
        // The stored count (200) is behind the file (300): the result is the file's length.
        let w = RecordingWriter::open(path.clone(), 200, u64::MAX, |_| {}).await.unwrap();
        assert!(w.low_space(), "a floor above any disk's free space");
        assert!(w.write(Bytes::from_static(&[2u8; 50])).await);
        assert_eq!(w.finish().await, 350);
        let data = std::fs::read(&path).unwrap();
        assert_eq!((data[299], data[300], data.len()), (1, 2, 350));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unopenable_path_is_an_error() {
        let dir = temp_file("x");
        std::fs::create_dir_all(&dir).unwrap(); // a directory where the file should be
        assert!(RecordingWriter::open(dir.clone(), 0, 0, |_| {}).await.is_err());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
