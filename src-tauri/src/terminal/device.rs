use std::sync::Arc;

use serde::Serialize;
use thiserror::Error;
use tokio::sync::watch;

use crate::adb::{
    connectivity::ConnectivityOperationGate,
    error::AdbError,
    port_mapping::{
        self, MappingAvailability, MappingDirection, MappingMutationCompletion,
        MappingOperationOutcome, PortMappingSnapshot, ValidatedDeviceIdentity,
    },
    server::{LifecycleState, ServerSnapshot, ServerStatusKind, ServerSupervisor},
    supervisor::{TrackerSnapshot, TrackerStatus, TrackerSupervisor},
};

use super::{
    BoundedOutputWriter, ExecutionOutcome, MappingInvalidationEmitter, OutputBuffer, OutputChannel,
    Session, SessionId, SessionKind, TerminalError, TerminalManager,
};

mod shell;
pub(super) use shell::interactive::{InteractiveShellControl, InteractiveShellError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceAdbOperation {
    GetState,
    ForwardList,
    ReverseList,
    GetProp,
    WindowSize,
    Logcat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DeviceInvalidationReason {
    DeviceRemoved,
    TransportChanged,
    AuthorizationLost,
    DeviceNotReady,
    AmbiguousIdentity,
    DeviceContinuityLost,
    TrackerContinuityLost,
    ServerRestarted,
    ServerContinuityLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DeviceAvailabilityReason {
    TrackerUnavailable,
    ServerUnavailable,
    ServerIncompatible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state", content = "reason")]
pub enum DeviceBindingStatus {
    Valid,
    TemporarilyUnavailable(DeviceAvailabilityReason),
    Invalidated(DeviceInvalidationReason),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceBindingSnapshot {
    pub serial: String,
    pub transport_id: u32,
    pub status: DeviceBindingStatus,
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "details")]
pub enum DeviceBindingError {
    #[error("The ADB server is unavailable")]
    ServerUnavailable,
    #[error("Another ADB operation or lifecycle change is in progress")]
    OperationInProgress,
    #[error("The device tracker has no current authoritative snapshot")]
    TrackerUnavailable,
    #[error("The requested device identity is missing, ambiguous, or not authorized")]
    InvalidTarget,
    #[error("The requested device serial is not present in the current tracker snapshot")]
    TargetNotFound,
    #[error("The requested device serial identifies multiple tracker entries")]
    TargetAmbiguous,
    #[error("The requested device is unauthorized")]
    TargetUnauthorized,
    #[error("The requested device is not currently available")]
    TargetUnavailable,
    #[error("The device binding is temporarily unavailable: {0:?}")]
    TemporarilyUnavailable(DeviceAvailabilityReason),
    #[error("The device binding has been permanently invalidated: {0:?}")]
    Invalidated(DeviceInvalidationReason),
}

#[derive(Clone)]
pub(super) struct DeviceBinding {
    serial: String,
    transport_id: u32,
    server_generation: u64,
    tracker_generation: u64,
    device_generation: u64,
    server: Arc<ServerSupervisor>,
    tracker: Arc<TrackerSupervisor>,
    connectivity_gate: ConnectivityOperationGate,
    status: watch::Sender<DeviceBindingStatus>,
}

pub(super) enum BindingCheck {
    Valid(Box<TrackerSnapshot>),
    TemporarilyUnavailable(DeviceAvailabilityReason),
    Invalidated(DeviceInvalidationReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeviceExecutionContext {
    BoundConsole,
    GlobalTargeted,
}

impl DeviceBinding {
    pub(super) fn transport_id(&self) -> u32 {
        self.transport_id
    }

    pub(super) fn matches_target(&self, serial: &str, transport_id: u32) -> bool {
        self.serial == serial && self.transport_id == transport_id
    }

    pub(super) fn same_target(&self, other: &Self) -> bool {
        self.matches_target(&other.serial, other.transport_id)
    }

    pub(super) fn same_identity(&self, other: &Self) -> bool {
        self.serial == other.serial
            && self.transport_id == other.transport_id
            && self.server_generation == other.server_generation
            && self.tracker_generation == other.tracker_generation
            && self.device_generation == other.device_generation
    }

    fn snapshot(&self) -> DeviceBindingSnapshot {
        DeviceBindingSnapshot {
            serial: self.serial.clone(),
            transport_id: self.transport_id,
            status: *self.status.borrow(),
        }
    }

    fn set_invalidated(&self, reason: DeviceInvalidationReason) {
        self.status
            .send_replace(DeviceBindingStatus::Invalidated(reason));
    }

    fn set_temporary(&self, reason: DeviceAvailabilityReason) {
        if !matches!(*self.status.borrow(), DeviceBindingStatus::Invalidated(_)) {
            self.status
                .send_replace(DeviceBindingStatus::TemporarilyUnavailable(reason));
        }
    }

    fn set_valid(&self) {
        if !matches!(*self.status.borrow(), DeviceBindingStatus::Invalidated(_)) {
            self.status.send_replace(DeviceBindingStatus::Valid);
        }
    }
}

/// Creates an execution-scoped immutable binding from the current authoritative
/// device snapshot. The global terminal session itself remains unbound.
pub(super) async fn create_execution_binding(
    serial: &str,
    server: Arc<ServerSupervisor>,
    tracker: Arc<TrackerSupervisor>,
    connectivity_gate: ConnectivityOperationGate,
) -> Result<DeviceBinding, TerminalError> {
    let admission = server.admit().await.map_err(map_admission_error)?;
    let first_server = server.snapshot();
    let first_tracker = tracker.snapshot();
    let identity = validate_target(
        serial,
        find_unique_transport(serial, &first_tracker)?,
        &first_tracker,
    )?;
    let server_generation = first_server.continuity_generation;
    let tracker_generation = first_tracker.continuity_generation;
    let device_generation = first_tracker
        .device_generations
        .get(serial)
        .map(|token| token.generation)
        .ok_or(DeviceBindingError::InvalidTarget)?;

    let latest_server = server.snapshot();
    let latest_tracker = tracker.snapshot();
    if latest_server.continuity_generation != server_generation
        || latest_tracker.continuity_generation != tracker_generation
        || latest_tracker
            .device_generations
            .get(serial)
            .map(|token| token.generation)
            != Some(device_generation)
    {
        return Err(DeviceBindingError::InvalidTarget.into());
    }
    validate_target(&identity.serial, identity.transport_id, &latest_tracker)?;

    let (status, _) = watch::channel(DeviceBindingStatus::Valid);
    let binding = DeviceBinding {
        serial: identity.serial,
        transport_id: identity.transport_id,
        server_generation,
        tracker_generation,
        device_generation,
        server,
        tracker,
        connectivity_gate,
        status,
    };
    match refresh_binding(&binding) {
        BindingCheck::Valid(_) => {}
        BindingCheck::TemporarilyUnavailable(reason) => {
            return Err(DeviceBindingError::TemporarilyUnavailable(reason).into());
        }
        BindingCheck::Invalidated(reason) => {
            return Err(DeviceBindingError::Invalidated(reason).into());
        }
    }
    drop(admission);
    Ok(binding)
}

fn find_unique_transport(
    serial: &str,
    tracker: &TrackerSnapshot,
) -> Result<u32, DeviceBindingError> {
    if !tracker.initialized || tracker.status != TrackerStatus::Running {
        return Err(DeviceBindingError::TrackerUnavailable);
    }
    let matching: Vec<_> = tracker
        .devices
        .iter()
        .filter(|device| device.serial == serial)
        .collect();
    let device = match matching.as_slice() {
        [] => return Err(DeviceBindingError::TargetNotFound),
        [device] => *device,
        _ => return Err(DeviceBindingError::TargetAmbiguous),
    };
    if device.state.eq_ignore_ascii_case("unauthorized")
        || device.state.eq_ignore_ascii_case("no permissions")
    {
        return Err(DeviceBindingError::TargetUnauthorized);
    }
    if !device.state.eq_ignore_ascii_case("device") {
        return Err(DeviceBindingError::TargetUnavailable);
    }
    device
        .transport_id
        .ok_or(DeviceBindingError::TargetUnavailable)
}

/// Acquires the application's shared mutation gate after the caller has acquired
/// server admission, then revalidates the immutable binding while holding it.
pub(super) async fn acquire_mapping_mutation_gate(
    binding: &DeviceBinding,
) -> Result<(tokio::sync::OwnedMutexGuard<()>, TrackerSnapshot), DeviceBindingError> {
    let gate = binding
        .connectivity_gate
        .acquire()
        .await
        .map_err(|error| match error {
            AdbError::OperationInProgress => DeviceBindingError::OperationInProgress,
            _ => DeviceBindingError::OperationInProgress,
        })?;
    match refresh_binding(binding) {
        BindingCheck::Valid(snapshot) => {
            validate_target(&binding.serial, binding.transport_id, &snapshot)?;
            Ok((gate, *snapshot))
        }
        BindingCheck::TemporarilyUnavailable(reason) => {
            Err(DeviceBindingError::TemporarilyUnavailable(reason))
        }
        BindingCheck::Invalidated(reason) => Err(DeviceBindingError::Invalidated(reason)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MappingMutationRequest {
    CreateForward { local_port: u16, remote_port: u16 },
    CreateReverse { device_port: u16, host_port: u16 },
    RemoveForward { source_port: u16 },
    RemoveReverse { source_port: u16 },
}

/// Shared worker entry point. Its caller owns ServerSupervisor admission before
/// entering; this acquires the same GUI mutation gate and retains it through settlement.
pub(super) async fn execute_mapping_mutation(
    binding: &DeviceBinding,
    request: MappingMutationRequest,
    tracker: &TrackerSnapshot,
    control: &port_mapping::MappingSubmissionControl,
) -> Result<port_mapping::MappingMutationCompletion, AdbError> {
    if control.is_cancelled_before_submission() {
        return Ok(port_mapping::MappingMutationCompletion::CancelledBeforeSubmission);
    }
    let (_gate, current) = acquire_mapping_mutation_gate(binding)
        .await
        .map_err(|_| AdbError::InvalidDeviceIdentity)?;
    // Revalidate the caller snapshot against the current exact tracker identity.
    validate_target(&binding.serial, binding.transport_id, tracker)
        .map_err(|_| AdbError::InvalidDeviceIdentity)?;
    validate_target(&binding.serial, binding.transport_id, &current)
        .map_err(|_| AdbError::InvalidDeviceIdentity)?;
    match request {
        MappingMutationRequest::CreateForward {
            local_port,
            remote_port,
        } => {
            port_mapping::create_forward_with_control(
                &binding.serial,
                binding.transport_id,
                &local_port.to_string(),
                &remote_port.to_string(),
                &current,
                control,
            )
            .await
        }
        MappingMutationRequest::CreateReverse {
            device_port,
            host_port,
        } => {
            port_mapping::create_reverse_with_control(
                &binding.serial,
                binding.transport_id,
                &device_port.to_string(),
                &host_port.to_string(),
                &current,
                control,
            )
            .await
        }
        MappingMutationRequest::RemoveForward { source_port } => {
            port_mapping::remove_tcp_source_with_control(
                MappingDirection::Forward,
                &binding.serial,
                binding.transport_id,
                source_port,
                &current,
                control,
            )
            .await
        }
        MappingMutationRequest::RemoveReverse { source_port } => {
            port_mapping::remove_tcp_source_with_control(
                MappingDirection::Reverse,
                &binding.serial,
                binding.transport_id,
                source_port,
                &current,
                control,
            )
            .await
        }
    }
}

pub(super) fn binding_snapshot(binding: &DeviceBinding) -> DeviceBindingSnapshot {
    binding.snapshot()
}

pub(super) fn reconcile_session(session: &mut Session) -> bool {
    if let Some(binding) = session.binding.as_ref() {
        let before = *binding.status.borrow();
        let _ = refresh_binding(binding);
        return before != *binding.status.borrow();
    }
    false
}

pub(super) fn refresh_binding(binding: &DeviceBinding) -> BindingCheck {
    if let DeviceBindingStatus::Invalidated(reason) = *binding.status.borrow() {
        return BindingCheck::Invalidated(reason);
    }

    let server = binding.server.snapshot();
    if matches!(
        server.lifecycle,
        LifecycleState::Stopping | LifecycleState::Restarting
    ) {
        return invalidate(binding, DeviceInvalidationReason::ServerRestarted);
    }
    if !server_is_usable(&server) {
        let reason = if server.lifecycle == LifecycleState::Incompatible
            || server
                .status
                .as_ref()
                .is_some_and(|status| status.compatibility_mismatch)
        {
            DeviceAvailabilityReason::ServerIncompatible
        } else {
            DeviceAvailabilityReason::ServerUnavailable
        };
        binding.set_temporary(reason);
        return BindingCheck::TemporarilyUnavailable(reason);
    }

    let tracker = binding.tracker.snapshot();
    if tracker.status != TrackerStatus::Running || !tracker.initialized {
        binding.set_temporary(DeviceAvailabilityReason::TrackerUnavailable);
        return BindingCheck::TemporarilyUnavailable(DeviceAvailabilityReason::TrackerUnavailable);
    }

    if server.continuity_generation != binding.server_generation {
        return invalidate(binding, DeviceInvalidationReason::ServerContinuityLost);
    }
    if tracker.continuity_generation != binding.tracker_generation {
        return invalidate(binding, DeviceInvalidationReason::TrackerContinuityLost);
    }

    let serial_matches: Vec<_> = tracker
        .devices
        .iter()
        .filter(|device| device.serial == binding.serial)
        .collect();
    let device = match serial_matches.as_slice() {
        [] => return invalidate(binding, DeviceInvalidationReason::DeviceRemoved),
        [device] => *device,
        _ => return invalidate(binding, DeviceInvalidationReason::AmbiguousIdentity),
    };
    if device.transport_id != Some(binding.transport_id) {
        return invalidate(binding, DeviceInvalidationReason::TransportChanged);
    }
    if tracker
        .devices
        .iter()
        .filter(|candidate| candidate.transport_id == Some(binding.transport_id))
        .count()
        != 1
    {
        return invalidate(binding, DeviceInvalidationReason::AmbiguousIdentity);
    }
    if device.state == "unauthorized" || device.state == "no permissions" {
        return invalidate(binding, DeviceInvalidationReason::AuthorizationLost);
    }
    if device.state != "device" {
        return invalidate(binding, DeviceInvalidationReason::DeviceNotReady);
    }
    if tracker
        .device_generations
        .get(&binding.serial)
        .map(|token| token.generation)
        != Some(binding.device_generation)
    {
        return invalidate(binding, DeviceInvalidationReason::DeviceContinuityLost);
    }

    binding.set_valid();
    BindingCheck::Valid(Box::new(tracker))
}

pub(super) async fn run_android_shell(
    binding: DeviceBinding,
    rows: u16,
    columns: u16,
    mut activation: watch::Receiver<bool>,
    control_tx: watch::Sender<Option<InteractiveShellControl>>,
    output: Arc<OutputBuffer>,
    mut cancel: watch::Receiver<bool>,
) -> ExecutionOutcome {
    use shell::interactive::InteractiveShellWorker;

    while !*activation.borrow() {
        tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                return ExecutionOutcome::Cancelled;
            }
            changed = activation.changed() => {
                if changed.is_err() {
                    return ExecutionOutcome::OutputDeliveryFailed;
                }
            }
        }
    }
    if *cancel.borrow() {
        return ExecutionOutcome::Cancelled;
    }
    let mut server_watch = binding.server.subscribe();
    let mut tracker_watch = binding.tracker.subscribe();
    let mut output_closed = output.closed.subscribe();
    let admission = match binding.server.admit().await {
        Ok(admission) => admission,
        Err(_) => return ExecutionOutcome::ServerAdmissionFailed,
    };
    if !matches!(refresh_binding(&binding), BindingCheck::Valid(_)) {
        drop(admission);
        return binding_outcome(&binding);
    }
    let endpoint = match crate::adb::server::resolve_endpoint() {
        Ok(endpoint) => endpoint,
        Err(_) => {
            drop(admission);
            return ExecutionOutcome::ConnectionFailed;
        }
    };
    if binding
        .server
        .correlation_context()
        .is_none_or(|context| context.endpoint != endpoint.display())
    {
        drop(admission);
        return ExecutionOutcome::ServerUnavailable;
    }

    let (setup_cancel_tx, setup_cancel_rx) = watch::channel(false);
    let setup = InteractiveShellWorker::connect(
        &endpoint,
        binding.transport_id,
        rows,
        columns,
        setup_cancel_rx,
    );
    tokio::pin!(setup);
    let worker = loop {
        tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                setup_cancel_tx.send_replace(true);
                drop(admission);
                return ExecutionOutcome::Cancelled;
            }
            changed = output_closed.changed() => {
                let _ = changed;
                setup_cancel_tx.send_replace(true);
                drop(admission);
                return ExecutionOutcome::OutputDeliveryFailed;
            }
            changed = tracker_watch.changed() => {
                if changed.is_err() {
                    setup_cancel_tx.send_replace(true);
                    drop(admission);
                    return ExecutionOutcome::TrackerUnavailable;
                }
                if !matches!(refresh_binding(&binding), BindingCheck::Valid(_)) {
                    setup_cancel_tx.send_replace(true);
                    drop(admission);
                    return binding_outcome(&binding);
                }
            }
            changed = server_watch.changed() => {
                if changed.is_err() {
                    setup_cancel_tx.send_replace(true);
                    drop(admission);
                    return ExecutionOutcome::ServerUnavailable;
                }
                if !matches!(refresh_binding(&binding), BindingCheck::Valid(_)) {
                    setup_cancel_tx.send_replace(true);
                    drop(admission);
                    return binding_outcome(&binding);
                }
            }
            result = &mut setup => {
                match result {
                    Ok(worker) => break worker,
                    Err(error) => {
                        drop(admission);
                        return interactive_error_outcome(error);
                    }
                }
            }
        }
    };
    drop(admission);
    run_connected_android_shell(
        worker,
        control_tx,
        AndroidShellRunContext {
            binding,
            output,
            cancel,
            server_watch,
            tracker_watch,
            output_closed,
        },
    )
    .await
}

async fn run_connected_android_shell(
    mut worker: shell::interactive::InteractiveShellWorker,
    control_tx: watch::Sender<Option<InteractiveShellControl>>,
    context: AndroidShellRunContext,
) -> ExecutionOutcome {
    use shell::interactive::InteractiveShellEnd;

    let AndroidShellRunContext {
        binding,
        output,
        mut cancel,
        mut server_watch,
        mut tracker_watch,
        mut output_closed,
    } = context;

    if !matches!(refresh_binding(&binding), BindingCheck::Valid(_)) {
        worker.cancel();
        let _ = worker.wait().await;
        return binding_outcome(&binding);
    }
    control_tx.send_replace(Some(worker.control()));

    loop {
        tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                return settle_android_shell_worker(&mut worker, ExecutionOutcome::Cancelled).await;
            }
            changed = output_closed.changed() => {
                let _ = changed;
                return settle_android_shell_worker(
                    &mut worker,
                    ExecutionOutcome::OutputDeliveryFailed,
                )
                .await;
            }
            changed = tracker_watch.changed() => {
                if changed.is_err() || !matches!(refresh_binding(&binding), BindingCheck::Valid(_)) {
                    let outcome = binding_outcome(&binding);
                    return settle_android_shell_worker(&mut worker, outcome).await;
                }
            }
            changed = server_watch.changed() => {
                if changed.is_err() {
                    return settle_android_shell_worker(
                        &mut worker,
                        ExecutionOutcome::ServerUnavailable,
                    )
                    .await;
                }
                if !matches!(refresh_binding(&binding), BindingCheck::Valid(_)) {
                    let outcome = binding_outcome(&binding);
                    return settle_android_shell_worker(&mut worker, outcome).await;
                }
            }
            event = worker.recv() => {
                match event {
                    Some(shell::interactive::InteractiveShellOutput::Stdout(bytes)
                        | shell::interactive::InteractiveShellOutput::Stderr(bytes)) => {
                        let mut offset = 0;
                        while offset < bytes.len() {
                            let end = (offset + super::MAX_OUTPUT_CHUNK).min(bytes.len());
                            let chunk = bytes[offset..end].to_vec();
                            if let Err(outcome) = push_android_shell_chunk(
                                output.clone(),
                                chunk,
                                &binding,
                                &mut server_watch,
                                &mut tracker_watch,
                                &mut cancel,
                                &mut output_closed,
                            )
                            .await
                            {
                                return settle_android_shell_worker(&mut worker, outcome).await;
                            }
                            offset = end;
                        }
                    }
                    None => {
                        return match worker.wait().await {
                            InteractiveShellEnd::RemoteExit(code) => ExecutionOutcome::RemoteExitCode(code),
                            InteractiveShellEnd::Cancelled => ExecutionOutcome::Cancelled,
                            InteractiveShellEnd::Failed(error) => interactive_error_outcome(error),
                        };
                    }
                }
            }
        }
    }
}

struct AndroidShellRunContext {
    binding: DeviceBinding,
    output: Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
    server_watch: watch::Receiver<ServerSnapshot>,
    tracker_watch: watch::Receiver<TrackerSnapshot>,
    output_closed: watch::Receiver<bool>,
}

async fn settle_android_shell_worker(
    worker: &mut shell::interactive::InteractiveShellWorker,
    fallback: ExecutionOutcome,
) -> ExecutionOutcome {
    worker.cancel();
    match worker.wait().await {
        shell::interactive::InteractiveShellEnd::RemoteExit(code) => {
            ExecutionOutcome::RemoteExitCode(code)
        }
        shell::interactive::InteractiveShellEnd::Cancelled => fallback,
        shell::interactive::InteractiveShellEnd::Failed(error) => interactive_error_outcome(error),
    }
}

async fn push_android_shell_chunk(
    output: Arc<OutputBuffer>,
    bytes: Vec<u8>,
    binding: &DeviceBinding,
    server_watch: &mut watch::Receiver<ServerSnapshot>,
    tracker_watch: &mut watch::Receiver<TrackerSnapshot>,
    cancel: &mut watch::Receiver<bool>,
    output_closed: &mut watch::Receiver<bool>,
) -> Result<(), ExecutionOutcome> {
    let push = output.push(bytes, OutputChannel::Terminal, cancel.clone());
    tokio::pin!(push);
    loop {
        tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                return Err(ExecutionOutcome::Cancelled);
            }
            changed = output_closed.changed() => {
                let _ = changed;
                return Err(ExecutionOutcome::OutputDeliveryFailed);
            }
            changed = tracker_watch.changed() => {
                if changed.is_err() || !matches!(refresh_binding(binding), BindingCheck::Valid(_)) {
                    return Err(binding_outcome(binding));
                }
            }
            changed = server_watch.changed() => {
                if changed.is_err() {
                    return Err(ExecutionOutcome::ServerUnavailable);
                }
                if !matches!(refresh_binding(binding), BindingCheck::Valid(_)) {
                    return Err(binding_outcome(binding));
                }
            }
            result = &mut push => {
                return result.map_err(|_| ExecutionOutcome::OutputDeliveryFailed);
            }
        }
    }
}

fn binding_outcome(binding: &DeviceBinding) -> ExecutionOutcome {
    match *binding.status.borrow() {
        DeviceBindingStatus::Invalidated(_) => ExecutionOutcome::TargetInvalidated,
        DeviceBindingStatus::TemporarilyUnavailable(_) => {
            ExecutionOutcome::TargetTemporarilyUnavailable
        }
        DeviceBindingStatus::Valid => ExecutionOutcome::TrackerUnavailable,
    }
}

fn interactive_error_outcome(error: shell::interactive::InteractiveShellError) -> ExecutionOutcome {
    use shell::interactive::InteractiveShellError as Error;
    match error {
        Error::UnsupportedShellV2 => ExecutionOutcome::UnsupportedCapability,
        Error::CapabilityNegotiationFailed => ExecutionOutcome::CapabilityFailed,
        Error::TimedOut => ExecutionOutcome::TimedOut,
        Error::UnexpectedEof => ExecutionOutcome::MissingExitStatus,
        Error::MalformedFrame { .. } | Error::FrameTooLarge { .. } => {
            ExecutionOutcome::ProtocolFailed
        }
        Error::ServiceNegotiationFailed | Error::ConnectionFailed | Error::TransportFailure => {
            ExecutionOutcome::ConnectionFailed
        }
        Error::CancelledDuringSetup => ExecutionOutcome::Cancelled,
        Error::InvalidTransportId
        | Error::InvalidDimensions
        | Error::EmptyInput
        | Error::InputTooLarge
        | Error::InputQueueFull
        | Error::InputQueueClosed
        | Error::InputSequenceExhausted
        | Error::OutputReceiverClosed
        | Error::WorkerFailed => ExecutionOutcome::Failed,
    }
}

fn invalidate(binding: &DeviceBinding, reason: DeviceInvalidationReason) -> BindingCheck {
    binding.set_invalidated(reason);
    BindingCheck::Invalidated(reason)
}

impl TerminalManager {
    /// Creates a device console bound to the exact current serial and transport identity.
    pub async fn create_device_session(
        &self,
        serial: &str,
        transport_id: u32,
        server: Arc<ServerSupervisor>,
        tracker: Arc<TrackerSupervisor>,
    ) -> Result<SessionId, TerminalError> {
        if !self.accepting.load(std::sync::atomic::Ordering::Acquire) {
            return Err(TerminalError::ShuttingDown);
        }
        {
            let state = self.state.lock().await;
            if state.shutting_down || !self.accepting.load(std::sync::atomic::Ordering::Acquire) {
                return Err(TerminalError::ShuttingDown);
            }
            if state.sessions.len() >= super::MAX_SESSIONS {
                return Err(TerminalError::SessionLimit);
            }
        }

        let admission = server.admit().await.map_err(map_admission_error)?;
        let first_server = server.snapshot();
        let first_tracker = tracker.snapshot();
        let identity = validate_target(serial, transport_id, &first_tracker)?;
        let server_generation = first_server.continuity_generation;
        let tracker_generation = first_tracker.continuity_generation;
        let device_generation = first_tracker
            .device_generations
            .get(serial)
            .map(|token| token.generation)
            .ok_or(DeviceBindingError::InvalidTarget)?;

        let latest_server = server.snapshot();
        let latest_tracker = tracker.snapshot();
        if latest_server.continuity_generation != server_generation
            || latest_tracker.continuity_generation != tracker_generation
            || latest_tracker
                .device_generations
                .get(serial)
                .map(|token| token.generation)
                != Some(device_generation)
        {
            return Err(DeviceBindingError::InvalidTarget.into());
        }
        validate_target(serial, transport_id, &latest_tracker)?;

        let (status, _) = watch::channel(DeviceBindingStatus::Valid);
        let binding = DeviceBinding {
            serial: identity.serial,
            transport_id: identity.transport_id,
            server_generation,
            tracker_generation,
            device_generation,
            server,
            tracker,
            connectivity_gate: self.connectivity_gate.clone(),
            status,
        };
        let mut state = self.state.lock().await;
        let _gate = self
            .admission_gate
            .lock()
            .expect("terminal admission gate poisoned");
        if state.shutting_down || !self.accepting.load(std::sync::atomic::Ordering::Acquire) {
            return Err(TerminalError::ShuttingDown);
        }
        if state.sessions.len() >= super::MAX_SESSIONS {
            return Err(TerminalError::SessionLimit);
        }
        match refresh_binding(&binding) {
            BindingCheck::Valid(_) => {}
            BindingCheck::TemporarilyUnavailable(reason) => {
                return Err(DeviceBindingError::TemporarilyUnavailable(reason).into());
            }
            BindingCheck::Invalidated(reason) => {
                return Err(DeviceBindingError::Invalidated(reason).into());
            }
        }
        let id = SessionId(state.next_session);
        state.next_session = state
            .next_session
            .checked_add(1)
            .expect("session identity space exhausted");
        state.sessions.insert(
            id,
            Session {
                kind: SessionKind::DeviceAdbConsole,
                lifecycle: super::SessionLifecycle::Idle,
                execution: None,
                binding: Some(binding),
            },
        );
        self.note_metadata_changed();
        drop(admission);
        Ok(id)
    }

    /// Starts a read-only command against the session's immutable binding.
    pub async fn start_device_command(
        &self,
        id: SessionId,
        command: &str,
    ) -> Result<(super::ExecutionId, super::OutputStream), TerminalError> {
        if !self.accepting.load(std::sync::atomic::Ordering::Acquire) {
            return Err(TerminalError::ShuttingDown);
        }
        let parsed = super::parse_managed_adb_command(command)?;
        let binding = {
            let mut state = self.state.lock().await;
            if state.shutting_down || !self.accepting.load(std::sync::atomic::Ordering::Acquire) {
                return Err(TerminalError::ShuttingDown);
            }
            let session = state
                .sessions
                .get_mut(&id)
                .ok_or(TerminalError::InvalidSession)?;
            if session.kind != SessionKind::DeviceAdbConsole {
                return Err(TerminalError::WrongSessionScope);
            }
            let binding = session
                .binding
                .as_ref()
                .ok_or(TerminalError::WrongSessionScope)?;
            match refresh_binding(binding) {
                BindingCheck::Valid(_) => binding.clone(),
                BindingCheck::TemporarilyUnavailable(reason) => {
                    return Err(DeviceBindingError::TemporarilyUnavailable(reason).into());
                }
                BindingCheck::Invalidated(reason) => {
                    return Err(DeviceBindingError::Invalidated(reason).into());
                }
            }
        };
        match parsed {
            super::ManagedAdbOperation::Device(operation) => {
                self.start_work(id, super::ExecutionWork::DeviceAdb { operation, binding })
                    .await
            }
            super::ManagedAdbOperation::MappingMutation(request) => {
                self.start_work(
                    id,
                    super::ExecutionWork::DeviceMappingMutation { request, binding },
                )
                .await
            }
            super::ManagedAdbOperation::Global(_) => Err(TerminalError::WrongSessionScope),
        }
    }
}

fn validate_target(
    serial: &str,
    transport_id: u32,
    snapshot: &TrackerSnapshot,
) -> Result<ValidatedDeviceIdentity, DeviceBindingError> {
    port_mapping::validate_device_identity(serial, transport_id, snapshot)
        .map_err(|_| DeviceBindingError::InvalidTarget)
}

fn map_admission_error(error: AdbError) -> DeviceBindingError {
    match error {
        AdbError::OperationInProgress => DeviceBindingError::OperationInProgress,
        _ => DeviceBindingError::ServerUnavailable,
    }
}

fn contextual_binding_message(
    error: DeviceBindingError,
    context: DeviceExecutionContext,
) -> String {
    match (context, error) {
        (DeviceExecutionContext::GlobalTargeted, DeviceBindingError::Invalidated(_)) => {
            "The selected device connection changed or was lost. Check devices -l and choose its current serial.".into()
        }
        (
            DeviceExecutionContext::GlobalTargeted,
            DeviceBindingError::TemporarilyUnavailable(_),
        ) => "The selected device or ADB server is temporarily unavailable. Check devices -l and ADB status.".into(),
        (_, error) => error.to_string(),
    }
}

async fn contextual_outcome(
    outcome: ExecutionOutcome,
    context: DeviceExecutionContext,
    output: &Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
) -> ExecutionOutcome {
    if context == DeviceExecutionContext::GlobalTargeted {
        let message = match outcome {
            ExecutionOutcome::Invalidated => Some(
                "The selected device connection changed or was lost. Check devices -l and choose its current serial.",
            ),
            ExecutionOutcome::TemporarilyUnavailable => Some(
                "The selected device or ADB server is temporarily unavailable. Check devices -l and ADB status.",
            ),
            _ => None,
        };
        if let Some(message) = message {
            let mut writer = BoundedOutputWriter::new(output.clone(), cancel);
            let _ = writer.write_sanitized(&format!("{message}\n")).await;
            let _ = writer.flush().await;
            return match outcome {
                ExecutionOutcome::Invalidated => ExecutionOutcome::TargetInvalidated,
                ExecutionOutcome::TemporarilyUnavailable => {
                    ExecutionOutcome::TargetTemporarilyUnavailable
                }
                _ => outcome,
            };
        }
    }
    outcome
}

pub(super) async fn run_device_adb(
    operation: DeviceAdbOperation,
    binding: DeviceBinding,
    output: Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
    context: DeviceExecutionContext,
) -> ExecutionOutcome {
    let outcome = run_device_adb_inner(operation, binding, output, cancel, context).await;
    match (context, outcome) {
        (DeviceExecutionContext::GlobalTargeted, ExecutionOutcome::Invalidated) => {
            ExecutionOutcome::TargetInvalidated
        }
        (DeviceExecutionContext::GlobalTargeted, ExecutionOutcome::TemporarilyUnavailable) => {
            ExecutionOutcome::TargetTemporarilyUnavailable
        }
        (_, outcome) => outcome,
    }
}

async fn run_device_adb_inner(
    operation: DeviceAdbOperation,
    binding: DeviceBinding,
    output: Arc<OutputBuffer>,
    mut cancel: watch::Receiver<bool>,
    context: DeviceExecutionContext,
) -> ExecutionOutcome {
    if *cancel.borrow() {
        return ExecutionOutcome::Cancelled;
    }
    let mut server_watch = binding.server.subscribe();
    let mut tracker_watch = binding.tracker.subscribe();
    let mut output_closed = output.closed.subscribe();
    let admission = match binding.server.admit().await {
        Ok(admission) => admission,
        Err(error) => {
            return write_failure(
                &output,
                cancel,
                map_admission_error(error).to_string(),
                ExecutionOutcome::ServerAdmissionFailed,
            )
            .await;
        }
    };
    let initial_tracker = match refresh_binding(&binding) {
        BindingCheck::Valid(snapshot) => *snapshot,
        BindingCheck::TemporarilyUnavailable(reason) => {
            drop(admission);
            return write_failure(
                &output,
                cancel,
                contextual_binding_message(
                    DeviceBindingError::TemporarilyUnavailable(reason),
                    context,
                ),
                ExecutionOutcome::TemporarilyUnavailable,
            )
            .await;
        }
        BindingCheck::Invalidated(reason) => {
            drop(admission);
            return write_failure(
                &output,
                cancel,
                contextual_binding_message(DeviceBindingError::Invalidated(reason), context),
                ExecutionOutcome::Invalidated,
            )
            .await;
        }
    };

    let result = watch_device_operation(
        execute_device_operation(
            operation,
            &binding,
            &initial_tracker,
            &output,
            cancel.clone(),
        ),
        &binding,
        &mut server_watch,
        &mut tracker_watch,
        &mut cancel,
        &mut output_closed,
        None,
    )
    .await;
    drop(admission);

    let result = match result {
        WatchedOperation::Completed(result) => result,
        WatchedOperation::Cancelled => return ExecutionOutcome::Cancelled,
        WatchedOperation::DeliveryFailed => return ExecutionOutcome::OutputDeliveryFailed,
        WatchedOperation::TemporarilyUnavailable => {
            return write_failure(
                &output,
                cancel,
                contextual_binding_message(
                    DeviceBindingError::TemporarilyUnavailable(
                        DeviceAvailabilityReason::TrackerUnavailable,
                    ),
                    context,
                ),
                ExecutionOutcome::TemporarilyUnavailable,
            )
            .await;
        }
        WatchedOperation::Invalidated(reason) => {
            return write_failure(
                &output,
                cancel,
                contextual_binding_message(DeviceBindingError::Invalidated(reason), context),
                ExecutionOutcome::Invalidated,
            )
            .await;
        }
        WatchedOperation::Unavailable(message) => {
            return write_failure(
                &output,
                cancel,
                if context == DeviceExecutionContext::GlobalTargeted {
                    contextual_binding_message(
                        DeviceBindingError::TemporarilyUnavailable(
                            DeviceAvailabilityReason::TrackerUnavailable,
                        ),
                        context,
                    )
                } else {
                    message.into()
                },
                ExecutionOutcome::TemporarilyUnavailable,
            )
            .await;
        }
    };

    let current = refresh_binding(&binding);
    let valid_snapshot = match current {
        BindingCheck::Valid(snapshot) => *snapshot,
        BindingCheck::TemporarilyUnavailable(reason) => {
            return write_failure(
                &output,
                cancel,
                contextual_binding_message(
                    DeviceBindingError::TemporarilyUnavailable(reason),
                    context,
                ),
                ExecutionOutcome::TemporarilyUnavailable,
            )
            .await;
        }
        BindingCheck::Invalidated(reason) => {
            return write_failure(
                &output,
                cancel,
                contextual_binding_message(DeviceBindingError::Invalidated(reason), context),
                ExecutionOutcome::Invalidated,
            )
            .await;
        }
    };
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            if let Some(message) = error.safe_message() {
                return write_failure(&output, cancel, message.into(), error.outcome()).await;
            }
            return error.outcome();
        }
    };
    write_device_result(result, operation, &binding, &valid_snapshot, output, cancel).await
}

