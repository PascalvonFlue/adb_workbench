# ADB Workbench

<p align="center">
	<img src="src/lib/assets/ADBWorkbenchLogo-transparent.svg" alt="ADB Workbench logo" width="112" height="112">
</p>

**In active development · Linux · Windows (native validation ongoing)**

I love a good terminal, but I don't particularly love repeatedly typing IP addresses, juggling device connections and recreating port mappings when all I really want to do is work on an Android project.

That's why I started **ADB Workbench**: a desktop application that brings everyday Android Debug Bridge (ADB) workflows together in one place, without taking the terminal away from you.

It's my little contribution to the Android development community. I'm building it around the tools I wish I had when working with my own phones and tablets, and I hope it makes your day a little easier too.

## What can it do?

| Feature             | What you can do today                                                                                                 |
| ------------------- | --------------------------------------------------------------------------------------------------------------------- |
| Device connectivity | Connect over USB or Wi-Fi, pair modern wireless debugging devices, and manage individual connections.                 |
| Nearby devices      | Discover advertised ADB services using mDNS, recognize existing connections, and choose where to connect.             |
| Device workspaces   | Switch between devices, see their connection details, and work with their exact ADB transports.                       |
| Port mapping        | Inspect, create and remove TCP forward and reverse mappings, including mappings created outside Workbench.            |
| ADB consoles        | Run supported managed ADB commands globally or against a specific device, with separate sessions and command history. |
| Interactive shells  | Explicitly open a shell on one selected Android transport or a Linux system shell.                                    |
| Runtime management  | Use an existing ADB installation, select a custom executable, or set up managed Platform Tools.                       |
| Diagnostics         | Inspect ADB runtime, server, discovery and connection status from the application.                                    |

Workbench groups direct TCP/IP and Wireless TLS connections when it has verified evidence that they belong together. You can still select each connection independently. USB connections and other unassociated entries remain separate; Workbench does not guess which devices belong together.

## A little tour

You don't need to learn a new set of commands to use Workbench. The idea is to make the parts of ADB that you use all the time easier to find and work with.

### Get connected

1. Let Workbench detect your ADB installation, or use the setup wizard to choose a runtime.
2. Connect a USB device, or open **Add device** to pair or connect wirelessly.
3. For wireless pairing, enable **Developer options → Wireless debugging** on Android and choose **Pair device with pairing code**.
4. After a successful pairing, Workbench takes you to the wireless connection form. The debugging port is separate from the temporary pairing port; enter or select the connection endpoint and connect explicitly.
5. Select your device and get to work.

Wireless discovery depends on your network, the device and your ADB server's mDNS support. You can always enter a connection endpoint manually when discovery is unavailable. Pairing establishes trust; it doesn't necessarily mean the device is already connected. ADB itself may reconnect a previously authorized device.

### Make port forwarding less of a chore

Working on a local development server? Open the device's **Connectivity** workspace to inspect your mappings or create a reverse mapping without having to remember the command syntax.

Prefer the terminal? You can do that too. For example, in a managed device console:

```text
$adb@SMT510 reverse tcp:5173 tcp:5173
```

That makes your host's development server on port `5173` reachable through the device's local port `5173`.

The Connectivity view and terminal use the same mapping operation infrastructure, so a change made in the managed terminal can be reflected in the GUI. Existing mappings aren't silently overwritten.

### A workspace that stays with you

Workbench provides a device sidebar, a tabbed device workspace and a resizable terminal panel. A Global ADB console is available by default, and eligible devices receive designated consoles. Multiple terminal sessions can remain open as you move between devices and other parts of the application.

Changing your selected device never silently changes the target of an existing terminal. Your terminal stays bound to the connection it was created for.

## The terminals

Workbench is designed for people who enjoy the command line _and_ people who would rather use a GUI.

| Terminal                       | Availability                                                           | Purpose                                                                                                                                      |
| ------------------------------ | ---------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| **Global ADB**                 | Implemented                                                            | A managed console for global commands and supported explicitly targeted device commands using `-s SERIAL`.                                   |
| **Device ADB**                 | Implemented                                                            | A managed console bound to one exact device transport. No need to enter `-s` for every command.                                              |
| **Local system shell**         | Linux                                                                  | An interactive shell on your computer, running with your normal OS user privileges.                                                          |
| **Interactive Android shell**  | Implemented; Linux acceptance reported, Windows native acceptance open | An explicit interactive shell on one exact, currently connected Android transport; the ADB server and device must support shell-v2.          |
| **Windows local system shell** | Not yet enabled                                                        | A native ConPTY implementation exists, but production availability remains disabled until native Windows acceptance and activation approval. |

