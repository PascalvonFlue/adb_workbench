use std::{
    future::Future,
    io::{self, Read, Write},
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::{Notify, watch},
    time::{Instant, sleep},
};

use super::{
    error::{StartupDiagnostic, StartupFailure, StartupFailureKind},
    server::{ServerStatus, ServerStatusKind, is_compatible_server},
};

const MAX_STARTUP_DIAGNOSTIC_BYTES: usize = 16 * 1024;
const OUTPUT_READ_BUFFER: usize = 4096;
const RELAY_ARGUMENT: &str = "--adb-diagnostic-relay";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessTermination {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub wait_failed: bool,
}

#[derive(Debug, Clone)]
pub struct StartupDiagnostics {
    capture: Arc<Mutex<DiagnosticCapture>>,
    drainers_done: Arc<Notify>,
}

#[derive(Debug)]
struct DiagnosticCapture {
    bytes: Vec<u8>,
    accepting: bool,
    drainers_remaining: usize,
}

impl Default for StartupDiagnostics {
    fn default() -> Self {
        Self {
            capture: Arc::new(Mutex::new(DiagnosticCapture {
                bytes: Vec::with_capacity(MAX_STARTUP_DIAGNOSTIC_BYTES),
                accepting: true,
                drainers_remaining: 0,
            })),
            drainers_done: Arc::new(Notify::new()),
        }
    }
}

impl StartupDiagnostics {
    fn record(&self, chunk: &[u8]) {
        let Ok(mut capture) = self.capture.lock() else {
            return;
        };
        if !capture.accepting {
            return;
        }
        let remaining = MAX_STARTUP_DIAGNOSTIC_BYTES.saturating_sub(capture.bytes.len());
        capture
            .bytes
            .extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }

    pub fn finish_startup_capture(&self) {
        if let Ok(mut capture) = self.capture.lock() {
            capture.accepting = false;
        }
    }

    fn set_drainer_count(&self, count: usize) {
        if let Ok(mut capture) = self.capture.lock() {
            capture.drainers_remaining = count;
            if count == 0 {
                self.drainers_done.notify_one();
            }
        }
    }

    fn drainer_finished(&self) {
        if let Ok(mut capture) = self.capture.lock() {
            capture.drainers_remaining = capture.drainers_remaining.saturating_sub(1);
            if capture.drainers_remaining == 0 {
                self.drainers_done.notify_one();
            }
        }
    }

    pub async fn wait_for_drainers(&self, deadline: Duration) {
        let _ = tokio::time::timeout(deadline, async {
            loop {
                let notified = self.drainers_done.notified();
                if self
                    .capture
                    .lock()
                    .map(|capture| capture.drainers_remaining == 0)
                    .unwrap_or(true)
                {
                    return;
                }
                notified.await;
            }
        })
        .await;
    }

    pub fn classify(&self) -> Option<StartupDiagnostic> {
        let capture = self.capture.lock().ok()?;
        if capture.bytes.is_empty() {
            return None;
        }
        let text = String::from_utf8_lossy(&capture.bytes).to_ascii_lowercase();
        Some(
            if text.contains("address already in use") || text.contains("eaddrinuse") {
                StartupDiagnostic::BindConflict
            } else if text.contains("bind") && (text.contains("failed") || text.contains("error")) {
                StartupDiagnostic::BindFailure
            } else if text.contains("inotify")
                || text.contains("too many open files")
                || text.contains("resource temporarily unavailable")
            {
                StartupDiagnostic::ResourceLimit
            } else if text.contains("listening on specified hostname currently unsupported") {
                StartupDiagnostic::UnsupportedListenerHostname
            } else if text.contains("fatal") || text.contains("abort") {
                StartupDiagnostic::FatalAbort
            } else if text.contains("could not start server")
                || text.contains("server initialization")
            {
                StartupDiagnostic::ServerInitializationFailure
            } else {
                StartupDiagnostic::Unclassified
            },
        )
    }

