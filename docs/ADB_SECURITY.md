# ADB Security and Process Safety

ADB is shared host infrastructure. Workbench keeps ADB operations local and routes them through backend owners that validate runtime, endpoint, lifecycle and device identity.

## Shared server and runtime

`ServerSupervisor` is the sole owner of ADB endpoint checks, lifecycle and ordinary-operation admission. Do not use ordinary ADB CLI commands as a lifecycle shortcut: client version negotiation can start or replace a server. Start, Stop and Restart coordinate with ordinary work and fail fast when unsafe. A successfully started shared server remains running after Workbench closes; Workbench must not kill by process name or stop it on exit.

`RuntimeManager` is the sole owner of System, Managed and Custom executable selection. Executable-dependent operations use the selected validated runtime with fixed arguments, bounded output and time. Custom executable selection is an explicit trust decision; version output is not proof of publisher authenticity. Runtime selection does not start, stop, restart or replace the server.

The installer accepts only reviewed embedded artifact entries, verifies the pinned digest, constrains downloads to the approved HTTPS host/path, stages and validates archive contents, and commits without overwriting an existing managed destination. The embedded digest is a Workbench byte pin, not a Google signature. Both the artifact-associated license and current terms require explicit acceptance for each attempt. Installation does not activate the runtime or control the server.

## Device identity and discovery

The tracker is the one authoritative device registry. Serial numbers, endpoints and transport IDs are transient observations, not permanent identities or proof of authorization. Keep cached entries stale when tracking is unavailable; do not infer that stale devices are connected, reconnect them, or restore mappings automatically.

Discovery-to-tracker associations require exact backend evidence from a bounded mDNS observation and current server/tracker continuity. They are presentation evidence only. A grouped row is never an operation target. Connection, disconnect, terminal and mapping actions revalidate one exact current serial and transport. Wireless TLS classification is for presentation and does not itself authorize mutation. A no-match or empty discovery result does not prove physical disconnection.

Pairing codes and credentials must not be persisted or logged. Avoid storing sensitive device history, serials, endpoints or private terminal output in reports and test artifacts.

## Commands, terminals and native processes

Managed ADB consoles enforce a Rust command catalog. They do not provide arbitrary ADB passthrough or raw protocol access. Global targeted operations use an explicit exact serial and execution-scoped immutable binding; device consoles cannot override their bound target. Ordinary ADB IPC commands acquire server admission. Frontend disabled controls are feedback, not enforcement.

TCP mapping mutations use the shared operation owner and mutation gate. Creation uses no-rebind behavior; removal selects one exact matching TCP source. Once submitted, a mutation may have an uncertain result. Do not silently retry it or report cancellation as rollback.

The explicit local shell runs with the current user's host privileges and is not a sandbox. It accepts no frontend-supplied executable, arguments, environment, working directory or handles. Linux uses the platform PTY worker. Windows ConPTY production availability remains disabled pending native lifecycle tests and separate activation approval. Windows named-pipe access is scoped to the current logon SID; this does not isolate the shell from peer processes in that logon session. The Linux worker cannot guarantee termination of ordinary background jobs in another process group after direct-shell exit.

Interactive Android shells are separate from managed ADB consoles. Creation requires an explicit exact current transport and shell-v2 support; the backend validates both. Shell input executes with the authority exposed by the selected transport's device-side ADB shell service, while managed ADB commands remain restricted to their Rust-enforced catalog. **Send line** uses a bounded queue and does not enter managed command history or Workbench logs. Local queue acceptance does not prove remote execution. On cancellation or transport loss, whether a command already accepted by Android has stopped can be uncertain; Workbench does not retry it or switch transports.

ADB server stdout/stderr is untrusted and may be sensitive. Keep only bounded transient startup data, classify it to safe fixed diagnostics, and do not publish raw output through IPC or persist it. Terminal output is bounded and transient; raw local-shell bytes are not sent through managed plain-text rendering.

Android shell output is also untrusted terminal protocol data. Preserve the xterm protections that block OSC clipboard access (52), terminal title changes (0/1/2), hyperlinks (8), and WebView window options. Interactive terminal output and submitted lines are transient and are not written to application logs or managed command history. These checks have synthetic coverage; native WebKitGTK and WebView2 behavior still requires platform acceptance.

## Native picker and capabilities

The custom executable picker selects one file path. It does not read, copy, validate, execute or activate the file. Validation occurs only after an explicit user action. The Tauri main window receives only the open-dialog capability; do not broaden capabilities casually or expose filesystem, shell or process access through frontend IPC.

## Safe development and verification

Do not perform live ADB operations, target connected development devices, or start/stop/restart/replace a live server without explicit maintainer approval. The Samsung development tablet is observation-only. Do not run the socket-discovery verification script without approval because it probes the configured endpoint, even though its probe is read-only.

Use synthetic fixtures for routine tests. Tests must not contact connected devices, download or install managed runtime artifacts, use credentials or pairing codes, or make live lifecycle mutations. See [Testing](TESTING.md) and [Development](DEVELOPMENT.md).
