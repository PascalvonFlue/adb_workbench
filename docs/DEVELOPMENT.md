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

The supported branch flow is `dev` → qualification → `test` → practical acceptance → `main` → release:

- `dev` is the primary development branch. Feature branches start from `dev`, and feature, bug fix and refactoring pull requests target `dev`.
- `test` contains explicitly promoted release candidates. Promote from `dev` through a pull request, then keep `test` stable while practical acceptance takes place. It does not automatically follow every `dev` merge.
- `main` contains accepted release candidates. Ordinary promotions come from `test`; `main` is the only source for official release versions.

Create `dev` and `test` from the current verified `main` baseline. Feature pull requests may be squash merged. Use regular merge commits for promotions between `dev`, `test` and `main` so branch ancestry remains intact. Promote by opening a pull request with the source long-lived branch as head and the next branch as base; review the CI results before merging.

The GitHub Actions workflow in `.github/workflows/ci.yml` runs on pull requests targeting `dev`, `test` or `main`, pushes to these branches, and manual dispatch. It installs locked dependencies and does not launch ADB Workbench, ADB, or a user shell. The Windows job compiles application and test targets only; it does not establish native Windows/WebView2 acceptance or enable the Windows local shell.

### GitHub repository setup

The workflow triggers and this branch policy are repository changes. Branch creation, the default branch and branch protection are GitHub repository settings and require maintainer action:

1. From the verified `main` baseline, create `dev`, then create `test` from that same baseline (for example, `git switch main`, `git pull --ff-only`, `git switch -c dev`, push `dev`, then repeat from `main` for `test`). Do this only after confirming the intended `main` commit is the verified baseline.
2. In **Settings → General → Default branch**, set `dev` as the default development branch.
3. In **Settings → Rules → Rulesets** (or classic branch protection), protect `dev`, `test` and `main`: require pull requests, require the CI checks `Frontend quality (Node.js 24)`, `Linux Rust checks (stable and Rust 1.92)` and `Windows MSVC compilation (not native acceptance)`, and block force pushes and branch deletion. Apply the required-check policy to pushes and promotions as well as feature work.
4. Do not require an external reviewer approval when the repository has a sole maintainer. Keep the pull request and required CI checks as the merge gate; configure approvals only when another maintainer is available.
5. Prevent direct pushes to `test` and `main` through the ruleset. Keep promotion pull requests as the route from `dev` to `test` and from `test` to `main`; use regular merges for those promotions.

GitHub may show required checks only after they have reported at least once. If so, run CI on each branch or temporarily configure the checks after their first report, then verify the ruleset. Repository rulesets and available enforcement options depend on the GitHub plan and organization policy.

### Qualification extension point

Today, the existing CI suite is the automated qualification gate. A future E2E qualification job belongs in `.github/workflows/ci.yml` alongside the frontend and platform jobs, after the current automated checks and before promotion to `test`. Future packaging jobs can be added after qualification and practical acceptance establish the required platform outputs. Neither job exists yet: there is no E2E coverage, packaging pipeline, or release automation, and no E2E check should be configured as required until it is implemented and producing trustworthy results.

These jobs reproduce automated checks, not practical acceptance on a desktop host or connected device. See [Testing](TESTING.md) for the evidence boundary and the first-run checks to review.

## Working safely with ADB

- Do not use the ADB CLI for lifecycle shortcuts: an ordinary client command can start or replace a server. Lifecycle and ordinary operations go through the backend's server supervisor.
- Do not target connected development devices, perform live device operations, or start, stop, restart or replace a live shared server without explicit maintainer approval. The Samsung development tablet is observation-only.
- Do not run the socket-discovery verification script without approval; it includes a read-only probe of the configured ADB endpoint.
- Use synthetic fixtures for protocol and lifecycle work. Tests must not download/install managed Platform Tools or use real pairing codes, credentials or device histories.
- Treat serials, endpoints and transport IDs as transient observed identity. Backend validation is authoritative; frontend disabled controls are not a security boundary.
- Keep terminal command catalogs constrained and operations bounded. Preserve exact device binding and uncertain mutation outcomes.

For ownership and trust boundaries, read [Architecture](ARCHITECTURE.md), [Security](ADB_SECURITY.md), and [Terminal Architecture](TERMINAL_ARCHITECTURE.md). Frontend conventions are in [UI Architecture](UI_ARCHITECTURE.md) and [UI Guidelines](UI_GUIDELINES.md).
