pub mod commands;
pub mod db;
pub mod error;
pub mod models;
pub mod parsers;
pub mod player;
pub mod relay;
pub mod security;

use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use tauri::{LogicalSize, Manager, Size, WindowEvent};

use crate::commands::AppState;
use crate::db::app_data_dir;
use crate::db::sqlite::Database;
use crate::player::manager::PlayerManager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let installer_setup_mode = std::env::args().any(|a| a == "--installer-setup");

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .setup(move |app| {
            let db_path = app_data_dir()?.join("echostream.db");
            let db = Arc::new(Database::open(&db_path)?);
            let http = Client::builder()
                .timeout(Duration::from_secs(20))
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

            let player = PlayerManager::new(app.handle().clone(), Arc::clone(&db), hwnd);

            app.manage(AppState {
                db,
                http,
                player: Arc::clone(&player),
                installer_setup_mode,
            });

            let player_for_events = Arc::clone(&player);
            let db_for_events = Arc::clone(&app.state::<AppState>().db);
            let win_for_events = window.clone();
            window.on_window_event(move |ev| match ev {
                WindowEvent::Resized(_) => {
                    player_for_events.sync_video_bounds();
                    if win_for_events.is_minimized().unwrap_or(false) {
                        if let Ok(settings) = db_for_events.get_playback_settings() {
                            if settings.pause_on_minimize {
                                player_for_events.stop_primary();
                            }
                        }
                    }
                }
                WindowEvent::Destroyed => {
                    player_for_events.shutdown();
                }
                _ => {}
            });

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
            commands::toggle_pause,
            commands::toggle_mute,
            commands::set_volume,
            commands::seek_relative,
            commands::seek_absolute,
            commands::select_track,
            commands::get_telemetry,
            commands::get_player_logs,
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
            commands::get_vod_resume,
            commands::toggle_watchlist,
            commands::list_watchlist,
            commands::start_relay_pairing,
            commands::poll_relay_pairing,
            commands::start_remote_edit_session,
            commands::poll_remote_edit_changes,
            commands::ack_remote_edit_change,
            commands::end_remote_edit_session,
            commands::apply_remote_edit_batch,
            commands::get_settings_bundle,
            commands::save_playback_settings,
            commands::save_display_settings,
            commands::save_name_cleanup,
            commands::save_keybindings,
            commands::get_parental_status,
            commands::set_parental_pin,
            commands::clear_parental_pin,
            commands::verify_parental_pin,
            commands::export_backup_v2_json,
            commands::import_backup_v2_json,
        ])
        .run(tauri::generate_context!())
        .expect("error while running EchoStreamTV");
}
