// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--adb-diagnostic-relay")
    {
        std::process::exit(adb_workbench_lib::run_adb_diagnostic_relay());
    }
    adb_workbench_lib::run();
}