pub(super) async fn run_device_mapping_mutation(
    request: MappingMutationRequest,
    binding: DeviceBinding,
    control: port_mapping::MappingSubmissionControl,
    output: Arc<OutputBuffer>,
    mut cancel: watch::Receiver<bool>,
    invalidation_emitter: Option<MappingInvalidationEmitter>,
    context: DeviceExecutionContext,
) -> ExecutionOutcome {
    if *cancel.borrow() && !control.request_cancel() {
        return ExecutionOutcome::Cancelled;
    }
    let mut server_watch = binding.server.subscribe();
    let mut tracker_watch = binding.tracker.subscribe();
    let mut output_closed = output.closed.subscribe();
    let admission = match binding.server.admit().await {
        Ok(admission) => admission,
        Err(error) => {
            return match map_admission_error(error) {
                DeviceBindingError::OperationInProgress => ExecutionOutcome::OperationInProgress,
                _ => ExecutionOutcome::ServerAdmissionFailed,
            };
        }
    };
    match refresh_binding(&binding) {
        BindingCheck::Valid(_) => {}
        BindingCheck::Invalidated(_) => {
            drop(admission);
            return contextual_outcome(ExecutionOutcome::Invalidated, context, &output, cancel)
                .await;
        }
        BindingCheck::TemporarilyUnavailable(_) => {
            drop(admission);
            return contextual_outcome(
                ExecutionOutcome::TemporarilyUnavailable,
                context,
                &output,
                cancel,
            )
            .await;
        }
    }
    let tracker = binding.tracker.snapshot();
    let watched = watch_device_operation(
        execute_mapping_mutation(&binding, request, &tracker, &control),
        &binding,
        &mut server_watch,
        &mut tracker_watch,
        &mut cancel,
        &mut output_closed,
        Some(&control),
    )
    .await;
    // The operation future and shared gate have settled before releasing server admission.
    drop(admission);
    match watched {
        WatchedOperation::Completed(Ok(MappingMutationCompletion::Settled(result))) => {
            let outcome = ExecutionOutcome::MappingMutation {
                direction: result.direction,
                outcome: result.outcome,
            };
            if mapping_invalidation_required(result.outcome)
                && let Some(emit) = invalidation_emitter.as_ref()
            {
                let event = super::MappingInvalidationEvent {
                    serial: binding.serial.clone(),
                    transport_id: binding.transport_id,
                    direction: result.direction,
                };
                emit(event);
            }
            // Output is deliberately best-effort; it cannot replace operation settlement.
            if !*output.closed.borrow() {
                let mut writer = BoundedOutputWriter::new(output, cancel);
                let _ = writer
                    .write_sanitized(&format!("{}\n", result.message))
                    .await;
                let _ = writer.flush().await;
            }
            outcome
        }
        WatchedOperation::Completed(Ok(MappingMutationCompletion::CancelledBeforeSubmission))
        | WatchedOperation::Cancelled => ExecutionOutcome::Cancelled,
        WatchedOperation::Completed(Err(AdbError::OperationInProgress)) => {
            ExecutionOutcome::OperationInProgress
        }
        WatchedOperation::Completed(Err(_)) => ExecutionOutcome::Failed,
        WatchedOperation::DeliveryFailed => ExecutionOutcome::OutputDeliveryFailed,
        WatchedOperation::TemporarilyUnavailable | WatchedOperation::Unavailable(_) => {
            contextual_outcome(
                ExecutionOutcome::TemporarilyUnavailable,
                context,
                &output,
                cancel,
            )
            .await
        }
        WatchedOperation::Invalidated(_) => {
            contextual_outcome(ExecutionOutcome::Invalidated, context, &output, cancel).await
        }
    }
}

