mod accounts;
mod aggregate;
mod baidu_verify;
mod browser_import;
mod clipboard_watch;
mod commands;
mod drive;
mod error;
mod hub;
mod monitor;
mod net_proxy;
mod oauth_login;
mod preview;
mod secrets;
mod share_link;
mod site_icon;
mod sync;
mod transfer;

use std::sync::Arc;

use tauri::Manager;

/// 系统托盘图标：沿用打包进程序的窗口图标（与标题栏图标同一张图），左键单击显示主窗口，右键菜单可退出
fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show = MenuItem::with_id(app, "show", "显示 AllPan", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;
    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("AllPan")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .register_asynchronous_uri_scheme_protocol(preview::SCHEME, preview::handle)
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            app.manage(accounts::DriveManager::load(data_dir.clone())?);
            app.manage(preview::Preview::new()?);
            app.manage(site_icon::SiteIcons::new(&data_dir)?);
            let transfers = Arc::new(transfer::TransferManager::new(app.handle().clone(), &data_dir)?);
            transfers.start();
            app.manage(transfers);
            let hub = hub::Hub::new(app.handle().clone(), &data_dir)?;
            hub.start_if_enabled();
            app.manage(hub);
            let sync = Arc::new(sync::SyncManager::new(app.handle().clone(), &data_dir)?);
            sync.start();
            app.manage(sync);
            // 账号健康监听：登录失效的账号自动移除（启动 20 秒后首轮探活）
            let monitor = Arc::new(monitor::AccountMonitor::new(app.handle().clone()));
            monitor.start();
            app.manage(monitor);
            // 剪贴板分享识别：复制了网盘链接/口令时弹「去转存」引导
            clipboard_watch::spawn(app.handle().clone());
            setup_tray(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_drives,
            commands::add_drive,
            browser_import::browser_import_scan,
            browser_import::browser_import_close_browser,
            commands::alipan_qr_start,
            commands::alipan_qr_poll,
            commands::qr_start,
            commands::qr_poll,
            commands::oauth_start,
            commands::oauth_poll,
            commands::sms_send,
            commands::sms_verify,
            commands::remove_drive,
            commands::probe_account,
            commands::start_cross_transfer,
            aggregate::space_all,
            commands::set_clipboard_watch,
            commands::refresh_quota,
            commands::baidu_verify_sms_info,
            commands::baidu_verify_sms_send,
            commands::baidu_verify_sms_check,
            commands::list_files,
            commands::search_files,
            aggregate::search_all,
            aggregate::trash_all,
            aggregate::duplicates_all,
            aggregate::shares_all,
            aggregate::cancel_share,
            commands::create_folder,
            commands::rename_file,
            commands::delete_files,
            commands::preview_text,
            commands::share_files,
            commands::parse_share_link,
            commands::open_share,
            commands::list_share,
            commands::save_share,
            commands::move_files,
            commands::copy_files,
            commands::list_trash,
            commands::restore_files,
            commands::delete_forever,
            commands::empty_trash,
            sync::sync_list,
            sync::sync_save,
            sync::sync_remove,
            sync::sync_run_now,
            commands::set_webhook,
            commands::list_transfers,
            commands::start_download,
            commands::start_upload,
            commands::toggle_transfer,
            commands::pause_all,
            commands::resume_all,
            commands::remove_transfer,
            commands::clear_done,
            commands::open_transfer_file,
            commands::set_max_concurrent,
            commands::set_connections,
            commands::set_speed_limit,
            commands::set_speed_window,
            commands::notify,
            commands::drive_icon,
            hub::commands::hub_config,
            hub::commands::hub_save,
            hub::commands::hub_keys,
            hub::commands::hub_reset_key,
            hub::commands::hub_start,
            hub::commands::hub_stop,
            hub::commands::hub_status,
            hub::commands::hub_mcp_catalog,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
