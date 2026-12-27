# Terminal Architecture

ADB Workbench has managed ADB consoles and an explicit local interactive shell. These are separate execution models with different authority and safety boundaries.

## Session types

- **Global ADB Console** runs a bounded catalog of global operations. Certain device commands require an explicit `-s SERIAL` target resolved against current tracker evidence for that execution.
- **Device ADB Console** is bound to one exact serial and transport identity. Commands cannot override the session target.
- **Local System Shell** is an interactive shell on the host. It runs with the application's current user privileges and is not a sandbox.
- **Interactive Android Shell** is planned and is not currently available.

Managed consoles are not general ADB passthrough. Their supported commands include selected runtime/device reads, logcat and TCP forward/reverse mapping operations. The exact catalog is enforced by Rust. A session may run one managed execution at a time; separate sessions can run concurrently.

## Ownership and identity

One application-scoped Rust `TerminalManager` owns sessions and executions. Sessions are user-facing contexts; each execution has its own identity and worker/resource lifecycle. Workers own process or protocol resources while the manager coordinates cancellation, output, limits and session metadata.

The manager does not replace existing owners:

- `RuntimeManager` selects and validates the ADB executable.
- `ServerSupervisor` owns the shared server and ordinary operation admission.
- `TrackerSupervisor` owns the device registry and continuity evidence.
- The installer owns Platform Tools acquisition and commit.
- Frontend `terminalState` mirrors metadata and coordinates typed IPC. Bounded output stores retain presentation data outside reactive Svelte state.

A device execution captures an immutable exact binding. Selecting another device does not retarget an existing console. A Global ADB session remains unbound; a targeted execution captures its own binding. Grouped device presentation never becomes an execution target.

## Managed ADB execution

Every request acquires server admission and resolves through the selected validated runtime where an executable is needed. Device operations revalidate the exact serial, transport and continuity before dispatch. Mapping mutations use the shared connectivity operation gate and submit-aware worker; a submitted request settles as confirmed or uncertain. Logcat uses the acknowledged device output worker. Mutations are not automatically retried.

Output is bounded and transient. The backend streams ordered messages over a typed Tauri channel and retains worker ownership until required acknowledgements or cleanup settle. Frontend consumers acknowledge after accepting/writing data, not after browser paint. Raw local-shell bytes are distinct from managed text output and are not written to logs.

## Local interactive shell

Shell creation is explicit; startup never creates or executes a shell automatically. The frontend cannot supply an executable, arguments, environment, working directory, privileges or native handles. Input and resize requests are typed and bounded. A persistent xterm instance handles raw bytes for each local session, and output is acknowledged after xterm's write callback.

Linux uses the Linux-targeted `portable-pty` worker. Ordinary background jobs in a separate process group can outlive the direct shell process; this is a known ownership limitation. Workbench still settles its own worker and PTY resources. Native Linux WebKitGTK interaction, high-output behavior and process lifecycle have remaining practical acceptance items.

A Windows ConPTY worker exists, using per-execution resources and explicit ownership controls. Production Windows shell availability stays disabled until native lifecycle fixtures pass and activation is separately approved. Windows GNU compilation does not verify native behavior.

## Lifecycle and resource limits

- Operations are bounded by per-session and application resource limits.
- Closing a session, stopping an execution, replacing the consumer and application shutdown coordinate with worker ownership; a UI timeout does not discard a still-running native resource.
- Cancellation does not imply that a submitted ADB mutation was rolled back.
- The application has one bounded terminal consumer lease. A replacement or release coordinates with active workers.
- Output and history are transient, bounded application memory; terminal output is not persisted by Workbench.

The app's terminal workspace keeps session navigation and output independently scrollable. Local and managed renderers remain distinct. Presentation grouping can coordinate session creation, but every device session and execution retains an exact member binding.

## Acceptance boundaries

Synthetic Rust and Vitest tests cover parsing, binding, operation admission, streaming order, acknowledgements, lifecycle races and mounted UI behavior. They do not establish native WebKitGTK/WebView2 behavior, native process cleanup on every host, or acceptance against real devices. Windows ConPTY native tests must run on Windows, including the supported Windows version gates. The local Linux shell's background-job ownership limitation remains open for maintainer acceptance.

See [ADB Security](ADB_SECURITY.md) for operation rules and [Testing](TESTING.md) for commands and evidence categories.
