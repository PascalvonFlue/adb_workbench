# Development Guide

ADB Workbench is a Tauri 2 desktop application with a SvelteKit frontend and Rust backend. Use the repository root for the commands below.

## Prerequisites

### All platforms

- Node.js 24 and npm, with `package-lock.json` support.
- Rust 1.92 or newer with Cargo. The project uses Rust 2024 edition.
- Git to obtain the source tree.

### Linux

Install the [Tauri v2 Linux prerequisites](https://v2.tauri.app/start/prerequisites/) for your distribution, including a C toolchain, pkg-config, WebKitGTK 4.1, GTK 3 and the required appindicator/DBus development libraries. The native executable picker uses the XDG Desktop Portal backend and requires a working portal backend; `zenity` is also part of the project runtime setup.

### Windows

Install the [Tauri v2 Windows prerequisites](https://v2.tauri.app/start/prerequisites/), including Microsoft C++ Build Tools with the desktop C++ workload, WebView2 Runtime, and the Windows SDK. Use the MSVC Rust target for a native desktop build. The GNU Windows target is used for cross-compilation checks and does not establish native behavior.

## Install project dependencies

```sh
npm ci
cargo fetch --manifest-path src-tauri/Cargo.toml
```

`npm ci` installs the exact frontend dependency graph from the lockfile. Cargo downloads the locked Rust crates; subsequent offline checks can use `--offline` when the required crates are cached. No Android device is required for synthetic tests.

## Run locally

```sh
npm run tauri -- dev
```

The app may start a local ADB server during initialization if it confirms that the configured endpoint is absent and a valid runtime is selected. Follow the [ADB safety guidance](ADB_SECURITY.md) before launching it on a machine with shared ADB use or connected development devices.

For frontend-only work, `npm run dev` starts the Vite development server. This does not run the native Tauri shell or verify native plugins and WebView behavior.

## Build

```sh
npm run build
npm run tauri -- build
```

The Tauri build runs the frontend build through `src-tauri/tauri.conf.json`. These commands build the frontend and native application for the current host; they do not establish runtime acceptance on another platform. No published release artifacts are currently documented here.

## Quality checks

Frontend checks:

```sh
npm run check
npm run test
npm run lint
npm run build
```

Rust checks:

```sh
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo check --offline --manifest-path src-tauri/Cargo.toml
cargo test --offline --manifest-path src-tauri/Cargo.toml -- --test-threads=1
cargo clippy --offline --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
```

Additional dependency-free policy checks:

```sh
node --experimental-strip-types scripts/verify-adb-initialization-policy.ts
node --experimental-strip-types scripts/verify-frontend-connectivity-policy.ts
node --experimental-strip-types scripts/verify-toast-policy.ts
npm run verify:terminal-initialization
npm run verify:terminal-interactive
```

The Rust test suite uses synthetic protocol, process and state fixtures. Serial execution avoids interference between tests that temporarily use environment-backed endpoint configuration. The Windows GNU target can be checked with `cargo check --offline --manifest-path src-tauri/Cargo.toml --target x86_64-pc-windows-gnu` when that target and dependencies are installed; this is not native Windows validation. See [Testing](TESTING.md) for test scope and limitations.

## Continuous integration

The GitHub Actions workflow in `.github/workflows/ci.yml` runs frontend quality checks, synthetic policy verifiers, Linux Rust tests and Windows MSVC compilation for pull requests to `main`, pushes to `main`, and manual dispatch. It installs locked dependencies and does not launch ADB Workbench, ADB, or a user shell. The Windows job compiles application and test targets only; it does not establish native Windows/WebView2 acceptance or enable the Windows local shell.

These jobs reproduce automated checks, not practical acceptance on a desktop host or connected device. See [Testing](TESTING.md) for the evidence boundary and the first-run checks to review.

## Working safely with ADB

- Do not use the ADB CLI for lifecycle shortcuts: an ordinary client command can start or replace a server. Lifecycle and ordinary operations go through the backend's server supervisor.
- Do not target connected development devices, perform live device operations, or start, stop, restart or replace a live shared server without explicit maintainer approval. The Samsung development tablet is observation-only.
- Do not run the socket-discovery verification script without approval; it includes a read-only probe of the configured ADB endpoint.
- Use synthetic fixtures for protocol and lifecycle work. Tests must not download/install managed Platform Tools or use real pairing codes, credentials or device histories.
- Treat serials, endpoints and transport IDs as transient observed identity. Backend validation is authoritative; frontend disabled controls are not a security boundary.
- Keep terminal command catalogs constrained and operations bounded. Preserve exact device binding and uncertain mutation outcomes.

For ownership and trust boundaries, read [Architecture](ARCHITECTURE.md), [Security](ADB_SECURITY.md), and [Terminal Architecture](TERMINAL_ARCHITECTURE.md). Frontend conventions are in [UI Architecture](UI_ARCHITECTURE.md) and [UI Guidelines](UI_GUIDELINES.md).
