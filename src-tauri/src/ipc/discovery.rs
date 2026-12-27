use std::sync::Arc;

use tauri::{AppHandle, Emitter, Manager, State};

use crate::adb::supervisor::{TrackerSnapshot, TrackerSupervisor};

const TRACKER_EVENT: &str = "adb://tracker-snapshot";

#[tauri::command]
pub async fn adb_tracker_start(
    supervisor: State<'_, Arc<TrackerSupervisor>>,
    server: State<'_, Arc<crate::adb::server::ServerSupervisor>>,
) -> Result<bool, String> {
    Ok(supervisor.start(server.inner().clone()).await)
}

#[tauri::command]
pub async fn adb_tracker_stop(
    supervisor: State<'_, Arc<TrackerSupervisor>>,
) -> Result<bool, String> {
    Ok(supervisor.stop().await)
}

#[tauri::command]
pub fn adb_tracker_snapshot(supervisor: State<'_, Arc<TrackerSupervisor>>) -> TrackerSnapshot {
    supervisor.snapshot()
}

pub fn setup_event_bridge(app: &AppHandle) {
    let supervisor = app.state::<Arc<TrackerSupervisor>>();

    let mut receiver = supervisor.subscribe();

    let app = app.clone();

    tauri::async_runtime::spawn(async move {
        loop {
            let snapshot = { receiver.borrow_and_update().clone() };

            if app.emit(TRACKER_EVENT, snapshot).is_err() {
                break;
            }

            if receiver.changed().await.is_err() {
                break;
            }
        }
    });
}
