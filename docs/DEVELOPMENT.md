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

Interactive Android shell tests use synthetic transports and do not require or access a connected device. Do not launch the application or run live ADB operations as part of these checks. Android shell-v2 support and native WebKitGTK/WebView2 behavior require practical acceptance outside the synthetic test suite. The maintainer reported successful Linux Android shell interaction, resizing, Ctrl+C and exit-status presentation; Windows local system shells remain disabled pending their separate native gate and activation.

## Workspace maintenance

Check the sizes and presence of known workspace-generated artifacts with:

```sh
npm run maintenance:status
```

After stopping all development servers, builds and tests, explicitly remove the listed artifacts with:

```sh
npm run maintenance:clean
```

Cleanup is limited to this exact allowlist:

- `src-tauri/target`
- `.svelte-kit`
- `build`
- `node_modules/.vite`
- `node_modules/.vitest-cache`
- `scripts/__pycache__`

The utility preserves `node_modules` and installed dependencies, source files, manifests and lockfiles, test reports and coverage, other ignored build outputs, and all files outside those six directories. It reports configured `CARGO_TARGET_DIR` overrides but does not inspect or clean external or custom Cargo target directories. Review those separately if needed.

Removing `src-tauri/target` discards Rust incremental compilation data and compiled dependencies; the next Rust checks or builds may take substantially longer while they rebuild. Removing `.svelte-kit`, `build` and the Vite/Vitest caches also requires frontend artifacts or caches to be regenerated. Cleanup does not change dependencies or lockfiles.

Native Windows acceptance remains outstanding. The Windows GNU check and CI's Windows MSVC compilation provide compile coverage only; they do not verify native Windows or WebView2 runtime behavior. Cleanup on another platform does not establish Windows verification.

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

Today, the existing CI suite is the automated qualification gate. A future E2E qualification job belongs in `.github/workflows/ci.yml` alongside the frontend and platform jobs, after the current automated checks and before promotion to `test`. The separate `.github/workflows/test-build.yml` workflow packages the commit pushed to `test` as Linux x86-64 AppImage and DEB files and a Windows x86-64 NSIS installer. It also supports manual dispatch from `test`; dispatches from other branches are skipped. Each platform uploads a separate GitHub Actions artifact with build metadata and SHA-256 checksums, retained for 14 days. After both platform jobs pass, the workflow verifies their provenance and checksums and publishes a persistent experimental GitHub pre-release under a unique `test-build/` tag. It checks that the source commit is still the head of `test`, serializes runs, and publishes with `make_latest=false`. After the replacement is published and verified, it removes only older pre-releases whose tag namespace and workflow ownership metadata match. This packaging stage is not a required pre-promotion check.

The separate `.github/workflows/release.yml` workflow creates an official GitHub **draft** from a maintainer-supplied existing version tag and approved `main` commit. It requires all platform builds and provenance/checksum validation to pass first. It never creates or moves a tag and never publishes a release. The maintainer must inspect, smoke test and publish the draft in GitHub. Windows installers are unsigned. Code signing and automatic updates remain unimplemented; E2E qualification remains a separate future implementation.

### Downloading and checking test builds

