//! Long-running jobs (catalogue refresh, guide sync, VOD sync): progress events and
//! cancellation (P2-12).
//!
//! A job is started by [`JobManager::start`] and runs inside [`scope`]. Code inside the scope
//! reports progress and checks for cancellation without being handed the job:
//! - async code reads it with [`current`] (a task-local);
//! - `run_blocking` closures re-enter it on their blocking thread, so database code calls
//!   [`checkpoint`] / [`check`] between batches;
//! - `spawn_response_reader` reports downloaded bytes and stops the download when cancelled.
//!
//! Events go to every subscriber (`subscribe_jobs`, a `tauri::ipc::Channel`), throttled to
//! 10 Hz per job the way IPTVnator's `operation-progress-throttle.ts` does it: the first
//! report, every new phase (after any report still pending from the old one), a report that
//! reaches its total and the terminal event always go out at once.
//!
//! Cancellation is cooperative: it lands at the next batch boundary (a few hundred rows) or
//! download chunk. A catalogue replace is one transaction, so a cancelled refresh rolls back
//! and leaves the previous catalogue; a guide or Xtream VOD import discards its staging.
//!
//! Single flight (P2-05): [`JobManager::start_single`] runs at most one job per (kind, variant,
//! source). A second caller gets a [`Follower`] that waits for the running job's outcome
//! instead of downloading the same thing again, as IPTVnator's `epg-fetch-queue.ts` does.

use parking_lot::Mutex;
use serde::Serialize;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::error::{AppError, AppResult};

/// At most one progress event per job per interval (10 Hz).
pub const MIN_EMIT_INTERVAL: Duration = Duration::from_millis(100);
/// Subscribers kept; a reloaded page subscribes again, so the oldest are dropped.
const MAX_SINKS: usize = 4;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum JobState {
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// How a job ended, as a follower sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub state: JobState,
    pub message: Option<String>,
}

impl Outcome {
    /// `Ok` for a completed job; a failed job's message as `AppError::Invalid`; `Cancelled`.
    pub fn into_result(self) -> AppResult<()> {
        match self.state {
            JobState::Completed => Ok(()),
            JobState::Cancelled => Err(AppError::Cancelled),
            JobState::Failed | JobState::Running => Err(AppError::Invalid(
                self.message.unwrap_or_else(|| "the sync failed".into()),
            )),
        }
    }
}

/// The result of [`JobManager::start_single`].
pub enum Flight {
    /// No such job was running: the caller runs it.
    Lead(JobGuard),
    /// The same job is already running: wait for it with [`Follower::outcome`].
    Follow(Follower),
}

pub struct Follower {
    job_id: u64,
    rx: tokio::sync::watch::Receiver<Option<Outcome>>,
}

impl Follower {
    pub fn job_id(&self) -> u64 {
        self.job_id
    }

