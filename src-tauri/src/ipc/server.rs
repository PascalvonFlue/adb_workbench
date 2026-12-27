use std::sync::Arc;

use tauri::State;

use crate::adb::server::{self, ServerSnapshot, ServerStatus, ServerSupervisor};

/// Read-only status inspection. The command cannot manage or mutate the server.
#[tauri::command]
pub async fn adb_server_status() -> ServerStatus {
    server::get_status().await
}

#[tauri::command]
pub fn adb_server_snapshot(supervisor: State<'_, Arc<ServerSupervisor>>) -> ServerSnapshot {
    supervisor.snapshot()
}

#[tauri::command]
pub async fn adb_server_start(
    supervisor: State<'_, Arc<ServerSupervisor>>,
) -> Result<ServerSnapshot, crate::adb::error::AdbError> {
    supervisor.start(false).await
}

#[tauri::command]
pub async fn adb_server_stop(
    supervisor: State<'_, Arc<ServerSupervisor>>,
) -> Result<ServerSnapshot, crate::adb::error::AdbError> {
    supervisor.stop().await
}

#[tauri::command]
pub async fn adb_server_restart(
    supervisor: State<'_, Arc<ServerSupervisor>>,
) -> Result<ServerSnapshot, crate::adb::error::AdbError> {
    supervisor.restart().await
}