After a candidate is promoted into `test`, open the repository’s [Releases page](https://github.com/PascalvonFlue/adb_workbench/releases) and select the newest **Experimental Test Build** pre-release. These releases include Linux x86-64 AppImage/DEB and Windows x86-64 NSIS assets and remain downloadable after the 14-day Actions artifacts expire. The release title and unique `test-build/v<version>-<12-character-commit>-run<id>-attempt<attempt>` tag identify the build. `BUILD-METADATA.txt` records the full source commit, application version and workflow run URL; `SHA256SUMS.txt` covers all installer assets. Confirm the source commit is the intended promotion before installation. The same run’s platform artifacts remain available from **Actions → Test Build** for 14 days.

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

### Preparing an official release draft

Only release a version after its candidate has been accepted on `test` and promoted to `main`. Keep the version equal in `package.json`, the root entries in `package-lock.json`, `src-tauri/Cargo.toml`, the `adb-workbench` entry in `src-tauri/Cargo.lock`, and `src-tauri/tauri.conf.json`. For the current baseline these all read `0.1.0`. The release workflow rejects a tag whose version differs from any of these values and checks that the configured production identifier and product/package name remain unchanged.

Create and push the tag yourself from the accepted `main` commit. First update local `main` and capture the full commit SHA:

```sh
git switch main
git pull --ff-only
git rev-parse HEAD
git tag -a v0.1.0 -m "ADB Workbench v0.1.0"
git push origin v0.1.0
```

Use the actual release version in place of `v0.1.0`. Do not move or recreate a tag after the workflow starts. Configure a GitHub tag ruleset to restrict deletion and updates for release tags where available. The workflow file must be present on the repository’s default branch for GitHub to offer manual dispatch; choose `main` in the branch selector. It then verifies that the supplied tag resolves to the exact full commit SHA, that the commit is reachable from the dispatched `main` commit, and that every application version source matches the tag.

In **Actions → Official Release → Run workflow**, select `main` and provide the existing tag, the full approved commit SHA and the pre-release choice. The pre-release input defaults to true, including for the initial `0.x.x` distribution. GitHub CLI users can start the same run with:

```sh
SOURCE_COMMIT="$(git rev-parse HEAD)"
gh workflow run release.yml --ref main -f tag=v0.1.0 -f source_commit="$SOURCE_COMMIT" -f prerelease=true
```

The release workflow builds the Linux x86-64 AppImage and DEB and the Windows x86-64 NSIS installer on native runners. It validates the exact package set, source commit, version and per-platform checksums before a release job receives `contents: write`. The release job checks again that the remote tag still points to the approved commit and that no published release or draft already exists for the tag. It creates a draft with generated notes, the three installers, `SHA256SUMS.txt` and `BUILD-METADATA.txt`. No release is published by the workflow.

Open the resulting draft in GitHub and download the exact draft assets for final smoke testing. Verify the downloaded files from the directory containing `SHA256SUMS.txt`:

```sh
sha256sum --check SHA256SUMS.txt
```

On Windows, use PowerShell to compare each file against the corresponding manifest entry:

```powershell
Get-FileHash .\<asset-file-name> -Algorithm SHA256
```

Check `BUILD-METADATA.txt` against the tag, source commit and workflow run. Smoke test the exact AppImage/DEB or NSIS artifact intended for publication on the relevant native platform. The workflow does not install or launch packages, and a successful build is not native acceptance. The Windows NSIS installer is unsigned, and WebView2 follows the existing Tauri bootstrapper configuration. Preserve the ADB safety boundaries in [ADB Security](ADB_SECURITY.md); use an appropriate test environment and do not perform live device or shared-server operations without explicit maintainer approval.

After reviewing generated release notes, hashes and native smoke-test results, publish the draft manually in GitHub. If pre-release is selected, confirm the draft retains the pre-release flag before publishing. Signing, automatic updates and E2E qualification are not included. Native Linux/Windows practical acceptance items documented in the [roadmap](ROADMAP.md) remain separate from build success.

If validation or a platform build fails, no draft is created. If draft creation or its post-check is interrupted, inspect the Releases page before retrying. A complete draft with the expected five assets and matching checksums can be smoke tested and published manually. A partial or mismatched draft blocks retries; verify it is still unpublished and attached to the intended tag/commit, then remove that incomplete draft manually in GitHub before rerunning. Do not delete or replace a published release, overwrite assets, or move the tag. If a release has already been published, use a new version/tag for a correction.

These jobs reproduce automated checks, not practical acceptance on a desktop host or connected device. See [Testing](TESTING.md) for the evidence boundary and the first-run checks to review.

## Working safely with ADB

- Do not use the ADB CLI for lifecycle shortcuts: an ordinary client command can start or replace a server. Lifecycle and ordinary operations go through the backend's server supervisor.
- Do not target connected development devices, perform live device operations, or start, stop, restart or replace a live shared server without explicit maintainer approval. The Samsung development tablet is observation-only.
- Do not run the socket-discovery verification script without approval; it includes a read-only probe of the configured ADB endpoint.
- Use synthetic fixtures for protocol and lifecycle work. Tests must not download/install managed Platform Tools or use real pairing codes, credentials or device histories.
- Treat serials, endpoints and transport IDs as transient observed identity. Backend validation is authoritative; frontend disabled controls are not a security boundary.
- Keep terminal command catalogs constrained and operations bounded. Preserve exact device binding and uncertain mutation outcomes.

For ownership and trust boundaries, read [Architecture](ARCHITECTURE.md), [Security](ADB_SECURITY.md), and [Terminal Architecture](TERMINAL_ARCHITECTURE.md). Frontend conventions are in [UI Architecture](UI_ARCHITECTURE.md) and [UI Guidelines](UI_GUIDELINES.md).
