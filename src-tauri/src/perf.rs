//! Performance log (P2-01). With `ECHO_PERF=1`, every closed `tracing` span whose name starts
//! with `perf.` becomes one JSON line in `%LOCALAPPDATA%\\EchoStreamTV\\logs\\perf-<date>.jsonl`:
//! `{"ts":"<utc>","span":"perf.zap","ms":1.234,<fields>}`. The time is wall time from creation to
//! close. Without the variable no subscriber is installed and the spans cost almost nothing.
//!
//! Span names: `perf.launch`, `perf.zap`, `perf.search`, `perf.vod_page`, `perf.epg_import`,
//! `perf.epg_window` (Audit section 2.6); start-up adds `perf.db_open`, `perf.migration` (one per
//! schema step that runs, field `version`) and `perf.dvr_reconcile` (P2-21).

use std::io::Write;
use std::time::Instant;

use parking_lot::Mutex;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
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
