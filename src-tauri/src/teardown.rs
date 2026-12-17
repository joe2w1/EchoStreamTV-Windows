//! One bounded teardown for every way the app closes (P1-21). The window's close button, the
//! window being destroyed and the app exiting all call `Teardown::run_bounded`; only the first
//! call does the work, on a worker thread, and nobody waits for it longer than the cap. The video
//! windows are destroyed separately on the UI thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bookkeeping::ZapBookkeeper;
use crate::db::sqlite::Database;
use crate::player::manager::PlayerManager;
use crate::recording::DvrManager;

/// Same budget as IPTVnator's `QUIT_TEARDOWN_TIMEOUT_MS`.
pub const TEARDOWN_CAP: Duration = Duration::from_secs(4);
const DVR_CAP: Duration = Duration::from_secs(3);

pub struct Teardown {
    started: AtomicBool,
    player: Arc<PlayerManager>,
    dvr: Arc<DvrManager>,
    db: Arc<Database>,
    zap_book: Arc<ZapBookkeeper>,
    jobs: Arc<crate::jobs::JobManager>,
    downloads: Arc<crate::downloads::DownloadManager>,
}

impl Teardown {
    pub fn new(
        player: Arc<PlayerManager>,
        dvr: Arc<DvrManager>,
        db: Arc<Database>,
        zap_book: Arc<ZapBookkeeper>,
        jobs: Arc<crate::jobs::JobManager>,
        downloads: Arc<crate::downloads::DownloadManager>,
    ) -> Arc<Self> {
        Arc::new(Self { started: AtomicBool::new(false), player, dvr, db, zap_book, jobs, downloads })
    }

    pub fn player(&self) -> &Arc<PlayerManager> {
        &self.player
    }

    /// Runs the teardown on a worker thread and waits for it at most `cap`. Only the first call
    /// does anything: a later call (Destroyed, Exit) returns at once, so the UI thread never waits
    /// on a teardown that is already running. Returns true if this call ran it to the end in time.
    pub fn run_bounded(self: &Arc<Self>, cap: Duration) -> bool {
        if self.started.swap(true, Ordering::SeqCst) {
            return false;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("app-teardown".into())
            .spawn(move || {
                me.run(cap);
                let _ = tx.send(());
            });
        match spawned {
            Ok(_) => rx.recv_timeout(cap).is_ok(),
            Err(_) => {
                self.run(cap);
                true
            }
        }
    }

    fn run(&self, cap: Duration) {
        let t0 = Instant::now();
        // Imports stop at their next transaction, so the checkpoint below finds the writer free
        // (P2-11). Interactive writes (bookkeeping, recording states) still go through.
        // Running refreshes and syncs are cancelled too, so they stop at their next batch
        // instead of failing on the closed lane (P2-12).
        let jobs_cancelled = self.jobs.shutdown();
        self.db.close_bulk_lane();
        self.player.shutdown_cores();
        let player_ms = t0.elapsed().as_millis();

        // Zap bookkeeping is small and must survive the close: write it before the recordings,
        // which may use most of the budget (P2-02).
        let t_book = Instant::now();
        let book_ok = self.zap_book.flush();
        let book_ms = t_book.elapsed().as_millis();

        let left = cap.saturating_sub(t0.elapsed());
        // Recordings and downloads stop together; each flushes its file (P4-11).
        let (dvr, downloads) = tauri::async_runtime::block_on(async {
            tokio::join!(self.dvr.shutdown(left.min(DVR_CAP)), self.downloads.shutdown(left.min(DVR_CAP)))
        });

        let t_ckpt = Instant::now();
        let left = cap.saturating_sub(t0.elapsed()).saturating_sub(Duration::from_millis(100));
        let checkpointed = self.db.checkpoint_wal_within(left);

        self.player.push_log(&format!(
            "Teardown: jobs {jobs_cancelled} cancelled; player {player_ms} ms; zap bookkeeping {} in {book_ms} ms; recordings {}/{} stopped in {} ms; downloads {} paused; WAL checkpoint {} in {} ms; total {} ms",
            if book_ok { "written" } else { "NOT written" },
            dvr.finished,
            dvr.jobs,
            dvr.elapsed_ms,
            downloads,
            if checkpointed { "done" } else { "skipped (writer busy)" },
            t_ckpt.elapsed().as_millis(),
            t0.elapsed().as_millis()
        ));
        self.player.flush_logs();
    }
}