Managed ADB consoles currently support a deliberately restricted command catalog. Examples include `version`, `devices -l`, `get-state`, `shell getprop`, `shell wm size`, `logcat`, and supported TCP mapping operations. Command availability depends on the console type; device operations in the Global ADB console require an explicit target. Interactive Android shells are separate sessions and are not part of that managed command catalog.

Managed ADB consoles are not unrestricted ADB command passthroughs. To create an interactive Android shell, use the terminal creation action and choose **Android Shell**, then select a device. If a grouped device has multiple eligible transports, select the exact transport; Workbench does not choose an alternate transport automatically. The selected ADB server and device must support shell-v2. If they do not, Workbench reports the unsupported capability without falling back to another transport or shell mode.

Linux is the primary host and successful Android shell interaction has been reported there. Native Windows/WebView2 acceptance is still outstanding, and the reported interaction does not establish compatibility across Android models or ADB server versions.

The shell appears in its device group. Its output area resizes with the terminal workspace, and command entry stays at the bottom. **Send line** queues UTF-8 text followed by Enter; the device shell provides the echo. Use xterm directly for interactive programs, passwords, tab completion, shell-native history and control characters such as Ctrl+C. A displayed exit status is the status reported by the remote shell. Local cancellation or transport loss closes the Workbench session, but cannot always establish whether an already accepted command stopped running remotely.

Local system shells also provide **Send line** and direct xterm interaction, and run with the host user's privileges. Windows local system shells remain disabled. Managed consoles instead use **Run**, their validated command catalog and per-session command history. See [Terminal Architecture](docs/TERMINAL_ARCHITECTURE.md) and [Security](docs/ADB_SECURITY.md) for execution and trust boundaries.

## Why another ADB tool?

I want Workbench to be the kind of tool you can leave running while developing, testing and troubleshooting Android applications.

A few principles guide the project:

- **Keep the boring stuff simple.** Pairing, connecting, switching devices and managing ports should be straightforward.
- **Keep the terminal close.** A GUI should complement the command line, not replace it.
- **Be a good neighbour.** Workbench works with a shared local ADB server and doesn't stop that server when you close the application.
- **Stay local.** No accounts, external application backend, telemetry or analytics. Ordinary local ADB workflows do not need a cloud service; downloading managed Platform Tools requires network access.
- **Don't guess.** Device operations need exact, current transport identities. An ambiguous or unavailable target is handled explicitly.
- **Build carefully.** Correctness, bounded resources and predictable behaviour matter more than rushing to add features.

## Under the hood

The goal is a lightweight desktop application rather than another large development environment.

| Layer                 | Technology                                                                          |
| --------------------- | ----------------------------------------------------------------------------------- |
| Desktop               | Tauri v2                                                                            |
| Frontend              | SvelteKit, Svelte 5, TypeScript and Vite                                            |
| UI                    | Tailwind CSS and Skeleton UI                                                        |
| Backend               | Rust (2024 edition) and Tokio                                                       |
| Interactive terminals | xterm.js and its fit addon                                                          |
| Linux local shell     | `portable-pty`                                                                      |
| Windows local shell   | Native ConPTY, currently gated                                                      |
| ADB communication     | Direct local ADB server smart sockets and a validated ADB executable where required |
| Testing               | Rust, Vitest, Svelte Testing Library and jsdom                                      |

```mermaid
flowchart LR
    UI[Svelte workbench] --> IPC[Typed Tauri IPC]
    IPC --> Rust[Rust backend]
    Rust --> Server[Local ADB server]
    Rust --> Runtime[Validated ADB executable]
    Rust --> PTY[Local PTY]
    Server --> Devices[Android devices]
    PTY --> Shell[System shell]
```

The frontend owns the user experience. The Rust backend owns native execution, authoritative transport tracking, server supervision, validation and terminal lifecycles. Direct protocol requests handle discovery and supported connectivity operations; executable-dependent operations use the selected, validated ADB runtime.

Want to dig deeper? Start with the [Architecture](docs/ARCHITECTURE.md) and [Terminal Architecture](docs/TERMINAL_ARCHITECTURE.md).

## Privacy and safety

Workbench is designed around local operation and data minimization. Pairing codes and credentials are not intentionally persisted, and terminal output and command history are retained within bounded application memory rather than written to persistent application logs. ADB manages its own authentication keys and pairing state.

Device-specific requests are validated against their exact transport binding in the backend. Managed terminal commands use an allowlist, and actions that stop or restart the shared ADB server require confirmation. Legacy TCP/IP ADB has weaker transport security than modern Wireless TLS debugging.

The explicit local system shell runs with your own operating-system privileges. Workbench is not a sandbox for arbitrary shell commands, untrusted ADB executables or devices. OS shell history, swap, crash dumps and ADB's own state are outside Workbench's full control.

