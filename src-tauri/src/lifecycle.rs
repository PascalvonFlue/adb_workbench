use std::sync::atomic::{AtomicBool, Ordering};

use tauri::{AppHandle, Manager, RunEvent};

use crate::{
    adb::supervisor::TrackerSupervisor, ipc::terminal::TerminalIpcBridge, terminal::TerminalManager,
};
use std::sync::Arc;

#[derive(Default)]
pub struct ShutdownState {
    in_progress: AtomicBool,
}

pub fn handle_run_event(app: &AppHandle, event: RunEvent) {
    if let RunEvent::ExitRequested { api, code, .. } = event {
        api.prevent_exit();

        let shutdown = app.state::<ShutdownState>();

        // Only one shutdown operation may execute.
        if shutdown.in_progress.swap(true, Ordering::AcqRel) {
            return;
        }

        // Synchronously close the IPC and manager admission gates before handing off cleanup.
        app.state::<Arc<TerminalIpcBridge>>().begin_shutdown();
        app.state::<Arc<TerminalManager>>().begin_shutdown();
        app.state::<crate::ipc::package_manager::PackageRequestControl>()
            .begin_shutdown();

        let app = app.clone();

        tauri::async_runtime::spawn(async move {
            let terminal_bridge = app.state::<Arc<TerminalIpcBridge>>();
            terminal_bridge.shutdown().await;

            let terminal = app.state::<Arc<TerminalManager>>();
            let report = terminal.shutdown().await;
            if report.unresolved_sessions > 0 {
                eprintln!(
                    "Terminal shutdown left {} session(s) with unresolved cleanup",
                    report.unresolved_sessions
                );
            }

            let supervisor = app.state::<Arc<TrackerSupervisor>>();

            // Permanently prevent new tracker processes.
            supervisor.shutdown().await;

            app.cleanup_before_exit();

            std::process::exit(code.unwrap_or(0));
        });
    }
}
