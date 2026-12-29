# Testing and Verification

Run commands from the repository root. The normal automated suite uses synthetic state, protocol and process fixtures. It does not need an ADB server, connected device, or real Platform Tools download.

## Test categories

- **Rust unit and protocol tests** exercise runtime, server, tracker, installer, connectivity and terminal rules with injected state, in-memory streams and controlled local process fixtures.
- **Frontend unit and mounted component tests** use Vitest, Svelte Testing Library and jsdom. They exercise production state/components against strict synthetic Tauri IPC and event mocks.
- **Policy scripts** check selected frontend ownership, initialization, terminal and toast contracts without starting Tauri or ADB.
- **Cross-compilation** checks whether Rust code type-checks for another target. It does not test that platform's native process, dialog, WebView or device behavior.
- **Native application and device acceptance** requires running the built application on the relevant host and, where applicable, using explicitly authorized test devices. This is separate from synthetic verification.

## Standard checks

Frontend:

```sh
npm run check
npm run test
npm run lint
npm run build
```

Rust:

```sh
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo check --offline --manifest-path src-tauri/Cargo.toml
cargo test --offline --manifest-path src-tauri/Cargo.toml -- --test-threads=1
cargo clippy --offline --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
```

Policy checks:

```sh
node --experimental-strip-types scripts/verify-adb-initialization-policy.ts
node --experimental-strip-types scripts/verify-frontend-connectivity-policy.ts
node --experimental-strip-types scripts/verify-toast-policy.ts
npm run verify:terminal-initialization
npm run verify:terminal-interactive
```

The Rust tests should run serially because some synthetic fixtures temporarily set endpoint-related environment variables. Four opt-in benchmarks are ignored by the ordinary suite. They may be run explicitly when collecting measurements; their results are synthetic and do not measure native ADB or WebView performance.

## Platform-specific verification

A Windows GNU cross-check is available when the target and dependencies are installed:

```sh
cargo check --offline --manifest-path src-tauri/Cargo.toml --target x86_64-pc-windows-gnu
```

This is compile coverage only. Native Windows acceptance, including WebView2 and ConPTY lifecycle behavior, requires Windows. Linux tests do not establish Windows behavior. Likewise, jsdom tests and a frontend build do not establish native WebKitGTK rendering, focus, clipboard, or Tauri IPC scheduling.

The Windows ConPTY native fixture runner is `scripts/run-windows-conpty-tests.ps1 -TimeoutSeconds 180`; it must be run on Windows. The production Windows local shell remains disabled pending native validation and a separate activation decision.

## GitHub Actions CI

`.github/workflows/ci.yml` runs on pull requests targeting `dev`, `test` or `main`, pushes to these branches, and manual dispatch. Independent frontend, Linux Rust and Windows MSVC compilation jobs run with read-only repository permissions. CI installs dependencies from `package-lock.json` and `Cargo.lock`; it does not rely on an offline Cargo cache. Four opt-in Rust benchmarks remain ignored in the normal test suite.

The Linux job runs the full serial Rust suite, stable strict Clippy, Rust 1.92 production and test-target compilation, and the existing Windows GNU cross-check. The Windows job compiles for MSVC and builds test executables without running them. Neither cross-compilation nor Windows test-target compilation is native platform acceptance. CI does not launch the desktop app or perform live ADB/server/device operations.

The DS6 local verification on 29 December 2026 passed 409 Rust tests with 6 ignored tests and 94 frontend tests. Stable Rust formatting, check and strict Clippy passed; Rust 1.92 check and test-target compilation passed; and the Windows GNU cross-check passed. Frontend type checking, lint, production build and both terminal policy checks passed. These local results are not a claim that this workflow has passed on GitHub. On its first GitHub run, review runner prerequisite installation, lockfile resolution, test counts, loopback fixture permissions, cache behavior, and Windows MSVC/test-target compilation.

Android shell regression coverage includes explicit creation and grouped transport selection, duplicate prevention, renderer readiness before activation, binary output and callback-gated acknowledgements, input and resize routing, exit/disconnection presentation, stale identities and consumer replacement, hostile terminal output, and managed/local terminal preservation. These synthetic tests do not substitute for native WebKitGTK/WebView2 or broader device/server-version acceptance. The maintainer reported practical Linux acceptance for an Android shell, terminal resizing, Ctrl+C, exit-status presentation and the shared command-entry layout; this is maintainer-reported evidence, not a test run performed by this review.

For branch responsibilities and promotion rules, see [Development](DEVELOPMENT.md): `dev` is the development branch, `test` holds explicitly promoted candidates for practical acceptance, and `main` holds accepted candidates and is the sole source of official release versions. The current CI suite is the automated qualification gate. E2E qualification remains a future extension point; no E2E framework or E2E job is implemented. The separate test-build workflow packages commits after they reach `test`; it is not a required pre-promotion check. Official release packaging, code signing and automatic updates remain unimplemented.

## Installable test builds

`.github/workflows/test-build.yml` runs after a push to `test` and can be manually dispatched from `test`. It checks out the triggering commit and uses independent native Ubuntu 24.04 and Windows 2025 runners to build Linux x86-64 AppImage/DEB packages and a Windows x86-64 NSIS EXE installer. Each platform uploads a separate GitHub Actions artifact containing the package, `BUILD-METADATA.txt` and `SHA256SUMS.txt`, retained for 14 days. Only the final publication job receives `contents: write`; it depends on both platform jobs and independently validates their provenance and checksums.