For the detailed trust boundaries and data-handling rules, see [Security](docs/ADB_SECURITY.md).

## Getting started with development

The project is still in active development. For now, the documented source-build workflow is the best place to start.

### You'll need

- Node.js and npm (the current development baseline uses Node.js 24).
- Rust and Cargo (Rust 1.92 is the checked compatibility baseline).
- The platform-specific Tauri build prerequisites, including WebKitGTK on Linux and the appropriate Windows build tools on Windows.

See the [Development guide](docs/DEVELOPMENT.md) for the exact toolchain, system dependencies and native application launch instructions.

From the repository root, install the locked frontend dependencies:

```bash
npm ci
```

Then follow the native application startup instructions in the Development guide. An Android device isn't required to run the synthetic regression tests.

### Running the checks

Frontend:

```bash
npm run test
npm run check
npm run lint
npm run build
```

Rust backend:

```bash
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo test --locked --offline --manifest-path src-tauri/Cargo.toml -- --test-threads=1
cargo clippy --locked --offline --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
```

The offline Rust commands assume the locked dependencies are already available locally. Read the [Testing guide](docs/TESTING.md) for initial dependency preparation, additional checks, synthetic fixtures and platform-specific verification. Some backend fixtures need permission to bind local loopback sockets. Live ADB probes and device operations are separate from ordinary automated tests.

### Download an experimental test build

After a candidate reaches the `test` branch and both platform builds pass, download the Linux or Windows installer from the newest **Experimental Test Build** pre-release on the [GitHub Releases page](https://github.com/PascalvonFlue/adb_workbench/releases). Each release identifies its source commit, application version and workflow run, and includes `SHA256SUMS.txt` for verification. Test pre-releases are persistent until a later verified test build replaces them; they are labeled experimental and are not official releases. The matching Actions artifacts remain available for 14 days. See the [Testing guide](docs/TESTING.md) for checksum and installation guidance.

## How far along is it?

The core workbench, connectivity tools and managed terminal infrastructure are implemented, and a dedicated quality review has been completed. Linux is the primary development and practical testing platform. Windows compilation has been verified, but native Windows runtime and WebView2 acceptance remain outstanding.

The DS6 integration and security review on 29 December 2026 recorded:

- **409 passing Rust tests** and six ignored tests (including opt-in benchmarks).
- **94 passing frontend tests**.
- Passing stable Rust checks, strict Clippy, Rust 1.92 compatibility checks, Windows GNU cross-compilation, frontend type checks, lint, production build and terminal policy checks.
- The maintainer reported successful practical Linux Android shell interaction, terminal resizing, Ctrl+C, exit-status presentation and visual approval of the shared command-entry layout.

The Linux Android shell acceptance is maintainer-reported. Automated results are synthetic; native Windows/WebView2 acceptance and broader device/platform coverage remain open.

There's still plenty I would love to build:

- Broader managed ADB command support.
- A dedicated Logcat viewer.
- Application and package management.
- Device file browsing and explicit push/pull operations.
- Saved commands and reusable developer workflows.
- Screenshots and screen-related tools.

These are ideas and planned capabilities, not promises about release dates. The [Roadmap](docs/ROADMAP.md) tracks what is implemented and what remains open. [Project Status](docs/PROJECT_STATUS.md) summarizes the current native acceptance picture.

## Want to help?

Feedback, bug reports and ideas are very welcome. If you have a particular Android development workflow that involves a lot of repetitive ADB commands, I'd love to hear about it.

If you're contributing or experimenting with the source, the [Development guide](docs/DEVELOPMENT.md) and [Testing guide](docs/TESTING.md) are good starting points. The [UI Architecture](docs/UI_ARCHITECTURE.md) and [UI Guidelines](docs/UI_GUIDELINES.md) explain our frontend conventions.

Please be careful not to include real device serial numbers, network endpoints, pairing codes, credentials or private terminal contents in shared bug reports or screenshots.

## Authors and acknowledgements

- **Pascal von Flüe** — Project creator and maintainer. Product direction, frontend development, architectural decisions and hands-on testing.
- **OpenAI Codex** — AI development collaborator, responsible for the bulk of the Rust backend implementation, with contributions to frontend development, automated tests and code quality.

This is a small personal project built with a lot of care, plenty of testing, and a great deal of help from AI-assisted development. I want to be open about how it was made. The collaboration has made it possible for me to take an idea from my own everyday development workflow and turn it into a real application.

## License

ADB Workbench is open source and released under the [MIT License](LICENSE).

Feel free to use, modify and share it. If it makes your Android
development workflow a little easier, that's exactly what I hoped for.

---

Built for developers who like a good terminal but also appreciate a good GUI. Happy debugging!
