// Release builds are GUI apps: no console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod browser;
mod commands;
mod manager;
mod log;
mod media;
mod native_host;
mod settings;
mod torrent;
mod batch;
mod debrid;
mod extract;
mod ftp;
mod rpc;
mod phone;
mod mcp;
mod grabber;
mod i18n;
mod metalink;
mod stream;
mod update;
mod windows;
mod power;

use manager::DownloadManager;
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};

pub fn show_main_window<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        windows::maximize_main_if_pending(app);
        let _ = w.set_focus();
    }
}

/// Sets the main window's interface size, in percent (80-160).
pub fn main_zoom(app: &AppHandle, percent: u32) {
    let pct = if (80..=160).contains(&percent) { percent } else { 100 };
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_zoom(f64::from(pct) / 100.0);
    }
}

/// Only the visible text changes: stable ids keep click dispatch, and retaining
/// the items keeps the speed-limit checkmark.
pub struct TrayLabels {
    open: MenuItem<tauri::Wry>,
    quit: MenuItem<tauri::Wry>,
    no_limit: tauri::menu::CheckMenuItem<tauri::Wry>,
}

impl TrayLabels {
    fn update(&self, language: &str) {
        for (id, result) in [
            ("open", self.open.set_text(i18n::saved_text(language, "tray.open"))),
            ("quit", self.quit.set_text(i18n::saved_text(language, "tray.quit"))),
            ("nolimit", self.no_limit.set_text(i18n::saved_text(language, "tray.noLimit"))),
        ] {
            if let Err(e) = result {
                crate::log::line(&format!("could not update tray item {id}: {e}"));
            }
        }
    }
}

/// SwiftDL lives in the tray like IDM: closing the main window keeps
/// downloads (and browser integration) running.
fn build_tray(app: &AppHandle, language: &str) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", i18n::saved_text(language, "tray.open"), true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", i18n::saved_text(language, "tray.quit"), true, None::<&str>)?;
    let nolimit = tauri::menu::CheckMenuItem::with_id(app, "nolimit", i18n::saved_text(language, "tray.noLimit"), true, false, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &nolimit, &PredefinedMenuItem::separator(app)?, &quit])?;
    let mut tray = TrayIconBuilder::with_id("main").tooltip("SwiftDL").menu(&menu).show_menu_on_left_click(false);
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.on_menu_event(|app, event| match event.id().as_ref() {
        "open" => show_main_window(app),
        "nolimit" => {
            app.state::<Arc<DownloadManager>>().toggle_limit();
        }
        "quit" => {
            windows::remember_main(app, true);
            app.state::<Arc<DownloadManager>>().save();
            app.exit(0);
        }
        _ => {}
    })
    .on_tray_icon_event(|tray, event| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
            show_main_window(tray.app_handle());
        }
    })
    .build(app)?;
    app.manage(TrayLabels { open, quit, no_limit: nolimit });
    Ok(())
}