    #[cfg(test)]
    fn retained_len(&self) -> usize {
        self.capture.lock().unwrap().bytes.len()
    }
}

#[derive(Debug)]
pub struct MonitoredProcess {
    pub exit: watch::Receiver<Option<ProcessTermination>>,
    pub reaped: watch::Receiver<bool>,
    pub diagnostics: StartupDiagnostics,
}

pub trait ProcessLauncher: Send + Sync {
    fn spawn(&self, executable: &Path, listener_spec: &str) -> Result<MonitoredProcess, io::Error>;
}

pub fn spawn_configured(
    launcher: &dyn ProcessLauncher,
    resolve_executable: impl FnOnce() -> io::Result<std::path::PathBuf>,
    listener_spec: &str,
) -> Result<MonitoredProcess, StartupFailure> {
    let executable = resolve_executable()
        .map_err(|_| StartupFailure::new(StartupFailureKind::MissingExecutable))?;
    launcher
        .spawn(&executable, listener_spec)
        .map_err(|_| StartupFailure::new(StartupFailureKind::ProcessLaunchFailed))
}

#[derive(Default)]
pub struct SystemProcessLauncher;

impl ProcessLauncher for SystemProcessLauncher {
    fn spawn(&self, executable: &Path, listener_spec: &str) -> Result<MonitoredProcess, io::Error> {
        let mut stdout_relay = spawn_relay()?;
        let mut stderr_relay = match spawn_relay() {
            Ok(relay) => relay,
            Err(error) => {
                detach_relay(stdout_relay);
                return Err(error);
            }
        };

        let stdout = stdout_relay
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("diagnostic relay stdin unavailable"))?;
        let stderr = stderr_relay
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("diagnostic relay stdin unavailable"))?;
        let stdout: Stdio = stdout.try_into()?;
        let stderr: Stdio = stderr.try_into()?;
        let diagnostics = StartupDiagnostics::default();
        let mut command = Command::new(executable);
        command
            .args(["-L", listener_spec, "server", "nodaemon"])
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .kill_on_drop(false);
        #[cfg(windows)]
        {
            command.creation_flags(0x08000000);
        }

        let adb_child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                detach_relay(stdout_relay);
                detach_relay(stderr_relay);
                return Err(error);
            }
        };
        let stdout_reader = stdout_relay
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("diagnostic relay stdout unavailable"))?;
        let stderr_reader = stderr_relay
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("diagnostic relay stdout unavailable"))?;
        let stdout_diagnostics = diagnostics.clone();
        let stderr_diagnostics = diagnostics.clone();
        diagnostics.set_drainer_count(2);
        tokio::spawn(async move {
            drain_output(stdout_reader, stdout_diagnostics).await;
        });
        tokio::spawn(async move {
            drain_output(stderr_reader, stderr_diagnostics).await;
        });

        let (exit_rx, reaped_rx) = reap_child(adb_child, vec![stdout_relay, stderr_relay]);

        Ok(MonitoredProcess {
            exit: exit_rx,
            reaped: reaped_rx,
            diagnostics,
        })
    }
}

fn reap_child(
    mut child: Child,
    mut relays: Vec<Child>,
) -> (
    watch::Receiver<Option<ProcessTermination>>,
    watch::Receiver<bool>,
) {
    let (exit_tx, exit_rx) = watch::channel(None);
    let (reaped_tx, reaped_rx) = watch::channel(false);
    tokio::spawn(async move {
        let termination = match child.wait().await {
            Ok(status) => ProcessTermination::from_status(status),
            Err(_) => ProcessTermination {
                exit_code: None,
                signal: None,
                wait_failed: true,
            },
        };
        // Publish termination immediately after wait() reaps ADB. A relay may need to drain
        // buffered output, but it must not delay startup failure detection or health recovery.
        exit_tx.send_replace(Some(termination));
        // ADB closing its output streams gives each relay EOF; waiting reaps all helpers.
        for relay in &mut relays {
            let _ = relay.wait().await;
        }
        reaped_tx.send_replace(true);
    });
    (exit_rx, reaped_rx)
}