    /// Waits until the job being followed ends.
    pub async fn outcome(mut self) -> Outcome {
        match self.rx.wait_for(|o| o.is_some()).await {
            Ok(o) => o.clone().expect("checked by wait_for"),
            Err(_) => Outcome { state: JobState::Failed, message: Some("the job stopped unexpectedly".into()) },
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JobEvent {
    pub job_id: u64,
    /// "catalog", "epg" or "vod".
    pub kind: String,
    pub source_id: String,
    pub source_name: String,
    pub phase: String,
    pub current: u64,
    /// 0 when the total is not known (no Content-Length, say).
    pub total: u64,
    pub state: JobState,
    pub message: Option<String>,
}

type Sink = Arc<dyn Fn(&JobEvent) -> bool + Send + Sync>;

/// Sent as `catalog-updated` after a refresh, guide import or VOD sync commits (P2-06).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogUpdated {
    pub source_id: String,
    /// "channels" (catalogue, M3U VOD included), "guide", "movies" or "series".
    pub kinds: Vec<String>,
}

type UpdatedSink = Arc<dyn Fn(&CatalogUpdated) + Send + Sync>;

pub struct JobManager {
    next_id: AtomicU64,
    jobs: Mutex<HashMap<u64, Job>>,
    /// Single-flight jobs by key; an entry is removed when its job ends.
    flights: Mutex<HashMap<String, Job>>,
    sinks: Mutex<Vec<Sink>>,
    updated: Mutex<Option<UpdatedSink>>,
    /// Set when the app starts closing: jobs started afterwards begin cancelled.
    closing: AtomicBool,
    me: Weak<JobManager>,
}

struct Progress {
    phase: String,
    current: u64,
    total: u64,
    last_emit: Option<Instant>,
    pending: bool,
}

struct JobInner {
    id: u64,
    kind: String,
    source_id: String,
    source_name: String,
    cancel: AtomicBool,
    cancel_notify: tokio::sync::Notify,
    finished: AtomicBool,
    progress: Mutex<Progress>,
    /// The single-flight key, for jobs started by `start_single`.
    key: Option<String>,
    done: tokio::sync::watch::Sender<Option<Outcome>>,
    mgr: Weak<JobManager>,
}

/// A running job. Cheap to clone; all clones are the same job.
#[derive(Clone)]
pub struct Job(Arc<JobInner>);

/// Owns a job's lifetime: [`JobGuard::finish`] sends its terminal event. Dropped without
/// finishing (a panic, a dropped future), it reports the job as failed so the UI never keeps
/// a row for a job that is gone.
pub struct JobGuard(Job);

impl JobManager {
    pub fn new() -> Arc<Self> {
        Arc::new_cyclic(|me| JobManager {
            next_id: AtomicU64::new(1),
            jobs: Mutex::new(HashMap::new()),
            flights: Mutex::new(HashMap::new()),
            sinks: Mutex::new(Vec::new()),
            updated: Mutex::new(None),
            closing: AtomicBool::new(false),
            me: me.clone(),
        })
    }

    pub fn start(&self, kind: &str, source_id: &str, source_name: &str, phase: &str) -> JobGuard {
        let job = self.create(kind, source_id, source_name, phase, None);
        self.announce(&job);
        JobGuard(job)
    }

    /// Starts the job unless the same (kind, variant, source) is already running, in which
    /// case the caller follows the running one (P2-05). `variant` separates jobs of one kind
    /// that download different things, such as VOD movies and series.
    pub fn start_single(&self, kind: &str, variant: &str, source_id: &str, source_name: &str, phase: &str) -> Flight {
        let key = format!("{kind}/{variant}/{source_id}");
        let job = {
            let mut flights = self.flights.lock();
            if let Some(running) = flights.get(&key) {
                if !running.0.finished.load(Ordering::Acquire) {
                    return Flight::Follow(Follower { job_id: running.id(), rx: running.0.done.subscribe() });
                }
            }
            let job = self.create(kind, source_id, source_name, phase, Some(key.clone()));
            flights.insert(key, job.clone());
            job
        };
        self.announce(&job);
        Flight::Lead(JobGuard(job))
    }

    fn create(&self, kind: &str, source_id: &str, source_name: &str, phase: &str, key: Option<String>) -> Job {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let job = Job(Arc::new(JobInner {
            id,
            kind: kind.to_string(),
            source_id: source_id.to_string(),
            source_name: source_name.to_string(),
            // After shutdown() a job (a VOD sync queued behind a guide sync, say) starts
            // cancelled, so it stops at its first check instead of failing on the closed lane.
            cancel: AtomicBool::new(self.closing.load(Ordering::Acquire)),
            cancel_notify: tokio::sync::Notify::new(),
            finished: AtomicBool::new(false),
            progress: Mutex::new(Progress {
                phase: phase.to_string(),
                current: 0,
                total: 0,
                last_emit: None,
                pending: false,
            }),
            key,
            done: tokio::sync::watch::channel(None).0,
            mgr: self.me.clone(),
        }));
        self.jobs.lock().insert(id, job.clone());
        job
    }

    /// Sends a new job's first event (outside the flights lock: a sink may be slow).
    fn announce(&self, job: &Job) {
        let mut p = job.0.progress.lock();
        p.last_emit = Some(Instant::now());
        self.emit(&job.event(&p, JobState::Running, None));
    }

    /// Adds a subscriber and returns the jobs running now, so a late subscriber can draw them.
    pub fn subscribe(&self, sink: impl Fn(&JobEvent) -> bool + Send + Sync + 'static) -> Vec<JobEvent> {
        {
            let mut sinks = self.sinks.lock();
            sinks.push(Arc::new(sink));
            let excess = sinks.len().saturating_sub(MAX_SINKS);
            sinks.drain(..excess);
        }
        self.snapshot()
    }

    pub fn snapshot(&self) -> Vec<JobEvent> {
        let jobs: Vec<Job> = self.jobs.lock().values().cloned().collect();
        let mut out: Vec<JobEvent> = jobs
            .iter()
            .map(|j| {
                let p = j.0.progress.lock();
                j.event(&p, JobState::Running, None)
            })
            .collect();
        out.sort_by_key(|e| e.job_id);
        out
    }

    /// Asks a job to stop. False when no such job is running.
    pub fn cancel(&self, job_id: u64) -> bool {
        let job = self.jobs.lock().get(&job_id).cloned();
        match job {
            Some(j) => {
                j.cancel();
                true
            }
            None => false,
        }
    }

    /// The app is closing: cancels every running job and every job started from now on.
    /// Returns how many were running.
    pub fn shutdown(&self) -> usize {
        self.closing.store(true, Ordering::Release);
        self.cancel_all()
    }

    /// Asks every running job to stop.
    pub fn cancel_all(&self) -> usize {
        let jobs: Vec<Job> = self.jobs.lock().values().cloned().collect();
        for j in &jobs {
            j.cancel();
        }
        jobs.len()
    }

    pub fn running(&self) -> usize {
        self.jobs.lock().len()
    }

    /// True once the teardown has begun.
    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// Where `catalog-updated` goes (the app sets an emitter at start-up).
    pub fn on_catalog_updated(&self, sink: impl Fn(&CatalogUpdated) + Send + Sync + 'static) {
        *self.updated.lock() = Some(Arc::new(sink));
    }

    /// Announces that a source's data changed in a commit (P2-06).
    pub fn catalog_updated(&self, source_id: &str, kinds: &[&str]) {
        let sink = self.updated.lock().clone();
        if let Some(s) = sink {
            s(&CatalogUpdated { source_id: source_id.to_string(), kinds: kinds.iter().map(|k| k.to_string()).collect() });
        }
    }

    fn emit(&self, ev: &JobEvent) {
        let sinks: Vec<Sink> = self.sinks.lock().clone();
        let mut dead = Vec::new();
        for (i, s) in sinks.iter().enumerate() {
            if !s(ev) {
                dead.push(Arc::as_ptr(&sinks[i]) as *const () as usize);
            }
        }
        if !dead.is_empty() {
            self.sinks
                .lock()
                .retain(|s| !dead.contains(&(Arc::as_ptr(s) as *const () as usize)));
        }
    }
}

impl Job {
    pub fn id(&self) -> u64 {
        self.0.id
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancel.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        self.0.cancel.store(true, Ordering::Release);
        self.0.cancel_notify.notify_waiters();
    }

    /// `Err(AppError::Cancelled)` once the job has been cancelled.
    pub fn check(&self) -> AppResult<()> {
        if self.is_cancelled() {
            Err(AppError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Resolves once the job is cancelled.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.0.cancel_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    /// Runs `fut` until it finishes or the job is cancelled; dropping `fut` on cancel stops
    /// any request it has in flight.
    pub async fn cancellable<T>(&self, fut: impl std::future::Future<Output = AppResult<T>>) -> AppResult<T> {
        tokio::select! {
            biased;
            _ = self.cancelled() => Err(AppError::Cancelled),
            r = fut => r,
        }
    }

    /// Starts a new phase; its first report always goes out.
    pub fn phase(&self, phase: &str, total: u64) {
        self.report(phase, 0, total);
    }

    /// Progress in the current phase.
    pub fn progress(&self, current: u64, total: u64) {
        let phase = self.0.progress.lock().phase.clone();
        self.report(&phase, current, total);
    }

    pub fn report(&self, phase: &str, current: u64, total: u64) {
        let Some(mgr) = self.0.mgr.upgrade() else { return };
        let mut p = self.0.progress.lock();
        let now = Instant::now();
        if p.phase != phase {
            if p.pending {
                mgr.emit(&self.event(&p, JobState::Running, None));
            }
            p.phase = phase.to_string();
            p.current = current;
            p.total = total;
            p.pending = false;
            p.last_emit = Some(now);
            mgr.emit(&self.event(&p, JobState::Running, None));
            return;
        }
        p.current = current;
        p.total = total;
        let due = p.last_emit.map_or(true, |t| now.duration_since(t) >= MIN_EMIT_INTERVAL)
            || (total > 0 && current >= total);
        if due {
            p.pending = false;
            p.last_emit = Some(now);
            mgr.emit(&self.event(&p, JobState::Running, None));
        } else {
            p.pending = true;
        }
    }

    fn finish_with(&self, state: JobState, message: Option<String>) {
        if self.0.finished.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(mgr) = self.0.mgr.upgrade() else { return };
        {
            let mut p = self.0.progress.lock();
            if p.pending {
                p.pending = false;
                mgr.emit(&self.event(&p, JobState::Running, None));
            }
            mgr.emit(&self.event(&p, state, message.clone()));
        }
        mgr.jobs.lock().remove(&self.0.id);
        if let Some(key) = &self.0.key {
            let mut flights = mgr.flights.lock();
            if flights.get(key).map(|j| j.id()) == Some(self.0.id) {
                flights.remove(key);
            }
        }
        self.0.done.send_replace(Some(Outcome { state, message }));
    }

    fn event(&self, p: &Progress, state: JobState, message: Option<String>) -> JobEvent {
        JobEvent {
            job_id: self.0.id,
            kind: self.0.kind.clone(),
            source_id: self.0.source_id.clone(),
            source_name: self.0.source_name.clone(),
            phase: p.phase.clone(),
            current: p.current,
            total: p.total,
            state,
            message,
        }
    }
}

impl JobGuard {
    pub fn job(&self) -> &Job {
        &self.0
    }

    /// Sends the terminal event. A job that was cancelled ends as cancelled whatever its
    /// result, and its error becomes `AppError::Cancelled` (the step that noticed may have
    /// failed with something else, such as a cut-off download).
    pub fn finish<T>(self, res: AppResult<T>) -> AppResult<T> {
        let job = self.0.clone();
        std::mem::forget(self);
        if job.is_cancelled() {
            job.finish_with(JobState::Cancelled, None);
            return Err(AppError::Cancelled);
        }
        match &res {
            Ok(_) => job.finish_with(JobState::Completed, None),
            Err(e) => job.finish_with(JobState::Failed, Some(e.to_string())),
        }
        res
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        let state = if self.0.is_cancelled() { JobState::Cancelled } else { JobState::Failed };
        self.0.finish_with(state, Some("the job stopped unexpectedly".into()));
    }
}

tokio::task_local! {
    static TASK_JOB: Job;
}

thread_local! {
    static THREAD_JOB: RefCell<Option<Job>> = const { RefCell::new(None) };
}

/// Runs `fut` with `job` as the current job of its task.
pub async fn scope<F: std::future::Future>(job: Job, fut: F) -> F::Output {
    TASK_JOB.scope(job, fut).await
}

/// The job of the current task, or of the current blocking thread.
pub fn current() -> Option<Job> {
    TASK_JOB
        .try_with(|j| j.clone())
        .ok()
        .or_else(|| THREAD_JOB.with(|c| c.borrow().clone()))
}

/// Makes `job` the current job of this (blocking) thread until the guard drops.
pub fn enter(job: Job) -> EnterGuard {
    let prev = THREAD_JOB.with(|c| c.borrow_mut().replace(job));
    EnterGuard(prev)
}

pub struct EnterGuard(Option<Job>);

impl Drop for EnterGuard {
    fn drop(&mut self) {
        let prev = self.0.take();
        THREAD_JOB.with(|c| *c.borrow_mut() = prev);
    }
}

/// Reports progress to the current job, if any, and fails once it is cancelled. Bulk writes
/// call it every few hundred rows; outside a job it does nothing.
pub fn checkpoint(phase: &str, current: u64, total: u64) -> AppResult<()> {
    match current_thread_job() {
        Some(j) => {
            j.report(phase, current, total);
            j.check()
        }
        None => Ok(()),
    }
}

/// Runs `fut` until it finishes or the current job, if any, is cancelled.
pub async fn cancellable<T>(fut: impl std::future::Future<Output = AppResult<T>>) -> AppResult<T> {
    match current() {
        Some(j) => j.cancellable(fut).await,
        None => fut.await,
    }
}

/// Fails once the current job, if any, is cancelled.
pub fn check() -> AppResult<()> {
    match current() {
        Some(j) => j.check(),
        None => Ok(()),
    }
}

fn current_thread_job() -> Option<Job> {
    THREAD_JOB.with(|c| c.borrow().clone()).or_else(|| TASK_JOB.try_with(|j| j.clone()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collecting(mgr: &JobManager) -> Arc<Mutex<Vec<JobEvent>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = Arc::clone(&seen);
        mgr.subscribe(move |ev| {
            s.lock().push(ev.clone());
            true
        });
        seen
    }

    #[test]
    fn throttles_to_ten_hz_but_keeps_first_phase_changes_totals_and_terminal() {
        let mgr = JobManager::new();
        let seen = collecting(&mgr);
        let g = mgr.start("catalog", "s1", "Source", "download");
        let job = g.job().clone();
        job.phase("download", 1000);
        for i in 1..=500 {
            job.progress(i, 1000); // all inside one interval: coalesced
        }
        job.phase("save", 10); // the pending download report goes out first
        job.progress(10, 10); // reaches its total: goes out at once
        let _ = g.finish(Ok::<(), AppError>(()));
        let ev = seen.lock().clone();
        let tags: Vec<(String, u64, JobState)> = ev.iter().map(|e| (e.phase.clone(), e.current, e.state)).collect();
        assert_eq!(
            tags,
            vec![
                ("download".into(), 0, JobState::Running),
                ("download".into(), 500, JobState::Running),
                ("save".into(), 0, JobState::Running),
                ("save".into(), 10, JobState::Running),
                ("save".into(), 10, JobState::Completed),
            ],
            "first report of the 500 coalesced into the phase-change flush"
        );
        assert_eq!(mgr.running(), 0);
    }

    #[test]
    fn emits_again_after_the_interval() {
        let mgr = JobManager::new();
        let seen = collecting(&mgr);
        let g = mgr.start("epg", "s1", "Source", "guide");
        let job = g.job().clone();
        job.progress(1, 0);
        std::thread::sleep(MIN_EMIT_INTERVAL + Duration::from_millis(20));
        job.progress(2, 0);
        drop(g);
        let currents: Vec<u64> = seen.lock().iter().map(|e| e.current).collect();
        assert_eq!(currents, vec![0, 2, 2], "start, the report after the interval, terminal");
        assert_eq!(seen.lock().last().unwrap().state, JobState::Failed, "dropped unfinished");
    }

    #[test]
    fn cancel_reaches_checkpoints_on_entered_threads_and_wins_over_other_errors() {
        let mgr = JobManager::new();
        let seen = collecting(&mgr);
        let g = mgr.start("catalog", "s1", "Source", "save");
        let job = g.job().clone();
        let worker = {
            let job = job.clone();
            std::thread::spawn(move || {
                let _e = enter(job);
                let mut rows = 0u64;
                loop {
                    rows += 500;
                    if let Err(e) = checkpoint("save", rows, 0) {
                        return (rows, e);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            })
        };
        std::thread::sleep(Duration::from_millis(30));
        assert!(mgr.cancel(job.id()));
        let (_, err) = worker.join().unwrap();
        assert!(matches!(err, AppError::Cancelled));
        assert!(checkpoint("save", 1, 1).is_ok(), "no job on this thread");
        let res = g.finish::<()>(Err(AppError::Invalid("download cut off".into())));
        assert!(matches!(res, Err(AppError::Cancelled)));
        assert_eq!(seen.lock().last().unwrap().state, JobState::Cancelled);
        assert!(!mgr.cancel(job.id()), "finished jobs are gone");
    }

    #[tokio::test]
    async fn cancellable_stops_a_pending_future_and_scope_sets_current() {
        let mgr = JobManager::new();
        let g = mgr.start("vod", "s1", "Source", "titles");
        let job = g.job().clone();
        let canceller = {
            let job = job.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                job.cancel();
            })
        };
        let t = Instant::now();
        let r = scope(job.clone(), async {
            assert_eq!(current().map(|j| j.id()), Some(job.id()));
            job.cancellable(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok::<(), AppError>(())
            })
            .await
        })
        .await;
        assert!(matches!(r, Err(AppError::Cancelled)));
        assert!(t.elapsed() < Duration::from_secs(1));
        assert!(current().is_none(), "scope ended");
        canceller.await.unwrap();
        let _ = g.finish(r);
    }

    #[test]
    fn after_shutdown_new_jobs_start_cancelled() {
        let mgr = JobManager::new();
        let running = mgr.start("epg", "s1", "Source", "guide");
        assert_eq!(mgr.shutdown(), 1);
        assert!(running.job().is_cancelled());
        let later = mgr.start("vod", "s1", "Source", "titles");
        assert!(later.job().is_cancelled(), "a job queued behind the cancelled one");
        assert!(matches!(later.finish(Ok::<(), AppError>(())), Err(AppError::Cancelled)));
        let _ = running.finish(Ok::<(), AppError>(()));
    }

    #[tokio::test]
    async fn a_second_start_of_the_same_job_follows_it_and_gets_its_outcome() {
        let mgr = JobManager::new();
        let Flight::Lead(lead) = mgr.start_single("vod", "movies", "s1", "Source", "download") else {
            panic!("nothing was running")
        };
        let Flight::Follow(f1) = mgr.start_single("vod", "movies", "s1", "Source", "download") else {
            panic!("the same job is running")
        };
        assert_eq!(f1.job_id(), lead.job().id());
        let Flight::Lead(other) = mgr.start_single("vod", "series", "s1", "Source", "download") else {
            panic!("another variant runs on its own")
        };
        let Flight::Lead(other_src) = mgr.start_single("vod", "movies", "s2", "Source 2", "download") else {
            panic!("another source runs on its own")
        };
        assert_eq!(mgr.running(), 3);
        let waiter = tokio::spawn(f1.outcome());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "the follower waits for the leader");
        let _ = lead.finish::<()>(Err(AppError::Invalid("HTTP 503".into())));
        let o = waiter.await.unwrap();
        assert_eq!(o.state, JobState::Failed);
        assert!(matches!(o.into_result(), Err(AppError::Invalid(m)) if m.contains("503")));
        // A follower that arrives after the end gets a new job.
        assert!(matches!(mgr.start_single("vod", "movies", "s1", "Source", "download"), Flight::Lead(_)));
        let _ = other.finish(Ok::<(), AppError>(()));
        let _ = other_src.finish(Ok::<(), AppError>(()));
    }

    #[tokio::test]
    async fn followers_see_completed_and_cancelled_and_a_dropped_leader() {
        let mgr = JobManager::new();
        for end in ["completed", "cancelled", "dropped"] {
            let Flight::Lead(lead) = mgr.start_single("catalog", "", "s1", "Source", "download") else { panic!() };
            let Flight::Follow(f) = mgr.start_single("catalog", "", "s1", "Source", "download") else { panic!() };
            match end {
                "completed" => {
                    let _ = lead.finish(Ok::<(), AppError>(()));
                    assert!(f.outcome().await.into_result().is_ok());
                }
                "cancelled" => {
                    lead.job().cancel();
                    let _ = lead.finish(Ok::<(), AppError>(()));
                    assert!(matches!(f.outcome().await.into_result(), Err(AppError::Cancelled)));
                }
                _ => {
                    drop(lead);
                    assert_eq!(f.outcome().await.state, JobState::Failed);
                }
            }
        }
        assert_eq!(mgr.running(), 0);
    }

    #[test]
    fn a_failing_sink_is_dropped() {
        let mgr = JobManager::new();
        let calls = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&calls);
        mgr.subscribe(move |_| {
            c.fetch_add(1, Ordering::Relaxed);
            false
        });
        let g = mgr.start("epg", "s1", "Source", "guide");
        g.job().phase("save", 1);
        let _ = g.finish(Ok::<(), AppError>(()));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}
