# Rust backend instructions

Root instructions apply. Read `../docs/PROJECT_STATUS.md`, `../docs/ROADMAP.md`, `../docs/ARCHITECTURE.md`, `../docs/ADB_SECURITY.md` and `../docs/TESTING.md` before backend changes.

- Preserve the declared Rust 1.92 MSRV and edition 2024. Do not infer MSRV compatibility solely from a build using a newer compiler.
- `adb/runtime.rs` `RuntimeManager` exclusively owns selected runtime resolution, validation and persistence. Executable-dependent commands use its validated selection.
- `adb/server.rs` `ServerSupervisor` exclusively owns endpoint identity, server lifecycle/availability, compatibility and ordinary operation admission. Preserve fail-fast lifecycle coordination and shared-server lifetime.
- `adb/supervisor.rs` and `adb/tracker.rs` own the single device tracker subscription/registry flow. Do not introduce a parallel device registry.
- `adb/installer.rs` owns managed Platform Tools acquisition and installation, not runtime selection or server lifecycle. Preserve the embedded approved artifact pins, license acceptance contract, bounded staging/extraction and no-overwrite behavior.
- `adb/protocol.rs`, `adb/server.rs`, `adb/devices.rs`, `adb/connectivity.rs`, `adb/mdns.rs` and `adb/port_mapping.rs` implement direct smart-socket operations. Do not use CLI calls for status/lifecycle paths if they may implicitly start or replace a server.
- Lifecycle child processes and diagnostic relays follow `adb/server_process.rs`; preserve process reaping, bounded/sanitized diagnostics and cross-platform lifetime guarantees.
- Keep Tauri commands narrow under `src/ipc/`. Use typed errors, fixed arguments, bounded I/O/deadlines, endpoint/device identity validation and existing admission guards. Never shell-construct commands or leak raw ADB diagnostics/secrets.
- Mutations with uncertain outcomes must remain uncertain and must not be automatically retried. Device-specific failures must not invalidate server availability without server-level evidence.
- Test with injected process/protocol fixtures and synthetic streams. Do not use live ADB or connected devices in automated tests. Preserve Windows GNU compilation.
- Do not add dependencies, modify artifact pins/license rules or change persistent configuration without maintainer approval.

Use `cargo fmt --manifest-path Cargo.toml --check`, offline check/tests and strict Clippy from the repository root. Windows GNU cross-compilation is compile-only, not native Windows process/runtime validation.