fn spawn_relay() -> io::Result<Child> {
    let executable = std::env::current_exe()?;
    let mut command = Command::new(executable);
    command
        .args([RELAY_ARGUMENT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(false);
    #[cfg(windows)]
    {
        command.creation_flags(0x08000000);
    }
    command.spawn()
}

fn detach_relay(mut child: Child) -> tokio::task::JoinHandle<()> {
    // Closing the parent's write end lets the relay observe EOF and exit. Keeping this
    // handle open here would strand it forever if the second relay failed to spawn.
    child.stdin.take();
    child.stdout.take();
    child.stderr.take();
    tokio::spawn(async move {
        let _ = child.wait().await;
    })
}

async fn drain_output<R: AsyncRead + Unpin>(mut reader: R, diagnostics: StartupDiagnostics) {
    let mut buffer = [0u8; OUTPUT_READ_BUFFER];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => diagnostics.record(&buffer[..count]),
        }
    }
    diagnostics.drainer_finished();
}

impl ProcessTermination {
    fn from_status(status: std::process::ExitStatus) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            Self {
                exit_code: status.code(),
                signal: status.signal(),
                wait_failed: false,
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                exit_code: status.code(),
                signal: None,
                wait_failed: false,
            }
        }
    }
}

#[derive(Debug)]
pub enum StartupReadiness {
    Launched(ServerStatus),
    ExternalServer(ServerStatus),
}

pub async fn await_readiness<F, Fut>(
    process: &mut MonitoredProcess,
    mut probe: F,
    deadline: Duration,
) -> Result<StartupReadiness, StartupFailure>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ServerStatus>,
{
    let until = Instant::now() + deadline;
    let mut exit_channel_closed = false;
    loop {
        if let Some(termination) = current_termination(&mut process.exit) {
            let status = probe().await;
            process
                .diagnostics
                .wait_for_drainers(Duration::from_millis(200))
                .await;
            process.diagnostics.finish_startup_capture();
            if is_compatible_server(&status) {
                return Ok(StartupReadiness::ExternalServer(status));
            }
            let kind = if termination.signal.is_some() {
                StartupFailureKind::ProcessTerminated
            } else {
                StartupFailureKind::ProcessExited
            };
            return Err(process_failure(kind, termination, &process.diagnostics));
        }

        let probe_future = probe();
        tokio::pin!(probe_future);
        tokio::select! {
            biased;
            changed = process.exit.changed(), if !exit_channel_closed => {
                if changed.is_err() { exit_channel_closed = true; }
            }
            result = &mut probe_future => {
                if is_compatible_server(&result) {
                    process.diagnostics.finish_startup_capture();
                    return Ok(StartupReadiness::Launched(result));
                }
                if matches!(result.status, ServerStatusKind::InvalidConfiguration | ServerStatusKind::InvalidProtocolResponse) {
                    process.diagnostics.finish_startup_capture();
                    let mut failure = StartupFailure::new(StartupFailureKind::IncompatibleServer);
                    attach_diagnostic(&mut failure, process.diagnostics.classify());
                    return Err(failure);
                }
            }
            _ = sleep(until.saturating_duration_since(Instant::now()).min(Duration::from_millis(200))) => {}
        }
        if Instant::now() >= until {
            process.diagnostics.finish_startup_capture();
            let mut failure = StartupFailure::new(StartupFailureKind::ReadinessTimeout);
            attach_diagnostic(&mut failure, process.diagnostics.classify());
            return Err(failure);
        }
    }
}

fn current_termination(
    receiver: &mut watch::Receiver<Option<ProcessTermination>>,
) -> Option<ProcessTermination> {
    *receiver.borrow_and_update()
}

