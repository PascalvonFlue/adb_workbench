use tauri::State;

use crate::adb::installer::{
    Installer, InstallerFailure, InstallerOffer, InstallerSnapshot, LicenseAcceptance,
};
use crate::adb::server::ServerSupervisor;

#[tauri::command]
pub fn adb_installer_snapshot(installer: State<'_, Installer>) -> InstallerSnapshot {
    installer.snapshot()
}

#[tauri::command]
pub fn adb_installer_offer(
    installer: State<'_, Installer>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> InstallerOffer {
    let destination = server.runtime_manager().managed_install_destination();
    installer.offer(&destination)
}

#[tauri::command]
pub async fn adb_installer_start(
    installer: State<'_, Installer>,
    server: State<'_, Arc<ServerSupervisor>>,
    acceptance: LicenseAcceptance,
) -> Result<InstallerSnapshot, InstallerFailure> {
    installer
        .install(acceptance, server.runtime_manager(), &server)
        .await
}

#[tauri::command]
pub async fn adb_installer_cancel(
    installer: State<'_, Installer>,
) -> Result<bool, InstallerFailure> {
    Ok(installer.cancel().await)
}
use std::sync::Arc;
