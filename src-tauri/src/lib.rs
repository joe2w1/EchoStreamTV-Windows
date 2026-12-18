pub mod bookkeeping;
pub mod commands;
pub mod crash;
pub mod db;
pub mod downloads;
pub mod epg_cache;
pub mod error;
pub mod jobs;
pub mod models;
pub mod net;
pub mod parsers;
pub mod perf;
pub mod player;
pub mod recording;
pub mod relay;
pub mod scheduler;
pub mod security;
pub mod startup;
pub mod teardown;

/// The user agent for requests that have none of their own, with the version from `Cargo.toml`
/// (kept equal to `VERSION` by `scripts/version.mjs`).
pub const USER_AGENT: &str = concat!("EchoStreamTV/", env!("CARGO_PKG_VERSION"));

use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use tauri::{AppHandle, LogicalSize, Manager, Size, WindowEvent};

use crate::commands::AppState;
use crate::db::app_data_dir;
use crate::db::sqlite::Database;
use crate::player::manager::PlayerManager;
use crate::security::vault::ZeroizingSourceCredentials;

/// Debug aid (P1-17, feature `deadlock_detection`): every 10 s, asks parking_lot for lock cycles
/// and appends any it finds, with each thread's backtrace, to `deadlock_report.txt` in the data
/// directory (and stderr). Never compiled into a normal build.
#[cfg(feature = "deadlock_detection")]
fn spawn_deadlock_detector() {
    let _ = std::thread::Builder::new()
        .name("deadlock-detector".into())
        .spawn(|| loop {
            std::thread::sleep(Duration::from_secs(10));
            let cycles = parking_lot::deadlock::check_deadlock();
            if cycles.is_empty() {
                continue;
            }
            let mut report = format!(
                "{} lock cycle(s) detected at {}\n",
                cycles.len(),
                chrono::Local::now().to_rfc3339()
            );
            for (i, threads) in cycles.iter().enumerate() {
                report.push_str(&format!("cycle {i}:\n"));
                for t in threads {
                    report.push_str(&format!("  thread {:?}\n{:?}\n", t.thread_id(), t.backtrace()));
                }
            }
            eprintln!("{report}");
            if let Ok(dir) = app_data_dir() {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("deadlock_report.txt"))
                {
                    let _ = f.write_all(report.as_bytes());
                }
            }
        });
}

