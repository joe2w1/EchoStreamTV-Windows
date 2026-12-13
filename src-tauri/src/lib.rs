pub mod bookkeeping;
pub mod commands;
pub mod crash;
pub mod db;
pub mod error;
pub mod jobs;
pub mod models;
pub mod parsers;
pub mod perf;
pub mod player;
pub mod recording;
pub mod relay;
pub mod security;
pub mod teardown;

use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use tauri::{LogicalSize, Manager, Size, WindowEvent};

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

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    crash::install_panic_hook();
    perf::init();

    #[cfg(feature = "deadlock_detection")]
    spawn_deadlock_detector();

    let installer_setup_mode = std::env::args().any(|a| a == "--installer-setup");

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .setup(move |app| {
            let _perf_launch = tracing::info_span!("perf.launch", phase = "setup").entered();
            let db_path = app_data_dir()?.join("echostream.db");
            let db = Arc::new(Database::open(&db_path)?);
            crate::crash::set_crash_db(&db);
            let http = Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(90))
                .user_agent("EchoStreamTV/1.7.0")
                .build()?;

            let window = app
                .get_webview_window("main")
                .expect("main window must exist");

            if installer_setup_mode {
                let _ = window.set_title("EchoStreamTV — Initial Account Setup");
                let _ = window.set_size(Size::Logical(LogicalSize {
                    width: 780.0,
                    height: 660.0,
                }));
                let _ = window.center();
            }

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
            let (reconciled, continued) = dvr.reconcile_interrupted();
            if reconciled > 0 {
                eprintln!("DVR: {reconciled} interrupted recording(s) settled, {continued} continued");
            }
            dvr.spawn_scheduler();

            let player = PlayerManager::new(
                app.handle().clone(),
                Arc::clone(&db),
                http.clone(),
                hwnd,
                Arc::clone(&live_share),
            );

            let initial_playback = db.get_playback_settings().unwrap_or_default();
            let playback_settings = Arc::new(RwLock::new(initial_playback));
            let creds_cache = Arc::new(RwLock::new(HashMap::<String, ZeroizingSourceCredentials>::new()));
            let epg_fallback_cache = Arc::new(RwLock::new(HashMap::new()));

            let zap_book = crate::bookkeeping::ZapBookkeeper::start(Arc::clone(&db));
            let jobs = crate::jobs::JobManager::new();
            let teardown = crate::teardown::Teardown::new(
                Arc::clone(&player),
                Arc::clone(&dvr),
                Arc::clone(&db),
                Arc::clone(&zap_book),
                Arc::clone(&jobs),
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
            });

            let player_for_events = Arc::clone(&player);
            let teardown_for_events = Arc::clone(&teardown);
            let app_for_events = app.handle().clone();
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

            if !installer_setup_mode {
                let db_for_warm = Arc::clone(&db);
                let http_for_warm = http;
                let player_for_warm = Arc::clone(&player);
                let creds_cache_for_warm = Arc::clone(&creds_cache);
                let jobs_for_warm = Arc::clone(&jobs);
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                    let sources = match tokio::task::spawn_blocking({
                        let db = Arc::clone(&db_for_warm);
                        move || db.list_sources()
                    })
                    .await
                    {
                        Ok(Ok(s)) => s,
                        _ => return,
                    };

                    let now_ms = chrono::Utc::now().timestamp_millis();
                    const VOD_CACHE_TTL_MS: i64 = 86_400_000;

                    for src in sources {
                        if !src.is_active || src.source_type != crate::models::SourceType::Xtream {
                            continue;
                        }
                        let creds = {
                            let cached = creds_cache_for_warm
                                .read()
                                .get(&src.id)
                                .map(|z| z.clone_inner());
                            if let Some(c) = cached {
                                Some(c)
                            } else {
                                let sid = src.id.clone();
                                let loaded = tokio::task::spawn_blocking(move || {
                                    crate::security::vault::load_source_credentials(&sid)
                                })
                                .await
                                .ok()
                                .and_then(|r| r.ok())
                                .flatten();
                                if let Some(ref c) = loaded {
                                    creds_cache_for_warm.write().insert(
                                        src.id.clone(),
                                        ZeroizingSourceCredentials::new(c.clone()),
                                    );
                                }
                                loaded
                            }
                        };
                        let Some(crate::models::SourceCredentials::Xtream(xc)) = creds else {
                            continue;
                        };

                        for is_series in [false, true] {
                            let synced_at = tokio::task::spawn_blocking({
                                let db = Arc::clone(&db_for_warm);
                                let sid = src.id.clone();
                                move || db.get_xtream_vod_cache_synced_at(&sid, is_series)
                            })
                            .await
                            .ok()
                            .and_then(|r| r.ok())
                            .flatten();

                            let is_stale = match synced_at {
                                Some(ts) => now_ms - ts >= VOD_CACHE_TTL_MS,
                                None => true,
                            };
                            if is_stale {
                                let label = if is_series { "Series" } else { "Movies" };
                                // Through the single-flight VOD sync (P2-05): if a refresh or the
                                // VOD view is already syncing this list, wait for it.
                                match commands::sync_vod_single(
                                    &jobs_for_warm,
                                    &http_for_warm,
                                    Arc::clone(&db_for_warm),
                                    &src.id,
                                    &src.name,
                                    &xc,
                                    &src.user_agent,
                                    &src.referrer,
                                    is_series,
                                    now_ms,
                                )
                                .await
                                {
                                    Ok(commands::VodSyncRun::Joined(o)) => {
                                        player_for_warm.push_log(&format!(
                                            "Background VOD {} warm for '{}': joined a running sync ({:?})",
                                            label, src.name, o.state
                                        ));
                                        if o.state == crate::jobs::JobState::Cancelled {
                                            break; // as the post-sync does: a cancel stops this source's VOD sync
                                        }
                                    }
                                    Ok(commands::VodSyncRun::Synced(cats, titles)) => {
                                        player_for_warm.push_log(&format!(
                                            "Background VOD {} warm for '{}': {} categories, {} titles",
                                            label, src.name, cats, titles
                                        ));
                                    }
                                    Err(crate::error::AppError::Cancelled) => {
                                        player_for_warm.push_log(&format!(
                                            "Background VOD {} warm cancelled for '{}'; kept the previous list",
                                            label, src.name
                                        ));
                                        break; // a cancelled VOD sync stops this source's remaining VOD sync
                                    }
                                    Err(e) => {
                                        player_for_warm.push_log(&format!(
                                            "Background VOD {} warm failed for '{}': {}",
                                            label, src.name, e
                                        ));
                                    }
                                }
                            }
                        }
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::is_installer_setup_mode,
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
            commands::retry_playback,
            commands::toggle_pause,
            commands::toggle_mute,
            commands::set_volume,
            commands::seek_relative,
            commands::seek_absolute,
            commands::select_track,
            commands::get_telemetry,
            commands::get_player_logs,
            commands::debug_force_vo_fallback,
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
