mod accounts;
mod commands;
mod drive;
mod error;
mod hub;
mod preview;
mod secrets;
mod share_link;
mod site_icon;
mod transfer;

use std::sync::Arc;

use tauri::Manager;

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
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_drives,
            commands::add_drive,
            commands::alipan_qr_start,
            commands::alipan_qr_poll,
            commands::qr_start,
            commands::qr_poll,
            commands::sms_send,
            commands::sms_verify,
            commands::remove_drive,
            commands::refresh_quota,
            commands::list_files,
            commands::search_files,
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
            commands::notify,
            commands::drive_icon,
            hub::commands::hub_config,
            hub::commands::hub_save,
            hub::commands::hub_keys,
            hub::commands::hub_reset_key,
            hub::commands::hub_start,
            hub::commands::hub_stop,
            hub::commands::hub_status,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