/// Everything `setup` does once the database is open: on the UI thread, at once when no migration
/// is due, otherwise after it (P2-24).
fn finish_setup(app: &AppHandle, db: Arc<Database>, installer_setup_mode: bool) -> Result<(), Box<dyn std::error::Error>> {
    crate::crash::set_crash_db(&db);
    let http = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(90))
        .user_agent(USER_AGENT)
        .build()?;

    let window = app
        .get_webview_window("main")
        .expect("main window must exist");

    let hwnd = window
        .hwnd()
        .map(|h| h.0 as isize)
        .unwrap_or(0);

    let live_share = crate::recording::live_share::LiveShare::new();
    let dvr = crate::recording::DvrManager::new(
        Arc::clone(&db),
        app_data_dir()?.join("recordings"),
        Arc::clone(&live_share),
    );
    // Rows a crash or a killed process left in `recording` (P1-19), before the first tick.
    let (reconciled, continued) = {
        let _perf = tracing::info_span!("perf.dvr_reconcile").entered();
        dvr.reconcile_interrupted()
    };
    if reconciled > 0 {
        eprintln!("DVR: {reconciled} interrupted recording(s) settled, {continued} continued");
    }
    dvr.spawn_scheduler();
    dvr.spawn_progress_events(app.clone());

    let player = PlayerManager::new(
        app.clone(),
        Arc::clone(&db),
        http.clone(),
        hwnd,
        Arc::clone(&live_share),
    );

    let initial_playback = db.get_playback_settings().unwrap_or_default();
    let playback_settings = Arc::new(RwLock::new(initial_playback));
    let creds_cache = Arc::new(RwLock::new(HashMap::<String, ZeroizingSourceCredentials>::new()));
    let epg_fallback_cache = Arc::new(parking_lot::Mutex::new(crate::epg_cache::EpgFallbackCache::new(
        commands::EPG_FALLBACK_CACHE_ENTRIES,
        commands::EPG_FALLBACK_CACHE_TTL_MS,
    )));

    let zap_book = crate::bookkeeping::ZapBookkeeper::start(Arc::clone(&db));
    let jobs = crate::jobs::JobManager::new();
    // P4-11: paused at launch what the last run left running; the queue only moves when asked.
    let downloads = crate::downloads::DownloadManager::new(Arc::clone(&db), app_data_dir()?.join("downloads"));
    downloads.start(
        app.clone(),
        Arc::new(commands::DownloadResolver {
            db: Arc::clone(&db),
            player: Arc::clone(&player),
            zap_book: Arc::clone(&zap_book),
            creds_cache: Arc::clone(&creds_cache),
        }),
        {
            let player = Arc::clone(&player);
            Arc::new(move |line: &str| player.push_log(line))
        },
    );
    let teardown = crate::teardown::Teardown::new(
        Arc::clone(&player),
        Arc::clone(&dvr),
        Arc::clone(&db),
        Arc::clone(&zap_book),
        Arc::clone(&jobs),
        Arc::clone(&downloads),
    );
    app.manage(Arc::clone(&teardown));

    app.manage(AppState {
        db: Arc::clone(&db),
        http: http.clone(),
        player: Arc::clone(&player),
        live_share,
        dvr,
        epg_fallback_cache,
        installer_setup_mode,
        playback_settings: Arc::clone(&playback_settings),
        creds_cache: Arc::clone(&creds_cache),
        relay_sessions: Arc::new(crate::relay::RelaySessions::default()),
        zap_book,
        jobs: Arc::clone(&jobs),
        external: Arc::new(crate::player::external::ExternalPlayers::default()),
        downloads,
        tmdb: Arc::new(crate::parsers::tmdb::TmdbClient::new()),
    });

    let player_for_events = Arc::clone(&player);
    let teardown_for_events = Arc::clone(&teardown);
    let app_for_events = app.clone();
    let playback_for_events = Arc::clone(&playback_settings);
    let win_for_events = window.clone();
    window.on_window_event(move |ev| match ev {
        WindowEvent::Resized(_) => {
            player_for_events.set_fullscreen(win_for_events.is_fullscreen().unwrap_or(false));
            player_for_events.sync_video_bounds();
            if win_for_events.is_minimized().unwrap_or(false) {
                player_for_events.stop_multiview();
                if playback_for_events.read().pause_on_minimize {
                    player_for_events.stop_primary();
                }
            }
        }
        WindowEvent::Moved(_) => {
            player_for_events.set_fullscreen(win_for_events.is_fullscreen().unwrap_or(false));
            player_for_events.sync_video_bounds();
        }
        // P1-21: hide at once, tear down on a worker (4 s cap), then destroy the video
        // windows on the UI thread and exit.
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            let _ = win_for_events.hide();
            player_for_events.hide_host_windows();
            let teardown = Arc::clone(&teardown_for_events);
            let app = app_for_events.clone();
            let spawned = std::thread::Builder::new().name("close-requested".into()).spawn(move || {
                teardown.run_bounded(crate::teardown::TEARDOWN_CAP);
                let player = Arc::clone(teardown.player());
                let app_main = app.clone();
                let _ = app.run_on_main_thread(move || {
                    player.destroy_host_windows();
                    app_main.exit(0);
                });
            });
            if spawned.is_err() {
                teardown_for_events.run_bounded(crate::teardown::TEARDOWN_CAP);
                player_for_events.destroy_host_windows();
                app_for_events.exit(0);
            }
        }
        // Already on the UI thread; a no-op if the close button started the teardown.
        WindowEvent::Destroyed => {
            teardown_for_events.run_bounded(crate::teardown::TEARDOWN_CAP);
            player_for_events.destroy_host_windows();
        }
        _ => {}
    });

    // Auto-refresh and VOD freshness run in the backend (P2-06); the renderer only
    // reloads when `catalog-updated` arrives.
    {
        let app_for_updates = app.clone();
        jobs.on_catalog_updated(move |ev| {
            let _ = tauri::Emitter::emit(&app_for_updates, "catalog-updated", ev);
        });
    }
    if !installer_setup_mode {
        crate::scheduler::spawn(app.clone());
    }
    // Search rows a migration left to refill (P2-21; every search table since P2-13),
    // after the first screen so the channel list does not wait for them: a Search index
    // job with progress and Cancel.
    if !installer_setup_mode && db.index_pending() {
        let db_ix = Arc::clone(&db);
        let jobs_ix = Arc::clone(&jobs);
        let player_ix = Arc::clone(&player);
        let _ = std::thread::Builder::new().name("search-index".into()).spawn(move || {
            crate::perf::wait_launch_ready(Duration::from_secs(15));
            let t0 = std::time::Instant::now();
            let guard = jobs_ix.start("index", "", "Channels, VOD and TV guide", "Indexing");
            let res = {
                let _job = crate::jobs::enter(guard.job().clone());
                let _perf = tracing::info_span!("perf.index_backfill").entered();
                db_ix.run_pending_index()
            };
            match guard.finish(res) {
                Ok(n) => player_ix.push_log(&format!(
                    "Search index rebuilt after the update: {n} rows in {:.1} s",
                    t0.elapsed().as_secs_f64()
                )),
                Err(e) => player_ix.push_log(&format!(
                    "Search index rebuild stopped ({e}); it continues at the next start"
                )),
            }
        });
    }
    // Guide generations left by a crash or a teardown mid-import (listed when the
    // database opened), deleted in chunks off the start-up path (P2-08).
    {
        let db_purge = Arc::clone(&db);
        let player_purge = Arc::clone(&player);
        tauri::async_runtime::spawn_blocking(move || {
            match db_purge.purge_orphan_epg_gens() {
                Ok(0) => {}
                Ok(n) => player_purge.push_log(&format!("Removed {n} guide rows left by an unfinished import")),
                Err(e) => player_purge.push_log(&format!("Could not remove an unfinished guide import: {e}")),
            }
            match db_purge.purge_orphan_vod_gens() {
                Ok(0) => {}
                Ok(n) => player_purge.push_log(&format!("Removed {n} VOD titles left by an unfinished import or cleanup")),
                Err(e) => player_purge.push_log(&format!("Could not remove an unfinished VOD import: {e}")),
            }
            match db_purge.purge_orphan_catalog_gens() {
                Ok(0) => {}
                Ok(n) => player_purge.push_log(&format!("Removed {n} catalogue rows left by an unfinished refresh or cleanup")),
                Err(e) => player_purge.push_log(&format!("Could not remove an unfinished catalogue refresh: {e}")),
            }
        });
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    crash::install_panic_hook();
    perf::init();
    perf::launch_started();

    #[cfg(feature = "deadlock_detection")]
    spawn_deadlock_detector();

    let installer_setup_mode = std::env::args().any(|a| a == "--installer-setup");
    // P4-18: an installer that launches the account wizard over a library that already has
    // accounts (an upgrade by an installer without the upgrade check) has nothing to set up:
    // exit before any window opens, so the installer carries on at once.
    if installer_setup_mode
        && app_data_dir().is_ok_and(|dir| crate::db::sqlite::library_has_sources(&dir.join("echostream.db")))
    {
        return;
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .setup(move |app| {
            let _perf_launch = tracing::info_span!("perf.launch", phase = "setup").entered();
            let db_path = app_data_dir()?.join("echostream.db");
            if installer_setup_mode {
                let window = app
                    .get_webview_window("main")
                    .expect("main window must exist");
                let _ = window.set_title("EchoStreamTV — Initial Account Setup");
                let _ = window.set_size(Size::Logical(LogicalSize {
                    width: 780.0,
                    height: 660.0,
                }));
                let _ = window.center();
            }
            // P2-24: a schema migration runs on its own thread behind the start-up screen; the
            // rest of the set-up follows on the UI thread once the database is open.
            match crate::db::sqlite::pending_migration(&db_path)? {
                None => {
                    app.manage(Arc::new(crate::startup::Startup::ready()));
                    let db = {
                        let _perf = tracing::info_span!("perf.db_open").entered();
                        Arc::new(Database::open(&db_path)?)
                    };
                    finish_setup(app.handle(), db, installer_setup_mode)?;
                }
                Some(from) => {
                    let to = crate::db::sqlite::SCHEMA_VERSION;
                    let startup = Arc::new(crate::startup::Startup::migrating(from, to));
                    app.manage(Arc::clone(&startup));
                    let handle = app.handle().clone();
                    std::thread::Builder::new().name("db-migrate".into()).spawn(move || {
                        let opened = {
                            let _perf = tracing::info_span!("perf.db_open", from = from as u64).entered();
                            Database::open_with_progress(&db_path, &mut |version, name| {
                                startup.step(&handle, version, name)
                            })
                        };
                        let db = match opened {
                            Ok(db) => Arc::new(db),
                            Err(e) => {
                                startup.finish(&handle, Err(format!("The library could not be updated: {e}")));
                                return;
                            }
                        };
                        let main = handle.clone();
                        let queued = handle.run_on_main_thread(move || {
                            let res = {
                                let _perf = tracing::info_span!("perf.launch", phase = "setup_after_migration").entered();
                                finish_setup(&main, db, installer_setup_mode).map_err(|e| e.to_string())
                            };
                            startup.finish(&main, res);
                        });
                        if let Err(e) = queued {
                            eprintln!("start-up: could not reach the UI thread after the migration: {e}");
                        }
                    })?;
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            crate::startup::startup_status,
            commands::is_installer_setup_mode,
            commands::perf_launch_ready,
            commands::finish_installer_setup,
            commands::list_sources,
            commands::test_xtream_connection_cmd,
            commands::add_xtream_source,
            commands::add_m3u_source,
            commands::update_source,
            commands::toggle_source_active,
            commands::set_source_primary,
            commands::delete_source,
            commands::set_source_insecure_tls,
            commands::refresh_source_catalog,
            commands::list_groups,
            commands::set_group_hidden,
            commands::apply_group_preset,
            commands::list_channels,
            commands::list_group_channels,
            commands::list_channels_window,
            commands::save_channel_edit,
            commands::list_recent_channel_ids,
            commands::query_epg_window,
            commands::search_epg,
            commands::list_reminders,
            commands::add_reminder,
            commands::delete_reminder,
            commands::play_channel,
            commands::play_catchup,
            commands::play_vod_movie,
            commands::play_vod_episode,
            commands::stop_playback,
            commands::get_external_player_settings,
            commands::save_external_player_settings,
            commands::find_external_players,
            commands::play_external,
            commands::external_player_status,
            commands::close_external_player,
            commands::debug_external_seek,
            commands::list_downloads,
            commands::enqueue_download,
            commands::pause_download,
            commands::resume_download,
            commands::cancel_download,
            commands::remove_download,
            commands::play_download,
            commands::show_download,
            commands::get_tmdb_settings,
            commands::save_tmdb_settings,
            commands::check_tmdb_key,
            commands::tmdb_cache_stats,
            commands::clear_tmdb_cache,
            commands::tmdb_enrich,
            commands::vod_title_sources,
            commands::set_vod_source_pin,
            commands::retry_playback,
            commands::toggle_pause,
            commands::toggle_mute,
            commands::set_volume,
            commands::seek_relative,
            commands::seek_absolute,
            commands::select_track,
            commands::get_telemetry,
            commands::get_player_logs,
            commands::get_diagnostic_logs,
            commands::get_playback_report,
            commands::debug_force_vo_fallback,
            commands::debug_video_windows,
            commands::debug_underlay_sync,
            commands::debug_live_share,
            commands::debug_mpv_property,
            commands::debug_panic,
            commands::debug_dvr_shutdown,
            commands::sync_video_bounds,
            commands::set_multiview_tile,
            commands::update_multiview_rects,
            commands::set_multiview_audio_tile,
            commands::stop_multiview,
            commands::fetch_vod_categories_cmd,
            commands::fetch_vod_titles_cmd,
            commands::fetch_movie_detail_cmd,
            commands::fetch_series_detail_cmd,
            commands::save_vod_resume,
            commands::subscribe_jobs,
            commands::cancel_job,
            commands::get_vod_resume,
            commands::toggle_watchlist,
            commands::list_watchlist,
            commands::start_relay_pairing,
            commands::poll_relay_pairing,
            commands::cancel_relay_pairing,
            commands::start_remote_edit_session,
            commands::upload_remote_edit_snapshot,
            commands::poll_remote_edit_changes,
            commands::ack_remote_edit_change,
            commands::end_remote_edit_session,
            commands::apply_remote_edit_batch,
            commands::get_settings_bundle,
            commands::get_vault_status,
            commands::reset_unreadable_vault_key,
            commands::save_playback_settings,
            commands::save_display_settings,
            commands::save_name_cleanup,
            commands::save_keybindings,
            commands::save_ui_prefs,
            commands::get_parental_status,
            commands::set_parental_pin,
            commands::clear_parental_pin,
            commands::verify_parental_pin,
            commands::is_parental_unlocked,
            commands::lock_parental_session,
            commands::is_vod_locked,
            commands::set_vod_locked,
            commands::export_backup_v2_json,
            commands::import_backup_v2_json,
            commands::list_hidden_channels,
            commands::unhide_all_channels_and_groups,
            commands::get_catalog_stats,
            commands::export_file,
            commands::update_source_epg_url,
            commands::list_epg_mappings,
            commands::set_epg_mapping,
            commands::delete_epg_mapping,
            commands::search_epg_channels,
            commands::refresh_source_guide,
            commands::unified_search,
            commands::reorder_channels,
            commands::list_vod_languages_cmd,
            commands::fetch_vod_titles_filtered_cmd,
            commands::list_watch_progress,
            commands::list_series_progress,
            commands::delete_watch_progress,
            commands::list_audio_devices,
            commands::get_playback_log_path,
            commands::fetch_channel_epg_fallback,
            commands::mark_reminder_fired,
            commands::start_live_timeshift,
            commands::timeshift_back_to_live,
            commands::list_recordings,
            commands::schedule_recording,
            commands::update_recording_schedule,
            commands::stop_recording,
            commands::delete_recording,
            commands::play_recording,
            commands::clear_multiview_tile,
            commands::set_multiview_layout,
            commands::swap_multiview_tiles,
            commands::get_multiview_state,
            commands::save_multiview_state,
            commands::get_multiview_statuses,
        ])
        .build(tauri::generate_context!())
        .expect("error while building EchoStreamTV")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(teardown) = app_handle.try_state::<Arc<crate::teardown::Teardown>>() {
                    teardown.run_bounded(crate::teardown::TEARDOWN_CAP);
                    teardown.player().destroy_host_windows();
                }
            }
        });
}
