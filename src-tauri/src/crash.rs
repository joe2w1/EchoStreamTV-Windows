//! Crash log (P1-16). The release build aborts on panic, so the hook is the last code that runs:
//! it writes `%LOCALAPPDATA%\\EchoStreamTV\\logs\\crash-<utc>.log` (message, thread, location and a
//! backtrace, passed through the log scrubber), then tries a WAL checkpoint without waiting for
//! any lock, then hands over to the default hook.

use std::sync::{Arc, OnceLock, Weak};

use crate::db::sqlite::Database;

static CRASH_DB: OnceLock<Weak<Database>> = OnceLock::new();

/// Lets the hook checkpoint the database. Holds only a weak reference.
pub fn set_crash_db(db: &Arc<Database>) {
    let _ = CRASH_DB.set(Arc::downgrade(db));
}

/// Installs the hook once; call it first in `run()`.
pub fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "<non-string panic payload>".into());
            let location = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "<unknown>".into());
            let thread = std::thread::current();
            let backtrace = std::backtrace::Backtrace::force_capture().to_string();
            let report = format_crash_report(thread.name().unwrap_or("<unnamed>"), &location, &message, &backtrace);
            let _ = write_crash_log(&report);
            // Best effort: never wait for a lock here, the panicking thread may hold the writer.
            if let Some(db) = CRASH_DB.get().and_then(Weak::upgrade) {
                db.try_checkpoint_wal();
            }
            default_hook(info);
        }));
    });
}

/// The crash report, scrubbed line by line (a panic message can quote a URL with credentials).
pub fn format_crash_report(thread: &str, location: &str, message: &str, backtrace: &str) -> String {
    let raw = format!(
        "EchoStreamTV {} crashed at {}\nthread: {thread}\nlocation: {location}\nmessage: {message}\n\nbacktrace:\n{backtrace}\n",
        env!("CARGO_PKG_VERSION"),
        chrono::Utc::now().to_rfc3339(),
    );
    raw.lines()
        .map(crate::security::log_scrub::scrub_sensitive)
        .collect::<Vec<_>>()
        .join("\n")
}

fn write_crash_log(report: &str) -> std::io::Result<std::path::PathBuf> {
    let dir = crate::db::app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("EchoStreamTV"))
        .join("logs");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!(
        "crash-{}-{}.log",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ"),
        std::process::id()
    ));
    std::fs::write(&path, report)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_report_has_the_location_and_no_secret() {
        let r = format_crash_report(
            "player-event-loop",
            "src\\player\\manager.rs:123:9",
            "boom password=hunter2 at http://u:hunter3@h/x?password=hunter4 /live/user/hunter5/1.ts",
            "   0: echostream_tv_lib::player::manager::f\n             at password: hunter6",
        );
        assert!(r.contains("location: src\\player\\manager.rs:123:9"), "{r}");
        assert!(r.contains("thread: player-event-loop"));
        for s in ["hunter2", "hunter3", "hunter4", "hunter5", "hunter6"] {
            assert!(!r.contains(s), "{s} leaked: {r}");
        }
        assert!(r.contains("backtrace:\n   0: echostream_tv_lib::player::manager::f"));
    }
}