fn mapping_invalidation_required(outcome: MappingOperationOutcome) -> bool {
    matches!(
        outcome,
        MappingOperationOutcome::Created
            | MappingOperationOutcome::Removed
            | MappingOperationOutcome::Unconfirmed
    )
}

#[cfg(test)]
pub(super) async fn run_mapping_settlement_fixture(
    binding: DeviceBinding,
    control: port_mapping::MappingSubmissionControl,
    output: Arc<OutputBuffer>,
    mut cancel: watch::Receiver<bool>,
    preflight: tokio::sync::oneshot::Receiver<()>,
    submitted: tokio::sync::oneshot::Sender<()>,
    settlement: tokio::sync::oneshot::Receiver<ExecutionOutcome>,
) -> ExecutionOutcome {
    let mut server_watch = binding.server.subscribe();
    let mut tracker_watch = binding.tracker.subscribe();
    let mut output_closed = output.closed.subscribe();
    let admission = match binding.server.admit().await {
        Ok(admission) => admission,
        Err(_) => return ExecutionOutcome::ServerAdmissionFailed,
    };
    if !matches!(refresh_binding(&binding), BindingCheck::Valid(_)) {
        drop(admission);
        return ExecutionOutcome::Invalidated;
    }
    let (gate, _) = match acquire_mapping_mutation_gate(&binding).await {
        Ok(result) => result,
        Err(_) => return ExecutionOutcome::OperationInProgress,
    };
    let fixture_control = control.clone();
    let operation = async move {
        if preflight.await.is_err() {
            return Err(AdbError::OperationInProgress);
        }
        if !fixture_control.begin_test_submission() {
            return Ok(MappingMutationCompletion::CancelledBeforeSubmission);
        }
        let _gate = gate;
        let _ = submitted.send(());
        let result = settlement.await.unwrap_or(ExecutionOutcome::Failed);
        match result {
            ExecutionOutcome::MappingMutation { direction, outcome } => Ok(
                MappingMutationCompletion::Settled(port_mapping::MappingOperationResult {
                    direction,
                    outcome,
                    message: "synthetic settlement".into(),
                }),
            ),
            _ => Err(AdbError::ServiceRejected),
        }
    };
    let watched = watch_device_operation(
        operation,
        &binding,
        &mut server_watch,
        &mut tracker_watch,
        &mut cancel,
        &mut output_closed,
        Some(&control),
    )
    .await;
    drop(admission);
    match watched {
        WatchedOperation::Completed(Ok(MappingMutationCompletion::Settled(result))) => {
            ExecutionOutcome::MappingMutation {
                direction: result.direction,
                outcome: result.outcome,
            }
        }
        WatchedOperation::Completed(Ok(MappingMutationCompletion::CancelledBeforeSubmission))
        | WatchedOperation::Cancelled => ExecutionOutcome::Cancelled,
        WatchedOperation::DeliveryFailed => ExecutionOutcome::OutputDeliveryFailed,
        WatchedOperation::Invalidated(_) => ExecutionOutcome::Invalidated,
        WatchedOperation::TemporarilyUnavailable | WatchedOperation::Unavailable(_) => {
            ExecutionOutcome::TemporarilyUnavailable
        }
        WatchedOperation::Completed(Err(_)) => ExecutionOutcome::Failed,
    }
}