fn main() {
    log::install_panic_hook();
    let args: Vec<String> = std::env::args().collect();
    if native_host::is_native_host_launch(&args) {
        native_host::run();
        return;
    }
    // Started by an AI assistant as its MCP server.
    if mcp::is_mcp_launch(&args) {
        mcp::run();
        return;
    }

    tauri::Builder::default()
        // Must be first: a second launch (e.g. from the extension) hands its
        // args to this window and exits.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if let Some(inc) = native_host::parse_prepare_arg(&args) {
                app.state::<Arc<DownloadManager>>().prepare(&inc);
            } else if let Some(inc) = native_host::parse_add_arg(&args).or_else(|| torrent::parse_open_arg(&args)) {
                app.state::<Arc<DownloadManager>>().incoming(inc);
            } else if !args.iter().any(|a| a == "--background") {
                show_main_window(app);
            }
        }))
        // Started by the computer with --background: stay in the tray.
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--background"])))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .setup(move |app| {
            log::line(&format!("SwiftDL {} starting on {} {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH));
            let data_dir = app.path().app_data_dir()?;
            let downloads = app.path().download_dir().unwrap_or_else(|_| data_dir.join("Downloads"));
            let mgr = DownloadManager::new(app.handle().clone(), data_dir.clone(), downloads)?;
            if let Err(e) = browser::register(&data_dir) {
                crate::log::line(&format!("browser integration not registered: {e:#}"));
            }
            if let Err(e) = torrent::register_handlers() {
                crate::log::line(&format!("magnet and .torrent handlers not registered: {e:#}"));
            }
            if let Err(e) = browser::offer_extension(mgr.settings().offer_extension) {
                crate::log::line(&format!("could not offer the browser extension: {e:#}"));
            }
            app.manage(mgr.clone());
            if let Some(main) = app.get_webview_window("main") {
                windows::polish(&main);
            }
            // Restore bounds before the window is first shown, so nothing
            // flashes at the default position and size.
            windows::restore_main(app.handle());
            main_zoom(app.handle(), mgr.settings().ui_scale);
            if let Err(e) = build_tray(app.handle(), &mgr.settings().language) {
                crate::log::line(&format!("tray icon not available: {e:#}"));
            }
            mgr.apply_autostart();
            mgr.start_ticker();
            mgr.start_update_checker();
            rpc::start(&mgr);
            // Launched by the browser extension: show only the small
            // download window, like IDM. Otherwise open the main window.
            // Started only to look a video up: stay out of sight (tray).
            if let Some(inc) = native_host::parse_prepare_arg(&args) {
                mgr.prepare(&inc);
                return Ok(());
            }
            match native_host::parse_add_arg(&args).or_else(|| torrent::parse_open_arg(&args)) {
                Some(inc) => mgr.incoming(inc),
                None if args.iter().any(|a| a == "--background") => {}
                None => show_main_window(app.handle()),
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_state,
            commands::set_zoom,
            commands::set_window_border,
            commands::phone_link,
            commands::connect_phone,
            commands::restart_app,
            commands::ai_setup,
            commands::probe_url,
            commands::probe_media,
            commands::probe_note,
            commands::add_links,
            commands::is_playlist_url,
            commands::probe_playlist,
            commands::add_playlist,
            commands::set_url,
            commands::grab_page,
            commands::add_metalink,
            commands::download_next,
            commands::open_in_browser,
            commands::is_media_url,
            commands::is_torrent_url,
            commands::probe_torrent,
            commands::open_new_download,
            commands::default_dir,
            commands::add_download,
            commands::pause,
            commands::resume,
            commands::remove,
            commands::rename_download,
            commands::open_file,
            commands::open_folder,
            commands::show_download_window,
            commands::set_settings,
            commands::cancel_power,
            commands::open_url,
            commands::extension_dir,
            commands::open_extension_folder,
            commands::open_extensions_page,
            commands::open_log,
            commands::pick_folder,
            commands::integration_status,
            commands::open_store,
            commands::get_item,
            commands::confirm_info,
            commands::forget_confirm,
            commands::show_main,
            commands::check_update,
            commands::get_update,
            commands::set_skipped_update_version,
            commands::fit_window,
            commands::install_update,
        ])
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_)
                if window.label() == "main" =>
            {
                windows::remember_main(window.app_handle(), false);
            }
            tauri::WindowEvent::CloseRequested { api, .. } if window.label() == "main" => {
                let mgr = window.app_handle().state::<Arc<DownloadManager>>();
                // Save while the window is still visible, before hiding to tray.
                windows::remember_main(window.app_handle(), true);
                mgr.save();
                if mgr.settings().close_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("error while starting SwiftDL")
        .run(|app, event| {
            // Safety net for exit paths that bypass CloseRequested or the
            // tray quit item (restart, update install, external shutdown).
            if matches!(event, tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit) {
                windows::remember_main(app, true);
            }
            // macOS hands over magnet links and .torrent files as an event,
            // not as arguments.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { urls } = event {
                for url in urls {
                    let link = if url.scheme() == "file" {
                        url.to_file_path().ok().map(|p| p.to_string_lossy().into_owned())
                    } else {
                        Some(url.to_string())
                    };
                    if let (Some(link), Some(mgr)) = (link, app.try_state::<Arc<DownloadManager>>()) {
                        if torrent::is_torrent(&link, None) {
                            mgr.incoming(manager::Incoming { url: link, filename: None, referrer: None, cookies: None, user_agent: None, qualities: None, pick: None });
                        }
                    }
                }
            }
        });
}
