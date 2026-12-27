# UI Architecture

The Svelte frontend presents shared backend state and coordinates the user's workspace. Rust remains authoritative for ADB runtime, server, tracker, connectivity and terminal operations. Components do not establish parallel registries or bypass typed IPC.

## Application shell and navigation

The root route initializes shared state once, composes the persistent workbench shell and disposes application-scoped subscriptions. The shell contains navigation, workspace content, global status and a resizable terminal panel. Current navigation areas are Devices, Commands, History and Settings; Commands and History are workspace destinations whose broader workflows remain under development.

The Devices workspace presents tracked devices and their workspaces. Add Device handles temporary USB guidance and wireless pair/connect flows. Device Connectivity is scoped to one selected exact transport and presents forward/reverse mapping inspection and supported mutations. Settings presents runtime, managed installation, server, discovery and compatibility diagnostics.

## State ownership

- `deviceState` owns the frontend view of the one backend tracker snapshot and exact selected transport. A lost identity is not silently replaced by a sibling.
- `devicePresentationState` derives grouped and independent rows from tracker state and continuity-valid mDNS associations. It owns no registry, matching policy, mutation or target selection.
- `serverState`, `adbRuntimeState` and `adbInstallerState` mirror their respective revisioned backend snapshots. Settings reads these same owners.
- `connectivityState` presents shared connection operations; backend admission and mutation gates enforce authority.
- `mdnsState` owns the shared bounded discovery request and process-local presentation associations. Devices refresh, Add Device and app-level acquisition coalesce through this owner.
- `terminalState` mirrors terminal session metadata and coordinates IPC. Bounded output stores remain separate from Svelte rune state. `workbenchState` owns workspace and layout preferences only.

Use one owner when multiple views share a lifecycle or snapshot. Components may own temporary form values and view-specific validation, but they must not duplicate backend state or poll independently when a shared event/snapshot owner exists.

## Async results and lifecycle

Backend snapshots/events are authoritative and revisioned. Frontend request generations fence late results after a newer request, selection change or disposal. Device operations retain the exact serial/transport binding captured at submission. Mutation state remains confirmed or uncertain until authoritative refresh; navigation does not imply cancellation or rollback.

Workspace unmount stops only workspace-owned work. It must not stop the application tracker or shared ADB server. Pairing codes and temporary endpoint forms remain local to the active operation and are cleared at submission or dismissal.

## Terminal presentation

The terminal panel persists across workspace navigation. Managed ADB consoles and the local interactive shell use different renderers and execution contracts. Device sessions bind to one exact transport; grouped presentation can coordinate which consoles appear but never broadens the execution target. See [Terminal Architecture](TERMINAL_ARCHITECTURE.md).

## Adding a feature

Place device-specific information and actions in the selected device workspace; put runtime/server preferences and diagnostics in Settings. Temporary pairing or connection flows belong in Add Device. Add shared rune state only when multiple views need the same authoritative lifecycle. Keep commands typed and narrow, and preserve backend validation and server admission. See [Architecture](ARCHITECTURE.md), [ADB Security](ADB_SECURITY.md), and [UI Guidelines](UI_GUIDELINES.md).