To test a candidate, promote it from `dev` to `test` through the documented regular-merge promotion pull request. Once both packages pass and the publication job succeeds, open the [GitHub Releases page](https://github.com/PascalvonFlue/adb_workbench/releases) and download assets from the newest **Experimental Test Build** pre-release. It is publicly downloadable and remains available until a later verified test pre-release replaces it. Its tag uses the separate `test-build/` namespace and includes application version, a source-commit prefix, workflow run ID and attempt. The release title and notes clearly label it experimental; `BUILD-METADATA.txt` records the full commit, application version and workflow run URL. The release is published as a pre-release with `make_latest=false`, so it cannot become the latest stable release. The matching Actions artifacts are still available from the workflow run for 14 days.

The workflow serializes runs and refuses to publish if the tested commit is no longer the head of `test`. It stages a draft, checks the exact asset set and uploaded states, publishes it, and verifies the resulting release and tag before considering cleanup. Cleanup is limited to older pre-releases with the `test-build/` tag pattern and matching publisher, repository, source-branch and tag metadata. Official version tags and releases are outside that namespace and are never selected for cleanup. A failed build or checksum check does not publish a pre-release and leaves the previous successful test pre-release available.

Verify Linux packages from the extracted artifact with:

```sh
sha256sum --check SHA256SUMS.txt
```

On Windows, use PowerShell to calculate each downloaded installer’s SHA-256 and compare it with the matching entry in `SHA256SUMS.txt`:

```powershell
Get-FileHash .\<installer-file-name> -Algorithm SHA256
```

The test builds use the production identity `io.github.pascalvonflue.adbworkbench` and version `0.1.0`; no separate test identity is configured. NSIS and DEB installation may upgrade or replace an installation with the same identity/package name. Run practical installation and acceptance on a suitable host, and back up acceptance data before installation or removal. The old `adbWorkbench` identifier’s Tauri app-config and app-data directories are not migrated, removed or modified; the corrected identity resolves new directories and acts as a fresh-install baseline. See [Development](DEVELOPMENT.md) for the full identity and artifact instructions.

## Official release drafts

`.github/workflows/release.yml` is manually dispatched from `main`. It accepts an existing `vMAJOR.MINOR.PATCH` tag, the exact full source commit SHA and a pre-release choice (default true). It checks that the tag already exists and points to that commit, that the commit is reachable from the dispatched `main` commit, and that npm, both lockfiles, Cargo and Tauri version metadata match the tag. The workflow never creates or moves a tag. The workflow file must exist on the repository default branch for manual dispatch; select `main` as the run branch.

Before running it, align the version in `package.json`, both root version entries in `package-lock.json`, `src-tauri/Cargo.toml`, the `adb-workbench` package entry in `src-tauri/Cargo.lock`, and `src-tauri/tauri.conf.json`. Create and push the version tag manually from the accepted `main` commit, then run **Actions → Official Release** with the tag and the exact full SHA. Do not trigger the workflow from `dev` or `test`.

The workflow builds Linux x86-64 AppImage/DEB packages and a Windows x86-64 NSIS installer on native runners. Before creating a draft, it requires both build jobs to succeed, validates exactly one package of each expected type, checks per-platform metadata against the selected commit/version/run and verifies the downloaded checksums. It generates and verifies a combined `SHA256SUMS.txt`. The write-permission job rejects any existing published release or draft for the tag and rechecks the remote tag before creating a draft. It attaches the three installers, checksums and build metadata, with generated release notes. Only that job has `contents: write`; the workflow never publishes the release.

Download the exact draft assets from the GitHub Releases page after the workflow completes. Verify all installer files with `sha256sum --check SHA256SUMS.txt` on Linux. On Windows, compare each installer hash with its manifest entry using:

```powershell
Get-FileHash .\<asset-file-name> -Algorithm SHA256
```

The release and test-build installers share the production application identity, so installing one can replace or upgrade another installation with the same identity/package name.

Compare `BUILD-METADATA.txt` with the selected tag, source commit and workflow run, then smoke test those exact draft assets on the relevant native platforms. Only after final review should the maintainer publish the draft in GitHub. The initial `0.x.x` distribution defaults to pre-release; confirm that flag before publishing. The test-build workflow independently publishes experimental pre-releases under `test-build/` tags; it does not alter this manual draft-and-approval process for official releases from `main`.

Windows installers are unsigned. Tauri’s configured WebView2 bootstrapper behavior is unchanged. Native platform acceptance is still required; passing hosted builds does not verify installer UX or runtime behavior. The release pipeline does not change Windows local-shell availability, implement E2E qualification, signing or automatic updates, or perform live ADB/device work.

If a build or validation job fails, the draft creation job is skipped. If draft creation is interrupted, inspect the Releases page before retrying. A complete draft with all three packages, `SHA256SUMS.txt` and `BUILD-METADATA.txt` may be smoke tested and published manually. An incomplete or mismatched draft blocks a retry; verify it is still a draft for the intended tag and commit, then manually delete only that incomplete draft in GitHub before rerunning. The workflow never overwrites release assets. Never delete or replace a published release or move its tag; publish a correction under a new version instead.

## Safety boundaries

Do not run the app or ADB CLI as part of ordinary automated tests. App initialization may start a local ADB server under its guarded startup conditions. The script `scripts/verify-adb-socket-discovery.sh` includes a read-only probe of the configured ADB endpoint; it is not a synthetic test and requires explicit maintainer approval before use. Live device operations and shared-server lifecycle changes also require explicit approval. See [ADB Security](ADB_SECURITY.md).

Tests must not use connected development devices, real credentials or pairing codes, or download/install managed runtime artifacts. Use temporary directories, injected providers, in-memory protocol exchanges and controlled process fixtures. Avoid recording device serials, endpoints or private terminal data in test output.

## Reporting results

Record the exact command and outcome. Identify environment limitations, including loopback bind restrictions or unavailable platform tooling. Report synthetic verification, cross-compilation and native acceptance as separate evidence. A passing test suite does not imply native acceptance or release readiness.