enum WatchedOperation<T> {
    Completed(T),
    Cancelled,
    DeliveryFailed,
    TemporarilyUnavailable,
    Invalidated(DeviceInvalidationReason),
    Unavailable(&'static str),
}

async fn watch_device_operation<F, T>(
    operation: F,
    binding: &DeviceBinding,
    server_watch: &mut watch::Receiver<ServerSnapshot>,
    tracker_watch: &mut watch::Receiver<TrackerSnapshot>,
    cancel: &mut watch::Receiver<bool>,
    output_closed: &mut watch::Receiver<bool>,
    mapping_control: Option<&port_mapping::MappingSubmissionControl>,
) -> WatchedOperation<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(operation);
    if *cancel.borrow() && !mapping_control.is_some_and(|control| control.request_cancel()) {
        return WatchedOperation::Cancelled;
    }
    if *output_closed.borrow() && !mapping_control.is_some_and(|control| control.request_cancel()) {
        return WatchedOperation::DeliveryFailed;
    }
    loop {
        tokio::select! {
            biased;
            changed = cancel.changed() => {
                let _ = changed;
                if mapping_control.is_some_and(|control| control.request_cancel()) { continue; }
                return WatchedOperation::Cancelled;
            }
            changed = output_closed.changed() => {
                let _ = changed;
                if mapping_control.is_some_and(|control| control.request_cancel()) { continue; }
                return WatchedOperation::DeliveryFailed;
            }
            result = &mut operation => return WatchedOperation::Completed(result),
            changed = tracker_watch.changed() => {
                if changed.is_err() {
                    return WatchedOperation::Unavailable("The device tracker is unavailable.");
                }
                match refresh_binding(binding) {
                    BindingCheck::Invalidated(reason) => {
                        if mapping_control.is_some_and(|control| control.request_cancel()) { continue; }
                        return WatchedOperation::Invalidated(reason)
                    },
                    BindingCheck::TemporarilyUnavailable(_) => {
                        if mapping_control.is_some_and(|control| control.request_cancel()) { continue; }
                        return WatchedOperation::TemporarilyUnavailable
                    },
                    BindingCheck::Valid(_) => {}
                }
            }
            changed = server_watch.changed() => {
                if changed.is_err() {
                    return WatchedOperation::Unavailable("The ADB server is unavailable.");
                }
                match refresh_binding(binding) {
                    BindingCheck::Invalidated(reason) => {
                        if mapping_control.is_some_and(|control| control.request_cancel()) { continue; }
                        return WatchedOperation::Invalidated(reason)
                    },
                    BindingCheck::TemporarilyUnavailable(_) => {
                        if mapping_control.is_some_and(|control| control.request_cancel()) { continue; }
                        return WatchedOperation::TemporarilyUnavailable
                    },
                    BindingCheck::Valid(_) => {}
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceOperationError {
    ServiceUnavailable,
    Unsupported,
    InvalidMappingOwnership,
    BindingInvalidated,
    ShellUnsupported,
    CapabilityFailed,
    ConnectionFailed,
    ProtocolFailed,
    MissingExitStatus,
    TimedOut,
    OutputLimitExceeded,
    DeliveryFailed,
    TemporarilyUnavailable,
}

impl DeviceOperationError {
    fn outcome(self) -> ExecutionOutcome {
        match self {
            Self::BindingInvalidated => ExecutionOutcome::Invalidated,
            Self::TemporarilyUnavailable => ExecutionOutcome::TemporarilyUnavailable,
            Self::ShellUnsupported | Self::Unsupported => ExecutionOutcome::UnsupportedCapability,
            Self::CapabilityFailed => ExecutionOutcome::CapabilityFailed,
            Self::ConnectionFailed => ExecutionOutcome::ConnectionFailed,
            Self::ProtocolFailed => ExecutionOutcome::ProtocolFailed,
            Self::MissingExitStatus => ExecutionOutcome::MissingExitStatus,
            Self::TimedOut => ExecutionOutcome::TimedOut,
            Self::OutputLimitExceeded => ExecutionOutcome::OutputLimitExceeded,
            Self::DeliveryFailed => ExecutionOutcome::OutputDeliveryFailed,
            Self::ServiceUnavailable | Self::InvalidMappingOwnership => ExecutionOutcome::Failed,
        }
    }

    fn safe_message(self) -> Option<&'static str> {
        match self {
            Self::ServiceUnavailable => {
                Some("The read-only device operation could not be completed.")
            }
            Self::Unsupported => Some("This ADB server or device does not support the operation."),
            Self::InvalidMappingOwnership => {
                Some("Mapping ownership could not be validated for this device.")
            }
            Self::BindingInvalidated => {
                Some("The device session was invalidated during the operation.")
            }
            Self::TemporarilyUnavailable => {
                Some("The device or ADB server is temporarily unavailable.")
            }
            Self::ShellUnsupported => Some("This device does not report shell v2 support."),
            Self::CapabilityFailed => Some("Shell v2 capability detection failed."),
            Self::ConnectionFailed => Some("The device shell connection failed."),
            Self::ProtocolFailed => Some("The device shell protocol response was invalid."),
            Self::MissingExitStatus => Some("The device shell ended without an exit status."),
            Self::TimedOut => Some("The device shell operation timed out."),
            Self::OutputLimitExceeded | Self::DeliveryFailed => None,
        }
    }
}

enum DeviceOperationResult {
    State(String),
    Mappings(PortMappingSnapshot),
    RemoteExitCode(u8),
}

async fn execute_device_operation(
    operation: DeviceAdbOperation,
    binding: &DeviceBinding,
    snapshot: &TrackerSnapshot,
    output: &Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
) -> Result<DeviceOperationResult, DeviceOperationError> {
    match operation {
        DeviceAdbOperation::GetState => {
            let device = snapshot
                .devices
                .iter()
                .find(|device| device.serial == binding.serial)
                .ok_or(DeviceOperationError::BindingInvalidated)?;
            Ok(DeviceOperationResult::State(device.state.clone()))
        }
        DeviceAdbOperation::ForwardList => {
            let mappings = port_mapping::list_forward_for_device(
                &binding.serial,
                binding.transport_id,
                snapshot,
            )
            .await
            .map_err(|_| DeviceOperationError::ServiceUnavailable)?;
            validate_mapping_result(&mappings, MappingDirection::Forward, binding)?;
            Ok(DeviceOperationResult::Mappings(mappings))
        }
        DeviceAdbOperation::ReverseList => {
            let mappings = port_mapping::list_reverse_for_device(
                &binding.serial,
                binding.transport_id,
                snapshot,
            )
            .await
            .map_err(|_| DeviceOperationError::ServiceUnavailable)?;
            validate_mapping_result(&mappings, MappingDirection::Reverse, binding)?;
            Ok(DeviceOperationResult::Mappings(mappings))
        }
        DeviceAdbOperation::GetProp
        | DeviceAdbOperation::WindowSize
        | DeviceAdbOperation::Logcat => {
            let exit_code = shell::execute(operation, binding, output.clone(), cancel)
                .await
                .map_err(|error| match error {
                    shell::ShellFailure::UnsupportedCapability => {
                        DeviceOperationError::ShellUnsupported
                    }
                    shell::ShellFailure::CapabilityFailed => DeviceOperationError::CapabilityFailed,
                    shell::ShellFailure::ConnectionFailed => DeviceOperationError::ConnectionFailed,
                    shell::ShellFailure::ProtocolFailed => DeviceOperationError::ProtocolFailed,
                    shell::ShellFailure::MissingExitStatus => {
                        DeviceOperationError::MissingExitStatus
                    }
                    shell::ShellFailure::TimedOut => DeviceOperationError::TimedOut,
                    shell::ShellFailure::OutputLimitExceeded => {
                        DeviceOperationError::OutputLimitExceeded
                    }
                    shell::ShellFailure::DeliveryFailed => DeviceOperationError::DeliveryFailed,
                    shell::ShellFailure::BindingInvalidated => {
                        DeviceOperationError::BindingInvalidated
                    }
                    shell::ShellFailure::TemporarilyUnavailable => {
                        DeviceOperationError::TemporarilyUnavailable
                    }
                })?;
            Ok(DeviceOperationResult::RemoteExitCode(exit_code))
        }
    }
}

fn validate_mapping_result(
    snapshot: &PortMappingSnapshot,
    direction: MappingDirection,
    binding: &DeviceBinding,
) -> Result<(), DeviceOperationError> {
    if snapshot.availability == MappingAvailability::Unsupported {
        return Err(DeviceOperationError::Unsupported);
    }
    if snapshot.direction != direction || snapshot.skipped_rows != 0 {
        return Err(DeviceOperationError::InvalidMappingOwnership);
    }
    for mapping in &snapshot.mappings {
        let expected_transport =
            (direction == MappingDirection::Reverse).then_some(binding.transport_id);
        if mapping.device_serial.as_deref() != Some(binding.serial.as_str())
            || mapping.transport_id != expected_transport
        {
            return Err(DeviceOperationError::InvalidMappingOwnership);
        }
    }
    Ok(())
}

async fn write_device_result(
    result: DeviceOperationResult,
    operation: DeviceAdbOperation,
    binding: &DeviceBinding,
    _snapshot: &TrackerSnapshot,
    output: Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
) -> ExecutionOutcome {
    let remote_exit_code = match &result {
        DeviceOperationResult::RemoteExitCode(code) => Some(*code),
        _ => None,
    };
    let mut writer = BoundedOutputWriter::new(output, cancel);
    let write = async {
        match result {
            DeviceOperationResult::State(state) => {
                writer
                    .write_sanitized("ADB Workbench bound device state\n")
                    .await?;
                writer.write_field(&binding.serial).await?;
                writer.write_sanitized("\t").await?;
                writer.write_field(&state).await?;
                writer.write_sanitized("\n").await?;
            }
            DeviceOperationResult::Mappings(snapshot) => {
                let direction = match operation {
                    DeviceAdbOperation::ForwardList => "forward",
                    DeviceAdbOperation::ReverseList => "reverse",
                    DeviceAdbOperation::GetState
                    | DeviceAdbOperation::GetProp
                    | DeviceAdbOperation::WindowSize
                    | DeviceAdbOperation::Logcat => unreachable!(),
                };
                writer
                    .write_sanitized(&format!(
                        "ADB Workbench bound device {direction} mappings\nDevice: "
                    ))
                    .await?;
                writer.write_field(&binding.serial).await?;
                writer.write_sanitized("\n").await?;
                if snapshot.mappings.is_empty() {
                    writer.write_sanitized("No mappings\n").await?;
                } else {
                    for mapping in snapshot.mappings {
                        writer.write_field(&mapping.source.raw).await?;
                        writer.write_sanitized("\t=>\t").await?;
                        writer.write_field(&mapping.destination.raw).await?;
                        writer.write_sanitized("\n").await?;
                    }
                }
            }
            DeviceOperationResult::RemoteExitCode(_) => {}
        }
        writer.flush().await
    }
    .await;
    match write {
        Ok(()) => remote_exit_code
            .map(ExecutionOutcome::RemoteExitCode)
            .unwrap_or(ExecutionOutcome::Completed),
        Err(outcome) => outcome,
    }
}

async fn write_failure(
    output: &Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
    message: String,
    outcome: ExecutionOutcome,
) -> ExecutionOutcome {
    let mut writer = BoundedOutputWriter::new(output.clone(), cancel);
    if writer
        .write_sanitized(&format!("Error: {message}\n"))
        .await
        .is_err()
    {
        return ExecutionOutcome::OutputDeliveryFailed;
    }
    match writer.flush().await {
        Ok(()) => outcome,
        Err(error) => error,
    }
}

fn server_is_usable(snapshot: &ServerSnapshot) -> bool {
    snapshot.lifecycle == LifecycleState::Running
        && snapshot.status.as_ref().is_some_and(|status| {
            matches!(
                status.status,
                ServerStatusKind::Reachable | ServerStatusKind::DiscoveryUnsupported
            ) && !status.compatibility_mismatch
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::{
        devices::AdbDevice,
        port_mapping::{MappingEndpoint, MappingOperationOutcome, PortMapping},
        runtime::tests::manager_with_unavailable_custom_runtime,
    };
    use crate::terminal::OutputStream;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::time::timeout;

    fn output_fixture() -> (Arc<OutputBuffer>, OutputStream) {
        let (delivery_tx, delivery_rx) = watch::channel(super::super::DeliveryOutcome::Pending);
        let output = OutputBuffer::new(delivery_tx);
        let stream = OutputStream {
            buffer: output.clone(),
            closed: output.closed.subscribe(),
            delivery: delivery_rx,
            terminal: false,
        };
        (output, stream)
    }

    async fn read_shell_frame<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> Vec<u8> {
        let mut header = [0; 5];
        stream.read_exact(&mut header).await.unwrap();
        let size = u32::from_le_bytes(header[1..5].try_into().unwrap()) as usize;
        let mut frame = header.to_vec();
        frame.resize(5 + size, 0);
        stream.read_exact(&mut frame[5..]).await.unwrap();
        frame
    }

    fn shell_frame(packet_id: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![packet_id];
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    #[test]
    fn mapping_invalidation_is_limited_to_settled_changes_or_uncertainty() {
        for outcome in [
            MappingOperationOutcome::Created,
            MappingOperationOutcome::Removed,
            MappingOperationOutcome::Unconfirmed,
        ] {
            assert!(mapping_invalidation_required(outcome));
        }
        for outcome in [
            MappingOperationOutcome::Conflict,
            MappingOperationOutcome::Unsupported,
            MappingOperationOutcome::Failed,
        ] {
            assert!(!mapping_invalidation_required(outcome));
        }
    }

    fn fixture_device(serial: &str, transport_id: Option<u32>, state: &str) -> AdbDevice {
        AdbDevice {
            serial: serial.to_owned(),
            state: state.to_owned(),
            product: None,
            model: None,
            device: None,
            transport_id,
            usb: None,
        }
    }

    fn fixture_server() -> Arc<ServerSupervisor> {
        let runtime = manager_with_unavailable_custom_runtime("terminal-device-binding");
        let server = Arc::new(ServerSupervisor::new(Arc::new(runtime)));
        server.mark_test_running();
        server
    }

    fn fixture_tracker(devices: Vec<AdbDevice>) -> Arc<TrackerSupervisor> {
        let tracker = Arc::new(TrackerSupervisor::new());
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices,
            ..TrackerSnapshot::default()
        });
        tracker
    }

    async fn start_mapping_fixture(
        manager: &TerminalManager,
        session: SessionId,
    ) -> (
        super::super::ExecutionId,
        super::super::OutputStream,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<ExecutionOutcome>,
    ) {
        let binding = manager
            .state
            .lock()
            .await
            .sessions
            .get(&session)
            .unwrap()
            .binding
            .as_ref()
            .unwrap()
            .clone();
        let (preflight_tx, preflight_rx) = tokio::sync::oneshot::channel();
        let (submitted_tx, submitted_rx) = tokio::sync::oneshot::channel();
        let (settlement_tx, settlement_rx) = tokio::sync::oneshot::channel();
        let (execution, stream) = manager
            .start_work(
                session,
                super::super::ExecutionWork::MappingSettlementFixture {
                    binding,
                    preflight: preflight_rx,
                    submitted: submitted_tx,
                    settlement: settlement_rx,
                },
            )
            .await
            .unwrap();
        (execution, stream, preflight_tx, submitted_rx, settlement_tx)
    }

    fn mapping_outcome(outcome: MappingOperationOutcome) -> ExecutionOutcome {
        ExecutionOutcome::MappingMutation {
            direction: MappingDirection::Forward,
            outcome,
        }
    }

    async fn fixture_device_session(
        manager: &TerminalManager,
    ) -> (SessionId, Arc<TrackerSupervisor>) {
        let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        let session = manager
            .create_device_session("serial-a", 7, fixture_server(), tracker.clone())
            .await
            .unwrap();
        (session, tracker)
    }

    #[tokio::test]
    async fn interactive_android_worker_uses_acknowledged_output_and_propagates_remote_status() {
        use shell::interactive::InteractiveShellWorker;

        let server = fixture_server();
        let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        let binding = create_execution_binding(
            "serial-a",
            server.clone(),
            tracker.clone(),
            ConnectivityOperationGate::default(),
        )
        .await
        .unwrap();
        let (client, mut peer) = duplex(64 * 1024);
        let worker = InteractiveShellWorker::start(client);
        let (control_tx, mut control_rx) = watch::channel(None);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (output, mut stream) = output_fixture();
        let task_output = output.clone();
        let task = tokio::spawn(async move {
            let outcome = run_connected_android_shell(
                worker,
                control_tx,
                AndroidShellRunContext {
                    binding,
                    output: task_output.clone(),
                    cancel: cancel_rx,
                    server_watch: server.subscribe(),
                    tracker_watch: tracker.subscribe(),
                    output_closed: task_output.closed.subscribe(),
                },
            )
            .await;
            task_output.close_after_worker().await;
            outcome
        });

        timeout(super::super::ANDROID_SHELL_CONTROL_TIMEOUT, async {
            while control_rx.borrow().is_none() {
                control_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        control_rx
            .borrow()
            .as_ref()
            .unwrap()
            .stdin(&[0, 0xff, 3])
            .unwrap();
        assert_eq!(
            read_shell_frame(&mut peer).await,
            shell_frame(0, &[0, 0xff, 3])
        );
        peer.write_all(&shell_frame(1, b"raw\0bytes"))
            .await
            .unwrap();
        let output = stream.next().await.unwrap();
        assert_eq!(
            output.channel(),
            Some(super::super::OutputChannel::Terminal)
        );
        assert_eq!(output.bytes(), b"raw\0bytes");
        output.ack();
        peer.write_all(&shell_frame(3, &[7])).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap(),
            ExecutionOutcome::RemoteExitCode(7)
        );
        assert!(stream.next().await.is_none());
        assert_eq!(
            stream.finish().await,
            super::super::DeliveryOutcome::Completed
        );
        cancel_tx.send_replace(true);
    }

    #[tokio::test]
    async fn interactive_android_worker_cancels_on_binding_invalidation() {
        use shell::interactive::InteractiveShellWorker;

        let server = fixture_server();
        let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        let binding = create_execution_binding(
            "serial-a",
            server.clone(),
            tracker.clone(),
            ConnectivityOperationGate::default(),
        )
        .await
        .unwrap();
        let (client, mut peer) = duplex(64 * 1024);
        let worker = InteractiveShellWorker::start(client);
        let (control_tx, _) = watch::channel(None);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (output, _stream) = output_fixture();
        let task_output = output.clone();
        let task_tracker = tracker.clone();
        let task = tokio::spawn(async move {
            let outcome = run_connected_android_shell(
                worker,
                control_tx,
                AndroidShellRunContext {
                    binding,
                    output: task_output.clone(),
                    cancel: cancel_rx,
                    server_watch: server.subscribe(),
                    tracker_watch: task_tracker.subscribe(),
                    output_closed: task_output.closed.subscribe(),
                },
            )
            .await;
            task_output.close_after_worker().await;
            outcome
        });
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: vec![],
            ..TrackerSnapshot::default()
        });
        assert_eq!(
            timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap(),
            ExecutionOutcome::TargetInvalidated
        );
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(1), peer.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        cancel_tx.send_replace(true);
    }

    #[tokio::test]
    async fn interactive_android_worker_observes_server_stop_and_restart() {
        use shell::interactive::InteractiveShellWorker;

        for (server_change, expected) in [
            (0, ExecutionOutcome::TargetTemporarilyUnavailable),
            (1, ExecutionOutcome::TargetInvalidated),
            (2, ExecutionOutcome::TargetInvalidated),
        ] {
            let server = fixture_server();
            let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
            let binding = create_execution_binding(
                "serial-a",
                server.clone(),
                tracker.clone(),
                ConnectivityOperationGate::default(),
            )
            .await
            .unwrap();
            let (client, mut peer) = duplex(64 * 1024);
            let worker = InteractiveShellWorker::start(client);
            let (control_tx, mut control_rx) = watch::channel(None);
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            let (output, _stream) = output_fixture();
            let task_output = output.clone();
            let task_server = server.clone();
            let task_tracker = tracker.clone();
            let task = tokio::spawn(async move {
                let outcome = run_connected_android_shell(
                    worker,
                    control_tx,
                    AndroidShellRunContext {
                        binding,
                        output: task_output.clone(),
                        cancel: cancel_rx,
                        server_watch: task_server.subscribe(),
                        tracker_watch: task_tracker.subscribe(),
                        output_closed: task_output.closed.subscribe(),
                    },
                )
                .await;
                task_output.close_after_worker().await;
                outcome
            });
            timeout(super::super::ANDROID_SHELL_CONTROL_TIMEOUT, async {
                while control_rx.borrow().is_none() {
                    control_rx.changed().await.unwrap();
                }
            })
            .await
            .unwrap();

            match server_change {
                0 => server.mark_test_incompatible(),
                1 => server.mark_test_stopping(),
                _ => {
                    server.mark_test_stopping();
                    server.mark_test_running();
                }
            }
            assert_eq!(
                timeout(Duration::from_secs(1), task)
                    .await
                    .unwrap()
                    .unwrap(),
                expected
            );
            let mut byte = [0];
            assert_eq!(
                timeout(Duration::from_secs(1), peer.read(&mut byte))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        }
    }

    #[tokio::test]
    async fn android_shell_setup_gate_settles_when_server_stops_before_activation() {
        let server = fixture_server();
        let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        let binding = create_execution_binding(
            "serial-a",
            server.clone(),
            tracker,
            ConnectivityOperationGate::default(),
        )
        .await
        .unwrap();
        let (activation_tx, activation_rx) = watch::channel(false);
        let (control_tx, _) = watch::channel(None);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (output, _stream) = output_fixture();
        let task_output = output.clone();
        let task = tokio::spawn(async move {
            let outcome = run_android_shell(
                binding,
                24,
                80,
                activation_rx,
                control_tx,
                task_output.clone(),
                cancel_rx,
            )
            .await;
            task_output.close_after_worker().await;
            outcome
        });

        server.mark_test_stopping();
        activation_tx.send_replace(true);
        assert_eq!(
            timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap(),
            ExecutionOutcome::ServerAdmissionFailed
        );
    }

    #[tokio::test]
    async fn android_shell_session_rejects_a_stale_transport_id_before_connecting() {
        let manager = TerminalManager::new();
        let server = fixture_server();
        let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        assert!(matches!(
            manager
                .create_android_shell_session("serial-a", 8, 24, 80, server, tracker,)
                .await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::InvalidTarget
            ))
        ));
        assert!(manager.metadata_snapshot().await.sessions.is_empty());
    }

    #[tokio::test]
    async fn concurrent_android_shell_creation_admits_only_one_exact_transport() {
        let manager = TerminalManager::new();
        let server = fixture_server();
        let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        let target = || super::super::AndroidShellSessionTarget {
            serial: "serial-a".into(),
            transport_id: 7,
            rows: 24,
            columns: 80,
        };
        let (_activation_a, activation_a) = watch::channel(false);
        let (_activation_b, activation_b) = watch::channel(false);
        let (first, second) = tokio::join!(
            manager.create_android_shell_session_with_activation(
                target(),
                server.clone(),
                tracker.clone(),
                activation_a,
            ),
            manager.create_android_shell_session_with_activation(
                target(),
                server,
                tracker,
                activation_b,
            ),
        );
        let (created, rejected) = match (first, second) {
            (Ok(created), Err(error)) | (Err(error), Ok(created)) => (created, error),
            (Ok(_), Ok(_)) => panic!("duplicate exact-transport sessions were both admitted"),
            (Err(first), Err(_)) => panic!("both session requests failed: {first:?}"),
        };
        assert_eq!(rejected, TerminalError::InteractiveAndroidShellAlreadyOpen);
        let (session, execution, output) = created;
        drop(output);
        manager.cancel_execution(session, execution).await.unwrap();
        let settled = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(settled.outcome, Some(ExecutionOutcome::Cancelled));
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn execution_binding_requires_one_current_eligible_tracker_identity() {
        let server = fixture_server();
        let tracker = fixture_tracker(vec![
            fixture_device("serial-a", Some(7), "device"),
            fixture_device("serial-b", Some(8), "device"),
        ]);
        let binding = create_execution_binding(
            "serial-b",
            server.clone(),
            tracker.clone(),
            ConnectivityOperationGate::default(),
        )
        .await
        .unwrap();
        assert_eq!(binding.serial, "serial-b");
        assert_eq!(binding.transport_id, 8);
        assert!(matches!(refresh_binding(&binding), BindingCheck::Valid(_)));

        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: vec![
                fixture_device("serial-a", Some(7), "device"),
                fixture_device("serial-b", Some(9), "device"),
            ],
            ..TrackerSnapshot::default()
        });
        assert!(matches!(
            refresh_binding(&binding),
            BindingCheck::Invalidated(DeviceInvalidationReason::TransportChanged)
        ));

        for (devices, expected) in [
            (
                vec![
                    fixture_device("serial-a", Some(7), "device"),
                    fixture_device("serial-a", Some(8), "device"),
                ],
                DeviceBindingError::TargetAmbiguous,
            ),
            (
                vec![
                    fixture_device("serial-a", Some(7), "device"),
                    fixture_device("serial-b", Some(7), "device"),
                ],
                DeviceBindingError::InvalidTarget,
            ),
            (
                vec![fixture_device("serial-a", Some(7), "unauthorized")],
                DeviceBindingError::TargetUnauthorized,
            ),
            (
                vec![fixture_device("serial-a", None, "device")],
                DeviceBindingError::TargetUnavailable,
            ),
        ] {
            let current = fixture_tracker(devices);
            assert!(matches!(
                create_execution_binding(
                    "serial-a",
                    server.clone(),
                    current,
                    ConnectivityOperationGate::default(),
                )
                .await,
                Err(TerminalError::DeviceBinding(error)) if error == expected
            ));
        }

        assert_eq!(
            find_unique_transport("missing", &fixture_tracker(vec![]).snapshot()),
            Err(DeviceBindingError::TargetNotFound)
        );
        assert_eq!(
            find_unique_transport(
                "serial-a",
                &fixture_tracker(vec![fixture_device("serial-a", Some(7), "offline")]).snapshot()
            ),
            Err(DeviceBindingError::TargetUnavailable)
        );

        let continuity_server = fixture_server();
        let continuity_tracker =
            fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        let continuity_binding = create_execution_binding(
            "serial-a",
            continuity_server.clone(),
            continuity_tracker,
            ConnectivityOperationGate::default(),
        )
        .await
        .unwrap();
        continuity_server.mark_test_incompatible();
        continuity_server.mark_test_running();
        assert!(matches!(
            refresh_binding(&continuity_binding),
            BindingCheck::Invalidated(DeviceInvalidationReason::ServerContinuityLost)
        ));

        let stale = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        stale.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Retrying,
            initialized: true,
            devices: vec![fixture_device("serial-a", Some(7), "device")],
            ..TrackerSnapshot::default()
        });
        assert!(matches!(
            create_execution_binding(
                "serial-a",
                server,
                stale,
                ConnectivityOperationGate::default(),
            )
            .await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::TrackerUnavailable
            ))
        ));
    }

    #[tokio::test]
    async fn execution_record_cancels_mapping_before_submission_without_mutating() {
        let manager = TerminalManager::new();
        let (session, _) = fixture_device_session(&manager).await;
        let (execution, _stream, preflight, submitted, settlement) =
            start_mapping_fixture(&manager, session).await;
        assert!(manager.cancel_execution(session, execution).await.unwrap());
        let _ = preflight.send(());
        assert!(submitted.await.is_err());
        drop(settlement);
        let snapshot = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Cancelled));
        manager.close_session(session).await.unwrap();
    }

    #[tokio::test]
    async fn submitted_mapping_survives_stop_and_consumer_loss_then_releases_gate() {
        let manager = TerminalManager::new();
        let (session, _) = fixture_device_session(&manager).await;
        let (execution, stream, preflight, submitted, settlement) =
            start_mapping_fixture(&manager, session).await;
        preflight.send(()).unwrap();
        submitted.await.unwrap();
        assert!(manager.cancel_execution(session, execution).await.unwrap());
        stream
            .abandon(super::super::DeliveryFailure::ConsumerAbandoned)
            .await;
        let binding = manager
            .state
            .lock()
            .await
            .sessions
            .get(&session)
            .unwrap()
            .binding
            .as_ref()
            .unwrap()
            .clone();
        assert!(binding.connectivity_gate.acquire().await.is_err());
        assert!(binding.server.try_test_lifecycle_admission().is_err());
        settlement
            .send(mapping_outcome(MappingOperationOutcome::Created))
            .unwrap();
        let snapshot = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(
            snapshot.outcome,
            Some(mapping_outcome(MappingOperationOutcome::Created))
        );
        assert_eq!(
            snapshot.delivery,
            super::super::DeliveryOutcome::Failed(super::super::DeliveryFailure::ConsumerAbandoned)
        );
        let gate = binding.connectivity_gate.acquire().await.unwrap();
        drop(gate);
        let lifecycle = binding.server.try_test_lifecycle_admission().unwrap();
        drop(lifecycle);
        manager.close_session(session).await.unwrap();
    }

    #[tokio::test]
    async fn confirmed_rejection_after_stop_remains_the_execution_outcome() {
        let manager = TerminalManager::new();
        let (session, _) = fixture_device_session(&manager).await;
        let (execution, _stream, preflight, submitted, settlement) =
            start_mapping_fixture(&manager, session).await;
        preflight.send(()).unwrap();
        submitted.await.unwrap();
        assert!(manager.cancel_execution(session, execution).await.unwrap());
        settlement
            .send(mapping_outcome(MappingOperationOutcome::Failed))
            .unwrap();
        let snapshot = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(
            snapshot.outcome,
            Some(mapping_outcome(MappingOperationOutcome::Failed))
        );
        manager.close_session(session).await.unwrap();
    }

    #[tokio::test]
    async fn continuity_loss_after_submission_does_not_discard_typed_settlement() {
        let manager = TerminalManager::new();
        let (session, tracker) = fixture_device_session(&manager).await;
        let (execution, _stream, preflight, submitted, settlement) =
            start_mapping_fixture(&manager, session).await;
        preflight.send(()).unwrap();
        submitted.await.unwrap();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: Vec::new(),
            ..TrackerSnapshot::default()
        });
        tokio::task::yield_now().await;
        settlement
            .send(mapping_outcome(MappingOperationOutcome::Conflict))
            .unwrap();
        let snapshot = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(
            snapshot.outcome,
            Some(mapping_outcome(MappingOperationOutcome::Conflict))
        );
        manager.close_session(session).await.unwrap();
    }

    #[tokio::test]
    async fn server_change_after_submission_does_not_cancel_settlement() {
        let manager = TerminalManager::new();
        let (session, _) = fixture_device_session(&manager).await;
        let binding = manager
            .state
            .lock()
            .await
            .sessions
            .get(&session)
            .unwrap()
            .binding
            .as_ref()
            .unwrap()
            .clone();
        let (execution, _stream, preflight, submitted, settlement) =
            start_mapping_fixture(&manager, session).await;
        preflight.send(()).unwrap();
        submitted.await.unwrap();
        binding.server.mark_test_incompatible();
        tokio::task::yield_now().await;
        settlement
            .send(mapping_outcome(MappingOperationOutcome::Unconfirmed))
            .unwrap();
        let snapshot = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(
            snapshot.outcome,
            Some(mapping_outcome(MappingOperationOutcome::Unconfirmed))
        );
        manager.close_session(session).await.unwrap();
    }

    #[tokio::test]
    async fn close_keeps_submitted_worker_after_unresolved_deadline_and_applies_late_result() {
        let manager = TerminalManager::new();
        let (session, _) = fixture_device_session(&manager).await;
        let (execution, _stream, preflight, submitted, settlement) =
            start_mapping_fixture(&manager, session).await;
        preflight.send(()).unwrap();
        submitted.await.unwrap();
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            super::super::CloseOutcome::CleanupUnresolved
        );
        settlement
            .send(mapping_outcome(MappingOperationOutcome::Unconfirmed))
            .unwrap();
        let snapshot = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(
            snapshot.outcome,
            Some(mapping_outcome(MappingOperationOutcome::Unconfirmed))
        );
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            super::super::CloseOutcome::Closed
        );
    }

    #[tokio::test]
    async fn manager_shutdown_keeps_submitted_worker_and_late_typed_result() {
        let manager = TerminalManager::new();
        let (session, _) = fixture_device_session(&manager).await;
        let (execution, _stream, preflight, submitted, settlement) =
            start_mapping_fixture(&manager, session).await;
        preflight.send(()).unwrap();
        submitted.await.unwrap();
        let report = manager.shutdown().await;
        assert_eq!(report.unresolved_sessions, 1);
        assert!(report.deadline_reached);
        settlement
            .send(mapping_outcome(MappingOperationOutcome::Removed))
            .unwrap();
        let snapshot = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(
            snapshot.outcome,
            Some(mapping_outcome(MappingOperationOutcome::Removed))
        );
        assert_eq!(manager.shutdown().await.unresolved_sessions, 0);
    }

    #[tokio::test]
    async fn device_sessions_bind_immutable_identity_and_reject_invalid_targets() {
        let manager = TerminalManager::new();
        let server = fixture_server();
        let tracker = fixture_tracker(vec![
            fixture_device("serial-a", Some(7), "device"),
            fixture_device("serial-b", Some(8), "device"),
        ]);
        let first = manager
            .create_device_session("serial-a", 7, server.clone(), tracker.clone())
            .await
            .unwrap();
        let second = manager
            .create_device_session("serial-a", 7, server.clone(), tracker.clone())
            .await
            .unwrap();
        let third = manager
            .create_device_session("serial-b", 8, server.clone(), tracker.clone())
            .await
            .unwrap();
        assert_ne!(first, second);
        assert_ne!(first, third);
        assert_eq!(
            manager.inspect_session(first).await.unwrap().kind,
            SessionKind::DeviceAdbConsole
        );
        assert!(matches!(
            manager
                .create_device_session("serial-a", 8, server.clone(), tracker.clone())
                .await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::InvalidTarget
            ))
        ));

        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: vec![
                fixture_device("duplicate", Some(8), "device"),
                fixture_device("duplicate", Some(9), "device"),
            ],
            ..TrackerSnapshot::default()
        });
        assert!(matches!(
            manager
                .create_device_session("duplicate", 8, server, tracker)
                .await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::InvalidTarget
            ))
        ));
    }

    #[tokio::test]
    async fn device_session_rejects_missing_transport_and_unready_devices() {
        let manager = TerminalManager::new();
        let server = fixture_server();
        for (serial, transport, state) in [
            ("no-transport", None, "device"),
            ("unauthorized", Some(10), "unauthorized"),
            ("offline", Some(11), "offline"),
        ] {
            let tracker = fixture_tracker(vec![fixture_device(serial, transport, state)]);
            assert!(matches!(
                manager
                    .create_device_session(serial, transport.unwrap_or(0), server.clone(), tracker)
                    .await,
                Err(TerminalError::DeviceBinding(
                    DeviceBindingError::InvalidTarget
                ))
            ));
        }
        let stale = Arc::new(TrackerSupervisor::new());
        stale.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Retrying,
            initialized: true,
            devices: vec![fixture_device("stale", Some(12), "device")],
            ..TrackerSnapshot::default()
        });
        assert!(matches!(
            manager
                .create_device_session("stale", 12, server.clone(), stale)
                .await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::InvalidTarget
            ))
        ));
        assert!(matches!(
            manager
                .create_device_session(
                    "current",
                    13,
                    Arc::new(ServerSupervisor::default()),
                    fixture_tracker(vec![fixture_device("current", Some(13), "device")]),
                )
                .await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::ServerUnavailable
            ))
        ));
    }

    #[tokio::test]
    async fn device_session_permanently_invalidates_on_observed_loss_and_does_not_reactivate() {
        let manager = TerminalManager::new();
        let server = fixture_server();
        let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        let session = manager
            .create_device_session("serial-a", 7, server.clone(), tracker.clone())
            .await
            .unwrap();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: Vec::new(),
            ..TrackerSnapshot::default()
        });
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: vec![fixture_device("serial-a", Some(7), "device")],
            ..TrackerSnapshot::default()
        });

        let snapshot = manager.inspect_session(session).await.unwrap();
        assert_eq!(
            snapshot.device_binding.unwrap().status,
            DeviceBindingStatus::Invalidated(DeviceInvalidationReason::DeviceContinuityLost)
        );
        assert!(matches!(
            manager.start_device_command(session, "adb get-state").await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::Invalidated(_)
            ))
        ));
        assert!(manager.close_session(session).await.is_ok());
    }

    #[tokio::test]
    async fn temporary_tracker_uncertainty_blocks_execution_and_recovery_invalidates_binding() {
        let manager = TerminalManager::new();
        let server = fixture_server();
        let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        let session = manager
            .create_device_session("serial-a", 7, server, tracker.clone())
            .await
            .unwrap();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Retrying,
            initialized: true,
            devices: vec![fixture_device("serial-a", Some(7), "device")],
            ..TrackerSnapshot::default()
        });
        assert!(matches!(
            manager.start_device_command(session, "adb get-state").await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::TemporarilyUnavailable(_)
            ))
        ));
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: vec![fixture_device("serial-a", Some(7), "device")],
            ..TrackerSnapshot::default()
        });
        assert!(matches!(
            manager.start_device_command(session, "adb get-state").await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::Invalidated(_)
            ))
        ));
    }

    #[tokio::test]
    async fn device_and_global_command_scopes_are_separate() {
        let manager = TerminalManager::new();
        let global = manager.create_session().await.unwrap();
        assert!(matches!(
            manager.start_device_command(global, "adb get-state").await,
            Err(TerminalError::WrongSessionScope)
        ));
        let device_session = manager
            .create_device_session(
                "serial-a",
                7,
                fixture_server(),
                fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]),
            )
            .await
            .unwrap();
        assert!(matches!(
            manager
                .start_global_command(
                    device_session,
                    "adb devices",
                    fixture_server(),
                    fixture_tracker(Vec::new()),
                )
                .await,
            Err(TerminalError::WrongSessionScope)
        ));
        assert!(matches!(
            manager
                .start_global_command(
                    device_session,
                    "adb -s serial-a get-state",
                    fixture_server(),
                    fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]),
                )
                .await,
            Err(TerminalError::WrongSessionScope)
        ));
        assert!(
            manager
                .inspect_session(device_session)
                .await
                .unwrap()
                .latest_execution
                .is_none()
        );
        assert_eq!(
            super::super::parse_managed_adb_command(" adb  reverse --list\n").unwrap(),
            super::super::ManagedAdbOperation::Device(DeviceAdbOperation::ReverseList)
        );
        for unsupported in [
            "adb get-state -s other",
            "adb forward --list; adb shell",
            "adb -H host devices",
        ] {
            assert!(super::super::parse_managed_adb_command(unsupported).is_err());
        }
        let (execution_id, output) = manager
            .start_device_command(device_session, "adb forward tcp:9000 tcp:80")
            .await
            .unwrap();
        drop(output);
        assert_eq!(
            manager
                .inspect_session(device_session)
                .await
                .unwrap()
                .latest_execution
                .unwrap()
                .id,
            execution_id,
            "the accepted production parser result must enter the execution worker"
        );
    }

    #[tokio::test]
    async fn get_state_uses_bound_registry_state_and_metadata_changes_preserve_binding() {
        let manager = TerminalManager::new();
        let server = fixture_server();
        let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        let session = manager
            .create_device_session("serial-a", 7, server, tracker.clone())
            .await
            .unwrap();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: vec![AdbDevice {
                model: Some("model-b".into()),
                ..fixture_device("serial-a", Some(7), "device")
            }],
            ..TrackerSnapshot::default()
        });
        let (execution, mut output) = manager
            .start_device_command(session, " adb   get-state ")
            .await
            .unwrap();
        let mut bytes = Vec::new();
        while let Some(chunk) = output.next().await {
            bytes.extend_from_slice(chunk.bytes());
            chunk.ack();
        }
        assert_eq!(
            output.finish().await,
            super::super::DeliveryOutcome::Completed
        );
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "ADB Workbench bound device state\nserial-a\tdevice\n"
        );
        assert_eq!(
            manager
                .inspect_session(session)
                .await
                .unwrap()
                .latest_execution
                .unwrap()
                .id,
            execution
        );
    }

    #[tokio::test]
    async fn confirmed_invalidation_drops_an_active_service_future() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DropMarker(Arc<AtomicBool>);
        impl Drop for DropMarker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let manager = TerminalManager::new();
        let server = fixture_server();
        let tracker = fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]);
        let session = manager
            .create_device_session("serial-a", 7, server, tracker.clone())
            .await
            .unwrap();
        let binding = manager
            .state
            .lock()
            .await
            .sessions
            .get(&session)
            .unwrap()
            .binding
            .as_ref()
            .unwrap()
            .clone();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let marker = DropMarker(dropped.clone());
        let operation = async move {
            let _marker = marker;
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        };
        let mut server_watch = binding.server.subscribe();
        let mut tracker_watch = binding.tracker.subscribe();
        let (_cancel_tx, mut cancel) = watch::channel(false);
        let (closed_tx, mut output_closed) = watch::channel(false);
        let watcher_binding = binding.clone();
        let watcher = tokio::spawn(async move {
            watch_device_operation(
                operation,
                &watcher_binding,
                &mut server_watch,
                &mut tracker_watch,
                &mut cancel,
                &mut output_closed,
                None,
            )
            .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(1), started_rx)
            .await
            .unwrap()
            .unwrap();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: Vec::new(),
            ..TrackerSnapshot::default()
        });
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), watcher)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            outcome,
            WatchedOperation::Invalidated(DeviceInvalidationReason::DeviceRemoved)
        ));
        assert!(dropped.load(Ordering::SeqCst));
        drop(closed_tx);
    }

    #[tokio::test]
    async fn mapping_ownership_and_rendered_fields_fail_closed_and_escape_control_text() {
        let manager = TerminalManager::new();
        let session = manager
            .create_device_session(
                "serial-a",
                7,
                fixture_server(),
                fixture_tracker(vec![fixture_device("serial-a", Some(7), "device")]),
            )
            .await
            .unwrap();
        let binding = manager
            .state
            .lock()
            .await
            .sessions
            .get(&session)
            .unwrap()
            .binding
            .as_ref()
            .unwrap()
            .clone();
        let forward_row = PortMapping {
            id: "synthetic-forward".into(),
            direction: MappingDirection::Forward,
            device_serial: Some("serial-a".into()),
            transport_id: None,
            source: MappingEndpoint {
                raw: "tcp:8000\nspoof".into(),
                endpoint_type: "tcp".into(),
                tcp_port: None,
            },
            destination: MappingEndpoint {
                raw: "tcp:80".into(),
                endpoint_type: "tcp".into(),
                tcp_port: None,
            },
        };
        let forward = PortMappingSnapshot {
            direction: MappingDirection::Forward,
            availability: MappingAvailability::Available,
            mappings: vec![forward_row.clone()],
            skipped_rows: 0,
        };
        assert!(validate_mapping_result(&forward, MappingDirection::Forward, &binding).is_ok());
        let empty = PortMappingSnapshot {
            direction: MappingDirection::Forward,
            availability: MappingAvailability::Available,
            mappings: Vec::new(),
            skipped_rows: 0,
        };
        assert!(validate_mapping_result(&empty, MappingDirection::Forward, &binding).is_ok());
        let mut other_device = forward.clone();
        other_device.mappings[0].device_serial = Some("serial-b".into());
        assert!(
            validate_mapping_result(&other_device, MappingDirection::Forward, &binding).is_err()
        );
        let mut ambiguous = forward.clone();
        ambiguous.skipped_rows = 1;
        assert!(validate_mapping_result(&ambiguous, MappingDirection::Forward, &binding).is_err());

        let mut reverse = forward;
        reverse.direction = MappingDirection::Reverse;
        reverse.mappings[0].direction = MappingDirection::Reverse;
        reverse.mappings[0].transport_id = Some(7);
        assert!(validate_mapping_result(&reverse, MappingDirection::Reverse, &binding).is_ok());
        reverse.mappings[0].transport_id = Some(8);
        assert!(validate_mapping_result(&reverse, MappingDirection::Reverse, &binding).is_err());

        let (delivery, _) = watch::channel(super::super::DeliveryOutcome::Pending);
        let output = OutputBuffer::new(delivery);
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            write_device_result(
                DeviceOperationResult::Mappings(PortMappingSnapshot {
                    direction: MappingDirection::Forward,
                    availability: MappingAvailability::Available,
                    mappings: vec![forward_row],
                    skipped_rows: 0,
                }),
                DeviceAdbOperation::ForwardList,
                &binding,
                &TrackerSnapshot::default(),
                output.clone(),
                cancel,
            )
            .await,
            ExecutionOutcome::Completed
        );
        let rendered = output.queue.lock().await.pop_front().unwrap().bytes.clone();
        let rendered = String::from_utf8(rendered).unwrap();
        assert!(rendered.contains("tcp:8000\\nspoof"));
        assert!(!rendered.contains("tcp:8000\nspoof"));

        let (delivery, _) = watch::channel(super::super::DeliveryOutcome::Pending);
        let empty_output = OutputBuffer::new(delivery);
        let (_cancel_sender, cancel) = watch::channel(false);
        assert_eq!(
            write_device_result(
                DeviceOperationResult::Mappings(empty),
                DeviceAdbOperation::ForwardList,
                &binding,
                &TrackerSnapshot::default(),
                empty_output.clone(),
                cancel,
            )
            .await,
            ExecutionOutcome::Completed
        );
        let rendered = empty_output
            .queue
            .lock()
            .await
            .pop_front()
            .unwrap()
            .bytes
            .clone();
        assert!(
            String::from_utf8(rendered)
                .unwrap()
                .contains("No mappings\n")
        );
    }
}