fn process_failure(
    kind: StartupFailureKind,
    termination: ProcessTermination,
    diagnostics: &StartupDiagnostics,
) -> StartupFailure {
    let mut failure = StartupFailure::new(kind);
    failure.exit_code = termination.exit_code;
    failure.signal = termination.signal;
    attach_diagnostic(&mut failure, diagnostics.classify());
    if failure.diagnostic.is_none() && termination.wait_failed {
        failure.diagnostic = Some(StartupDiagnostic::Unclassified);
    }
    failure
}

fn attach_diagnostic(failure: &mut StartupFailure, diagnostic: Option<StartupDiagnostic>) {
    failure.diagnostic = diagnostic;
    if let Some(diagnostic) = diagnostic {
        failure.message = format!("{} {}", failure.message, diagnostic.safe_message());
    }
}

/// Helper mode used as a diagnostic pipe relay. After Workbench closes its read end,
/// relay stdout may fail; the relay then keeps draining and discarding until ADB exits.
pub fn run_diagnostic_relay() -> i32 {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut buffer = [0u8; OUTPUT_READ_BUFFER];
    let mut forward = true;
    loop {
        let count = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => return 1,
        };
        if forward && output.write_all(&buffer[..count]).is_err() {
            forward = false;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::watch;

    struct FixtureLauncher {
        calls: Arc<AtomicUsize>,
        fail_spawn: bool,
        termination: Option<ProcessTermination>,
    }

    impl ProcessLauncher for FixtureLauncher {
        fn spawn(&self, _executable: &Path, _endpoint: &str) -> io::Result<MonitoredProcess> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_spawn {
                return Err(io::Error::other("synthetic spawn failure"));
            }
            let (sender, exit) = watch::channel(None);
            if let Some(termination) = self.termination {
                sender.send_replace(Some(termination));
            }
            Ok(MonitoredProcess {
                exit,
                reaped: watch::channel(true).1,
                diagnostics: StartupDiagnostics::default(),
            })
        }
    }

    fn status(kind: ServerStatusKind) -> ServerStatus {
        ServerStatus {
            status: kind,
            endpoint: Some("127.0.0.1:5037".into()),
            server_protocol_version: Some(41),
            discovery_supported: Some(true),
            error: None,
            checked_runtime_protocol_version: None,
            compatibility_verified: false,
            compatibility_mismatch: false,
        }
    }

    fn mock_process() -> MonitoredProcess {
        let (_tx, rx) = watch::channel(None);
        MonitoredProcess {
            exit: rx,
            reaped: watch::channel(true).1,
            diagnostics: StartupDiagnostics::default(),
        }
    }

    #[test]
    fn diagnostic_capture_is_bounded_and_never_returns_raw_output() {
        let capture = StartupDiagnostics::default();
        capture.record(b"server cannot bind: Address already in use; serial=DO_NOT_LEAK");
        capture.record(&vec![b'x'; MAX_STARTUP_DIAGNOSTIC_BYTES * 2]);
        assert_eq!(capture.retained_len(), MAX_STARTUP_DIAGNOSTIC_BYTES);
        assert_eq!(capture.classify(), Some(StartupDiagnostic::BindConflict));
        assert_eq!(
            StartupDiagnostic::BindConflict.safe_message(),
            "ADB reported that the server endpoint is already in use."
        );
    }

    #[test]
    fn unsupported_listener_hostname_diagnostic_is_classified_safely() {
        let capture = StartupDiagnostics::default();
        capture.record(
            b"main.cpp:165 could not install *smartsocket* listener: listening on specified hostname currently unsupported",
        );
        assert_eq!(
            capture.classify(),
            Some(StartupDiagnostic::UnsupportedListenerHostname)
        );
        assert_eq!(
            StartupDiagnostic::UnsupportedListenerHostname.safe_message(),
            "ADB does not support the selected hostname in its server listener specification."
        );
    }

    #[tokio::test]
    async fn successful_readiness_is_reported() {
        let mut process = mock_process();
        let result = await_readiness(
            &mut process,
            || async { status(ServerStatusKind::Reachable) },
            Duration::from_millis(50),
        )
        .await
        .unwrap();
        assert!(matches!(result, StartupReadiness::Launched(_)));
    }

    #[tokio::test]
    async fn readiness_timeout_is_not_reported_as_process_exit() {
        let mut process = mock_process();
        let failure = await_readiness(
            &mut process,
            || async { status(ServerStatusKind::NotListening) },
            Duration::from_millis(10),
        )
        .await
        .unwrap_err();
        assert_eq!(failure.kind, StartupFailureKind::ReadinessTimeout);
    }

    #[tokio::test]
    async fn incompatible_endpoint_fails_without_waiting_for_timeout() {
        let mut process = mock_process();
        let failure = await_readiness(
            &mut process,
            || async { status(ServerStatusKind::InvalidProtocolResponse) },
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(failure.kind, StartupFailureKind::IncompatibleServer);
    }

    #[tokio::test]
    async fn exited_child_allows_a_concurrent_external_server_to_win() {
        let (tx, rx) = watch::channel(None);
        let mut process = MonitoredProcess {
            exit: rx,
            reaped: watch::channel(true).1,
            diagnostics: StartupDiagnostics::default(),
        };
        tx.send_replace(Some(ProcessTermination {
            exit_code: Some(1),
            signal: None,
            wait_failed: false,
        }));
        let result = await_readiness(
            &mut process,
            || async { status(ServerStatusKind::Reachable) },
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert!(matches!(result, StartupReadiness::ExternalServer(_)));
    }

    #[tokio::test]
    async fn external_server_appearing_during_readiness_is_detected() {
        let mut process = mock_process();
        let probes = Arc::new(AtomicUsize::new(0));
        let result = await_readiness(
            &mut process,
            {
                let probes = probes.clone();
                move || {
                    let probe_number = probes.fetch_add(1, Ordering::SeqCst);
                    async move {
                        status(if probe_number == 0 {
                            ServerStatusKind::NotListening
                        } else {
                            ServerStatusKind::Reachable
                        })
                    }
                }
            },
            Duration::from_millis(100),
        )
        .await
        .unwrap();

        assert!(matches!(result, StartupReadiness::Launched(_)));
        assert!(probes.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn process_exit_after_readiness_remains_observable() {
        let (exit_tx, exit) = watch::channel(None);
        let mut process = MonitoredProcess {
            exit,
            reaped: watch::channel(true).1,
            diagnostics: StartupDiagnostics::default(),
        };
        let result = await_readiness(
            &mut process,
            || async { status(ServerStatusKind::Reachable) },
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        assert!(matches!(result, StartupReadiness::Launched(_)));

        exit_tx.send_replace(Some(ProcessTermination {
            exit_code: Some(8),
            signal: None,
            wait_failed: false,
        }));
        assert_eq!(
            current_termination(&mut process.exit).unwrap().exit_code,
            Some(8)
        );
    }

    #[tokio::test]
    async fn signal_termination_is_reported_separately() {
        let (tx, rx) = watch::channel(None);
        let mut process = MonitoredProcess {
            exit: rx,
            reaped: watch::channel(true).1,
            diagnostics: StartupDiagnostics::default(),
        };
        tx.send_replace(Some(ProcessTermination {
            exit_code: None,
            signal: Some(6),
            wait_failed: false,
        }));
        let failure = await_readiness(
            &mut process,
            || async { status(ServerStatusKind::NotListening) },
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(failure.kind, StartupFailureKind::ProcessTerminated);
        assert_eq!(failure.signal, Some(6));
    }

    #[test]
    fn missing_executable_is_distinct_and_does_not_spawn() {
        let calls = Arc::new(AtomicUsize::new(0));
        let launcher = FixtureLauncher {
            calls: calls.clone(),
            fail_spawn: false,
            termination: None,
        };
        let failure = spawn_configured(
            &launcher,
            || Err(io::ErrorKind::NotFound.into()),
            "tcp:127.0.0.1:5037",
        )
        .unwrap_err();
        assert_eq!(failure.kind, StartupFailureKind::MissingExecutable);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn spawn_failure_is_distinct_from_readiness_timeout() {
        let calls = Arc::new(AtomicUsize::new(0));
        let launcher = FixtureLauncher {
            calls: calls.clone(),
            fail_spawn: true,
            termination: None,
        };
        let failure = spawn_configured(
            &launcher,
            || Ok(PathBuf::from("/synthetic/adb")),
            "tcp:127.0.0.1:5037",
        )
        .unwrap_err();
        assert_eq!(failure.kind, StartupFailureKind::ProcessLaunchFailed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn immediate_nonzero_exit_preserves_exit_code() {
        let calls = Arc::new(AtomicUsize::new(0));
        let launcher = FixtureLauncher {
            calls,
            fail_spawn: false,
            termination: Some(ProcessTermination {
                exit_code: Some(17),
                signal: None,
                wait_failed: false,
            }),
        };
        let mut process = spawn_configured(
            &launcher,
            || Ok(PathBuf::from("/synthetic/adb")),
            "tcp:127.0.0.1:5037",
        )
        .unwrap();
        let failure = await_readiness(
            &mut process,
            || async { status(ServerStatusKind::NotListening) },
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(failure.kind, StartupFailureKind::ProcessExited);
        assert_eq!(failure.exit_code, Some(17));
    }

    #[tokio::test]
    async fn successful_server_reuse_after_child_exit_is_not_a_failure() {
        let calls = Arc::new(AtomicUsize::new(0));
        let launcher = FixtureLauncher {
            calls: calls.clone(),
            fail_spawn: false,
            termination: Some(ProcessTermination {
                exit_code: Some(1),
                signal: None,
                wait_failed: false,
            }),
        };
        let mut process = spawn_configured(
            &launcher,
            || Ok(PathBuf::from("/synthetic/adb")),
            "tcp:127.0.0.1:5037",
        )
        .unwrap();
        let result = await_readiness(
            &mut process,
            || async { status(ServerStatusKind::Reachable) },
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert!(matches!(result, StartupReadiness::ExternalServer(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_reaper_collects_exit_status_and_signal() {
        let child = Command::new("/bin/true").spawn().unwrap();
        let (mut exit, mut reaped) = reap_child(child, Vec::new());
        tokio::time::timeout(Duration::from_secs(2), exit.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(exit.borrow().as_ref().unwrap().exit_code, Some(0));
        tokio::time::timeout(Duration::from_secs(2), reaped.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(*reaped.borrow());

        let mut child = Command::new("/bin/sleep").arg("10").spawn().unwrap();
        child.start_kill().unwrap();
        let (mut exit, mut reaped) = reap_child(child, Vec::new());
        tokio::time::timeout(Duration::from_secs(2), exit.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(exit.borrow().as_ref().unwrap().signal.is_some());
        tokio::time::timeout(Duration::from_secs(2), reaped.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(*reaped.borrow());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_reaper_waits_for_diagnostic_relay_cleanup() {
        let child = Command::new("/bin/true").spawn().unwrap();
        let mut relay = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        drop(relay.stdin.take());
        let (mut exit, mut reaped) = reap_child(child, vec![relay]);

        tokio::time::timeout(Duration::from_secs(2), exit.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(exit.borrow().is_some());
        tokio::time::timeout(Duration::from_secs(2), reaped.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(*reaped.borrow());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detached_relay_closes_pipes_and_is_reaped_after_partial_launch_failure() {
        let relay = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), detach_relay(relay))
            .await
            .expect("relay should observe EOF after its parent pipes close")
            .unwrap();
    }
}
