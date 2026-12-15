//! Performance log (P2-01). With `ECHO_PERF=1`, every closed `tracing` span whose name starts
//! with `perf.` becomes one JSON line in `%LOCALAPPDATA%\\EchoStreamTV\\logs\\perf-<date>.jsonl`:
//! `{"ts":"<utc>","span":"perf.zap","ms":1.234,<fields>}`. The time is wall time from creation to
//! close. Without the variable no subscriber is installed and the spans cost almost nothing.
//!
//! Span names: `perf.launch`, `perf.zap`, `perf.search`, `perf.vod_page`, `perf.epg_import`,
//! `perf.epg_window` (Audit section 2.6); start-up adds `perf.db_open`, `perf.migration` (one per
//! schema step that runs, field `version`) and `perf.dvr_reconcile` (P2-21); every per-channel
//! guide call to a provider adds `perf.epg_fallback` with `in_flight`, the calls running then (P3-08).
//! `perf.zap_play` is `PlayerManager::play_primary`, with `mv_stop_ms`, `sync_ms` and `sync`
//! (how the video window was placed: `skip`, `post` or `wait`) recorded as it runs (P3-23).

use std::io::Write;
use std::time::Instant;

use parking_lot::Mutex;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::Subscriber;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;

struct Started(Instant, serde_json::Map<String, serde_json::Value>);

struct Fields<'a>(&'a mut serde_json::Map<String, serde_json::Value>);

impl Visit for Fields<'_> {
    fn record_i64(&mut self, f: &Field, v: i64) {
        self.0.insert(f.name().into(), v.into());
    }
    fn record_u64(&mut self, f: &Field, v: u64) {
        self.0.insert(f.name().into(), v.into());
    }
    fn record_f64(&mut self, f: &Field, v: f64) {
        self.0.insert(f.name().into(), v.into());
    }
    fn record_bool(&mut self, f: &Field, v: bool) {
        self.0.insert(f.name().into(), v.into());
    }
    fn record_str(&mut self, f: &Field, v: &str) {
        self.0.insert(f.name().into(), v.into());
    }
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        self.0.insert(f.name().into(), format!("{v:?}").into());
    }
}

pub struct PerfLayer {
    out: Mutex<std::fs::File>,
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for PerfLayer {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if !attrs.metadata().name().starts_with("perf.") {
            return;
        }
        let mut fields = serde_json::Map::new();
        attrs.record(&mut Fields(&mut fields));
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(Started(Instant::now(), fields));
        }
    }

    /// Fields recorded after the span opened (`span.record(...)`) join its line.
    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut ext = span.extensions_mut();
        if let Some(Started(_, fields)) = ext.get_mut::<Started>() {
            values.record(&mut Fields(fields));
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        let ext = span.extensions();
        let Some(Started(t0, fields)) = ext.get::<Started>() else { return };
        let mut line = serde_json::Map::new();
        line.insert("ts".into(), chrono::Utc::now().to_rfc3339().into());
        line.insert("span".into(), span.name().into());
        line.insert("ms".into(), ((t0.elapsed().as_secs_f64() * 1e6).round() / 1e3).into());
        for (k, v) in fields {
            line.insert(k.clone(), v.clone());
        }
        let mut f = self.out.lock();
        let _ = writeln!(f, "{}", serde_json::Value::Object(line));
    }
}

/// `perf.launch` with `phase = "ready"` (P2-21): opened by `launch_started` right after `init`,
/// closed when the renderer first shows the channel list, so it is start to channel list.
static LAUNCH_READY: Mutex<Option<(Instant, tracing::Span)>> = parking_lot::const_mutex(None);

pub fn launch_started() {
    *LAUNCH_READY.lock() = Some((Instant::now(), tracing::info_span!("perf.launch", phase = "ready")));
}

static READY: Mutex<bool> = parking_lot::const_mutex(false);
static READY_CV: parking_lot::Condvar = parking_lot::Condvar::new();

/// Closes the launch span and wakes `wait_launch_ready`. Returns the milliseconds since
/// `launch_started` the first time only.
pub fn launch_ready() -> Option<f64> {
    *READY.lock() = true;
    READY_CV.notify_all();
    let (t0, span) = LAUNCH_READY.lock().take()?;
    drop(span);
    Some(t0.elapsed().as_secs_f64() * 1e3)
}

/// Waits until the renderer has shown the channel list, or `timeout`. Work that can wait for
/// the first screen (P2-21) starts after it. Returns whether the list was shown.
pub fn wait_launch_ready(timeout: std::time::Duration) -> bool {
    let mut ready = READY.lock();
    READY_CV.wait_while_for(&mut ready, |r| !*r, timeout);
    *ready
}

/// Times each poll of a future: the synchronous work between two awaits, during which the future
/// holds a Tokio worker. When dropped (finished or aborted) it writes one `perf.task_polls` line
/// with `polls`, `max_poll_us` and `over_10ms` (P2-19: blocking disk and database calls in the
/// recorder and timeshift tasks).
pub struct PollTimed<F> {
    name: &'static str,
    inner: std::pin::Pin<Box<F>>,
    polls: u64,
    max_us: u64,
    over_10ms: u64,
}

impl<F> PollTimed<F> {
    pub fn new(name: &'static str, inner: F) -> Self {
        Self { name, inner: Box::pin(inner), polls: 0, max_us: 0, over_10ms: 0 }
    }
}

impl<F: std::future::Future> std::future::Future for PollTimed<F> {
    type Output = F::Output;
    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<F::Output> {
        let t = Instant::now();
        let r = self.inner.as_mut().poll(cx);
        let us = t.elapsed().as_micros() as u64;
        self.polls += 1;
        self.max_us = self.max_us.max(us);
        if us > 10_000 {
            self.over_10ms += 1;
        }
        r
    }
}

impl<F> Drop for PollTimed<F> {
    fn drop(&mut self) {
        let _s = tracing::info_span!(
            "perf.task_polls",
            task = self.name,
            polls = self.polls,
            max_poll_us = self.max_us,
            over_10ms = self.over_10ms
        )
        .entered();
    }
}

/// Installs the layer when `ECHO_PERF=1`. Call once, first thing in `run()`.
pub fn init() {
    if std::env::var("ECHO_PERF").ok().as_deref() != Some("1") {
        return;
    }
    let Ok(dir) = crate::db::app_data_dir().map(|d| d.join("logs")) else { return };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(format!("perf-{}.jsonl", chrono::Local::now().format("%Y-%m-%d")));
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) else { return };
    let _ = tracing_subscriber::registry().with(PerfLayer { out: Mutex::new(file) }).try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P3-23: a field recorded after the span opened is written with the span's line.
    #[test]
    fn fields_recorded_later_join_the_line() {
        let path = std::env::temp_dir().join(format!("echostream-perf-test-{}.jsonl", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        let sub = tracing_subscriber::registry().with(PerfLayer { out: Mutex::new(file) });
        tracing::subscriber::with_default(sub, || {
            let span = tracing::info_span!(
                "perf.test_record",
                early = 1u64,
                late_ms = tracing::field::Empty,
                how = tracing::field::Empty
            );
            span.record("late_ms", 2.5f64);
            span.record("how", "skip");
            drop(span);
            // Not a perf span: no line.
            drop(tracing::info_span!("other.span", x = 1u64));
        });
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 1, "{text}");
        let l = &lines[0];
        assert_eq!(l["span"], "perf.test_record");
        assert_eq!(l["early"], 1);
        assert_eq!(l["late_ms"], 2.5);
        assert_eq!(l["how"], "skip");
        assert!(l["ms"].is_number());
    }
}
