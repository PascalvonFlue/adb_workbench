# Terminal Architecture

ADB Workbench has managed ADB consoles, an explicit local interactive shell and an explicit interactive Android shell IPC contract. These are separate execution models with different authority and safety boundaries.

## Session types

- **Global ADB Console** runs a bounded catalog of global operations. Certain device commands require an explicit `-s SERIAL` target resolved against current tracker evidence for that execution.
- **Device ADB Console** is bound to one exact serial and transport identity. Commands cannot override the session target.
- **Local System Shell** is an interactive shell on the host. It runs with the application's current user privileges and is not a sandbox.
- **Interactive Android Shell** is explicitly created for one exact current transport and uses backend IPC, a transient xterm renderer and the terminal consumer lease.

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

## Interactive Android shell IPC

Creation is explicit from the terminal creation workflow. A grouped device with more than one eligible transport requires the user to select one exact member. The frontend sends its serial and transport ID; Rust revalidates that exact current binding against the authoritative tracker and never silently selects a substitute. The frontend cannot supply an ADB endpoint or service string. The selected server and device must support shell-v2. An unsupported capability is presented as a session outcome; there is no fallback to another transport or shell mode. Duplicate interactive sessions for the same exact transport are rejected, and sessions are not automatically created or reconnected. This shell-v2 requirement is the supported transport boundary; no broader Android model or server-version compatibility matrix is claimed.

The existing consumer lease, output activation, ordered byte messages and acknowledgements apply to Android shells. The worker waits for output activation before connecting, so output is not produced before a consumer is ready. The frontend registers xterm before activation and acknowledges each ordered binary output sequence after xterm's write callback. Initial and subsequent dimensions use the terminal size bounds; xterm fits the available output area when the workspace changes size.

The dedicated **Send line** field submits one validated UTF-8 line and a carriage return through the bounded interactive input queue. Queue acceptance is local acceptance only, not confirmation of remote execution; an uncertain delivery is not retried. The remote shell supplies echo. Direct xterm input remains available for interactive applications, passwords, terminal-native completion and history, and control characters such as Ctrl+C. Remote exit status, local cancellation, unsupported shell-v2, transport invalidation and output-delivery failure are presented as distinct outcomes.

Cancellation and transport invalidation close the local IPC/ADB session and settle Workbench-owned resources. They cannot guarantee termination of a command that Android already accepted; report remote-process termination as uncertain when the connection is lost or cancellation races with delivery. A normal remote exit carries the shell-v2 exit status, and trailing output is delivered before that outcome is presented.

Managed consoles and interactive shells share the visual command-entry component while keeping separate actions. Managed consoles use **Run**, their existing command catalog, fixed prefixes and bounded in-memory command history. Local and Android shells also provide **Send line**, which queues UTF-8 text plus carriage return through the existing interactive input queue. It does not echo locally or enter Workbench history; direct xterm input remains available for interactive programs, prompts, control keys and shell-native history. The one-line entry rejects control and multiline input and applies the interactive pending-byte bound including carriage return. Its text clears after local queue acceptance; this does not confirm remote execution.

Remote terminal bytes are untrusted. The xterm renderer consumes them as terminal protocol data rather than HTML; OSC clipboard access (52), title changes (0/1/2), hyperlinks (8), and WebView window options are disabled. Interactive output and submitted lines remain transient and are not copied into managed command history or application logs. Native WebKitGTK/WebView2 acceptance remains separate.

- Output and history are transient, bounded application memory; terminal output is not persisted by Workbench.

The app's terminal workspace keeps session navigation and output independently scrollable. Local and managed renderers remain distinct. Presentation grouping can coordinate session creation, but every device session and execution retains an exact member binding.

## Acceptance boundaries

Synthetic Rust and Vitest tests cover parsing, exact transport binding, duplicate creation, operation admission, renderer readiness, binary streaming order, callback-gated acknowledgements, input/resize routing, lifecycle races, hostile terminal output and mounted UI behavior. They do not establish native WebKitGTK/WebView2 behavior, native process cleanup on every host, or broader acceptance across Android devices and ADB server versions. The maintainer has reported successful practical Linux Android shell interaction, resizing, Ctrl+C, exit-status presentation and approval of the shared command-entry layout. Native WebKitGTK/WebView2 security, focus and lifecycle checks remain separate. Windows local ConPTY tests and activation are still gated; the Linux local shell's background-job ownership limitation remains open for maintainer acceptance.

See [ADB Security](ADB_SECURITY.md) for operation rules and [Testing](TESTING.md) for commands and evidence categories.
