//! Start-up status (P2-24). When the database needs a schema migration, `setup` shows the window
//! at once and migrates on its own thread; the renderer polls `startup_status` (and listens for
//! `startup-progress`) and starts its own boot only once the state is `ready`, so no command that
//! needs `AppState` runs before it is managed.

use parking_lot::Mutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

use std::sync::Arc;

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartupStatus {
    /// "ready", "migrating" or "failed".
    pub state: &'static str,
    pub from_version: i64,
    pub to_version: i64,
    /// The migration step running now (0 before the first).
    pub step_version: i64,
    pub step_name: String,
    /// Steps started so far, of `steps_total`.
    pub step_index: i64,
    pub steps_total: i64,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct Startup {
    status: Mutex<StartupStatus>,
}

pub const PROGRESS_EVENT: &str = "startup-progress";

impl Startup {
    pub fn ready() -> Self {
        Self { status: Mutex::new(StartupStatus { state: "ready", ..Default::default() }) }
    }

    pub fn migrating(from: i64, to: i64) -> Self {
        Self {
            status: Mutex::new(StartupStatus {
                state: "migrating",
                from_version: from,
                to_version: to,
                steps_total: (to - from).max(0),
                ..Default::default()
            }),
        }
    }

    pub fn snapshot(&self) -> StartupStatus {
        self.status.lock().clone()
    }

    pub fn step(&self, app: &AppHandle, version: i64, name: &str) {
        let snap = {
            let mut s = self.status.lock();
            s.step_version = version;
            s.step_name = name.to_string();
            s.step_index = (version - s.from_version).clamp(0, s.steps_total);
            s.clone()
        };
        let _ = app.emit(PROGRESS_EVENT, snap);
    }

    pub fn finish(&self, app: &AppHandle, result: Result<(), String>) {
        let snap = {
            let mut s = self.status.lock();
            match result {
                Ok(()) => s.state = "ready",
                Err(e) => {
                    s.state = "failed";
                    s.error = Some(e);
                }
            }
            s.clone()
        };
        let _ = app.emit(PROGRESS_EVENT, snap);
    }
}

/// Synchronous on purpose: it runs on the UI thread, so its round trip also shows whether that
/// thread is free while the migration runs.
#[tauri::command]
pub fn startup_status(startup: State<'_, Arc<Startup>>) -> StartupStatus {
    startup.snapshot()
}
