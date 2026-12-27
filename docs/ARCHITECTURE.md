# Architecture

ADB Workbench is a Tauri 2 desktop application. Svelte presents the workbench and mirrors backend snapshots. Rust owns executable selection, ADB server lifecycle and admission, device tracking, connectivity operations, installation and terminal execution.

```mermaid
flowchart LR
    UI[Svelte views and rune state] --> IPC[Typed Tauri IPC]
    IPC --> Runtime[Runtime manager]
    IPC --> Server[Server supervisor]
    IPC --> Tracker[Device tracker]
    IPC --> Installer[Managed installer]
    IPC --> Terminal[Terminal manager]
    Server --> ADB[Shared local ADB server]
    Tracker --> ADB
    Installer --> Files[Managed Platform Tools]
    Terminal --> ADB
    Terminal --> PTY[Local shell worker]
```

## Frontend

- `src/routes/+page.svelte` initializes shared state once and composes the application shell.
- `src/lib/components/` contains the workspaces and UI. Device, layout, settings and terminal components are grouped by area.
- `src/lib/state/*.svelte.ts` contains shared Svelte rune state. These modules mirror revisioned backend snapshots and coordinate frontend lifecycle; they do not become alternate backend authorities.
- `src/lib/utils/adb.utils.ts` and `src/lib/types/adb.types.ts` define typed IPC wrappers and contracts.
- `deviceState` is the one frontend view of the tracker registry. `devicePresentationState` derives presentation groups from tracker data and verified mDNS associations; it is not a device registry and does not choose operation targets.
- Runtime, server, installer, connectivity, mDNS and terminal state each have a single shared owner. Workspace components consume those owners rather than polling independently.

## Backend ownership

- **RuntimeManager** resolves, validates and selects System, Managed and Custom ADB executables. Executable-dependent operations use the selected validated runtime and do not silently fall back.
- **ServerSupervisor** owns endpoint checks, server lifecycle, compatibility state and admission for ordinary ADB operations. Lifecycle changes reject while ordinary work is active.
- **TrackerSupervisor** owns one continuous tracking stream and the authoritative current device registry.
- **Installer** owns approved artifact acquisition, digest verification, safe staging/extraction and no-replace commit. Installation neither selects a runtime nor controls the server.
- **Connectivity owners** perform bounded pairing, connect, disconnect, discovery and mapping operations under server admission and the relevant shared mutation gate.
- **TerminalManager** owns sessions, executions, exact device bindings, workers and resource limits. Its commands remain catalogued and bounded.
- `src-tauri/src/ipc/` exposes narrow typed Tauri commands. Capabilities in `src-tauri/capabilities/` constrain frontend access.

## Identity and state guarantees

1. Runtime availability, server availability and device discovery are independent facts.
2. Backend snapshots and events are authoritative and revisioned. Frontend generations prevent late requests from overwriting newer context.
3. Device serials, endpoints and transport IDs are transient observations. Selection and execution bind to an exact current serial and transport with backend continuity checks.
4. mDNS associations are derived only from exact observed evidence. They may improve presentation but never authorize or broaden a device operation.
5. If tracking becomes unavailable, last-known device data is stale. It does not prove current connectivity or authorize reconnection.
6. Submitted mutations may have uncertain outcomes. Cancellation or a lost response does not mean rollback; refresh only against the original still-current identity.
7. Workbench does not own the shared ADB server's lifetime. A successfully started server is not stopped when the app closes.

## Startup and native boundaries

The application loads the runtime snapshot, starts the server monitor and starts the single tracker. Automatic server startup is allowed only when the configured local endpoint is safely confirmed absent and the selected runtime is valid. Existing incompatible, unresponsive, invalid, non-loopback or unidentified endpoints are not replaced automatically.

Linux and Windows are product host targets. The managed installer targets x86-64 on both. Windows cross-compilation is compile coverage only. Native Windows process, dialog and WebView2 behavior requires Windows validation. Linux local interactive shells are available; Windows ConPTY remains disabled pending native lifecycle validation and separate activation approval. See [Terminal Architecture](TERMINAL_ARCHITECTURE.md).

## Further reading

- [ADB security](ADB_SECURITY.md) for trust boundaries and operation admission.
- [UI architecture](UI_ARCHITECTURE.md) and [UI guidelines](UI_GUIDELINES.md) for frontend ownership and interaction conventions.
- [Development](DEVELOPMENT.md) and [Testing](TESTING.md) for setup and verification.
- [Product roadmap](ROADMAP.md) for current capabilities and open work.
