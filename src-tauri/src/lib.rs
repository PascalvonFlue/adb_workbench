mod adb;
mod ipc;
mod lifecycle;
pub mod terminal;

use std::sync::Arc;
use tauri::Manager;

use adb::connectivity::ConnectivityOperationGate;
use adb::runtime::RuntimeManager;
use adb::server::ServerSupervisor;
use adb::supervisor::TrackerSupervisor;
use lifecycle::ShutdownState;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let connectivity_gate = ConnectivityOperationGate::default();
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Arc::new(TrackerSupervisor::new()))
        .manage(connectivity_gate.clone())
        .manage(ShutdownState::default())
        .manage(ipc::package_manager::PackageRequestControl::default())
        .setup(move |app| {
            let config_dir = app.path().app_config_dir()?;
            let data_dir = app.path().app_data_dir()?;
            let runtime = std::sync::Arc::new(RuntimeManager::new(config_dir, data_dir)?);
            let server = Arc::new(ServerSupervisor::new(runtime));
            app.manage(server.clone());
            let package_service = Arc::new(adb::package_manager::PackageManagerService::new(
                server.clone(),
                app.state::<Arc<TrackerSupervisor>>().inner().clone(),
            ));
            app.manage(package_service);
            let terminal_manager = Arc::new(terminal::TerminalManager::with_gate_and_app(
                connectivity_gate.clone(),
                Some(app.handle().clone()),
            ));
            app.manage(terminal_manager.clone());
            let terminal_bridge = ipc::terminal::TerminalIpcBridge::new(terminal_manager);
            app.manage(terminal_bridge.clone());
            app.manage(adb::installer::Installer::new(app.path().app_data_dir()?));
            ipc::discovery::setup_event_bridge(app.handle());
            ipc::terminal::setup_event_bridge(
                app.handle(),
                &terminal_bridge,
                server.clone(),
                app.state::<Arc<TrackerSupervisor>>().inner().clone(),
            );
            ServerSupervisor::spawn_monitor(app.handle().clone());
            adb::installer::Installer::spawn_event_bridge(app.handle().clone());

            let app_handle = app.handle().clone();

            tauri::async_runtime::spawn(async move {
                let tracker = app_handle.state::<Arc<TrackerSupervisor>>().inner().clone();
                let server = app_handle.state::<Arc<ServerSupervisor>>().inner().clone();
                tracker.start(server).await;
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            ipc::runtime::adb_runtime_snapshot,
            ipc::runtime::adb_runtime_refresh,
            ipc::runtime::adb_runtime_validate_custom,
            ipc::runtime::adb_runtime_validate_system,
            ipc::runtime::adb_runtime_validate_managed,
            ipc::runtime::adb_runtime_select,
            ipc::installer::adb_installer_snapshot,
            ipc::installer::adb_installer_offer,
            ipc::installer::adb_installer_start,
            ipc::installer::adb_installer_cancel,
            ipc::discovery::adb_tracker_start,
            ipc::discovery::adb_tracker_stop,
            ipc::discovery::adb_tracker_snapshot,
            ipc::server::adb_server_status,
            ipc::server::adb_server_snapshot,
            ipc::server::adb_server_start,
            ipc::server::adb_server_stop,
            ipc::server::adb_server_restart,
            ipc::mdns::adb_mdns_discover,
            ipc::package_manager::adb_package_list,
            ipc::package_manager::adb_package_detail,
            ipc::package_manager::adb_package_cancel,
            ipc::port_mapping::adb_list_forward_mappings,
            ipc::port_mapping::adb_list_reverse_mappings,
            ipc::port_mapping::adb_create_forward_mapping,
            ipc::port_mapping::adb_remove_forward_mapping,
            ipc::port_mapping::adb_create_reverse_mapping,
            ipc::port_mapping::adb_remove_reverse_mapping,
            ipc::connectivity::adb_connect_device,
            ipc::connectivity::adb_connect_discovered_device,
            ipc::connectivity::adb_disconnect_device,
            ipc::connectivity::adb_pair_device,
            ipc::terminal::adb_terminal_open_consumer,
            ipc::terminal::adb_terminal_renew_consumer,
            ipc::terminal::adb_terminal_release_consumer,
            ipc::terminal::adb_terminal_local_shell_availability,
            ipc::terminal::adb_terminal_create_local_session,
            ipc::terminal::adb_terminal_create_android_shell_session,
            ipc::terminal::adb_terminal_write_input,
            ipc::terminal::adb_terminal_resize,
            ipc::terminal::adb_terminal_create_global_session,
            ipc::terminal::adb_terminal_create_device_session,
            ipc::terminal::adb_terminal_list_sessions,
            ipc::terminal::adb_terminal_inspect_session,
            ipc::terminal::adb_terminal_inspect_execution,
            ipc::terminal::adb_terminal_start_execution,
            ipc::terminal::adb_terminal_activate_output,
            ipc::terminal::adb_terminal_ack_output,
            ipc::terminal::adb_terminal_cancel_execution,
            ipc::terminal::adb_terminal_close_session
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(lifecycle::handle_run_event);
}

pub fn run_adb_diagnostic_relay() -> i32 {
    adb::server_process::run_diagnostic_relay()
}
