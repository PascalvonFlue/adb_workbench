param(
    [ValidateRange(30, 900)]
    [int]$TimeoutSeconds = 180
)

$ErrorActionPreference = "Stop"
$repositoryRoot = Split-Path -Parent $PSScriptRoot
$operatingSystem = Get-CimInstance Win32_OperatingSystem
$rustVersion = (& rustc.exe --version 2>&1 | Out-String).Trim()
if ($LASTEXITCODE -ne 0) {
    throw "Unable to query the installed Rust compiler."
}
$rustHost = (& rustc.exe -vV 2>&1 | Select-String '^host:').ToString().Split(':', 2)[1].Trim()
if ($LASTEXITCODE -ne 0 -or -not $rustHost) {
    throw "Unable to query the installed Rust host target."
}

Write-Output "Windows ConPTY native fixture acceptance"
Write-Output "OS: $($operatingSystem.Caption)"
Write-Output "OS version/build: $($operatingSystem.Version) / $($operatingSystem.BuildNumber)"
Write-Output "Rust: $rustVersion"
Write-Output "Rust host: $rustHost"
Write-Output "Cargo target: native host target; this runner does not cross-compile"
Write-Output "Overall watchdog: ${TimeoutSeconds}s (test-only supervision, not a production cleanup deadline)"

$suiteFilters = @("terminal::", "ipc::terminal::tests::windows_")
$passedTests = [System.Collections.Generic.List[string]]::new()
$failedTests = [System.Collections.Generic.List[string]]::new()
$deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
$suiteFailed = $false

foreach ($filter in $suiteFilters) {
    $remaining = [int][Math]::Floor(($deadline - [DateTime]::UtcNow).TotalSeconds)
    if ($remaining -lt 1) {
        Write-Output "TIMEOUT: overall watchdog expired before suite '$filter'."
        $suiteFailed = $true
        break
    }

    Write-Output "Running native test filter: $filter"
    $stdoutPath = [System.IO.Path]::GetTempFileName()
    $stderrPath = [System.IO.Path]::GetTempFileName()
    $arguments = @(
        "test",
        "--offline",
        "--locked",
        "--manifest-path",
        "src-tauri/Cargo.toml",
        $filter,
        "--",
        "--test-threads=1",
        "--nocapture"
    )

    $cargo = Start-Process `
        -FilePath "cargo.exe" `
        -ArgumentList $arguments `
        -WorkingDirectory $repositoryRoot `
        -PassThru `
        -NoNewWindow `
        -RedirectStandardOutput $stdoutPath `
        -RedirectStandardError $stderrPath

    try {
        if (-not $cargo.WaitForExit($remaining * 1000)) {
            # This exact Cargo invocation owns its descendant test process tree. A timeout is
            # recorded as failed acceptance; forced watchdog cleanup is not native cleanup proof.
            & taskkill.exe /PID $cargo.Id /T /F | Out-Null
            $cargo.WaitForExit(10_000) | Out-Null
            if (-not $cargo.HasExited) {
                throw "Watchdog could not stop the owned Cargo/test process tree for '$filter'."
            }
            Write-Output "TIMEOUT: native fixture suite '$filter' exceeded the shared ${TimeoutSeconds}s watchdog."
            $suiteFailed = $true
        }

        $stdout = Get-Content -Raw $stdoutPath
        $stderr = Get-Content -Raw $stderrPath
        if ($stdout) { Write-Output $stdout }
        if ($stderr) { [Console]::Error.WriteLine($stderr) }

        foreach ($line in ($stdout -split "`r?`n")) {
            if ($line -match '^test (.+) \.\.\. (ok|FAILED|ignored)$') {
                if ($Matches[2] -eq "ok") {
                    $passedTests.Add($Matches[1])
                } elseif ($Matches[2] -eq "FAILED") {
                    $failedTests.Add($Matches[1])
                } else {
                    $failedTests.Add("$($Matches[1]) (ignored unexpectedly)")
                }
            }
        }
        if ($cargo.ExitCode -ne 0) {
            $suiteFailed = $true
            Write-Output "FAILED: cargo test filter '$filter' exited $($cargo.ExitCode)."
        }
    } finally {
        Remove-Item -Force -ErrorAction SilentlyContinue $stdoutPath, $stderrPath
    }
}

$requiredTests = @(
    "terminal::local::windows_impl::tests::windows_conpty_fixture_requires_runtime_exports",
    "terminal::local::windows_impl::tests::pipe_security_fails_closed_without_a_logon_sid",
    "terminal::local::windows_impl::tests::pipe_names_use_fresh_random_tokens_and_peer_ids_are_exact",
    "terminal::local::windows_impl::tests::named_pipe_first_instance_flag_rejects_a_second_server",
    "terminal::local::windows_impl::tests::pipe_security_has_an_explicit_single_ace_dacl",
    "terminal::local::windows_impl::tests::pending_pipe_read_is_retained_until_cancel_completion_is_observed",
    "terminal::local::windows_impl::tests::pending_pipe_write_is_cancelled_without_releasing_its_buffer_early",
    "terminal::local::windows_impl::tests::pending_named_pipe_connection_is_cancelled_and_settled",
    "terminal::local::windows_impl::tests::completion_racing_cancel_is_observed_before_pending_memory_is_released",
    "terminal::local::windows_impl::tests::pending_operation_remains_owned_across_deadline_until_late_cancellation_settles",
    "terminal::tests::windows_conpty_fixture_transfers_bytes_and_settles_owned_job",
    "terminal::tests::windows_conpty_cancellation_settles_idle_fixture",
    "terminal::tests::windows_conpty_partial_startup_failures_settle_owned_resources",
    "terminal::tests::windows_conpty_flood_is_consumed_incrementally_above_sixteen_mib",
    "terminal::tests::windows_conpty_concurrent_sessions_keep_input_and_output_isolated",
    "terminal::tests::windows_conpty_resizes_the_native_screen_and_coalesces_requests",
    "terminal::tests::windows_conpty_terminates_owned_descendant_and_waits_for_job_settlement",
    "terminal::tests::windows_conpty_cancellation_is_independent_between_active_sessions",
    "terminal::tests::windows_conpty_output_saturation_cancels_and_cleans_up_before_delivery_settles",
    "terminal::tests::windows_conpty_manager_shutdown_settles_multiple_native_workers",
    "ipc::terminal::tests::windows_consumer_replacement_cancels_fixture_and_rejects_stale_controls",
    "ipc::terminal::tests::windows_channel_delivery_failure_cancels_native_fixture"
)

$missingTests = @($requiredTests | Where-Object { -not $passedTests.Contains($_) })
if ($missingTests.Count -gt 0) {
    $suiteFailed = $true
    foreach ($missing in $missingTests) {
        Write-Output "MISSING/FAILED REQUIRED TEST: $missing"
        $failedTests.Add($missing)
    }
}

Write-Output ""
Write-Output "ACCEPTANCE SUMMARY"
Write-Output "Passed test cases: $($passedTests.Count)"
Write-Output "Failed/ignored/missing test cases: $($failedTests.Count)"
foreach ($test in $failedTests) { Write-Output "FAIL $test" }
Write-Output "Native OS build: $($operatingSystem.BuildNumber)"
Write-Output "WebView2 dispatch is not exercised by this Rust fixture runner."
if ($suiteFailed -or $failedTests.Count -gt 0) {
    exit 1
}
exit 0
