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

### Qualification and test-build extension points

Today, the existing CI suite is the automated qualification gate. A future E2E qualification job belongs in `.github/workflows/ci.yml` alongside the frontend and platform jobs, after the current automated checks and before promotion to `test`. The separate `.github/workflows/test-build.yml` workflow packages the commit pushed to `test` as Linux x86-64 AppImage and DEB files and a Windows x86-64 NSIS installer. It also supports manual dispatch from `test`; dispatches from other branches are skipped. Each platform uploads a separate GitHub Actions artifact with build metadata and SHA-256 checksums, retained for 14 days. This packaging stage is not a required pre-promotion check.

Official release packaging, code signing and automatic updates remain unimplemented. Future official release packaging can build on the test-build packaging stage after release requirements are agreed. E2E qualification, official release packaging, signing and updates are not implemented by these workflows.

### Downloading and checking test builds

After a candidate is promoted into `test`, open the repository’s **Actions → Test Build** run for that push (or manually dispatch the workflow with `test` selected). Confirm the run’s source commit is the intended promotion, then download the platform artifact from the completed run. Each artifact name includes platform, architecture, app version, full source commit and workflow run number. `BUILD-METADATA.txt` repeats the source commit and links to the workflow run. `SHA256SUMS.txt` contains checksums for the installer files.

On Linux, verify files from the extracted artifact with:

```sh
sha256sum --check SHA256SUMS.txt
```

On Windows PowerShell, compare each installer’s hash with its line in `SHA256SUMS.txt`:

```powershell
Get-FileHash .\adb-workbench_0.1.0_x64-setup.exe -Algorithm SHA256
```

The exact installer filename can vary with Tauri’s bundle naming. Install only on an acceptance host, then perform practical acceptance using the normal [ADB safety guidance](ADB_SECURITY.md). The NSIS and DEB installers use the production application identity and can affect an installation of the same identity. Back up any acceptance-host data before installing or uninstalling. AppImage is a standalone executable file, though it still uses the production app identity when run.

The application identity baseline is `io.github.pascalvonflue.adbworkbench`, version `0.1.0`, and the product/package name remains `adb-workbench`. Existing installations created with the old `adbWorkbench` identifier may use different Tauri config and data directories. On Linux, Workbench’s `app_config_dir()` resolves under `${XDG_CONFIG_HOME:-$HOME/.config}/<identifier>` and `app_data_dir()` under `${XDG_DATA_HOME:-$HOME/.local/share}/<identifier>`. On Windows both resolve under `%APPDATA%\<identifier>`; WebView local data is separately identifier-scoped under `%LOCALAPPDATA%\<identifier>`. New builds use the corrected identifier in those paths, so they do not automatically read old settings or managed-runtime data. Existing directories are left in place; Workbench does not move, delete or migrate them. Treat this as a fresh-install baseline and do not assume the old and new installed identities upgrade or replace one another consistently across package formats.

These jobs reproduce automated checks, not practical acceptance on a desktop host or connected device. See [Testing](TESTING.md) for the evidence boundary and the first-run checks to review.

## Working safely with ADB

- Do not use the ADB CLI for lifecycle shortcuts: an ordinary client command can start or replace a server. Lifecycle and ordinary operations go through the backend's server supervisor.
- Do not target connected development devices, perform live device operations, or start, stop, restart or replace a live shared server without explicit maintainer approval. The Samsung development tablet is observation-only.
- Do not run the socket-discovery verification script without approval; it includes a read-only probe of the configured ADB endpoint.
- Use synthetic fixtures for protocol and lifecycle work. Tests must not download/install managed Platform Tools or use real pairing codes, credentials or device histories.
- Treat serials, endpoints and transport IDs as transient observed identity. Backend validation is authoritative; frontend disabled controls are not a security boundary.
- Keep terminal command catalogs constrained and operations bounded. Preserve exact device binding and uncertain mutation outcomes.

For ownership and trust boundaries, read [Architecture](ARCHITECTURE.md), [Security](ADB_SECURITY.md), and [Terminal Architecture](TERMINAL_ARCHITECTURE.md). Frontend conventions are in [UI Architecture](UI_ARCHITECTURE.md) and [UI Guidelines](UI_GUIDELINES.md).
