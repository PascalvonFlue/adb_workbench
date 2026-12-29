# Product Roadmap

This roadmap describes what ADB Workbench can do today and what remains open. “Implemented” describes product functionality; it does not imply native acceptance on every supported host. Automated tests and cross-compilation are recorded separately from practical application and device validation.

## ADB runtime and setup

| Status                     | Capability                                                                                                                                                                                                           |
| -------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Implemented                | Detect, validate, select and use System, Managed or explicitly chosen Custom ADB runtimes. Runtime selection is owned by the backend.                                                                                |
| Implemented                | First-run setup and recovery, runtime settings, native executable picker, and read-only compatibility diagnostics.                                                                                                   |
| Implemented                | Install the pinned Google Platform Tools artifacts for Linux x86-64 and Windows x86-64 after accepting the artifact license and current Google terms. Installation does not select the runtime or manage the server. |
| Partially implemented      | Managed runtime update, repair, replacement and removal are not supported. Existing managed destinations are protected from replacement.                                                                             |
| Awaiting native validation | Windows runtime, installer, process and dialog behavior have compile coverage but still need native Windows acceptance.                                                                                              |

## Device discovery and connectivity

| Status                     | Capability                                                                                                                                                                           |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Implemented                | Track devices continuously, show current and stale state, and connect or disconnect using exact current transport identity.                                                          |
| Implemented                | Pair and connect wireless debugging devices, discover advertised ADB services with mDNS, and offer manual endpoint entry when discovery is unavailable.                              |
| Implemented                | Present direct TCP/IP and Wireless TLS connections together only when backend evidence verifies their relationship. Each connection remains independently selectable and actionable. |
| Partially implemented      | Discovery depends on network, device and ADB server mDNS behavior. The cause of some successful-empty System ADB mDNS responses remains unknown.                                     |
| Awaiting native validation | Practical Nearby Devices integration and remaining wireless disconnect scenarios are not fully accepted on native hosts. Windows native behavior is unverified.                      |

## Port forwarding and reverse forwarding

| Status                     | Capability                                                                                                                                                            |
| -------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Implemented                | Inspect forward and reverse TCP mappings, including mappings created outside Workbench.                                                                               |
| Implemented                | Create and remove supported TCP mappings from Connectivity and managed ADB consoles. Mutations are scoped to an exact device binding and preserve uncertain outcomes. |
| Partially implemented      | Non-TCP endpoints and broader mapping operations are not available. Existing mappings are not silently overwritten.                                                   |
| Awaiting native validation | Remaining practical device and UI scenarios are still subject to native acceptance. Synthetic protocol tests do not establish device acceptance.                      |

## Managed ADB consoles

| Status                     | Capability                                                                                                                                                                                                                   |
| -------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Implemented                | Use a Global ADB console and device-bound consoles with bounded output, separate sessions and command history.                                                                                                               |
| Implemented                | Run an allowlisted command catalog, including version and device listing, selected read-only device commands, logcat and supported TCP mapping operations. Global device operations require an explicit exact serial target. |
| Partially implemented      | This is not unrestricted ADB passthrough. Available commands depend on console type; the complete catalog and binding rules are in [Terminal Architecture](TERMINAL_ARCHITECTURE.md).                                        |
| Awaiting native validation | Sustained streaming and remaining dynamic IPC behavior need practical validation in native WebKitGTK/WebView2. Some QA-07.3 scenarios remain unreported.                                                                     |

## Interactive terminals

| Status                     | Capability                                                                                                                                                                                                                                                                                                                                                                   |
| -------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Implemented                | Open an explicit interactive Linux system shell in the terminal workspace, using the current OS user's privileges.                                                                                                                                                                                                                                                           |
| Partially implemented      | Linux shell lifecycle and high-output native WebKitGTK behavior still have acceptance items. Ordinary background jobs in another process group may outlive the shell; Workbench-owned worker and PTY cleanup are covered separately.                                                                                                                                         |
| Implemented                | Explicit interactive Android shells require a user-selected exact current transport (including an explicit choice for multiple eligible grouped transports) and shell-v2 support. Renderer-gated output activation, ordered raw-byte output, bounded input, resize coalescing and remote lifecycle presentation are implemented; creation and reconnect are never automatic. |
| Awaiting native validation | The maintainer reports successful practical Linux Android shell interaction, resizing, Ctrl+C, exit-status presentation and visual approval of the shared command-entry layout. Native WebKitGTK/WebView2 security, focus and lifecycle checks and broader Android device/ADB-server coverage remain outstanding.                                                            |
| Awaiting native validation | Windows ConPTY code and controlled fixtures exist, but production Windows shell availability remains disabled pending native lifecycle validation and separate activation approval.                                                                                                                                                                                          |

## Device management

| Status      | Capability                                              |
| ----------- | ------------------------------------------------------- |
| Planned     | Application and package management.                     |
| Planned     | Device file browsing and explicit push/pull operations. |
| Exploratory | Screenshots and other screen-related tools.             |

## Developer tools

| Status      | Capability                                                                         |
| ----------- | ---------------------------------------------------------------------------------- |
| Planned     | A dedicated Logcat viewer beyond the managed console workflow.                     |
| Exploratory | Saved commands and reusable developer workflows.                                   |
| Exploratory | Additional focused tools for common Android development and troubleshooting tasks. |
| Planned     | Release preparation after product and platform acceptance gates are resolved.      |

## Platform support

| Status                     | Capability                                                                                                                                                                      |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Implemented                | Linux and Windows are the product host targets. The managed Platform Tools installer supports x86-64 on both.                                                                   |
| Awaiting native validation | Linux is the primary development and practical testing platform. Windows GNU compilation is compile coverage only; native Windows and WebView2 behavior have not been accepted. |
| Partially implemented      | Windows local interactive shell is intentionally unavailable until its native gate and separate activation decision are complete.                                               |

## Future ideas

These capabilities remain exploratory and have no delivery dates or commitments:

- Saved commands and workflow templates.
- Screenshots and screen-related tools.
- Additional device management workflows informed by contributor and user feedback.

## Validation notes

The DS6 local verification on 29 December 2026 passed 409 Rust tests with 6 ignored tests and 94 frontend tests. Stable formatting/check/strict Clippy, Rust 1.92 check and test compilation, Windows GNU cross-compilation, frontend type checking/lint/build and terminal policy checks passed. The maintainer-reported Linux Android shell acceptance is recorded separately from automated evidence. These results do not establish native Windows/WebView2 acceptance, broader device acceptance, or release readiness. See [Testing](TESTING.md) for test categories and commands, and [Development](DEVELOPMENT.md) to build and run locally.
