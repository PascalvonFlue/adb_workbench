use std::{path::PathBuf, sync::Arc};

use tauri::State;

use crate::adb::{
    runtime::{RuntimeSnapshot, RuntimeSource, RuntimeValidation},
    server::ServerSupervisor,
};

#[tauri::command]
pub fn adb_runtime_snapshot(supervisor: State<'_, Arc<ServerSupervisor>>) -> RuntimeSnapshot {
    supervisor.runtime_manager().snapshot()
}

#[tauri::command]
pub async fn adb_runtime_refresh(
    supervisor: State<'_, Arc<ServerSupervisor>>,
) -> Result<RuntimeSnapshot, crate::adb::error::AdbError> {
    let runtime = supervisor.runtime_manager().clone();
    Ok(runtime.refresh().await)
}

#[tauri::command]
pub async fn adb_runtime_validate_custom(
    supervisor: State<'_, Arc<ServerSupervisor>>,
    path: String,
) -> Result<RuntimeValidation, crate::adb::error::AdbError> {
    let runtime = supervisor.runtime_manager().clone();
    Ok(runtime.validate_custom_candidate(PathBuf::from(path)).await)
}

#[tauri::command]
pub async fn adb_runtime_validate_system(
    supervisor: State<'_, Arc<ServerSupervisor>>,
) -> Result<RuntimeValidation, crate::adb::error::AdbError> {
    let runtime = supervisor.runtime_manager().clone();
    Ok(runtime.validate_system_candidate().await)
}

#[tauri::command]
pub async fn adb_runtime_validate_managed(
    supervisor: State<'_, Arc<ServerSupervisor>>,
) -> Result<RuntimeValidation, crate::adb::error::AdbError> {
    let runtime = supervisor.runtime_manager().clone();
    Ok(runtime.validate_managed_candidate().await)
}

#[tauri::command]
pub async fn adb_runtime_select(
    supervisor: State<'_, Arc<ServerSupervisor>>,
    source: RuntimeSource,
    custom_path: Option<String>,
    expected_path: Option<String>,
) -> Result<RuntimeSnapshot, crate::adb::error::AdbError> {
    supervisor
        .select_runtime_candidate(
            source,
            custom_path.map(PathBuf::from),
            expected_path.map(PathBuf::from),
        )
        .await
}
