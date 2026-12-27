#!/usr/bin/env bash
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATUS=0

run_step() {
    local label="$1"
    shift
    printf '\n== %s ==\n' "$label"
    "$@"
    local result=$?
    if [ "$result" -ne 0 ]; then
        STATUS=1
        printf '%s: FAILED (exit %s)\n' "$label" "$result"
    else
        printf '%s: PASSED\n' "$label"
    fi
}

printf 'ADB Workbench socket-discovery verification\n'
printf 'This script never invokes the adb executable or sends live pairing/connect/disconnect requests.\n'
printf 'The Python live probe uses read-only host services; all mutation tests use only synthetic loopback mocks.\n'
printf 'TCP mocks bind only to 127.0.0.1 on ephemeral ports.\n'

run_step 'Corrected Python protocol PoC and read-only live probe' python3 "$ROOT/scripts/adb_socket_poc.py"
run_step 'Rust formatting' cargo fmt --manifest-path "$ROOT/src-tauri/Cargo.toml" -- --check
run_step 'Rust compile check' cargo check --manifest-path "$ROOT/src-tauri/Cargo.toml"
run_step 'Full Rust test suite (includes loopback TCP mocks)' cargo test --manifest-path "$ROOT/src-tauri/Cargo.toml"
run_step 'Strict Rust Clippy' cargo clippy --manifest-path "$ROOT/src-tauri/Cargo.toml" --all-targets -- -D warnings
run_step 'Frontend type and Svelte checks' npm --prefix "$ROOT" run check
run_step 'Frontend production build' npm --prefix "$ROOT" run build

if command -v rustup >/dev/null 2>&1 && rustup target list --installed | grep -qx 'x86_64-pc-windows-gnu'; then
    run_step 'Windows GNU cross-compilation' cargo check --manifest-path "$ROOT/src-tauri/Cargo.toml" --target x86_64-pc-windows-gnu
elif command -v rustup >/dev/null 2>&1 && rustup target list --installed | grep -qx 'x86_64-pc-windows-msvc'; then
    run_step 'Windows MSVC cross-compilation' cargo check --manifest-path "$ROOT/src-tauri/Cargo.toml" --target x86_64-pc-windows-msvc
else
    printf '\nWindows cross-compilation: NOT RUN (no Windows Rust target is installed; this script will not install targets)\n'
fi

if [ "$STATUS" -ne 0 ]; then
    printf '\nVerification finished with failures or environment-blocked checks. Review each section above.\n'
    exit 1
fi
printf '\nAll runnable checks passed. Live ADB results are read-only and printed as counts/version only.\n'
