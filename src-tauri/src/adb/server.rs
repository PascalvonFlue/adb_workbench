use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tauri::{Emitter, Manager};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio::{
    sync::{Mutex, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, watch},
    time::interval,
};

use super::error::{AdbError, StartupFailure, StartupFailureKind};
use super::protocol::{read_frame, read_status, write_request};
use super::runtime::{RuntimeFailure, RuntimeManager};
use super::server_process::{
    ProcessLauncher, ProcessTermination, StartupReadiness, SystemProcessLauncher, await_readiness,
    spawn_configured,
};
use super::supervisor::{TrackerStatus, TrackerSupervisor};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerEndpoint {
    host: String,
    port: u16,
}

impl ServerEndpoint {
    pub fn display(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// ADB uses `tcp:<port>` for its default IPv4 loopback listener. The smart-socket
    /// connection endpoint remains a separate host/port pair used by Workbench probes.
    pub fn listener_spec(&self) -> Result<String, AdbError> {
        match self.host.as_str() {
            "127.0.0.1" => Ok(format!("tcp:{}", self.port)),
            "localhost" => Ok(format!("tcp:localhost:{}", self.port)),
            "::1" => Ok(format!("tcp:[::1]:{}", self.port)),
            _ => Err(AdbError::InvalidConfiguration(
                "The configured endpoint cannot be represented safely as an ADB listener. Choose 127.0.0.1, localhost, or ::1 before starting the server.".into(),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ServerStatusKind {
    Reachable,
    DiscoveryUnsupported,
    NotListening,
    TimedOut,
    InvalidConfiguration,
    InvalidProtocolResponse,
    ConnectionFailed,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerStatus {
    pub status: ServerStatusKind,
    pub endpoint: Option<String>,
    pub server_protocol_version: Option<u32>,
    pub discovery_supported: Option<bool>,
    pub error: Option<AdbError>,
    /// Runtime protocol used by the backend compatibility decision, if one was made.
    pub checked_runtime_protocol_version: Option<String>,
    pub compatibility_verified: bool,
    pub compatibility_mismatch: bool,
}

/// The application-wide lifecycle and health owner for the shared ADB server.
/// It intentionally never kills the child process when Workbench exits.
pub struct ServerSupervisor {
    state: watch::Sender<ServerSnapshot>,
    process_launcher: std::sync::Arc<dyn ProcessLauncher>,
    runtime: std::sync::Arc<RuntimeManager>,
    runtime_selection_in_progress: std::sync::atomic::AtomicBool,
    owned_process: Mutex<Option<OwnedProcessWatch>>,
    process_monitor: Mutex<Option<JoinHandle<()>>>,
    admission: std::sync::Arc<RwLock<()>>,
    health_probe: Mutex<()>,
    publication: std::sync::Arc<std::sync::Mutex<()>>,
    revision: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

#[derive(Clone)]
struct OwnedProcessWatch {
    exit: watch::Receiver<Option<ProcessTermination>>,
    reaped: watch::Receiver<bool>,
}

struct RuntimeSelectionFlagGuard<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for RuntimeSelectionFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSnapshot {
    pub revision: u64,
    /// Opaque presentation equality token; distinct from the ordinary publication revision.
    pub continuity_id: String,
    /// Backend-only numeric continuity counter.
    #[serde(skip)]
    pub continuity_generation: u64,
    pub lifecycle: LifecycleState,
    pub status: Option<ServerStatus>,
    pub reason: Option<String>,
    pub last_failure: Option<StartupFailure>,
}

/// Backend-only evidence that identifies one continuous, currently usable server epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerContinuityContext {
    pub(crate) continuity_generation: u64,
    pub(crate) endpoint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LifecycleState {
    Checking,
    NotListening,
    Starting,
    Running,
    Stopping,
    Restarting,
    Unresponsive,
    Incompatible,
    InvalidConfiguration,
    Unknown,
}

struct SnapshotUpdate {
    lifecycle: LifecycleState,
    status: Option<ServerStatus>,
    reason: Option<String>,
    last_failure: Option<StartupFailure>,
}

fn publish_snapshot(
    publication: &std::sync::Mutex<()>,
    state: &watch::Sender<ServerSnapshot>,
    revision: &std::sync::atomic::AtomicU64,
    expected_revision: Option<u64>,
    update: SnapshotUpdate,
) -> bool {
    use std::sync::atomic::Ordering;
    let _publication = publication
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if expected_revision.is_some_and(|expected| state.borrow().revision != expected) {
        return false;
    }
    let previous = state.borrow().clone();
    let continuity_generation = previous
        .continuity_generation
        .checked_add(u64::from(server_continuity_break(&previous, &update)))
        .expect("server continuity generation exhausted");
    let revision = revision.fetch_add(1, Ordering::AcqRel) + 1;
    state.send_replace(ServerSnapshot {
        revision,
        continuity_id: continuity_generation.to_string(),
        continuity_generation,
        lifecycle: update.lifecycle,
        status: update.status,
        reason: update.reason,
        last_failure: update.last_failure,
    });
    true
}

fn server_continuity_break(previous: &ServerSnapshot, update: &SnapshotUpdate) -> bool {
    if matches!(
        update.lifecycle,
        LifecycleState::Stopping | LifecycleState::Restarting
    ) {
        return true;
    }
    let previously_usable = previous.status.as_ref().is_some_and(is_compatible_server);
    let now_usable = update.status.as_ref().is_some_and(is_compatible_server);
    let endpoint_changed = previous
        .status
        .as_ref()
        .zip(update.status.as_ref())
        .is_some_and(|(old, new)| old.endpoint != new.endpoint);
    let protocol_changed = previous
        .status
        .as_ref()
        .zip(update.status.as_ref())
        .is_some_and(|(old, new)| {
            old.server_protocol_version.is_some()
                && new.server_protocol_version.is_some()
                && old.server_protocol_version != new.server_protocol_version
        });
    (previously_usable && !now_usable) || endpoint_changed || protocol_changed
}

impl Default for ServerSupervisor {
    fn default() -> Self {
        Self::new(std::sync::Arc::new(RuntimeManager::default()))
    }
}

impl ServerSupervisor {
    pub fn new(runtime: std::sync::Arc<RuntimeManager>) -> Self {
        let (state, _) = watch::channel(ServerSnapshot {
            revision: 0,
            continuity_id: "0".into(),
            continuity_generation: 0,
            lifecycle: LifecycleState::Checking,
            status: None,
            reason: None,
            last_failure: None,
        });
        Self {
            state,
            process_launcher: std::sync::Arc::new(SystemProcessLauncher),
            runtime,
            runtime_selection_in_progress: std::sync::atomic::AtomicBool::new(false),
            owned_process: Mutex::new(None),
            process_monitor: Mutex::new(None),
            admission: std::sync::Arc::new(RwLock::new(())),
            health_probe: Mutex::new(()),
            publication: std::sync::Arc::new(std::sync::Mutex::new(())),
            revision: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_test_running(&self) {
        let endpoint = resolve_endpoint()
            .expect("test endpoint should be valid")
            .display();
        self.publish(
            LifecycleState::Running,
            Some(ServerStatus {
                status: ServerStatusKind::Reachable,
                endpoint: Some(endpoint),
                server_protocol_version: Some(41),
                discovery_supported: Some(true),
                error: None,
                checked_runtime_protocol_version: Some("1.0.41".into()),
                compatibility_verified: true,
                compatibility_mismatch: false,
            }),
            None,
        );
    }

    #[cfg(test)]
    pub(crate) fn mark_test_incompatible(&self) {
        let endpoint = resolve_endpoint()
            .expect("test endpoint should be valid")
            .display();
        self.publish(
            LifecycleState::Incompatible,
            Some(ServerStatus {
                status: ServerStatusKind::InvalidProtocolResponse,
                endpoint: Some(endpoint),
                server_protocol_version: Some(40),
                discovery_supported: None,
                error: Some(AdbError::InvalidResponse(
                    "ADB executable protocol version does not match the server".into(),
                )),
                checked_runtime_protocol_version: Some("1.0.41".into()),
                compatibility_verified: true,
                compatibility_mismatch: true,
            }),
            Some("ADB executable protocol version does not match the server".into()),
        );
    }

    #[cfg(test)]
    pub(crate) fn mark_test_stopping(&self) {
        self.publish(LifecycleState::Stopping, None, None);
    }

    pub fn runtime_manager(&self) -> &std::sync::Arc<RuntimeManager> {
        &self.runtime
    }

    pub async fn commit_managed_install(
        &self,
        staging_directory: PathBuf,
        version: &str,
        required_files: &[String],
    ) -> Result<(), super::installer::InstallerFailureKind> {
        let _admission = self
            .try_lifecycle_admission()
            .map_err(|_| super::installer::InstallerFailureKind::InstallationConflict)?;
        self.runtime
            .commit_managed_install(&staging_directory, version, required_files)
            .map_err(|error| match error {
                super::runtime::ManagedCommitError::Conflict => {
                    super::installer::InstallerFailureKind::InstallationConflict
                }
                super::runtime::ManagedCommitError::Failed => {
                    super::installer::InstallerFailureKind::CommitFailure
                }
            })?;
        self.runtime.refresh().await;
        Ok(())
    }

    fn runtime_error(failure: RuntimeFailure) -> AdbError {
        AdbError::RuntimeUnavailable {
            kind: format!("{:?}", failure.kind),
            message: failure.message,
        }
    }

    async fn verify_current_compatibility(&self, status: ServerStatus) -> ServerStatus {
        let protocol = self
            .runtime
            .selected_runtime()
            .await
            .ok()
            .map(|runtime| runtime.protocol_version);
        verify_client_compatibility(status, protocol.as_deref())
    }

    #[cfg(test)]
    pub async fn select_runtime(
        &self,
        source: super::runtime::RuntimeSource,
        custom_path: Option<std::path::PathBuf>,
    ) -> Result<super::runtime::RuntimeSnapshot, AdbError> {
        self.select_runtime_candidate(source, custom_path, None)
            .await
    }

    pub async fn select_runtime_candidate(
        &self,
        source: super::runtime::RuntimeSource,
        custom_path: Option<std::path::PathBuf>,
        expected_path: Option<std::path::PathBuf>,
    ) -> Result<super::runtime::RuntimeSnapshot, AdbError> {
        let _admission = self.try_lifecycle_admission()?;
        self.runtime_selection_in_progress
            .store(true, std::sync::atomic::Ordering::Release);
        let _selection_flag = RuntimeSelectionFlagGuard(&self.runtime_selection_in_progress);
        let result = self
            .runtime
            .select_candidate(source, custom_path, expected_path)
            .await;
        let snapshot = result.map_err(Self::runtime_error)?;
        // Runtime preference selection is independent of the configured server endpoint.
        // Keep the server's last authoritative snapshot; do not probe, start, or alter it here.
        drop(_selection_flag);
        Ok(snapshot)
    }

    pub fn snapshot(&self) -> ServerSnapshot {
        self.state.borrow().clone()
    }

    pub(crate) fn correlation_context(&self) -> Option<ServerContinuityContext> {
        let snapshot = self.snapshot();
        if snapshot.lifecycle != LifecycleState::Running
            || !snapshot.status.as_ref().is_some_and(|status| {
                matches!(
                    status.status,
                    ServerStatusKind::Reachable | ServerStatusKind::DiscoveryUnsupported
                ) && !status.compatibility_mismatch
            })
        {
            return None;
        }
        let endpoint = resolve_endpoint().ok()?.display();
        let status_endpoint = snapshot.status?.endpoint?;
        (status_endpoint == endpoint).then_some(ServerContinuityContext {
            continuity_generation: snapshot.continuity_generation,
            endpoint,
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<ServerSnapshot> {
        self.state.subscribe()
    }
    fn publish(
        &self,
        lifecycle: LifecycleState,
        status: Option<ServerStatus>,
        reason: Option<String>,
    ) {
        let last_failure = if lifecycle == LifecycleState::Running {
            None
        } else {
            self.snapshot().last_failure
        };
        publish_snapshot(
            &self.publication,
            &self.state,
            &self.revision,
            None,
            SnapshotUpdate {
                lifecycle,
                status,
                reason,
                last_failure,
            },
        );
    }

    fn publish_failure(
        &self,
        lifecycle: LifecycleState,
        status: Option<ServerStatus>,
        failure: StartupFailure,
    ) {
        let reason = Some(failure.message.clone());
        publish_snapshot(
            &self.publication,
            &self.state,
            &self.revision,
            None,
            SnapshotUpdate {
                lifecycle,
                status,
                reason,
                last_failure: Some(failure),
            },
        );
    }

    pub async fn check(&self) -> ServerSnapshot {
        if !self.health_check_is_allowed() {
            return self.snapshot();
        }
        let Ok(_probe_guard) = self.health_probe.try_lock() else {
            return self.snapshot();
        };
        let previous = self.snapshot();
        let observed_revision = previous.revision;
        let runtime_revision = self.runtime.snapshot().revision;
        let runtime_protocol = self
            .runtime
            .selected_runtime()
            .await
            .ok()
            .map(|runtime| runtime.protocol_version);
        let mut status = health_probe().await;
        let healthy = matches!(status.status, ServerStatusKind::Reachable);
        if reusable_compatibility_evidence(
            previous.lifecycle,
            previous.status.as_ref(),
            &status,
            runtime_protocol.as_deref(),
        ) {
            if let Some(old) = previous.status.as_ref() {
                status.checked_runtime_protocol_version =
                    old.checked_runtime_protocol_version.clone();
                status.compatibility_verified = old.compatibility_verified;
                status.compatibility_mismatch = old.compatibility_mismatch;
                status.discovery_supported = old.discovery_supported;
                if status.discovery_supported == Some(false) {
                    status.status = ServerStatusKind::DiscoveryUnsupported;
                }
            }
        } else if healthy {
            status = self.verify_current_compatibility(get_status().await).await;
        }
        let lifecycle = match status.status {
            ServerStatusKind::Reachable | ServerStatusKind::DiscoveryUnsupported => {
                LifecycleState::Running
            }
            ServerStatusKind::NotListening => LifecycleState::NotListening,
            ServerStatusKind::TimedOut | ServerStatusKind::ConnectionFailed => {
                LifecycleState::Unresponsive
            }
            ServerStatusKind::InvalidConfiguration => LifecycleState::InvalidConfiguration,
            ServerStatusKind::InvalidProtocolResponse => LifecycleState::Incompatible,
        };
        let reason = status.error.as_ref().map(ToString::to_string);
        if self.runtime.snapshot().revision != runtime_revision {
            return self.snapshot();
        }
        let last_failure = if lifecycle == LifecycleState::Running {
            None
        } else {
            previous.last_failure
        };
        publish_snapshot(
            &self.publication,
            &self.state,
            &self.revision,
            Some(observed_revision),
            SnapshotUpdate {
                lifecycle,
                status: Some(status),
                reason,
                last_failure,
            },
        );
        self.snapshot()
    }

    pub async fn admit(&self) -> Result<OwnedRwLockReadGuard<()>, AdbError> {
        let guard = self
            .admission
            .clone()
            .try_read_owned()
            .map_err(|_| AdbError::OperationInProgress)?;
        let snapshot = self.snapshot();
        let eligible = matches!(snapshot.lifecycle, LifecycleState::Running)
            && snapshot.status.as_ref().is_some_and(|status| {
                matches!(
                    status.status,
                    ServerStatusKind::Reachable | ServerStatusKind::DiscoveryUnsupported
                ) && resolve_endpoint().ok().map(|endpoint| endpoint.display()) == status.endpoint
            });
        if eligible {
            Ok(guard)
        } else {
            Err(AdbError::ServerUnavailable)
        }
    }

    pub async fn verify_after_error(&self, error: &AdbError) {
        if matches!(
            error,
            AdbError::ServerUnavailable
                | AdbError::ConnectionFailed
                | AdbError::Timeout
                | AdbError::InvalidResponse(_)
        ) {
            self.check().await;
        }
    }

    pub async fn verify_result<T>(&self, result: Result<T, AdbError>) -> Result<T, AdbError> {
        if let Err(error) = &result {
            self.verify_after_error(error).await;
        }
        result
    }

    pub async fn start(&self, automatic: bool) -> Result<ServerSnapshot, AdbError> {
        let _admission = self.try_lifecycle_admission()?;
        self.start_unlocked(automatic).await
    }

    fn try_lifecycle_admission(&self) -> Result<OwnedRwLockWriteGuard<()>, AdbError> {
        self.admission
            .clone()
            .try_write_owned()
            .map_err(|_| AdbError::OperationInProgress)
    }

    #[cfg(test)]
    pub(crate) fn try_test_lifecycle_admission(
        &self,
    ) -> Result<OwnedRwLockWriteGuard<()>, AdbError> {
        self.try_lifecycle_admission()
    }

    async fn start_unlocked(&self, _automatic: bool) -> Result<ServerSnapshot, AdbError> {
        let runtime_result = self.runtime.selected_runtime().await;
        let runtime_protocol = runtime_result
            .as_ref()
            .ok()
            .map(|runtime| runtime.protocol_version.as_str());
        let status = verify_client_compatibility(get_status().await, runtime_protocol);
        match status.status {
            ServerStatusKind::Reachable | ServerStatusKind::DiscoveryUnsupported => {
                self.publish(LifecycleState::Running, Some(status), None);
                return Ok(self.snapshot());
            }
            ServerStatusKind::NotListening => {}
            ServerStatusKind::InvalidConfiguration | ServerStatusKind::InvalidProtocolResponse => {
                let lifecycle = lifecycle_from_status(status.status);
                let error = status.error.clone().unwrap_or(AdbError::ConnectionFailed);
                self.publish(lifecycle, Some(status), Some(error.to_string()));
                return Err(error);
            }
            _ => {
                let lifecycle = lifecycle_from_status(status.status);
                let error = status.error.clone().unwrap_or(AdbError::ConnectionFailed);
                self.publish(lifecycle, Some(status), Some(error.to_string()));
                return Err(error);
            }
        }
        let endpoint = match resolve_endpoint() {
            Ok(endpoint) => endpoint,
            Err(error) => {
                self.publish(
                    LifecycleState::InvalidConfiguration,
                    Some(status),
                    Some(error.to_string()),
                );
                return Err(error);
            }
        };
        let runtime = match runtime_result.map_err(Self::runtime_error) {
            Ok(runtime) => runtime,
            Err(error) => {
                self.publish(
                    LifecycleState::NotListening,
                    Some(status),
                    Some(error.to_string()),
                );
                return Err(error);
            }
        };
        // Explicit server mode bypasses client version negotiation, which can kill an
        // incompatible server. Listener specs are separate from client connection endpoints.
        let listener_spec = match endpoint.listener_spec() {
            Ok(spec) => spec,
            Err(error) => {
                self.publish(
                    LifecycleState::InvalidConfiguration,
                    Some(status),
                    Some(error.to_string()),
                );
                return Err(error);
            }
        };
        self.prepare_previous_child().await?;
        self.publish(LifecycleState::Starting, Some(status.clone()), None);
        // On a bind race ADB exits; then reuse only a verified server.
        let mut process = match spawn_configured(
            self.process_launcher.as_ref(),
            || Ok(runtime.path.clone()),
            &listener_spec,
        ) {
            Ok(process) => process,
            Err(failure) => {
                let error = if failure.kind == StartupFailureKind::MissingExecutable {
                    AdbError::NotFound
                } else {
                    AdbError::from(failure.clone())
                };
                self.publish_failure(LifecycleState::NotListening, None, failure);
                return Err(error);
            }
        };
        let process_watch = OwnedProcessWatch {
            exit: process.exit.clone(),
            reaped: process.reaped.clone(),
        };
        let exit_monitor = process_watch.exit.clone();
        let ready = await_readiness(
            &mut process,
            || async {
                verify_client_compatibility(
                    get_status().await,
                    Some(runtime.protocol_version.as_str()),
                )
            },
            Duration::from_secs(10),
        )
        .await;
        let diagnostics = process.diagnostics.clone();
        *self.owned_process.lock().await = Some(process_watch);
        match ready {
            Ok(StartupReadiness::Launched(status)) => {
                self.publish(LifecycleState::Running, Some(status), None);
                self.supervise_child(exit_monitor, diagnostics).await;
                Ok(self.snapshot())
            }
            Ok(StartupReadiness::ExternalServer(status)) => {
                self.publish(LifecycleState::Running, Some(status), None);
                *self.owned_process.lock().await = None;
                Ok(self.snapshot())
            }
            Err(failure) => {
                let lifecycle = match failure.kind {
                    StartupFailureKind::IncompatibleServer => LifecycleState::Incompatible,
                    StartupFailureKind::ReadinessTimeout => LifecycleState::Unknown,
                    _ => LifecycleState::NotListening,
                };
                let error = AdbError::from(failure.clone());
                if matches!(
                    failure.kind,
                    StartupFailureKind::ProcessExited | StartupFailureKind::ProcessTerminated
                ) {
                    // Keep the watch until the reaper has also collected both diagnostic
                    // relays. A later Start can proceed through prepare_previous_child().
                } else {
                    self.supervise_child(exit_monitor, diagnostics).await;
                }
                self.publish_failure(lifecycle, Some(status), failure);
                Err(error)
            }
        }
    }

    async fn prepare_previous_child(&self) -> Result<(), AdbError> {
        let child = self.owned_process.lock().await;
        let Some(process) = child.as_ref() else {
            return Ok(());
        };
        if process.exit.borrow().is_none() {
            return Err(AdbError::ServerStartupFailed {
                kind: StartupFailureKind::ServerUnavailable,
                message:
                    "A previous ADB process is still running without a verified server endpoint."
                        .into(),
                exit_code: None,
                signal: None,
                diagnostic: None,
            });
        }
        drop(child);
        if !self.await_owned_process_exit(Duration::from_secs(4)).await {
            return Err(AdbError::OperationInProgress);
        }
        Ok(())
    }

    async fn await_owned_process_exit(&self, deadline: Duration) -> bool {
        let process = self.owned_process.lock().await.as_ref().cloned();
        let Some(process) = process else {
            return true;
        };
        let mut exit = process.exit;
        let mut reaped = process.reaped;
        let finished = tokio::time::timeout(deadline, async {
            let exited = loop {
                if exit.borrow().is_some() {
                    break true;
                }
                if exit.changed().await.is_err() {
                    break false;
                }
            };
            if !exited {
                return false;
            }
            loop {
                if *reaped.borrow() {
                    return true;
                }
                if reaped.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .unwrap_or(false);
        if finished {
            *self.owned_process.lock().await = None;
            if let Some(task) = self.process_monitor.lock().await.take() {
                let _ = task.await;
            }
        }
        finished
    }

    async fn supervise_child(
        &self,
        mut exit: watch::Receiver<Option<ProcessTermination>>,
        diagnostics: super::server_process::StartupDiagnostics,
    ) {
        if let Some(existing) = self.process_monitor.lock().await.take() {
            if existing.is_finished() {
                let _ = existing.await;
            } else {
                *self.process_monitor.lock().await = Some(existing);
                return;
            }
        }
        let state = self.state.clone();
        let revision = self.revision.clone();
        let publication = self.publication.clone();
        let runtime = self.runtime.clone();
        let task = tokio::spawn(async move {
            loop {
                let termination = { *exit.borrow_and_update() };
                if let Some(termination) = termination {
                    let before = state.borrow().clone();
                    if matches!(
                        before.lifecycle,
                        LifecycleState::Starting
                            | LifecycleState::Stopping
                            | LifecycleState::Restarting
                            | LifecycleState::NotListening
                    ) {
                        return;
                    }
                    if matches!(
                        before.lifecycle,
                        LifecycleState::Running
                            | LifecycleState::Unknown
                            | LifecycleState::Starting
                    ) && !publish_snapshot(
                        &publication,
                        &state,
                        &revision,
                        Some(before.revision),
                        SnapshotUpdate {
                            lifecycle: LifecycleState::Checking,
                            status: before.status.clone(),
                            reason: before.reason.clone(),
                            last_failure: before.last_failure.clone(),
                        },
                    ) {
                        return;
                    }
                    let check_revision = state.borrow().revision;
                    let protocol = runtime
                        .selected_runtime()
                        .await
                        .ok()
                        .map(|runtime| runtime.protocol_version);
                    let status =
                        verify_client_compatibility(get_status().await, protocol.as_deref());
                    if is_compatible_server(&status) {
                        if !publish_snapshot(
                            &publication,
                            &state,
                            &revision,
                            Some(check_revision),
                            SnapshotUpdate {
                                lifecycle: LifecycleState::Running,
                                status: Some(status),
                                reason: None,
                                last_failure: None,
                            },
                        ) {
                            return;
                        }
                    } else {
                        diagnostics
                            .wait_for_drainers(Duration::from_millis(200))
                            .await;
                        diagnostics.finish_startup_capture();
                        let kind = if termination.signal.is_some() {
                            StartupFailureKind::ProcessTerminated
                        } else {
                            StartupFailureKind::ProcessExited
                        };
                        let mut failure = StartupFailure::new(kind);
                        failure.exit_code = termination.exit_code;
                        failure.signal = termination.signal;
                        failure.diagnostic = diagnostics.classify();
                        if let Some(diagnostic) = failure.diagnostic {
                            failure.message =
                                format!("{} {}", failure.message, diagnostic.safe_message());
                        }
                        let lifecycle = lifecycle_from_status(status.status);
                        if !publish_snapshot(
                            &publication,
                            &state,
                            &revision,
                            Some(check_revision),
                            SnapshotUpdate {
                                lifecycle,
                                status: Some(status),
                                reason: Some(failure.message.clone()),
                                last_failure: Some(failure),
                            },
                        ) {
                            return;
                        }
                    }
                    return;
                }
                if exit.changed().await.is_err() {
                    return;
                }
            }
        });
        *self.process_monitor.lock().await = Some(task);
    }

    pub async fn stop(&self) -> Result<ServerSnapshot, AdbError> {
        let _admission = self.try_lifecycle_admission()?;
        let endpoint = resolve_endpoint()?;
        let verified = self.verify_current_compatibility(get_status().await).await;
        if let Err(error) = require_compatible_endpoint(&verified, &endpoint) {
            let state = lifecycle_from_status(verified.status);
            self.publish(state, Some(verified), Some(error.to_string()));
            return Err(error);
        }
        self.publish(LifecycleState::Stopping, self.snapshot().status, None);
        let shutdown = confirm_shutdown(
            || send_shutdown_request(&endpoint),
            || wait_for_server_absence(Duration::from_secs(8)),
            || self.await_owned_process_exit(Duration::from_secs(4)),
        )
        .await;
        match shutdown {
            Ok(()) => {
                self.publish(LifecycleState::NotListening, None, None);
                Ok(self.snapshot())
            }
            Err(error) => {
                self.publish(
                    LifecycleState::Unknown,
                    None,
                    Some(format!("Shutdown outcome is unconfirmed: {error}")),
                );
                Err(error)
            }
        }
    }

    pub async fn restart(&self) -> Result<ServerSnapshot, AdbError> {
        let _admission = self.try_lifecycle_admission()?;
        self.publish(LifecycleState::Restarting, self.snapshot().status, None);
        match coordinated_restart(|| self.stop_locked(), || self.start_unlocked(false)).await {
            Ok(snapshot) => Ok(snapshot),
            Err(RestartFailure::Shutdown(error)) => {
                self.publish(
                    LifecycleState::Unknown,
                    self.snapshot().status,
                    Some(error.to_string()),
                );
                Err(error)
            }
            Err(RestartFailure::StartupAfterShutdown(error)) => {
                self.publish(
                    LifecycleState::NotListening,
                    None,
                    Some(format!("Server stopped, but startup failed: {error}")),
                );
                Err(error)
            }
        }
    }

    async fn stop_locked(&self) -> Result<(), AdbError> {
        let endpoint = resolve_endpoint()?;
        let verified = self.verify_current_compatibility(get_status().await).await;
        require_compatible_endpoint(&verified, &endpoint)?;
        confirm_shutdown(
            || send_shutdown_request(&endpoint),
            || wait_for_server_absence(Duration::from_secs(8)),
            || self.await_owned_process_exit(Duration::from_secs(4)),
        )
        .await
    }

    fn transition_in_progress(&self) -> bool {
        matches!(
            self.snapshot().lifecycle,
            LifecycleState::Starting | LifecycleState::Stopping | LifecycleState::Restarting
        )
    }

    fn health_check_is_allowed(&self) -> bool {
        !self.transition_in_progress()
            && !self
                .runtime_selection_in_progress
                .load(std::sync::atomic::Ordering::Acquire)
    }

    fn tracker_snapshot_requires_verification(status: TrackerStatus) -> bool {
        status == TrackerStatus::Retrying
    }

    pub fn spawn_monitor(app: tauri::AppHandle) {
        let mut receiver = app.state::<Arc<ServerSupervisor>>().subscribe();
        let event_app = app.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                let snapshot = { receiver.borrow_and_update().clone() };
                if event_app.emit("adb://server-snapshot", snapshot).is_err() {
                    break;
                }
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        });
        let mut runtime_receiver = app
            .state::<Arc<ServerSupervisor>>()
            .runtime_manager()
            .subscribe();
        let runtime_event_app = app.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                let snapshot = { runtime_receiver.borrow_and_update().clone() };
                if runtime_event_app
                    .emit("adb://runtime-snapshot", snapshot)
                    .is_err()
                {
                    break;
                }
                if runtime_receiver.changed().await.is_err() {
                    break;
                }
            }
        });
        tauri::async_runtime::spawn(async move {
            let mut ticker = interval(Duration::from_secs(5));
            let mut tracker = app.state::<Arc<TrackerSupervisor>>().subscribe();
            let supervisor = app.state::<Arc<ServerSupervisor>>();
            supervisor.runtime_manager().refresh().await;
            let _ = supervisor.start(true).await;
            loop {
                let verify = tokio::select! {
                    _ = ticker.tick() => true,
                    changed = tracker.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        Self::tracker_snapshot_requires_verification(
                            tracker.borrow_and_update().status,
                        )
                    }
                };
                if verify {
                    let supervisor = app.state::<Arc<ServerSupervisor>>();
                    if matches!(
                        supervisor.snapshot().lifecycle,
                        LifecycleState::Starting
                            | LifecycleState::Stopping
                            | LifecycleState::Restarting
                    ) {
                        continue;
                    }
                    supervisor.check().await;
                }
            }
        });
    }
}

/// Lightweight five-second health check: one host:version exchange. Full feature discovery
/// runs only on recovery or endpoint changes.
pub async fn health_probe() -> ServerStatus {
    let endpoint = match resolve_endpoint() {
        Ok(endpoint) => endpoint,
        Err(error) => {
            return ServerStatus::failed(ServerStatusKind::InvalidConfiguration, None, error);
        }
    };
    let display = endpoint.display();
    match timeout(STATUS_TIMEOUT, async {
        let mut stream = connect(&endpoint).await.map_err(|error| (error, false))?;
        read_server_version(&mut stream)
            .await
            .map_err(|error| (error, true))
    })
    .await
    {
        Ok(Ok(version)) => ServerStatus {
            status: ServerStatusKind::Reachable,
            endpoint: Some(display),
            server_protocol_version: Some(version),
            discovery_supported: None,
            error: None,
            checked_runtime_protocol_version: None,
            compatibility_verified: false,
            compatibility_mismatch: false,
        },
        Ok(Err((error, connected))) => ServerStatus::failed(
            classify_status_error(&error, connected),
            Some(display),
            error,
        ),
        Err(_) => {
            ServerStatus::failed(ServerStatusKind::TimedOut, Some(display), AdbError::Timeout)
        }
    }
}

async fn send_shutdown_request(endpoint: &ServerEndpoint) -> Result<(), AdbError> {
    bounded_shutdown_request(|| connect(endpoint), SHUTDOWN_REQUEST_TIMEOUT).await
}

async fn bounded_shutdown_request<C, ConnectFuture, S>(
    connect: C,
    deadline: Duration,
) -> Result<(), AdbError>
where
    C: FnOnce() -> ConnectFuture,
    ConnectFuture: Future<Output = Result<S, AdbError>>,
    S: AsyncRead + AsyncWrite + Unpin,
{
    match timeout(deadline, async {
        let mut stream = connect().await?;
        write_request(&mut stream, "host:kill").await?;
        read_status(&mut stream).await
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(AdbError::Timeout),
    }
}

async fn wait_for_server_absence(deadline: Duration) -> bool {
    timeout(deadline, async {
        loop {
            if health_probe().await.status == ServerStatusKind::NotListening {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .unwrap_or(false)
}

fn require_compatible_endpoint(
    status: &ServerStatus,
    endpoint: &ServerEndpoint,
) -> Result<(), AdbError> {
    if !is_compatible_server(status) {
        return Err(status.error.clone().unwrap_or(AdbError::ServerUnavailable));
    }
    if status.endpoint.as_deref() != Some(endpoint.display().as_str()) {
        return Err(AdbError::InvalidConfiguration(
            "The verified ADB server endpoint changed; refresh status before stopping it.".into(),
        ));
    }
    Ok(())
}

async fn confirm_shutdown<Q, QFuture, A, AFuture, P, PFuture>(
    request: Q,
    endpoint_absent: A,
    process_reaped: P,
) -> Result<(), AdbError>
where
    Q: FnOnce() -> QFuture,
    QFuture: Future<Output = Result<(), AdbError>>,
    A: FnOnce() -> AFuture,
    AFuture: Future<Output = bool>,
    P: FnOnce() -> PFuture,
    PFuture: Future<Output = bool>,
{
    let request_error = request().await.err();
    if !endpoint_absent().await || !process_reaped().await {
        return Err(request_error.unwrap_or(AdbError::Timeout));
    }
    Ok(())
}

enum RestartFailure {
    Shutdown(AdbError),
    StartupAfterShutdown(AdbError),
}

async fn coordinated_restart<S, SFut, T, Start, StartFut>(
    shutdown: S,
    start: Start,
) -> Result<T, RestartFailure>
where
    S: FnOnce() -> SFut,
    SFut: Future<Output = Result<(), AdbError>>,
    Start: FnOnce() -> StartFut,
    StartFut: Future<Output = Result<T, AdbError>>,
{
    shutdown().await.map_err(RestartFailure::Shutdown)?;
    start().await.map_err(RestartFailure::StartupAfterShutdown)
}

impl ServerStatus {
    fn failed(status: ServerStatusKind, endpoint: Option<String>, error: AdbError) -> Self {
        Self {
            status,
            endpoint,
            server_protocol_version: None,
            discovery_supported: None,
            error: Some(error),
            checked_runtime_protocol_version: None,
            compatibility_verified: false,
            compatibility_mismatch: false,
        }
    }
}

/// Resolves endpoint settings without reading process-global environment.
/// A present but invalid higher-priority value is always an error.
pub fn resolve_endpoint_from(
    adb_server_socket: Option<&str>,
    server_address: Option<&str>,
    server_port: Option<&str>,
) -> Result<ServerEndpoint, AdbError> {
    if let Some(spec) = adb_server_socket {
        return parse_socket_spec(spec);
    }

    let host = server_address.unwrap_or("127.0.0.1");
    validate_loopback_host(host)?;
    let port = parse_port(server_port.unwrap_or("5037"))?;

    Ok(ServerEndpoint {
        host: normalize_host(host),
        port,
    })
}

pub fn resolve_endpoint() -> Result<ServerEndpoint, AdbError> {
    if let Some(spec) = read_endpoint_env("ADB_SERVER_SOCKET")? {
        return resolve_endpoint_from(Some(&spec), None, None);
    }

    let address = read_endpoint_env("ANDROID_ADB_SERVER_ADDRESS")?;
    let port = read_endpoint_env("ANDROID_ADB_SERVER_PORT")?;
    resolve_endpoint_from(None, address.as_deref(), port.as_deref())
}

fn read_endpoint_env(name: &str) -> Result<Option<String>, AdbError> {
    std::env::var_os(name)
        .map(|value| {
            value.into_string().map_err(|_| {
                AdbError::InvalidConfiguration(
                    "ADB endpoint environment value is not valid UTF-8".into(),
                )
            })
        })
        .transpose()
}

fn parse_socket_spec(spec: &str) -> Result<ServerEndpoint, AdbError> {
    let rest = spec.strip_prefix("tcp:").ok_or_else(|| {
        AdbError::InvalidConfiguration("Only loopback TCP endpoints are supported".into())
    })?;

    let (host, port) = if let Some(port) = rest.strip_prefix('[') {
        let (host, port) = port.split_once("]:").ok_or_else(invalid_socket_spec)?;
        (host, port)
    } else if rest.bytes().all(|byte| byte.is_ascii_digit()) {
        ("127.0.0.1", rest)
    } else {
        let (host, port) = rest.rsplit_once(':').ok_or_else(invalid_socket_spec)?;
        if host.contains(':') {
            return Err(invalid_socket_spec());
        }
        (host, port)
    };

    validate_loopback_host(host)?;
    let port = parse_port(port)?;

    Ok(ServerEndpoint {
        host: normalize_host(host),
        port,
    })
}

fn invalid_socket_spec() -> AdbError {
    AdbError::InvalidConfiguration("Malformed ADB_SERVER_SOCKET value".into())
}

fn parse_port(port: &str) -> Result<u16, AdbError> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(AdbError::InvalidConfiguration(
            "ADB server port must be a decimal number from 1 to 65535".into(),
        ));
    }

    port.parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| {
            AdbError::InvalidConfiguration(
                "ADB server port must be a decimal number from 1 to 65535".into(),
            )
        })
}

fn validate_loopback_host(host: &str) -> Result<(), AdbError> {
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(());
    }

    let address = host.parse::<IpAddr>().map_err(|_| {
        AdbError::InvalidConfiguration("ADB server host must be a loopback IP or localhost".into())
    })?;

    if address.is_loopback() {
        Ok(())
    } else {
        Err(AdbError::InvalidConfiguration(
            "Remote ADB server endpoints are not supported".into(),
        ))
    }
}

fn normalize_host(host: &str) -> String {
    if host.eq_ignore_ascii_case("localhost") {
        "localhost".into()
    } else {
        host.to_ascii_lowercase()
    }
}

pub async fn connect(endpoint: &ServerEndpoint) -> Result<TcpStream, AdbError> {
    timeout(CONNECT_TIMEOUT, connect_inner(endpoint))
        .await
        .map_err(|_| AdbError::Timeout)?
}

async fn connect_inner(endpoint: &ServerEndpoint) -> Result<TcpStream, AdbError> {
    let addresses = lookup_host((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(|_| AdbError::ConnectionFailed)?
        .collect::<Vec<_>>();

    validate_resolved_addresses(&addresses)?;

    let mut connected = None;
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect(address).await {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }

    connected.ok_or_else(|| match last_error.map(|error| error.kind()) {
        Some(std::io::ErrorKind::ConnectionRefused) => AdbError::ServerUnavailable,
        Some(std::io::ErrorKind::TimedOut) => AdbError::Timeout,
        _ => AdbError::ConnectionFailed,
    })
}

/// Inspects only host protocol services. It never starts a server and does not
/// read a second device listing; device counts remain owned by the tracker.
pub async fn get_status() -> ServerStatus {
    let endpoint = match resolve_endpoint() {
        Ok(endpoint) => endpoint,
        Err(error @ AdbError::InvalidConfiguration(_)) => {
            return ServerStatus::failed(ServerStatusKind::InvalidConfiguration, None, error);
        }
        Err(error) => {
            return ServerStatus::failed(ServerStatusKind::ConnectionFailed, None, error);
        }
    };
    let display = endpoint.display();

    match timeout(STATUS_TIMEOUT, inspect_server(&endpoint)).await {
        Ok(Ok((version, discovery_supported))) => ServerStatus {
            status: if discovery_supported {
                ServerStatusKind::Reachable
            } else {
                ServerStatusKind::DiscoveryUnsupported
            },
            endpoint: Some(display),
            server_protocol_version: version,
            discovery_supported: Some(discovery_supported),
            error: None,
            checked_runtime_protocol_version: None,
            compatibility_verified: false,
            compatibility_mismatch: false,
        },
        Ok(Err((error, tcp_reached))) => {
            let status = classify_status_error(&error, tcp_reached);
            ServerStatus::failed(status, Some(display), error)
        }
        Err(_) => {
            ServerStatus::failed(ServerStatusKind::TimedOut, Some(display), AdbError::Timeout)
        }
    }
}

fn classify_status_error(error: &AdbError, tcp_reached: bool) -> ServerStatusKind {
    match error {
        AdbError::ServerUnavailable if !tcp_reached => ServerStatusKind::NotListening,
        AdbError::Timeout => ServerStatusKind::TimedOut,
        AdbError::InvalidConfiguration(_) => ServerStatusKind::InvalidConfiguration,
        AdbError::InvalidResponse(_) => ServerStatusKind::InvalidProtocolResponse,
        _ => ServerStatusKind::ConnectionFailed,
    }
}

pub(super) fn is_compatible_server(status: &ServerStatus) -> bool {
    matches!(
        status.status,
        ServerStatusKind::Reachable | ServerStatusKind::DiscoveryUnsupported
    )
}

fn verify_client_compatibility(
    mut status: ServerStatus,
    runtime_protocol_version: Option<&str>,
) -> ServerStatus {
    if !is_compatible_server(&status) {
        return status;
    }
    let Some(server_version) = status.server_protocol_version else {
        return status;
    };
    let Some(expected) = runtime_protocol_version
        .and_then(|version| version.rsplit('.').next())
        .and_then(|part| part.parse::<u32>().ok())
    else {
        return status;
    };
    status.checked_runtime_protocol_version = runtime_protocol_version.map(str::to_owned);
    status.compatibility_verified = true;
    if expected != server_version {
        status.compatibility_mismatch = true;
        status.status = ServerStatusKind::InvalidProtocolResponse;
        status.discovery_supported = None;
        status.error = Some(AdbError::InvalidResponse(
            "ADB executable protocol version does not match the server".into(),
        ));
    }
    status
}

/// A lightweight successful probe may reuse compatibility evidence only while both
/// server identity and selected client protocol still match the checked snapshot.
fn reusable_compatibility_evidence(
    lifecycle: LifecycleState,
    previous: Option<&ServerStatus>,
    current: &ServerStatus,
    runtime_protocol_version: Option<&str>,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    current.status == ServerStatusKind::Reachable
        && lifecycle == LifecycleState::Running
        && previous.compatibility_verified
        && !previous.compatibility_mismatch
        && previous.endpoint == current.endpoint
        && previous.server_protocol_version == current.server_protocol_version
        && previous.checked_runtime_protocol_version.as_deref() == runtime_protocol_version
}

fn lifecycle_from_status(status: ServerStatusKind) -> LifecycleState {
    match status {
        ServerStatusKind::Reachable | ServerStatusKind::DiscoveryUnsupported => {
            LifecycleState::Running
        }
        ServerStatusKind::NotListening => LifecycleState::NotListening,
        ServerStatusKind::TimedOut | ServerStatusKind::ConnectionFailed => {
            LifecycleState::Unresponsive
        }
        ServerStatusKind::InvalidConfiguration => LifecycleState::InvalidConfiguration,
        ServerStatusKind::InvalidProtocolResponse => LifecycleState::Incompatible,
    }
}

async fn inspect_server(
    endpoint: &ServerEndpoint,
) -> Result<(Option<u32>, bool), (AdbError, bool)> {
    let mut version_stream = connect(endpoint).await.map_err(|error| (error, false))?;
    let version = read_server_version(&mut version_stream).await.ok();
    drop(version_stream);

    let mut stream = connect(endpoint).await.map_err(|error| (error, true))?;
    match probe_discovery_service(&mut stream).await {
        Ok(()) => Ok((version, true)),
        Err(AdbError::ServiceRejected) => Ok((version, false)),
        Err(error) => Err((error, true)),
    }
}

async fn read_server_version<S>(stream: &mut S) -> Result<u32, AdbError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    request_service(stream, "host:version").await?;
    let payload = read_frame(stream).await?;
    if payload.len() != 4 || !payload.iter().all(u8::is_ascii_hexdigit) {
        return Err(AdbError::InvalidResponse(
            "Invalid ADB server protocol version".into(),
        ));
    }
    let version = std::str::from_utf8(&payload)
        .ok()
        .and_then(|value| u32::from_str_radix(value, 16).ok())
        .ok_or_else(|| AdbError::InvalidResponse("Invalid ADB server protocol version".into()))?;
    Ok(version)
}

async fn probe_discovery_service<S>(stream: &mut S) -> Result<(), AdbError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    request_service(stream, "host:track-devices-l").await
}

fn validate_resolved_addresses(addresses: &[SocketAddr]) -> Result<(), AdbError> {
    if addresses.is_empty() || addresses.iter().any(|address| !address.ip().is_loopback()) {
        return Err(AdbError::InvalidConfiguration(
            "ADB server host did not resolve exclusively to loopback".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn request_service<S>(stream: &mut S, service: &str) -> Result<(), AdbError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_request(stream, service).await?;
    read_status(stream).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_snapshot_serializes_continuity_as_opaque_string_separate_from_revision() {
        let snapshot = ServerSnapshot {
            revision: 19,
            continuity_id: "7".into(),
            continuity_generation: 7,
            lifecycle: LifecycleState::Running,
            status: None,
            reason: None,
            last_failure: None,
        };
        let serialized = serde_json::to_value(snapshot).unwrap();
        assert_eq!(serialized["revision"], 19);
        assert_eq!(serialized["continuityId"], "7");
        assert!(serialized.get("continuityGeneration").is_none());
    }

    struct SyntheticRuntimeInspector;

    impl super::super::runtime::RuntimeInspector for SyntheticRuntimeInspector {
        fn inspect(&self, executable: PathBuf) -> super::super::runtime::InspectFuture {
            Box::pin(async move {
                Ok(super::super::binary::AdbInfo {
                    available: true,
                    path: Some(executable.to_string_lossy().into_owned()),
                    protocol_version: Some("1.0.41".into()),
                    version: Some("synthetic-adb".into()),
                })
            })
        }
    }

    fn runtime_selection_fixture(name: &str) -> (ServerSupervisor, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "adb-server-runtime-selection-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let executable = root
            .join("bin")
            .join(if cfg!(windows) { "adb.exe" } else { "adb" });
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, b"synthetic executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runtime = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            std::sync::Arc::new(SyntheticRuntimeInspector),
        )
        .unwrap();
        (ServerSupervisor::new(std::sync::Arc::new(runtime)), root)
    }

    fn mock_status(kind: ServerStatusKind) -> ServerStatus {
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

    #[test]
    fn compatibility_metadata_is_backend_authoritative_and_protocol_specific() {
        let compatible =
            verify_client_compatibility(mock_status(ServerStatusKind::Reachable), Some("1.0.41"));
        assert!(compatible.compatibility_verified);
        assert!(!compatible.compatibility_mismatch);
        assert_eq!(
            compatible.checked_runtime_protocol_version.as_deref(),
            Some("1.0.41")
        );

        let incompatible =
            verify_client_compatibility(mock_status(ServerStatusKind::Reachable), Some("1.0.42"));
        assert!(incompatible.compatibility_verified);
        assert!(incompatible.compatibility_mismatch);
        assert_eq!(
            incompatible.status,
            ServerStatusKind::InvalidProtocolResponse
        );

        let unavailable = verify_client_compatibility(
            mock_status(ServerStatusKind::NotListening),
            Some("1.0.41"),
        );
        assert!(!unavailable.compatibility_verified);
        assert!(!unavailable.compatibility_mismatch);
    }

    #[test]
    fn routine_health_status_reuses_only_current_compatibility_evidence() {
        let previous =
            verify_client_compatibility(mock_status(ServerStatusKind::Reachable), Some("1.0.41"));
        let mut lightweight = mock_status(ServerStatusKind::Reachable);
        lightweight.checked_runtime_protocol_version = None;
        lightweight.compatibility_verified = false;
        lightweight.compatibility_mismatch = false;
        assert!(reusable_compatibility_evidence(
            LifecycleState::Running,
            Some(&previous),
            &lightweight,
            Some("1.0.41")
        ));
        // Repeated lightweight health snapshots retain the same authoritative result.
        for _ in 0..5 {
            lightweight.checked_runtime_protocol_version =
                previous.checked_runtime_protocol_version.clone();
            lightweight.compatibility_verified = previous.compatibility_verified;
            lightweight.compatibility_mismatch = previous.compatibility_mismatch;
            assert!(lightweight.compatibility_verified);
            assert!(!lightweight.compatibility_mismatch);
            assert!(reusable_compatibility_evidence(
                LifecycleState::Running,
                Some(&lightweight),
                &mock_status(ServerStatusKind::Reachable),
                Some("1.0.41")
            ));
        }

        let mut changed_endpoint = mock_status(ServerStatusKind::Reachable);
        changed_endpoint.endpoint = Some("127.0.0.1:5038".into());
        assert!(!reusable_compatibility_evidence(
            LifecycleState::Running,
            Some(&previous),
            &changed_endpoint,
            Some("1.0.41")
        ));
        let mut changed_server = mock_status(ServerStatusKind::Reachable);
        changed_server.server_protocol_version = Some(42);
        assert!(!reusable_compatibility_evidence(
            LifecycleState::Running,
            Some(&previous),
            &changed_server,
            Some("1.0.41")
        ));
        assert!(!reusable_compatibility_evidence(
            LifecycleState::Running,
            Some(&previous),
            &mock_status(ServerStatusKind::Reachable),
            Some("1.0.42")
        ));
        assert!(!reusable_compatibility_evidence(
            LifecycleState::Unresponsive,
            Some(&previous),
            &mock_status(ServerStatusKind::Reachable),
            Some("1.0.41")
        ));
        assert!(!reusable_compatibility_evidence(
            LifecycleState::Running,
            Some(&previous),
            &mock_status(ServerStatusKind::TimedOut),
            Some("1.0.41")
        ));
    }

    #[test]
    fn server_continuity_generation_survives_coalesced_unavailability() {
        let supervisor = ServerSupervisor::new(std::sync::Arc::new(RuntimeManager::default()));
        supervisor.mark_test_running();
        let original = supervisor.snapshot().continuity_generation;
        let mut observer = supervisor.subscribe();
        supervisor.mark_test_incompatible();
        supervisor.mark_test_running();
        assert!(observer.has_changed().unwrap());
        let latest = observer.borrow_and_update().clone();
        assert_eq!(latest.lifecycle, LifecycleState::Running);
        assert!(latest.continuity_generation > original);
    }

    #[tokio::test]
    async fn ordinary_operation_admission_rejects_unconfirmed_server_state() {
        let supervisor = ServerSupervisor::default();
        assert!(matches!(
            supervisor.admit().await,
            Err(AdbError::ServerUnavailable)
        ));
        assert_eq!(supervisor.snapshot().lifecycle, LifecycleState::Checking);
    }

    #[test]
    fn reachable_server_state_is_distinct_from_missing_local_runtime() {
        let supervisor = ServerSupervisor::default();
        supervisor.publish(
            LifecycleState::Running,
            Some(mock_status(ServerStatusKind::Reachable)),
            None,
        );
        assert_eq!(supervisor.snapshot().lifecycle, LifecycleState::Running);
        assert!(!supervisor.runtime_manager().snapshot().available);
    }

    #[tokio::test]
    async fn startup_failure_survives_not_listening_health_publication_and_clears_on_recovery() {
        let supervisor = ServerSupervisor::default();
        supervisor.publish_failure(
            LifecycleState::NotListening,
            Some(mock_status(ServerStatusKind::NotListening)),
            StartupFailure::new(StartupFailureKind::ProcessExited),
        );

        supervisor.publish(
            LifecycleState::NotListening,
            Some(mock_status(ServerStatusKind::NotListening)),
            None,
        );
        assert_eq!(
            supervisor.snapshot().last_failure.as_ref().unwrap().kind,
            StartupFailureKind::ProcessExited
        );

        supervisor.publish(
            LifecycleState::Running,
            Some(mock_status(ServerStatusKind::Reachable)),
            None,
        );
        assert!(supervisor.snapshot().last_failure.is_none());
    }

    #[tokio::test]
    async fn ordinary_admission_stays_closed_during_startup_and_after_start_failure() {
        let supervisor = ServerSupervisor::default();
        supervisor.publish(
            LifecycleState::Starting,
            Some(mock_status(ServerStatusKind::NotListening)),
            None,
        );
        assert!(matches!(
            supervisor.admit().await,
            Err(AdbError::ServerUnavailable)
        ));

        supervisor.publish_failure(
            LifecycleState::NotListening,
            Some(mock_status(ServerStatusKind::NotListening)),
            StartupFailure::new(StartupFailureKind::ProcessExited),
        );
        assert!(matches!(
            supervisor.admit().await,
            Err(AdbError::ServerUnavailable)
        ));
    }

    #[tokio::test]
    async fn lifecycle_admission_rejects_active_operations_and_duplicate_transitions() {
        let supervisor = ServerSupervisor::default();
        let active_operation = supervisor.admission.clone().read_owned().await;
        assert!(matches!(
            supervisor.try_lifecycle_admission(),
            Err(AdbError::OperationInProgress)
        ));
        drop(active_operation);

        let lifecycle = supervisor.try_lifecycle_admission().unwrap();
        assert!(matches!(
            supervisor.admit().await,
            Err(AdbError::OperationInProgress)
        ));
        assert!(matches!(
            supervisor.try_lifecycle_admission(),
            Err(AdbError::OperationInProgress)
        ));
        drop(lifecycle);
    }

    #[tokio::test]
    async fn managed_install_commit_rejects_while_an_adb_operation_is_active() {
        let supervisor = ServerSupervisor::default();
        let active_operation = supervisor.admission.clone().read_owned().await;
        let result = supervisor
            .commit_managed_install(PathBuf::from("/unused/stage"), "37.0.1", &[])
            .await;
        assert_eq!(
            result,
            Err(super::super::installer::InstallerFailureKind::InstallationConflict)
        );
        assert_eq!(supervisor.snapshot().lifecycle, LifecycleState::Checking);
        drop(active_operation);
    }

    #[tokio::test]
    async fn runtime_selection_is_rejected_during_active_operations_or_lifecycle() {
        let supervisor = ServerSupervisor::default();
        let active_operation = supervisor.admission.clone().read_owned().await;
        assert!(matches!(
            supervisor
                .select_runtime(super::super::runtime::RuntimeSource::System, None)
                .await,
            Err(AdbError::OperationInProgress)
        ));
        drop(active_operation);

        let lifecycle = supervisor.admission.clone().write_owned().await;
        assert!(matches!(
            supervisor
                .select_runtime(super::super::runtime::RuntimeSource::System, None)
                .await,
            Err(AdbError::OperationInProgress)
        ));
        drop(lifecycle);
    }

    #[tokio::test]
    async fn runtime_activation_succeeds_without_server_and_preserves_server_snapshot() {
        for (name, lifecycle, status) in [
            (
                "not-listening",
                LifecycleState::NotListening,
                ServerStatusKind::NotListening,
            ),
            (
                "invalid-endpoint",
                LifecycleState::InvalidConfiguration,
                ServerStatusKind::InvalidConfiguration,
            ),
        ] {
            let (supervisor, root) = runtime_selection_fixture(name);
            let executable = root
                .join("bin")
                .join(if cfg!(windows) { "adb.exe" } else { "adb" });
            supervisor.publish(
                lifecycle,
                Some(mock_status(status)),
                Some("synthetic".into()),
            );
            let before = supervisor.snapshot();
            let selected = supervisor
                .select_runtime_candidate(
                    super::super::runtime::RuntimeSource::Custom,
                    Some(executable.clone()),
                    Some(executable),
                )
                .await
                .unwrap();
            assert!(selected.available);
            assert_eq!(
                supervisor.runtime_manager().snapshot().source,
                super::super::runtime::RuntimeSource::Custom
            );
            let after = supervisor.snapshot();
            assert_eq!(after.revision, before.revision);
            assert_eq!(after.lifecycle, before.lifecycle);
            assert_eq!(after.status.as_ref().unwrap().status, status);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn independent_read_admissions_can_overlap() {
        let admission = std::sync::Arc::new(RwLock::new(()));
        let first = admission.clone().try_read_owned().unwrap();
        let second = admission.clone().try_read_owned().unwrap();
        drop((first, second));
    }

    #[tokio::test]
    async fn restart_aborts_after_uncertain_shutdown_and_reports_partial_start_failure() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let started = std::sync::Arc::new(AtomicBool::new(false));
        let start_flag = started.clone();
        let uncertain = coordinated_restart(
            || async { Err::<(), _>(AdbError::Timeout) },
            || async move {
                start_flag.store(true, Ordering::SeqCst);
                Ok::<_, AdbError>(())
            },
        )
        .await;
        assert!(matches!(
            uncertain,
            Err(RestartFailure::Shutdown(AdbError::Timeout))
        ));
        assert!(!started.load(Ordering::SeqCst));

        let restarted = coordinated_restart(
            || async { Ok::<_, AdbError>(()) },
            || async { Ok::<_, AdbError>("started") },
        )
        .await;
        assert!(matches!(restarted, Ok("started")));

        let partial = coordinated_restart(
            || async { Ok::<_, AdbError>(()) },
            || async { Err::<(), _>(AdbError::NotFound) },
        )
        .await;
        assert!(matches!(
            partial,
            Err(RestartFailure::StartupAfterShutdown(AdbError::NotFound))
        ));
    }

    #[tokio::test]
    async fn shutdown_request_uses_direct_protocol_and_has_a_deadline() {
        let (client, mut server) = duplex(64);
        let success = tokio::spawn(async move {
            let mut request = [0u8; 13];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"0009host:kill");
            server.write_all(b"OKAY").await.unwrap();
        });
        let result = bounded_shutdown_request(
            || async { Ok::<_, AdbError>(client) },
            Duration::from_secs(1),
        )
        .await;
        success.await.unwrap();
        assert!(result.is_ok());

        let (client, _server) = duplex(64);
        let result = bounded_shutdown_request(
            || async { Ok::<_, AdbError>(client) },
            Duration::from_millis(10),
        )
        .await;
        assert!(matches!(result, Err(AdbError::Timeout)));
    }

    #[tokio::test]
    async fn shutdown_verification_accepts_server_exit_after_lost_response() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let reaped = std::sync::Arc::new(AtomicUsize::new(0));
        let reaped_call = reaped.clone();
        let outcome = confirm_shutdown(
            || async { Err::<(), _>(AdbError::ConnectionFailed) },
            || async { true },
            || async move {
                reaped_call.fetch_add(1, Ordering::SeqCst);
                true
            },
        )
        .await;
        assert!(outcome.is_ok());
        assert_eq!(reaped.load(Ordering::SeqCst), 1);

        let outcome = confirm_shutdown(
            || async { Ok::<_, AdbError>(()) },
            || async { false },
            || async { panic!("must not claim process cleanup before endpoint absence") },
        )
        .await;
        assert!(matches!(outcome, Err(AdbError::Timeout)));

        let outcome = confirm_shutdown(
            || async { Err::<(), _>(AdbError::Timeout) },
            || async { true },
            || async { false },
        )
        .await;
        assert!(matches!(outcome, Err(AdbError::Timeout)));
    }

    #[test]
    fn stop_requires_a_compatible_server_at_the_same_endpoint() {
        let endpoint = endpoint("127.0.0.1", 5037);
        assert!(
            require_compatible_endpoint(&mock_status(ServerStatusKind::Reachable), &endpoint)
                .is_ok()
        );
        assert!(matches!(
            require_compatible_endpoint(
                &mock_status(ServerStatusKind::InvalidProtocolResponse),
                &endpoint
            ),
            Err(AdbError::ServerUnavailable)
        ));
        let mut changed = mock_status(ServerStatusKind::Reachable);
        changed.endpoint = Some("127.0.0.1:5038".into());
        assert!(matches!(
            require_compatible_endpoint(&changed, &endpoint),
            Err(AdbError::InvalidConfiguration(_))
        ));
    }

    #[test]
    fn health_checks_are_suppressed_during_lifecycle_transitions() {
        let supervisor = ServerSupervisor::default();
        for state in [
            LifecycleState::Starting,
            LifecycleState::Stopping,
            LifecycleState::Restarting,
        ] {
            supervisor.publish(state, None, None);
            assert!(!supervisor.health_check_is_allowed());
        }
        supervisor.publish(
            LifecycleState::Running,
            Some(mock_status(ServerStatusKind::Reachable)),
            None,
        );
        assert!(supervisor.health_check_is_allowed());
    }

    #[test]
    fn stale_health_publication_cannot_overwrite_newer_lifecycle_snapshot() {
        let supervisor = ServerSupervisor::default();
        let observed = supervisor.snapshot().revision;
        supervisor.publish(LifecycleState::Stopping, None, None);
        let published = publish_snapshot(
            &supervisor.publication,
            &supervisor.state,
            &supervisor.revision,
            Some(observed),
            SnapshotUpdate {
                lifecycle: LifecycleState::Running,
                status: Some(mock_status(ServerStatusKind::Reachable)),
                reason: None,
                last_failure: None,
            },
        );
        assert!(!published);
        assert_eq!(supervisor.snapshot().lifecycle, LifecycleState::Stopping);
    }
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::net::TcpListener;

    fn endpoint(host: &str, port: u16) -> ServerEndpoint {
        ServerEndpoint {
            host: host.into(),
            port,
        }
    }

    #[test]
    fn endpoint_precedence_prefers_adb_server_socket() {
        assert_eq!(
            resolve_endpoint_from(
                Some("tcp:127.0.0.1:6000"),
                Some("remote.example"),
                Some("bad")
            )
            .unwrap(),
            endpoint("127.0.0.1", 6000)
        );
    }

    #[test]
    fn resolves_address_port_and_default() {
        assert_eq!(
            resolve_endpoint_from(None, Some("::1"), Some("5038")).unwrap(),
            endpoint("::1", 5038)
        );
        assert_eq!(
            resolve_endpoint_from(None, None, None).unwrap(),
            endpoint("127.0.0.1", 5037)
        );
    }

    #[test]
    fn default_ipv4_connection_endpoint_has_port_only_listener_spec() {
        let endpoint = resolve_endpoint_from(None, None, None).unwrap();
        assert_eq!(endpoint.display(), "127.0.0.1:5037");
        assert_eq!(endpoint.listener_spec().unwrap(), "tcp:5037");
    }

    #[test]
    fn custom_loopback_port_uses_port_only_listener_spec() {
        let endpoint = resolve_endpoint_from(None, Some("127.0.0.1"), Some("6042")).unwrap();
        assert_eq!(endpoint.display(), "127.0.0.1:6042");
        assert_eq!(endpoint.listener_spec().unwrap(), "tcp:6042");
    }

    #[test]
    fn localhost_and_ipv6_listener_specs_preserve_the_requested_loopback_family() {
        let hostname = resolve_endpoint_from(Some("tcp:localhost:6043"), None, None).unwrap();
        assert_eq!(hostname.listener_spec().unwrap(), "tcp:localhost:6043");

        let ipv6 = resolve_endpoint_from(Some("tcp:[::1]:6044"), None, None).unwrap();
        assert_eq!(ipv6.display(), "[::1]:6044");
        assert_eq!(ipv6.listener_spec().unwrap(), "tcp:[::1]:6044");
    }

    #[test]
    fn unsupported_ipv4_loopback_listener_is_rejected_without_substitution() {
        let endpoint = resolve_endpoint_from(None, Some("127.0.0.2"), Some("6045")).unwrap();
        let error = endpoint.listener_spec().unwrap_err();
        assert!(matches!(error, AdbError::InvalidConfiguration(_)));
        assert!(error.to_string().contains("127.0.0.1, localhost, or ::1"));
    }

    #[test]
    fn supports_adb_tcp_socket_spec_forms() {
        for (spec, expected) in [
            ("tcp:5039", endpoint("127.0.0.1", 5039)),
            ("tcp:localhost:5040", endpoint("localhost", 5040)),
            ("tcp:127.0.0.1:5041", endpoint("127.0.0.1", 5041)),
            ("tcp:[::1]:5042", endpoint("::1", 5042)),
        ] {
            assert_eq!(
                resolve_endpoint_from(Some(spec), None, None).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn rejects_remote_and_unsupported_endpoint_forms() {
        for spec in [
            "tcp:192.0.2.1:5037",
            "tcp:example.invalid:5037",
            "localabstract:adb",
            "localfilesystem:/tmp/adb.sock",
            "npipe:////./pipe/adb",
            "tcp:[2001:db8::1]:5037",
            "tcp:localhost:0",
            "tcp:localhost:65536",
            "tcp:localhost:abc",
        ] {
            assert!(matches!(
                resolve_endpoint_from(Some(spec), None, None),
                Err(AdbError::InvalidConfiguration(_))
            ));
        }
    }

    #[test]
    fn invalid_high_precedence_value_does_not_fall_back() {
        assert!(matches!(
            resolve_endpoint_from(Some("npipe:adb"), Some("127.0.0.1"), Some("5037")),
            Err(AdbError::InvalidConfiguration(_))
        ));
        assert!(matches!(
            resolve_endpoint_from(None, Some("192.0.2.1"), Some("5037")),
            Err(AdbError::InvalidConfiguration(_))
        ));
        assert!(matches!(
            resolve_endpoint_from(None, Some("localhost"), Some("")),
            Err(AdbError::InvalidConfiguration(_))
        ));
    }

    #[test]
    fn localhost_results_must_all_be_loopback() {
        let loopback = [
            SocketAddr::from((Ipv4Addr::LOCALHOST, 5037)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, 5037)),
        ];
        assert!(validate_resolved_addresses(&loopback).is_ok());

        let mixed = [
            SocketAddr::from((Ipv4Addr::LOCALHOST, 5037)),
            SocketAddr::from(([192, 0, 2, 1], 5037)),
        ];
        assert!(matches!(
            validate_resolved_addresses(&mixed),
            Err(AdbError::InvalidConfiguration(_))
        ));
        assert!(matches!(
            validate_resolved_addresses(&[]),
            Err(AdbError::InvalidConfiguration(_))
        ));
    }

    #[tokio::test]
    async fn parses_server_protocol_version_from_fragmented_response() {
        let (mut client, mut server) = duplex(32);
        let mock = tokio::spawn(async move {
            assert_eq!(read_frame(&mut server).await.unwrap(), b"host:version");
            for part in [b"OK".as_slice(), b"AY", b"00", b"04", b"0029"] {
                server.write_all(part).await.unwrap();
            }
        });

        assert_eq!(read_server_version(&mut client).await.unwrap(), 41);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_malformed_server_protocol_version() {
        let (mut client, mut server) = duplex(32);
        let mock = tokio::spawn(async move {
            assert_eq!(read_frame(&mut server).await.unwrap(), b"host:version");
            server.write_all(b"OKAY0004xx29").await.unwrap();
        });
        let error = read_server_version(&mut client).await.unwrap_err();
        assert!(matches!(error, AdbError::InvalidResponse(_)));
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn discovery_compatibility_uses_service_status_without_reading_snapshot() {
        let (mut client, mut server) = duplex(64);
        let mock = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut server).await.unwrap(),
                b"host:track-devices-l"
            );
            server.write_all(b"OKAY").await.unwrap();
            server.write_all(b"0000").await.unwrap();
        });

        probe_discovery_service(&mut client).await.unwrap();
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn discovery_service_rejection_means_unsupported_not_unreachable() {
        let (mut client, mut server) = duplex(64);
        let mock = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut server).await.unwrap(),
                b"host:track-devices-l"
            );
            server.write_all(b"FAIL0010synthetic reject").await.unwrap();
        });

        assert!(matches!(
            probe_discovery_service(&mut client).await,
            Err(AdbError::ServiceRejected)
        ));
        mock.await.unwrap();
    }

    #[test]
    fn status_serializes_independently_from_executable_information() {
        let status = ServerStatus {
            status: ServerStatusKind::Reachable,
            endpoint: Some("127.0.0.1:5037".into()),
            server_protocol_version: Some(41),
            discovery_supported: Some(true),
            error: None,
            checked_runtime_protocol_version: None,
            compatibility_verified: false,
            compatibility_mismatch: false,
        };
        let value = serde_json::to_value(status).unwrap();
        assert_eq!(value["status"], "reachable");
        assert_eq!(value["endpoint"], "127.0.0.1:5037");
        assert_eq!(value["serverProtocolVersion"], 41);
        assert_eq!(value["discoverySupported"], true);
    }

    #[test]
    fn accepted_tcp_connection_is_not_misreported_as_not_listening() {
        assert_eq!(
            classify_status_error(&AdbError::ServerUnavailable, true),
            ServerStatusKind::ConnectionFailed
        );
        assert_eq!(
            classify_status_error(&AdbError::ServerUnavailable, false),
            ServerStatusKind::NotListening
        );
        assert_eq!(
            classify_status_error(&AdbError::InvalidResponse("mock".into()), true),
            ServerStatusKind::InvalidProtocolResponse
        );
    }

    #[tokio::test]
    async fn status_protocol_reads_have_bounded_deadlines() {
        let (mut client, _server) = duplex(32);
        let result = timeout(Duration::from_millis(20), read_server_version(&mut client)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn tcp_connection_refusal_maps_to_server_unavailable() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let host = address.ip().to_string();
        let port = address.port().to_string();
        let endpoint = resolve_endpoint_from(None, Some(&host), Some(&port)).unwrap();

        assert!(matches!(
            connect(&endpoint).await,
            Err(AdbError::ServerUnavailable)
        ));
    }
}
