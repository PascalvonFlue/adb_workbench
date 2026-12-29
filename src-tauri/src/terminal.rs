//! Backend-only terminal session and managed ADB execution infrastructure.
//!
//! Backend terminal session management; the production Tauri boundary lives in `ipc::terminal`.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex as SyncMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize, Serializer, de};
use tauri::Emitter;
use thiserror::Error;
use tokio::{
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, watch},
    task::{AbortHandle, JoinHandle},
    time::timeout,
};

use crate::adb::{
    connectivity::ConnectivityOperationGate,
    devices::AdbDevice,
    error::AdbError,
    port_mapping::{
        MappingDirection, MappingOperationOutcome, MappingSubmissionControl, validate_tcp_port,
    },
    runtime::RuntimeSource,
    server::ServerSupervisor,
    supervisor::{TrackerSnapshot, TrackerStatus, TrackerSupervisor},
};

mod device;
mod local;
pub use device::{
    DeviceAdbOperation, DeviceAvailabilityReason, DeviceBindingError, DeviceBindingSnapshot,
    DeviceBindingStatus, DeviceInvalidationReason,
};

const MAX_SESSIONS: usize = 16;
pub(crate) const MAX_OUTPUT_CHUNK: usize = 16 * 1024;
const OUTPUT_BUDGET: usize = 256 * 1024;
// Reserve one producer-held chunk so queued and in-flight bytes remain within the total budget.
const OUTPUT_QUEUE_BUDGET: usize = OUTPUT_BUDGET - MAX_OUTPUT_CHUNK;
// Bound per-chunk metadata even when a remote peer sends many tiny frames.
pub(crate) const OUTPUT_CHUNK_BUDGET: usize = 4096;
#[cfg(test)]
const MAX_SYNTHETIC_PLAN_BYTES: usize = OUTPUT_BUDGET;
#[cfg(test)]
const MAX_SYNTHETIC_PLAN_CHUNKS: usize = 4096;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
// Cancellation becomes visibly unresolved at the same boundary used by explicit close.
// Shutdown keeps its independent shared three-second graceful deadline plus join grace.
const CLEANUP_OBSERVATION_TIMEOUT: Duration = CLOSE_TIMEOUT;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const DELIVERY_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(5)
};
const FORCED_SHUTDOWN_GRACE: Duration = Duration::from_millis(250);
const MAX_COMMAND_BYTES: usize = 128;
const MAX_EXECUTION_OUTPUT: usize = 256 * 1024;
const OUTPUT_LINE_CAPACITY: usize = MAX_OUTPUT_CHUNK;
const ANDROID_SHELL_CONTROL_TIMEOUT: Duration = Duration::from_secs(9);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExecutionId(u64);

pub(crate) struct AndroidShellSessionTarget {
    pub(crate) serial: String,
    pub(crate) transport_id: u32,
    pub(crate) rows: u16,
    pub(crate) columns: u16,
}

macro_rules! decimal_id_serde {
    ($id:ty) => {
        impl Serialize for $id {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(&self.0.to_string())
            }
        }

        impl<'de> Deserialize<'de> for $id {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                let parsed = value.parse::<u64>().map_err(de::Error::custom)?;
                if parsed == 0 || parsed.to_string() != value {
                    return Err(de::Error::custom(
                        "identifier must be a canonical positive decimal string",
                    ));
                }
                Ok(Self(parsed))
            }
        }
    };
}

decimal_id_serde!(SessionId);
decimal_id_serde!(ExecutionId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionLifecycle {
    Idle,
    Executing,
    Closing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionKind {
    GlobalAdbConsole,
    DeviceAdbConsole,
    LocalInteractiveShell,
    InteractiveAndroidShell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalAdbOperation {
    Version,
    Devices,
    DevicesExpanded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ManagedAdbOperation {
    Global(GlobalAdbOperation),
    Device(DeviceAdbOperation),
    MappingMutation(device::MappingMutationRequest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GlobalAdbRequest {
    Untargeted(GlobalAdbOperation),
    Targeted {
        serial: String,
        operation: GlobalTargetedOperation,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GlobalTargetedOperation {
    Device(DeviceAdbOperation),
    MappingMutation(device::MappingMutationRequest),
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum CommandParseError {
    #[error("Command input is empty")]
    Empty,
    #[error("Command input exceeds 128 bytes")]
    TooLong,
    #[error("Unsupported managed ADB operation")]
    Unsupported,
    #[error("Invalid arguments for a supported managed ADB command")]
    InvalidArguments,
    #[error("Explicit device selection is not supported in managed ADB consoles")]
    ExplicitDeviceSelection,
}

/// Accepts only the three approved operation spellings after trimming ASCII whitespace.
/// Input is tokenized only on whitespace; no token is ever forwarded as an executable argument.
pub fn parse_global_adb_command(input: &str) -> Result<GlobalAdbOperation, CommandParseError> {
    match parse_managed_adb_command(input)? {
        ManagedAdbOperation::Global(operation) => Ok(operation),
        ManagedAdbOperation::Device(_) => Err(CommandParseError::Unsupported),
        ManagedAdbOperation::MappingMutation(_) => Err(CommandParseError::Unsupported),
    }
}

fn parse_global_adb_request(input: &str) -> Result<GlobalAdbRequest, CommandParseError> {
    if input.len() > MAX_COMMAND_BYTES {
        return Err(CommandParseError::TooLong);
    }
    let trimmed = input.trim();
    let tokens: Vec<_> = trimmed.split_ascii_whitespace().collect();
    if tokens.first() == Some(&"adb") && tokens.get(1) == Some(&"-s") {
        let serial = tokens
            .get(2)
            .filter(|serial| !serial.is_empty())
            .ok_or(CommandParseError::InvalidArguments)?;
        if tokens.len() < 4 {
            return Err(CommandParseError::InvalidArguments);
        }
        let remainder = format!("adb {}", tokens[3..].join(" "));
        return match parse_managed_adb_command(&remainder)? {
            ManagedAdbOperation::Device(operation)
                if matches!(
                    operation,
                    DeviceAdbOperation::GetState
                        | DeviceAdbOperation::WindowSize
                        | DeviceAdbOperation::GetProp
                        | DeviceAdbOperation::ForwardList
                        | DeviceAdbOperation::ReverseList
                        | DeviceAdbOperation::Logcat
                ) =>
            {
                Ok(GlobalAdbRequest::Targeted {
                    serial: (*serial).to_owned(),
                    operation: GlobalTargetedOperation::Device(operation),
                })
            }
            ManagedAdbOperation::MappingMutation(request) => Ok(GlobalAdbRequest::Targeted {
                serial: (*serial).to_owned(),
                operation: GlobalTargetedOperation::MappingMutation(request),
            }),
            _ => Err(CommandParseError::Unsupported),
        };
    }
    match parse_managed_adb_command(input)? {
        ManagedAdbOperation::Global(operation) => Ok(GlobalAdbRequest::Untargeted(operation)),
        _ => Err(CommandParseError::Unsupported),
    }
}

async fn resolve_global_request(
    request: GlobalAdbRequest,
    server: Arc<ServerSupervisor>,
    tracker: Arc<TrackerSupervisor>,
    connectivity_gate: ConnectivityOperationGate,
) -> Result<ExecutionWork, TerminalError> {
    match request {
        GlobalAdbRequest::Untargeted(operation) => Ok(ExecutionWork::GlobalAdb {
            operation,
            server,
            tracker,
        }),
        GlobalAdbRequest::Targeted { serial, operation } => {
            let binding =
                device::create_execution_binding(&serial, server, tracker, connectivity_gate)
                    .await?;
            match operation {
                GlobalTargetedOperation::Device(operation) => {
                    Ok(ExecutionWork::GlobalTargetedDeviceAdb { operation, binding })
                }
                GlobalTargetedOperation::MappingMutation(request) => {
                    Ok(ExecutionWork::GlobalTargetedDeviceMappingMutation { request, binding })
                }
            }
        }
    }
}

fn parse_managed_adb_command(input: &str) -> Result<ManagedAdbOperation, CommandParseError> {
    if input.len() > MAX_COMMAND_BYTES {
        return Err(CommandParseError::TooLong);
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CommandParseError::Empty);
    }
    let tokens: Vec<_> = trimmed.split_ascii_whitespace().collect();
    if tokens.first() == Some(&"adb")
        && tokens.get(1).is_some_and(|token| {
            *token == "-s" || *token == "--serial" || token.starts_with("--serial=")
        })
    {
        return Err(CommandParseError::ExplicitDeviceSelection);
    }
    if tokens.first() == Some(&"adb")
        && matches!(tokens.get(1), Some(&"forward") | Some(&"reverse"))
    {
        return match tokens.as_slice() {
            ["adb", "forward", "--list"] => {
                Ok(ManagedAdbOperation::Device(DeviceAdbOperation::ForwardList))
            }
            ["adb", "reverse", "--list"] => {
                Ok(ManagedAdbOperation::Device(DeviceAdbOperation::ReverseList))
            }
            ["adb", "forward", "--remove", source] => Ok(ManagedAdbOperation::MappingMutation(
                device::MappingMutationRequest::RemoveForward {
                    source_port: parse_tcp_port_argument(source)?,
                },
            )),
            ["adb", "reverse", "--remove", source] => Ok(ManagedAdbOperation::MappingMutation(
                device::MappingMutationRequest::RemoveReverse {
                    source_port: parse_tcp_port_argument(source)?,
                },
            )),
            ["adb", "forward", local, remote] => Ok(ManagedAdbOperation::MappingMutation(
                device::MappingMutationRequest::CreateForward {
                    local_port: parse_tcp_port_argument(local)?,
                    remote_port: parse_tcp_port_argument(remote)?,
                },
            )),
            ["adb", "reverse", device_port, host_port] => Ok(ManagedAdbOperation::MappingMutation(
                device::MappingMutationRequest::CreateReverse {
                    device_port: parse_tcp_port_argument(device_port)?,
                    host_port: parse_tcp_port_argument(host_port)?,
                },
            )),
            _ => Err(CommandParseError::InvalidArguments),
        };
    }
    if matches!(
        tokens.as_slice(),
        ["adb", "version", ..]
            | ["adb", "devices", ..]
            | ["adb", "get-state", ..]
            | ["adb", "forward", "--list", ..]
            | ["adb", "reverse", "--list", ..]
            | ["adb", "shell", "getprop", ..]
            | ["adb", "shell", "wm", "size", ..]
            | ["adb", "logcat", ..]
    ) {
        let exact = matches!(
            tokens.as_slice(),
            ["adb", "version"]
                | ["adb", "devices"]
                | ["adb", "devices", "-l"]
                | ["adb", "get-state"]
                | ["adb", "forward", "--list"]
                | ["adb", "reverse", "--list"]
                | ["adb", "shell", "getprop"]
                | ["adb", "shell", "wm", "size"]
                | ["adb", "logcat"]
        );
        if !exact {
            return Err(CommandParseError::InvalidArguments);
        }
    }
    match tokens.as_slice() {
        ["adb", "version"] => Ok(ManagedAdbOperation::Global(GlobalAdbOperation::Version)),
        ["adb", "devices"] => Ok(ManagedAdbOperation::Global(GlobalAdbOperation::Devices)),
        ["adb", "devices", "-l"] => Ok(ManagedAdbOperation::Global(
            GlobalAdbOperation::DevicesExpanded,
        )),
        ["adb", "get-state"] => Ok(ManagedAdbOperation::Device(DeviceAdbOperation::GetState)),
        ["adb", "forward", "--list"] => {
            Ok(ManagedAdbOperation::Device(DeviceAdbOperation::ForwardList))
        }
        ["adb", "reverse", "--list"] => {
            Ok(ManagedAdbOperation::Device(DeviceAdbOperation::ReverseList))
        }
        ["adb", "shell", "getprop"] => Ok(ManagedAdbOperation::Device(DeviceAdbOperation::GetProp)),
        ["adb", "shell", "wm", "size"] => {
            Ok(ManagedAdbOperation::Device(DeviceAdbOperation::WindowSize))
        }
        ["adb", "logcat"] => Ok(ManagedAdbOperation::Device(DeviceAdbOperation::Logcat)),
        _ => Err(CommandParseError::Unsupported),
    }
}

fn parse_tcp_port_argument(token: &str) -> Result<u16, CommandParseError> {
    let port = token
        .strip_prefix("tcp:")
        .ok_or(CommandParseError::InvalidArguments)?;
    validate_tcp_port(port).map_err(|_| CommandParseError::InvalidArguments)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecutionOutcome {
    Completed,
    Failed,
    Cancelled,
    OutputDeliveryFailed,
    OutputLimitExceeded,
    Invalidated,
    TemporarilyUnavailable,
    TargetInvalidated,
    TargetTemporarilyUnavailable,
    ServerAdmissionFailed,
    RuntimeUnavailable,
    ServerUnavailable,
    ServerIncompatible,
    TrackerUnavailable,
    OperationInProgress,
    UnsupportedCapability,
    CapabilityFailed,
    ConnectionFailed,
    ProtocolFailed,
    MissingExitStatus,
    TimedOut,
    RemoteExitCode(u8),
    MappingMutation {
        direction: MappingDirection,
        outcome: MappingOperationOutcome,
    },
    MappingMutationSettling,
}

pub const MAPPING_INVALIDATION_EVENT: &str = "adb://port-mapping-invalidated";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MappingInvalidationEvent {
    pub serial: String,
    pub transport_id: u32,
    pub direction: MappingDirection,
}

/// Synchronous dispatch boundary for a settled mapping invalidation. Production wraps Tauri's
/// `Emitter`; controlled tests capture the same production event without a native app runtime.
pub(crate) type MappingInvalidationEmitter =
    Arc<dyn Fn(MappingInvalidationEvent) + Send + Sync + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum OutputChannel {
    Workbench,
    Stdout,
    Stderr,
    /// Raw merged PTY bytes for an interactive local terminal.
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CleanupState {
    Running,
    CancellationRequested,
    Completed,
    Unresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state", content = "reason")]
pub enum DeliveryOutcome {
    Pending,
    Completed,
    Failed(DeliveryFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DeliveryFailure {
    ConsumerAbandoned,
    ConsumerStalled,
    ManagerShutdown,
    OutputLimitExceeded,
    WorkerFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    pub id: SessionId,
    pub kind: SessionKind,
    pub lifecycle: SessionLifecycle,
    pub latest_execution: Option<ExecutionSnapshot>,
    pub device_binding: Option<DeviceBindingSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalMetadataSnapshot {
    /// Decimal text avoids JavaScript's 53-bit integer precision limit.
    pub revision: String,
    pub sessions: Vec<SessionSnapshot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionSnapshot {
    pub id: ExecutionId,
    pub cleanup: CleanupState,
    pub outcome: Option<ExecutionOutcome>,
    pub delivery: DeliveryOutcome,
}

#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "details")]
pub enum TerminalError {
    #[error("The terminal manager is shutting down")]
    ShuttingDown,
    #[error("The maximum number of terminal sessions is open")]
    SessionLimit,
    #[error("The session does not exist")]
    InvalidSession,
    #[error("The session is closing")]
    SessionClosing,
    #[error("An execution is still active or its output stream is not settled")]
    ExecutionBusy,
    #[error("The execution does not match the session's current execution")]
    InvalidExecution,
    #[error("Local interactive shells are supported only on Linux")]
    UnsupportedPlatform,
    #[error("Local shell input was empty")]
    EmptyInput,
    #[error("Local shell input exceeds 16 KiB")]
    InputTooLarge,
    #[error("Local shell input queue is full")]
    InputBackpressure,
    #[error("Local shell input is no longer accepted")]
    InputClosed,
    #[error("Local shell terminal dimensions are outside the supported range")]
    InvalidTerminalSize,
    #[error("Interactive Android shell setup or transport failed")]
    InteractiveShellUnavailable,
    #[error("An interactive Android shell is already open for this exact device transport")]
    InteractiveAndroidShellAlreadyOpen,
    #[error("The session cleanup did not complete before the deadline")]
    CleanupUnresolved,
    #[error("The synthetic output chunk exceeds 16 KiB")]
    OutputChunkTooLarge,
    #[error("The synthetic output plan exceeds its bounded fixture size")]
    OutputPlanTooLarge,
    #[error("The managed ADB command is not supported: {0}")]
    InvalidCommand(#[from] CommandParseError),
    #[error("The managed ADB operation is not valid in this session scope")]
    WrongSessionScope,
    #[error(transparent)]
    DeviceBinding(#[from] device::DeviceBindingError),
}

fn map_android_shell_input_error(error: device::InteractiveShellError) -> TerminalError {
    use device::InteractiveShellError as Error;
    match error {
        Error::EmptyInput => TerminalError::EmptyInput,
        Error::InputTooLarge => TerminalError::InputTooLarge,
        Error::InputQueueFull => TerminalError::InputBackpressure,
        Error::InvalidDimensions => TerminalError::InvalidTerminalSize,
        Error::InputQueueClosed | Error::InputSequenceExhausted => TerminalError::InputClosed,
        _ => TerminalError::InteractiveShellUnavailable,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CloseOutcome {
    Closed,
    AlreadyClosed,
    CleanupUnresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownReport {
    pub cleaned_sessions: usize,
    pub unresolved_sessions: usize,
    pub deadline_reached: bool,
}

#[derive(Debug)]
struct OutputItem {
    bytes: Vec<u8>,
    channel: OutputChannel,
    byte_budget: Option<OwnedSemaphorePermit>,
    chunk_budget: Option<OwnedSemaphorePermit>,
    progress: watch::Sender<u64>,
}

impl Drop for OutputItem {
    fn drop(&mut self) {
        drop(self.byte_budget.take());
        drop(self.chunk_budget.take());
        self.progress
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }
}

struct OutputBuffer {
    queue: Mutex<VecDeque<OutputItem>>,
    available: Notify,
    closed: watch::Sender<bool>,
    budget: Arc<Semaphore>,
    chunk_budget: Arc<Semaphore>,
    progress: watch::Sender<u64>,
    delivery: watch::Sender<DeliveryOutcome>,
}

impl OutputBuffer {
    fn new(delivery: watch::Sender<DeliveryOutcome>) -> Arc<Self> {
        let (closed, _) = watch::channel(false);
        let (progress, _) = watch::channel(0);
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            available: Notify::new(),
            closed,
            budget: Arc::new(Semaphore::new(OUTPUT_QUEUE_BUDGET)),
            chunk_budget: Arc::new(Semaphore::new(OUTPUT_CHUNK_BUDGET)),
            progress,
            delivery,
        })
    }

    async fn push(
        &self,
        bytes: Vec<u8>,
        channel: OutputChannel,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), DeliveryFailure> {
        if bytes.len() > MAX_OUTPUT_CHUNK {
            self.fail(DeliveryFailure::OutputLimitExceeded);
            return Err(DeliveryFailure::OutputLimitExceeded);
        }
        if bytes.is_empty() {
            return Ok(());
        }

        let amount =
            u32::try_from(bytes.len()).map_err(|_| DeliveryFailure::OutputLimitExceeded)?;
        let mut closed = self.closed.subscribe();
        let mut progress = self.progress.subscribe();
        let _ = progress.borrow_and_update();
        let acquire = async {
            let chunk = self
                .chunk_budget
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| DeliveryFailure::ManagerShutdown)?;
            let bytes = self
                .budget
                .clone()
                .acquire_many_owned(amount)
                .await
                .map_err(|_| DeliveryFailure::ManagerShutdown)?;
            Ok::<_, DeliveryFailure>((chunk, bytes))
        };
        tokio::pin!(acquire);
        let mut stalled_deadline = tokio::time::Instant::now() + DELIVERY_TIMEOUT;
        let (chunk_permit, byte_permit) = loop {
            tokio::select! {
                biased;
                _ = cancel.changed() => return Err(DeliveryFailure::WorkerFailed),
                _ = closed.changed() => return Err(self.current_failure()),
                changed = progress.changed() => {
                    if changed.is_err() {
                        return Err(self.current_failure());
                    }
                    stalled_deadline = tokio::time::Instant::now() + DELIVERY_TIMEOUT;
                }
                _ = tokio::time::sleep_until(stalled_deadline) => {
                    self.fail(DeliveryFailure::ConsumerStalled);
                    return Err(DeliveryFailure::ConsumerStalled);
                }
                result = &mut acquire => break result?,
            }
        };
        if *self.closed.borrow() {
            return Err(self.current_failure());
        }
        let mut queue = self.queue.lock().await;
        if *self.closed.borrow() {
            return Err(self.current_failure());
        }
        queue.push_back(OutputItem {
            bytes,
            channel,
            byte_budget: Some(byte_permit),
            chunk_budget: Some(chunk_permit),
            progress: self.progress.clone(),
        });
        drop(queue);
        self.available.notify_one();
        Ok(())
    }

    fn fail(&self, failure: DeliveryFailure) {
        if matches!(*self.delivery.borrow(), DeliveryOutcome::Pending) {
            self.delivery.send_replace(DeliveryOutcome::Failed(failure));
        }
        self.closed.send_replace(true);
        self.available.notify_waiters();
    }

    async fn close_after_worker(&self) {
        self.closed.send_replace(true);
        self.available.notify_waiters();
    }

    fn current_failure(&self) -> DeliveryFailure {
        match *self.delivery.borrow() {
            DeliveryOutcome::Failed(failure) => failure,
            DeliveryOutcome::Pending | DeliveryOutcome::Completed => {
                DeliveryFailure::ManagerShutdown
            }
        }
    }

    async fn abandon(&self, failure: DeliveryFailure) {
        self.fail(failure);
        self.queue.lock().await.clear();
    }

    async fn clear_for_shutdown(&self) {
        self.fail(DeliveryFailure::ManagerShutdown);
        self.queue.lock().await.clear();
    }
}

/// One ordered output chunk. Holding it retains its share of the execution's byte budget;
/// dropping it or calling `ack` releases that budget.
pub struct OutputChunk(Option<OutputItem>);

impl OutputChunk {
    pub fn bytes(&self) -> &[u8] {
        self.0.as_ref().map_or(&[], |item| item.bytes.as_slice())
    }

    pub fn channel(&self) -> Option<OutputChannel> {
        self.0.as_ref().map(|item| item.channel)
    }

    pub fn ack(mut self) {
        self.0.take();
    }
}

/// Consumer for one execution only. It cannot read output from a later execution.
pub struct OutputStream {
    buffer: Arc<OutputBuffer>,
    closed: watch::Receiver<bool>,
    delivery: watch::Receiver<DeliveryOutcome>,
    terminal: bool,
}

impl OutputStream {
    pub async fn next(&mut self) -> Option<OutputChunk> {
        loop {
            let notified = self.buffer.available.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(item) = self.buffer.queue.lock().await.pop_front() {
                return Some(OutputChunk(Some(item)));
            }
            if *self.closed.borrow() {
                self.terminal = true;
                return None;
            }
            tokio::select! {
                _ = notified => {},
                _ = self.closed.changed() => {},
            }
        }
    }

    /// Marks delivery complete only after the worker closed the stream and all handed-off
    /// chunks were acknowledged. A stalled consumer is reported after a bounded deadline.
    pub async fn finish(self) -> DeliveryOutcome {
        self.finish_with(|_| Ok(())).await
    }

    pub(crate) async fn abandon(mut self, failure: DeliveryFailure) -> DeliveryOutcome {
        self.buffer.abandon(failure).await;
        self.terminal = true;
        *self.delivery.borrow()
    }

    pub(crate) async fn finish_with(
        mut self,
        notify_final: impl FnOnce(DeliveryOutcome) -> Result<(), ()>,
    ) -> DeliveryOutcome {
        if self.next().await.is_some() {
            // Explicitly fail instead of silently consuming bytes the caller did not read.
            self.buffer
                .abandon(DeliveryFailure::ConsumerAbandoned)
                .await;
            self.terminal = true;
            return DeliveryOutcome::Failed(DeliveryFailure::ConsumerAbandoned);
        }
        let budget = self.buffer.budget.clone();
        let acquire = budget.acquire_many(OUTPUT_QUEUE_BUDGET as u32);
        match timeout(DELIVERY_TIMEOUT, acquire).await {
            Ok(Ok(permit)) => {
                drop(permit);
                let current = *self.delivery.borrow();
                let final_outcome = if matches!(current, DeliveryOutcome::Pending) {
                    DeliveryOutcome::Completed
                } else {
                    current
                };
                if notify_final(final_outcome).is_err()
                    && matches!(current, DeliveryOutcome::Pending)
                {
                    self.buffer.fail(DeliveryFailure::ConsumerAbandoned);
                    return DeliveryOutcome::Failed(DeliveryFailure::ConsumerAbandoned);
                }
                if matches!(current, DeliveryOutcome::Pending) {
                    self.buffer
                        .delivery
                        .send_replace(DeliveryOutcome::Completed);
                    DeliveryOutcome::Completed
                } else {
                    current
                }
            }
            _ => {
                self.buffer.fail(DeliveryFailure::ConsumerStalled);
                DeliveryOutcome::Failed(DeliveryFailure::ConsumerStalled)
            }
        }
    }
}

impl Drop for OutputStream {
    fn drop(&mut self) {
        if matches!(*self.delivery.borrow(), DeliveryOutcome::Pending) {
            if self.terminal && self.buffer.budget.available_permits() == OUTPUT_QUEUE_BUDGET {
                self.buffer
                    .delivery
                    .send_replace(DeliveryOutcome::Completed);
            } else {
                self.buffer
                    .delivery
                    .send_replace(DeliveryOutcome::Failed(DeliveryFailure::ConsumerAbandoned));
                self.buffer.closed.send_replace(true);
                if let Ok(mut queue) = self.buffer.queue.try_lock() {
                    queue.clear();
                }
            }
            self.buffer.available.notify_waiters();
        }
    }
}

#[derive(Debug)]
#[cfg(test)]
enum SyntheticBehavior {
    Complete,
    Fail,
    WaitForCancellation,
    /// Signals readiness, then waits for `release` or cancellation.
    Gate {
        ready: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
    /// Holds the worker-owned resource after cancellation until the test releases it.
    HoldForCleanup {
        ready: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
    /// Deliberately ignores cancellation so shutdown exercises forced task disposal.
    Stall {
        ready: tokio::sync::oneshot::Sender<()>,
    },
}

#[derive(Debug)]
#[cfg(test)]
pub(crate) struct SyntheticPlan {
    chunks: Vec<Vec<u8>>,
    behavior: SyntheticBehavior,
    /// Test observation of the worker-owned resource's Drop.
    cleanup_observed: Option<tokio::sync::oneshot::Sender<()>>,
}

#[cfg(test)]
impl SyntheticPlan {
    pub(crate) fn complete(chunks: Vec<Vec<u8>>) -> Self {
        Self {
            chunks,
            behavior: SyntheticBehavior::Complete,
            cleanup_observed: None,
        }
    }

    pub(crate) fn wait_for_cancellation() -> Self {
        Self {
            chunks: Vec::new(),
            behavior: SyntheticBehavior::WaitForCancellation,
            cleanup_observed: None,
        }
    }
}

struct Session {
    kind: SessionKind,
    lifecycle: SessionLifecycle,
    execution: Option<ExecutionRecord>,
    binding: Option<device::DeviceBinding>,
}

struct ExecutionRecord {
    snapshot: watch::Receiver<ExecutionSnapshot>,
    status: watch::Sender<ExecutionSnapshot>,
    cancel: watch::Sender<bool>,
    abort: AbortHandle,
    task: Arc<Mutex<Option<JoinHandle<()>>>>,
    worker_done: watch::Receiver<bool>,
    joined: watch::Sender<bool>,
    output: Arc<OutputBuffer>,
    delivery: watch::Receiver<DeliveryOutcome>,
    local_control: Option<Arc<local::LocalShellControl>>,
    android_shell_control: Option<watch::Receiver<Option<device::InteractiveShellControl>>>,
    mapping_control: Option<MappingSubmissionControl>,
}

enum ExecutionWork {
    #[cfg(test)]
    Synthetic(SyntheticPlan),
    GlobalAdb {
        operation: GlobalAdbOperation,
        server: Arc<ServerSupervisor>,
        tracker: Arc<TrackerSupervisor>,
    },
    DeviceAdb {
        operation: DeviceAdbOperation,
        binding: device::DeviceBinding,
    },
    GlobalTargetedDeviceAdb {
        operation: DeviceAdbOperation,
        binding: device::DeviceBinding,
    },
    GlobalTargetedDeviceMappingMutation {
        request: device::MappingMutationRequest,
        binding: device::DeviceBinding,
    },
    #[allow(dead_code)]
    DeviceMappingMutation {
        request: device::MappingMutationRequest,
        binding: device::DeviceBinding,
    },
    #[cfg(test)]
    MappingSettlementFixture {
        binding: device::DeviceBinding,
        preflight: tokio::sync::oneshot::Receiver<()>,
        submitted: tokio::sync::oneshot::Sender<()>,
        settlement: tokio::sync::oneshot::Receiver<ExecutionOutcome>,
    },
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    LocalShell(Arc<local::LocalShellControl>),
    AndroidShell {
        binding: device::DeviceBinding,
        rows: u16,
        columns: u16,
        activation: watch::Receiver<bool>,
        control: watch::Sender<Option<device::InteractiveShellControl>>,
    },
    #[cfg(all(test, any(target_os = "linux", target_os = "windows")))]
    LocalShellFixture(
        Arc<local::LocalShellControl>,
        std::path::PathBuf,
        Vec<std::ffi::OsString>,
        &'static str,
    ),
}

struct ManagerState {
    next_session: u64,
    next_execution: u64,
    shutting_down: bool,
    sessions: HashMap<SessionId, Session>,
}

/// Application-scoped authority for terminal session metadata and worker controls.
/// ADB and local-shell operations are exposed only through their narrow typed IPC contracts.
pub struct TerminalManager {
    state: Mutex<ManagerState>,
    metadata_revision: watch::Sender<u64>,
    accepting: AtomicBool,
    admission_gate: SyncMutex<()>,
    connectivity_gate: ConnectivityOperationGate,
    mapping_invalidation_emitter: Option<MappingInvalidationEmitter>,
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalManager {
    pub fn new() -> Self {
        Self::with_connectivity_gate(ConnectivityOperationGate::default())
    }

    pub(crate) fn with_connectivity_gate(connectivity_gate: ConnectivityOperationGate) -> Self {
        Self::with_gate_and_app(connectivity_gate, None)
    }

    pub(crate) fn with_gate_and_app(
        connectivity_gate: ConnectivityOperationGate,
        app_handle: Option<tauri::AppHandle>,
    ) -> Self {
        let emitter = app_handle.map(|app| {
            Arc::new(move |event| {
                let _ = app.emit(MAPPING_INVALIDATION_EVENT, event);
            }) as MappingInvalidationEmitter
        });
        Self::with_invalidation_emitter(connectivity_gate, emitter)
    }

    fn with_invalidation_emitter(
        connectivity_gate: ConnectivityOperationGate,
        mapping_invalidation_emitter: Option<MappingInvalidationEmitter>,
    ) -> Self {
        let (metadata_revision, _) = watch::channel(0);
        Self {
            state: Mutex::new(ManagerState {
                next_session: 1,
                next_execution: 1,
                shutting_down: false,
                sessions: HashMap::new(),
            }),
            metadata_revision,
            accepting: AtomicBool::new(true),
            admission_gate: SyncMutex::new(()),
            connectivity_gate,
            mapping_invalidation_emitter,
        }
    }

    pub(crate) fn begin_shutdown(&self) {
        let _gate = self
            .admission_gate
            .lock()
            .expect("terminal admission gate poisoned");
        self.accepting.store(false, Ordering::Release);
    }

    pub(crate) fn subscribe_metadata(&self) -> watch::Receiver<u64> {
        self.metadata_revision.subscribe()
    }

    pub(crate) fn note_metadata_changed(&self) {
        self.metadata_revision.send_modify(|revision| {
            *revision = revision
                .checked_add(1)
                .expect("terminal metadata revision exhausted");
        });
    }

    pub(crate) async fn reconcile_device_sessions(&self) {
        let mut state = self.state.lock().await;
        let mut changed = false;
        for session in state.sessions.values_mut() {
            changed |= device::reconcile_session(session);
        }
        if changed {
            self.note_metadata_changed();
        }
    }

    pub(crate) async fn fail_delivery(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
        failure: DeliveryFailure,
    ) -> Result<(), TerminalError> {
        let output = {
            let state = self.state.lock().await;
            let session = state
                .sessions
                .get(&session_id)
                .ok_or(TerminalError::InvalidSession)?;
            session
                .execution
                .as_ref()
                .filter(|record| record.snapshot.borrow().id == execution_id)
                .ok_or(TerminalError::InvalidExecution)?
                .output
                .clone()
        };
        output.abandon(failure).await;
        self.note_metadata_changed();
        Ok(())
    }

    pub async fn metadata_snapshot(&self) -> TerminalMetadataSnapshot {
        let mut state = self.state.lock().await;
        let mut changed = false;
        for session in state.sessions.values_mut() {
            changed |= device::reconcile_session(session);
        }
        if changed {
            self.note_metadata_changed();
        }
        let mut sessions: Vec<_> = state
            .sessions
            .iter()
            .map(|(id, session)| snapshot_session(*id, session))
            .collect();
        sessions.sort_by_key(|session| session.id);
        TerminalMetadataSnapshot {
            revision: self.metadata_revision.borrow().to_string(),
            sessions,
        }
    }

    pub async fn create_session(&self) -> Result<SessionId, TerminalError> {
        self.create_session_kind(SessionKind::GlobalAdbConsole)
            .await
    }

    /// Explicitly creates one exact-device interactive Android shell session.
    /// This backend lifecycle entry point is not currently exposed through IPC.
    pub async fn create_android_shell_session(
        &self,
        serial: &str,
        transport_id: u32,
        rows: u16,
        columns: u16,
        server: Arc<ServerSupervisor>,
        tracker: Arc<TrackerSupervisor>,
    ) -> Result<(SessionId, ExecutionId, OutputStream), TerminalError> {
        let (_, activation) = watch::channel(true);
        self.create_android_shell_session_with_activation(
            AndroidShellSessionTarget {
                serial: serial.to_owned(),
                transport_id,
                rows,
                columns,
            },
            server,
            tracker,
            activation,
        )
        .await
    }

    pub(crate) async fn create_android_shell_session_with_activation(
        &self,
        target: AndroidShellSessionTarget,
        server: Arc<ServerSupervisor>,
        tracker: Arc<TrackerSupervisor>,
        activation: watch::Receiver<bool>,
    ) -> Result<(SessionId, ExecutionId, OutputStream), TerminalError> {
        let AndroidShellSessionTarget {
            serial,
            transport_id,
            rows,
            columns,
        } = target;
        if !(1..=200).contains(&rows) || !(1..=240).contains(&columns) {
            return Err(TerminalError::InvalidTerminalSize);
        }
        if !self.accepting.load(Ordering::Acquire) {
            return Err(TerminalError::ShuttingDown);
        }
        {
            let state = self.state.lock().await;
            if state.shutting_down || !self.accepting.load(Ordering::Acquire) {
                return Err(TerminalError::ShuttingDown);
            }
            if state.sessions.values().any(|session| {
                session.kind == SessionKind::InteractiveAndroidShell
                    && session
                        .binding
                        .as_ref()
                        .is_some_and(|binding| binding.matches_target(&serial, transport_id))
            }) {
                return Err(TerminalError::InteractiveAndroidShellAlreadyOpen);
            }
            if state.sessions.len() >= MAX_SESSIONS {
                return Err(TerminalError::SessionLimit);
            }
        }
        let binding = device::create_execution_binding(
            &serial,
            server,
            tracker,
            self.connectivity_gate.clone(),
        )
        .await?;
        if binding.transport_id() != transport_id {
            return Err(device::DeviceBindingError::InvalidTarget.into());
        }
        let id = self
            .create_android_shell_session_record(binding.clone())
            .await?;
        let (control, _) = watch::channel(None);
        match self
            .start_work(
                id,
                ExecutionWork::AndroidShell {
                    binding,
                    rows,
                    columns,
                    activation,
                    control,
                },
            )
            .await
        {
            Ok((execution, output)) => Ok((id, execution, output)),
            Err(error) => {
                let mut state = self.state.lock().await;
                state.sessions.remove(&id);
                self.note_metadata_changed();
                Err(error)
            }
        }
    }

    async fn create_android_shell_session_record(
        &self,
        binding: device::DeviceBinding,
    ) -> Result<SessionId, TerminalError> {
        let mut state = self.state.lock().await;
        let _gate = self
            .admission_gate
            .lock()
            .expect("terminal admission gate poisoned");
        if state.shutting_down || !self.accepting.load(Ordering::Acquire) {
            return Err(TerminalError::ShuttingDown);
        }
        if state.sessions.values().any(|session| {
            session.kind == SessionKind::InteractiveAndroidShell
                && session
                    .binding
                    .as_ref()
                    .is_some_and(|current| current.same_target(&binding))
        }) {
            return Err(TerminalError::InteractiveAndroidShellAlreadyOpen);
        }
        if state.sessions.len() >= MAX_SESSIONS {
            return Err(TerminalError::SessionLimit);
        }
        let id = SessionId(state.next_session);
        state.next_session = state
            .next_session
            .checked_add(1)
            .expect("session identity space exhausted");
        state.sessions.insert(
            id,
            Session {
                kind: SessionKind::InteractiveAndroidShell,
                lifecycle: SessionLifecycle::Idle,
                execution: None,
                binding: Some(binding),
            },
        );
        self.note_metadata_changed();
        Ok(id)
    }

    /// Queues bytes once for a live Android shell. Success means locally queued;
    /// it does not confirm that Android consumed the bytes.
    pub async fn queue_android_shell_input(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
        bytes: &[u8],
    ) -> Result<u64, TerminalError> {
        self.android_shell_control(session_id, execution_id)
            .await?
            .stdin(bytes)
            .map_err(map_android_shell_input_error)
    }

    pub async fn resize_android_shell(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
        rows: u16,
        columns: u16,
    ) -> Result<(), TerminalError> {
        self.android_shell_control(session_id, execution_id)
            .await?
            .resize(rows, columns)
            .map_err(map_android_shell_input_error)
    }

    async fn android_shell_control(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
    ) -> Result<device::InteractiveShellControl, TerminalError> {
        let mut control = {
            let state = self.state.lock().await;
            let session = state
                .sessions
                .get(&session_id)
                .ok_or(TerminalError::InvalidSession)?;
            if session.kind != SessionKind::InteractiveAndroidShell {
                return Err(TerminalError::WrongSessionScope);
            }
            let record = session
                .execution
                .as_ref()
                .filter(|record| record.snapshot.borrow().id == execution_id)
                .ok_or(TerminalError::InvalidExecution)?;
            if record.snapshot.borrow().cleanup != CleanupState::Running {
                return Err(TerminalError::InputClosed);
            }
            let binding = session
                .binding
                .as_ref()
                .ok_or(TerminalError::WrongSessionScope)?;
            match device::refresh_binding(binding) {
                device::BindingCheck::Valid(_) => {}
                device::BindingCheck::TemporarilyUnavailable(reason) => {
                    return Err(device::DeviceBindingError::TemporarilyUnavailable(reason).into());
                }
                device::BindingCheck::Invalidated(reason) => {
                    return Err(device::DeviceBindingError::Invalidated(reason).into());
                }
            }
            record
                .android_shell_control
                .clone()
                .ok_or(TerminalError::InputClosed)?
        };
        if let Some(control) = control.borrow().clone() {
            return Ok(control);
        }
        timeout(ANDROID_SHELL_CONTROL_TIMEOUT, async {
            loop {
                control
                    .changed()
                    .await
                    .map_err(|_| TerminalError::InputClosed)?;
                if let Some(control) = control.borrow().clone() {
                    return Ok(control);
                }
            }
        })
        .await
        .unwrap_or(Err(TerminalError::InputClosed))
    }

    async fn create_session_kind(&self, kind: SessionKind) -> Result<SessionId, TerminalError> {
        let mut state = self.state.lock().await;
        let _gate = self
            .admission_gate
            .lock()
            .expect("terminal admission gate poisoned");
        if state.shutting_down || !self.accepting.load(Ordering::Acquire) {
            return Err(TerminalError::ShuttingDown);
        }
        if state.sessions.len() >= MAX_SESSIONS {
            return Err(TerminalError::SessionLimit);
        }
        let id = SessionId(state.next_session);
        state.next_session = state
            .next_session
            .checked_add(1)
            .expect("session identity space exhausted");
        state.sessions.insert(
            id,
            Session {
                kind,
                lifecycle: SessionLifecycle::Idle,
                execution: None,
                binding: None,
            },
        );
        self.note_metadata_changed();
        Ok(id)
    }

    /// Explicitly creates and starts one Linux interactive shell.
    #[cfg(target_os = "linux")]
    pub async fn create_local_shell_session(
        &self,
    ) -> Result<(SessionId, ExecutionId, OutputStream), TerminalError> {
        self.create_local_shell_session_with_size(24, 80).await
    }

    #[cfg(target_os = "linux")]
    pub async fn create_local_shell_session_with_size(
        &self,
        rows: u16,
        cols: u16,
    ) -> Result<(SessionId, ExecutionId, OutputStream), TerminalError> {
        let control = local::LocalShellControl::new_with_size(rows, cols)
            .map_err(|_| TerminalError::InvalidTerminalSize)?;
        let id = self
            .create_session_kind(SessionKind::LocalInteractiveShell)
            .await?;
        match self
            .start_work(id, ExecutionWork::LocalShell(control))
            .await
        {
            Ok((execution, output)) => Ok((id, execution, output)),
            Err(error) => {
                let mut state = self.state.lock().await;
                state.sessions.remove(&id);
                self.note_metadata_changed();
                Err(error)
            }
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) async fn create_local_shell_fixture(
        &self,
        program: std::path::PathBuf,
        args: Vec<std::ffi::OsString>,
        mode: &'static str,
    ) -> Result<(SessionId, ExecutionId, OutputStream), TerminalError> {
        let id = self
            .create_session_kind(SessionKind::LocalInteractiveShell)
            .await?;
        let control = local::LocalShellControl::new();
        match self
            .start_work(
                id,
                ExecutionWork::LocalShellFixture(control, program, args, mode),
            )
            .await
        {
            Ok((execution, output)) => Ok((id, execution, output)),
            Err(error) => {
                self.state.lock().await.sessions.remove(&id);
                Err(error)
            }
        }
    }

    #[cfg(all(test, target_os = "windows"))]
    pub(crate) async fn create_local_shell_fixture(
        &self,
        program: std::path::PathBuf,
        args: Vec<std::ffi::OsString>,
        mode: &'static str,
    ) -> Result<(SessionId, ExecutionId, OutputStream), TerminalError> {
        let id = self
            .create_session_kind(SessionKind::LocalInteractiveShell)
            .await?;
        let control = local::LocalShellControl::new();
        match self
            .start_work(
                id,
                ExecutionWork::LocalShellFixture(control, program, args, mode),
            )
            .await
        {
            Ok((execution, output)) => Ok((id, execution, output)),
            Err(error) => {
                self.state.lock().await.sessions.remove(&id);
                Err(error)
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn create_local_shell_session(
        &self,
    ) -> Result<(SessionId, ExecutionId, OutputStream), TerminalError> {
        Err(TerminalError::UnsupportedPlatform)
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn create_local_shell_session_with_size(
        &self,
        _rows: u16,
        _cols: u16,
    ) -> Result<(SessionId, ExecutionId, OutputStream), TerminalError> {
        Err(TerminalError::UnsupportedPlatform)
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub async fn queue_local_shell_input(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
        bytes: &[u8],
    ) -> Result<u64, TerminalError> {
        let control = self.local_shell_control(session_id, execution_id).await?;
        control.enqueue_input(bytes).map_err(|error| match error {
            local::LocalInputError::Empty => TerminalError::EmptyInput,
            local::LocalInputError::RequestTooLarge => TerminalError::InputTooLarge,
            local::LocalInputError::Backpressure => TerminalError::InputBackpressure,
            local::LocalInputError::Closed => TerminalError::InputClosed,
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    pub async fn queue_local_shell_input(
        &self,
        _session_id: SessionId,
        _execution_id: ExecutionId,
        _bytes: &[u8],
    ) -> Result<u64, TerminalError> {
        Err(TerminalError::UnsupportedPlatform)
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub async fn wait_local_shell_input_written(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
        sequence: u64,
    ) -> Result<(), TerminalError> {
        self.local_shell_control(session_id, execution_id)
            .await?
            .wait_input_written(sequence)
            .await
            .map_err(|_| TerminalError::InputClosed)
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub async fn resize_local_shell(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
        rows: u16,
        cols: u16,
    ) -> Result<bool, TerminalError> {
        self.local_shell_control(session_id, execution_id)
            .await?
            .request_resize(rows, cols)
            .map_err(|error| match error {
                local::LocalResizeError::InvalidSize => TerminalError::InvalidTerminalSize,
                local::LocalResizeError::Closed => TerminalError::InputClosed,
            })
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    pub async fn resize_local_shell(
        &self,
        _session_id: SessionId,
        _execution_id: ExecutionId,
        _rows: u16,
        _cols: u16,
    ) -> Result<bool, TerminalError> {
        Err(TerminalError::UnsupportedPlatform)
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    async fn local_shell_control(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
    ) -> Result<Arc<local::LocalShellControl>, TerminalError> {
        let state = self.state.lock().await;
        let session = state
            .sessions
            .get(&session_id)
            .ok_or(TerminalError::InvalidSession)?;
        if session.kind != SessionKind::LocalInteractiveShell {
            return Err(TerminalError::WrongSessionScope);
        }
        let record = session
            .execution
            .as_ref()
            .filter(|record| record.snapshot.borrow().id == execution_id)
            .ok_or(TerminalError::InvalidExecution)?;
        if record.snapshot.borrow().cleanup != CleanupState::Running {
            return Err(TerminalError::InputClosed);
        }
        record
            .local_control
            .clone()
            .ok_or(TerminalError::InvalidExecution)
    }

    pub async fn list_sessions(&self) -> Vec<SessionSnapshot> {
        self.metadata_snapshot().await.sessions
    }

    pub async fn inspect_session(&self, id: SessionId) -> Result<SessionSnapshot, TerminalError> {
        let mut state = self.state.lock().await;
        let session = state
            .sessions
            .get_mut(&id)
            .ok_or(TerminalError::InvalidSession)?;
        if device::reconcile_session(session) {
            self.note_metadata_changed();
        }
        Ok(snapshot_session(id, session))
    }

    /// Starts a synthetic worker for unit and IPC integration tests.
    #[cfg(test)]
    pub(crate) async fn start_synthetic(
        &self,
        id: SessionId,
        plan: SyntheticPlan,
    ) -> Result<(ExecutionId, OutputStream), TerminalError> {
        if plan
            .chunks
            .iter()
            .any(|chunk| chunk.len() > MAX_OUTPUT_CHUNK)
        {
            return Err(TerminalError::OutputChunkTooLarge);
        }
        if plan.chunks.len() > MAX_SYNTHETIC_PLAN_CHUNKS
            || plan
                .chunks
                .iter()
                .fold(0usize, |total, chunk| total.saturating_add(chunk.len()))
                > MAX_SYNTHETIC_PLAN_BYTES
        {
            return Err(TerminalError::OutputPlanTooLarge);
        }
        self.start_work(id, ExecutionWork::Synthetic(plan)).await
    }

    /// Starts one of the deliberately limited managed global ADB operations.
    /// Dependencies are the existing application service owners; no process or CLI is spawned.
    pub async fn start_global_command(
        &self,
        id: SessionId,
        command: &str,
        server: Arc<ServerSupervisor>,
        tracker: Arc<TrackerSupervisor>,
    ) -> Result<(ExecutionId, OutputStream), TerminalError> {
        {
            let state = self.state.lock().await;
            if state.shutting_down || !self.accepting.load(Ordering::Acquire) {
                return Err(TerminalError::ShuttingDown);
            }
            let session = state
                .sessions
                .get(&id)
                .ok_or(TerminalError::InvalidSession)?;
            if session.kind != SessionKind::GlobalAdbConsole {
                return Err(TerminalError::WrongSessionScope);
            }
            if session.lifecycle == SessionLifecycle::Closing {
                return Err(TerminalError::SessionClosing);
            }
        }
        let request = parse_global_adb_request(command)?;
        let work = resolve_global_request(request, server, tracker, self.connectivity_gate.clone())
            .await?;
        self.start_work(id, work).await
    }

    async fn start_work(
        &self,
        id: SessionId,
        work: ExecutionWork,
    ) -> Result<(ExecutionId, OutputStream), TerminalError> {
        let mut state = self.state.lock().await;
        let _gate = self
            .admission_gate
            .lock()
            .expect("terminal admission gate poisoned");
        if state.shutting_down || !self.accepting.load(Ordering::Acquire) {
            return Err(TerminalError::ShuttingDown);
        }
        let session = state
            .sessions
            .get(&id)
            .ok_or(TerminalError::InvalidSession)?;
        if session.lifecycle == SessionLifecycle::Closing {
            return Err(TerminalError::SessionClosing);
        }
        match &work {
            #[cfg(test)]
            ExecutionWork::Synthetic(_) => {}
            ExecutionWork::GlobalAdb { .. } if session.kind == SessionKind::GlobalAdbConsole => {}
            ExecutionWork::DeviceAdb { binding, .. }
            | ExecutionWork::DeviceMappingMutation { binding, .. }
                if session.kind == SessionKind::DeviceAdbConsole
                    && session
                        .binding
                        .as_ref()
                        .is_some_and(|current| current.same_identity(binding)) =>
            {
                match device::refresh_binding(binding) {
                    device::BindingCheck::Valid(_) => {}
                    device::BindingCheck::TemporarilyUnavailable(reason) => {
                        return Err(
                            device::DeviceBindingError::TemporarilyUnavailable(reason).into()
                        );
                    }
                    device::BindingCheck::Invalidated(reason) => {
                        return Err(device::DeviceBindingError::Invalidated(reason).into());
                    }
                }
            }
            ExecutionWork::GlobalTargetedDeviceAdb { binding, .. }
            | ExecutionWork::GlobalTargetedDeviceMappingMutation { binding, .. }
                if session.kind == SessionKind::GlobalAdbConsole =>
            {
                match device::refresh_binding(binding) {
                    device::BindingCheck::Valid(_) => {}
                    device::BindingCheck::TemporarilyUnavailable(reason) => {
                        return Err(
                            device::DeviceBindingError::TemporarilyUnavailable(reason).into()
                        );
                    }
                    device::BindingCheck::Invalidated(reason) => {
                        return Err(device::DeviceBindingError::Invalidated(reason).into());
                    }
                }
            }
            #[cfg(test)]
            ExecutionWork::MappingSettlementFixture { binding, .. }
                if session.kind == SessionKind::DeviceAdbConsole
                    && session
                        .binding
                        .as_ref()
                        .is_some_and(|current| current.same_identity(binding)) =>
            {
                match device::refresh_binding(binding) {
                    device::BindingCheck::Valid(_) => {}
                    device::BindingCheck::TemporarilyUnavailable(reason) => {
                        return Err(
                            device::DeviceBindingError::TemporarilyUnavailable(reason).into()
                        );
                    }
                    device::BindingCheck::Invalidated(reason) => {
                        return Err(device::DeviceBindingError::Invalidated(reason).into());
                    }
                }
            }
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            ExecutionWork::LocalShell(_) if session.kind == SessionKind::LocalInteractiveShell => {}
            ExecutionWork::AndroidShell { binding, .. }
                if session.kind == SessionKind::InteractiveAndroidShell
                    && session
                        .binding
                        .as_ref()
                        .is_some_and(|current| current.same_identity(binding)) =>
            {
                match device::refresh_binding(binding) {
                    device::BindingCheck::Valid(_) => {}
                    device::BindingCheck::TemporarilyUnavailable(reason) => {
                        return Err(
                            device::DeviceBindingError::TemporarilyUnavailable(reason).into()
                        );
                    }
                    device::BindingCheck::Invalidated(reason) => {
                        return Err(device::DeviceBindingError::Invalidated(reason).into());
                    }
                }
            }
            #[cfg(all(test, any(target_os = "linux", target_os = "windows")))]
            ExecutionWork::LocalShellFixture(_, _, _, _)
                if session.kind == SessionKind::LocalInteractiveShell => {}
            _ => return Err(TerminalError::WrongSessionScope),
        }
        if let Some(previous) = session.execution.as_ref() {
            let settled = previous.snapshot.borrow().cleanup == CleanupState::Completed
                && !matches!(*previous.delivery.borrow(), DeliveryOutcome::Pending);
            if !settled {
                return Err(TerminalError::ExecutionBusy);
            }
        }
        let execution = ExecutionId(state.next_execution);
        state.next_execution = state
            .next_execution
            .checked_add(1)
            .expect("execution identity space exhausted");
        let (cancel, cancel_rx) = watch::channel(false);
        let (status_tx, status_rx) = watch::channel(ExecutionSnapshot {
            id: execution,
            cleanup: CleanupState::Running,
            outcome: None,
            delivery: DeliveryOutcome::Pending,
        });
        let (delivery_tx, delivery_rx) = watch::channel(DeliveryOutcome::Pending);
        let output = OutputBuffer::new(delivery_tx);
        let worker_output = output.clone();
        let worker_status = status_tx.clone();
        let worker_metadata = self.metadata_revision.clone();
        spawn_cleanup_observer(
            status_tx.clone(),
            cancel.subscribe(),
            self.metadata_revision.clone(),
        );
        let (worker_done_tx, worker_done) = watch::channel(false);
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let native_worker_done = worker_done_tx.clone();
        let (joined, _) = watch::channel(false);
        let local_control = match &work {
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            ExecutionWork::LocalShell(control) => Some(control.clone()),
            #[cfg(all(test, any(target_os = "linux", target_os = "windows")))]
            ExecutionWork::LocalShellFixture(control, _, _, _) => Some(control.clone()),
            _ => None,
        };
        let android_shell_control = match &work {
            ExecutionWork::AndroidShell { control, .. } => Some(control.subscribe()),
            _ => None,
        };
        let mapping_control = match &work {
            ExecutionWork::DeviceMappingMutation { .. }
            | ExecutionWork::GlobalTargetedDeviceMappingMutation { .. } => {
                Some(MappingSubmissionControl::default())
            }
            #[cfg(test)]
            ExecutionWork::MappingSettlementFixture { .. } => {
                Some(MappingSubmissionControl::default())
            }
            _ => None,
        };
        let worker_mapping_control = mapping_control.clone();
        let mapping_invalidation_emitter = self.mapping_invalidation_emitter.clone();
        let native_cleanup_owner = local_control.is_some();
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let worker_session_id = id;
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let worker_execution_id = execution;
        let task = tokio::spawn(async move {
            let _completion = WorkerCompletionGuard {
                output: worker_output.clone(),
                status: worker_status.clone(),
                done: worker_done_tx,
                native_cleanup_owner,
            };
            let outcome = match work {
                #[cfg(test)]
                ExecutionWork::Synthetic(plan) => {
                    run_synthetic(plan, worker_output.clone(), cancel_rx.clone()).await
                }
                ExecutionWork::GlobalAdb {
                    operation,
                    server,
                    tracker,
                } => {
                    run_global_adb(
                        operation,
                        server,
                        tracker,
                        worker_output.clone(),
                        cancel_rx.clone(),
                    )
                    .await
                }
                ExecutionWork::DeviceAdb { operation, binding } => {
                    device::run_device_adb(
                        operation,
                        binding,
                        worker_output.clone(),
                        cancel_rx.clone(),
                        device::DeviceExecutionContext::BoundConsole,
                    )
                    .await
                }
                ExecutionWork::GlobalTargetedDeviceAdb { operation, binding } => {
                    device::run_device_adb(
                        operation,
                        binding,
                        worker_output.clone(),
                        cancel_rx.clone(),
                        device::DeviceExecutionContext::GlobalTargeted,
                    )
                    .await
                }
                ExecutionWork::GlobalTargetedDeviceMappingMutation { request, binding } => {
                    device::run_device_mapping_mutation(
                        request,
                        binding,
                        worker_mapping_control.expect("mapping control created before spawn"),
                        worker_output.clone(),
                        cancel_rx.clone(),
                        mapping_invalidation_emitter.clone(),
                        device::DeviceExecutionContext::GlobalTargeted,
                    )
                    .await
                }
                ExecutionWork::DeviceMappingMutation { request, binding } => {
                    device::run_device_mapping_mutation(
                        request,
                        binding,
                        worker_mapping_control.expect("mapping control created before spawn"),
                        worker_output.clone(),
                        cancel_rx.clone(),
                        mapping_invalidation_emitter.clone(),
                        device::DeviceExecutionContext::BoundConsole,
                    )
                    .await
                }
                #[cfg(test)]
                ExecutionWork::MappingSettlementFixture {
                    binding,
                    preflight,
                    submitted,
                    settlement,
                } => {
                    device::run_mapping_settlement_fixture(
                        binding,
                        worker_mapping_control
                            .expect("fixture mapping control created before spawn"),
                        worker_output.clone(),
                        cancel_rx.clone(),
                        preflight,
                        submitted,
                        settlement,
                    )
                    .await
                }
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                ExecutionWork::LocalShell(control) => local::start(local::LocalWorkerContext {
                    session: worker_session_id,
                    execution: worker_execution_id,
                    control,
                    output: worker_output.clone(),
                    cancel: cancel_rx.clone(),
                    status: worker_status.clone(),
                    worker_done: native_worker_done,
                    metadata: worker_metadata.clone(),
                    runtime: tokio::runtime::Handle::current(),
                })
                .await
                .unwrap_or(ExecutionOutcome::Failed),
                ExecutionWork::AndroidShell {
                    binding,
                    rows,
                    columns,
                    activation,
                    control,
                } => {
                    device::run_android_shell(
                        binding,
                        rows,
                        columns,
                        activation,
                        control,
                        worker_output.clone(),
                        cancel_rx.clone(),
                    )
                    .await
                }
                #[cfg(all(test, any(target_os = "linux", target_os = "windows")))]
                ExecutionWork::LocalShellFixture(control, program, args, mode) => {
                    local::start_fixture(
                        local::LocalWorkerContext {
                            session: worker_session_id,
                            execution: worker_execution_id,
                            control,
                            output: worker_output.clone(),
                            cancel: cancel_rx.clone(),
                            status: worker_status.clone(),
                            worker_done: native_worker_done,
                            metadata: worker_metadata.clone(),
                            runtime: tokio::runtime::Handle::current(),
                        },
                        program,
                        args,
                        mode,
                    )
                    .await
                    .unwrap_or(ExecutionOutcome::Failed)
                }
            };
            if native_cleanup_owner && worker_status.borrow().cleanup == CleanupState::Unresolved {
                return;
            }
            worker_output.close_after_worker().await;
            worker_status.send_modify(|snapshot| {
                snapshot.cleanup = CleanupState::Completed;
                snapshot.outcome = Some(outcome);
            });
            worker_metadata.send_modify(|revision| {
                *revision = revision
                    .checked_add(1)
                    .expect("terminal metadata revision exhausted");
            });
        });
        let abort = task.abort_handle();
        let session = state
            .sessions
            .get_mut(&id)
            .ok_or(TerminalError::InvalidSession)?;
        session.execution = Some(ExecutionRecord {
            snapshot: status_rx,
            status: status_tx,
            cancel,
            abort,
            task: Arc::new(Mutex::new(Some(task))),
            worker_done,
            joined,
            output: output.clone(),
            delivery: delivery_rx.clone(),
            local_control,
            android_shell_control,
            mapping_control,
        });
        session.lifecycle = SessionLifecycle::Executing;
        self.note_metadata_changed();
        let stream = OutputStream {
            buffer: output.clone(),
            closed: output.closed.subscribe(),
            delivery: delivery_rx,
            terminal: false,
        };
        Ok((execution, stream))
    }

    pub async fn execution_snapshot(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
    ) -> Result<ExecutionSnapshot, TerminalError> {
        let state = self.state.lock().await;
        let session = state
            .sessions
            .get(&session_id)
            .ok_or(TerminalError::InvalidSession)?;
        let execution = session
            .execution
            .as_ref()
            .filter(|record| record.snapshot.borrow().id == execution_id)
            .ok_or(TerminalError::InvalidExecution)?;
        let mut snapshot = *execution.snapshot.borrow();
        snapshot.delivery = *execution.delivery.borrow();
        Ok(snapshot)
    }

    pub async fn wait_execution_cleanup(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
    ) -> Result<ExecutionSnapshot, TerminalError> {
        let mut snapshot = {
            let state = self.state.lock().await;
            let session = state
                .sessions
                .get(&session_id)
                .ok_or(TerminalError::InvalidSession)?;
            session
                .execution
                .as_ref()
                .filter(|record| record.snapshot.borrow().id == execution_id)
                .ok_or(TerminalError::InvalidExecution)?
                .snapshot
                .clone()
        };
        wait_cleanup(&mut snapshot).await;
        self.execution_snapshot(session_id, execution_id).await
    }

    pub async fn cancel_execution(
        &self,
        session_id: SessionId,
        execution_id: ExecutionId,
    ) -> Result<bool, TerminalError> {
        let state = self.state.lock().await;
        let session = state
            .sessions
            .get(&session_id)
            .ok_or(TerminalError::InvalidSession)?;
        let record = session
            .execution
            .as_ref()
            .filter(|record| record.snapshot.borrow().id == execution_id)
            .ok_or(TerminalError::InvalidExecution)?;
        let (active, changed) = request_cancellation(&record.status);
        if !active {
            return Ok(false);
        }
        if let Some(control) = &record.mapping_control
            && control.request_cancel()
        {
            record.status.send_modify(|snapshot| {
                snapshot.outcome = Some(ExecutionOutcome::MappingMutationSettling)
            });
        }
        record.cancel.send_replace(true);
        if let Some(control) = &record.local_control {
            control.request_cancel();
        }
        if changed {
            self.note_metadata_changed();
        }
        Ok(true)
    }

    pub async fn close_session(&self, id: SessionId) -> Result<CloseOutcome, TerminalError> {
        let record = {
            let mut state = self.state.lock().await;
            let Some(session) = state.sessions.get_mut(&id) else {
                return Ok(CloseOutcome::AlreadyClosed);
            };
            session.lifecycle = SessionLifecycle::Closing;
            self.note_metadata_changed();
            if let Some(record) = session.execution.as_ref() {
                request_cancellation(&record.status);
                if let Some(control) = &record.mapping_control
                    && control.request_cancel()
                {
                    record.status.send_modify(|snapshot| {
                        snapshot.outcome = Some(ExecutionOutcome::MappingMutationSettling)
                    });
                }
                record.cancel.send_replace(true);
                if let Some(control) = &record.local_control {
                    control.request_cancel();
                }
                Some((
                    record.snapshot.clone(),
                    record.status.clone(),
                    record.abort.clone(),
                    record.task.clone(),
                    record.worker_done.clone(),
                    record.joined.clone(),
                    record.output.clone(),
                    record.local_control.clone(),
                    record.mapping_control.clone(),
                ))
            } else {
                None
            }
        };
        if let Some((
            mut snapshot,
            status,
            abort,
            task,
            worker_done,
            joined,
            output,
            local_control,
            mapping_control,
        )) = record
        {
            if snapshot.borrow().cleanup != CleanupState::Completed {
                let completed = timeout(CLOSE_TIMEOUT, wait_cleanup(&mut snapshot))
                    .await
                    .is_ok();
                if !completed {
                    if mapping_control
                        .as_ref()
                        .is_some_and(MappingSubmissionControl::has_submitted)
                    {
                        status.send_modify(|value| value.cleanup = CleanupState::Unresolved);
                        return Ok(CloseOutcome::CleanupUnresolved);
                    }
                    abort.abort();
                    if join_worker(
                        task.clone(),
                        worker_done.clone(),
                        joined.clone(),
                        status.clone(),
                        local_control.clone(),
                        FORCED_SHUTDOWN_GRACE,
                    )
                    .await
                    .is_err()
                    {
                        status.send_modify(|value| value.cleanup = CleanupState::Unresolved);
                        return Ok(CloseOutcome::CleanupUnresolved);
                    }
                    status.send_modify(|value| {
                        value.cleanup = CleanupState::Completed;
                        value.outcome.get_or_insert(ExecutionOutcome::Cancelled);
                    });
                }
            }
            if join_worker(
                task,
                worker_done,
                joined,
                status.clone(),
                local_control,
                FORCED_SHUTDOWN_GRACE,
            )
            .await
            .is_err()
            {
                status.send_modify(|value| value.cleanup = CleanupState::Unresolved);
                return Ok(CloseOutcome::CleanupUnresolved);
            }
            output.clear_for_shutdown().await;
        }
        let mut state = self.state.lock().await;
        state.sessions.remove(&id);
        self.note_metadata_changed();
        Ok(CloseOutcome::Closed)
    }

    pub async fn shutdown(&self) -> ShutdownReport {
        self.begin_shutdown();
        let records = {
            let mut state = self.state.lock().await;
            state.shutting_down = true;
            self.note_metadata_changed();
            state
                .sessions
                .values_mut()
                .filter_map(|session| {
                    session.lifecycle = SessionLifecycle::Closing;
                    session.execution.as_ref().map(|record| {
                        request_cancellation(&record.status);
                        record.cancel.send_replace(true);
                        if let Some(control) = &record.local_control {
                            control.request_cancel();
                        }
                        if let Some(control) = &record.mapping_control
                            && control.request_cancel()
                        {
                            record.status.send_modify(|snapshot| {
                                snapshot.outcome = Some(ExecutionOutcome::MappingMutationSettling)
                            });
                        }
                        (
                            record.snapshot.clone(),
                            record.status.clone(),
                            record.cancel.clone(),
                            record.abort.clone(),
                            record.task.clone(),
                            record.worker_done.clone(),
                            record.joined.clone(),
                            record.output.clone(),
                            record.local_control.clone(),
                            record.mapping_control.clone(),
                        )
                    })
                })
                .collect::<Vec<_>>()
        };
        let started = tokio::time::Instant::now();
        let mut unresolved = 0;
        let mut deadline_reached = false;
        for (
            _snapshot,
            _status,
            cancel,
            _abort,
            _task,
            _worker_done,
            _joined,
            output,
            _local_control,
            _mapping_control,
        ) in &records
        {
            let _ = cancel;
            output.clear_for_shutdown().await;
        }
        for (
            snapshot,
            _status,
            _cancel,
            _abort,
            _task,
            worker_done,
            _joined,
            _,
            _local_control,
            _mapping_control,
        ) in &records
        {
            let mut snapshot = snapshot.clone();
            let remaining = SHUTDOWN_TIMEOUT.saturating_sub(started.elapsed());
            if timeout(remaining, wait_cleanup(&mut snapshot))
                .await
                .is_err()
            {
                deadline_reached = true;
                break;
            }
            let _ = worker_done;
        }
        if deadline_reached {
            for (_, _, _, abort, _, _, _, _, _local_control, mapping_control) in &records {
                if !mapping_control
                    .as_ref()
                    .is_some_and(MappingSubmissionControl::has_submitted)
                {
                    abort.abort();
                }
            }
        }
        let forced_deadline = tokio::time::Instant::now() + FORCED_SHUTDOWN_GRACE;
        for (
            snapshot,
            status,
            _,
            abort,
            task,
            worker_done,
            joined,
            _,
            local_control,
            mapping_control,
        ) in &records
        {
            let remaining = forced_deadline.saturating_duration_since(tokio::time::Instant::now());
            if join_worker(
                task.clone(),
                worker_done.clone(),
                joined.clone(),
                status.clone(),
                local_control.clone(),
                remaining,
            )
            .await
            .is_err()
            {
                if !mapping_control
                    .as_ref()
                    .is_some_and(MappingSubmissionControl::has_submitted)
                {
                    abort.abort();
                }
                status.send_modify(|value| value.cleanup = CleanupState::Unresolved);
                unresolved += 1;
            } else if snapshot.borrow().cleanup != CleanupState::Completed {
                status.send_modify(|value| {
                    value.cleanup = CleanupState::Completed;
                    value.outcome.get_or_insert(ExecutionOutcome::Cancelled);
                });
            }
        }
        let mut state = self.state.lock().await;
        let cleaned = state.sessions.len().saturating_sub(unresolved);
        if unresolved == 0 {
            state.sessions.clear();
        } else {
            state.sessions.retain(|_, session| {
                session.execution.as_ref().is_some_and(|record| {
                    record.snapshot.borrow().cleanup == CleanupState::Unresolved
                })
            });
        }
        self.note_metadata_changed();
        ShutdownReport {
            cleaned_sessions: cleaned,
            unresolved_sessions: unresolved,
            deadline_reached: deadline_reached
                || unresolved > 0
                || started.elapsed() >= SHUTDOWN_TIMEOUT,
        }
    }
}

fn snapshot_session(id: SessionId, session: &Session) -> SessionSnapshot {
    let mut lifecycle = session.lifecycle;
    let latest_execution = session.execution.as_ref().map(|record| {
        let mut snapshot = *record.snapshot.borrow();
        snapshot.delivery = *record.delivery.borrow();
        if snapshot.cleanup == CleanupState::Completed
            && !matches!(*record.delivery.borrow(), DeliveryOutcome::Pending)
            && lifecycle == SessionLifecycle::Executing
        {
            lifecycle = SessionLifecycle::Idle;
        }
        snapshot
    });
    SessionSnapshot {
        id,
        kind: session.kind,
        lifecycle,
        latest_execution,
        device_binding: session.binding.as_ref().map(device::binding_snapshot),
    }
}

async fn wait_cleanup(snapshot: &mut watch::Receiver<ExecutionSnapshot>) {
    while snapshot.borrow().cleanup != CleanupState::Completed {
        if snapshot.changed().await.is_err() {
            break;
        }
    }
}

fn request_cancellation(status: &watch::Sender<ExecutionSnapshot>) -> (bool, bool) {
    let mut active = false;
    let mut changed = false;
    status.send_modify(|snapshot| match snapshot.cleanup {
        CleanupState::Running => {
            snapshot.cleanup = CleanupState::CancellationRequested;
            active = true;
            changed = true;
        }
        CleanupState::CancellationRequested | CleanupState::Unresolved => active = true,
        CleanupState::Completed => {}
    });
    (active, changed)
}

fn mark_cleanup_unresolved_if_pending(status: &watch::Sender<ExecutionSnapshot>) -> bool {
    let mut changed = false;
    status.send_modify(|snapshot| {
        if snapshot.cleanup == CleanupState::CancellationRequested {
            snapshot.cleanup = CleanupState::Unresolved;
            changed = true;
        }
    });
    changed
}

fn spawn_cleanup_observer(
    status: watch::Sender<ExecutionSnapshot>,
    mut cancel: watch::Receiver<bool>,
    metadata_revision: watch::Sender<u64>,
) {
    tokio::spawn(async move {
        let mut snapshot = status.subscribe();
        loop {
            match snapshot.borrow().cleanup {
                CleanupState::Completed => return,
                CleanupState::Unresolved => {
                    publish_metadata_revision(&metadata_revision);
                    return;
                }
                CleanupState::CancellationRequested => break,
                CleanupState::Running => {}
            }
            if *cancel.borrow() {
                break;
            }
            tokio::select! {
                changed = cancel.changed() => if changed.is_err() { return; },
                changed = snapshot.changed() => if changed.is_err() { return; },
            }
        }

        // This is an observation deadline only. Native worker handles and resources remain
        // owned by their existing execution record and platform worker after it expires.
        let deadline = tokio::time::Instant::now() + CLEANUP_OBSERVATION_TIMEOUT;
        loop {
            match snapshot.borrow().cleanup {
                CleanupState::Completed | CleanupState::Running => return,
                CleanupState::Unresolved => {
                    publish_metadata_revision(&metadata_revision);
                    return;
                }
                CleanupState::CancellationRequested => {}
            }
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    if mark_cleanup_unresolved_if_pending(&status) {
                        publish_metadata_revision(&metadata_revision);
                    }
                    return;
                }
                changed = snapshot.changed() => if changed.is_err() { return; },
            }
        }
    });
}

fn publish_metadata_revision(revision: &watch::Sender<u64>) {
    revision.send_modify(|current| {
        *current = current
            .checked_add(1)
            .expect("terminal metadata revision exhausted");
    });
}

enum GlobalResult {
    Runtime(crate::adb::runtime::ValidatedRuntime),
    Devices(Vec<AdbDevice>),
}

#[derive(Debug, Clone, Copy)]
enum GlobalFailure {
    RuntimeUnavailable,
    ServerUnavailable,
    ServerIncompatible,
    DiscoveryStopped,
    DiscoveryStarting,
    DiscoveryRetrying,
    DiscoveryUninitialized,
    OperationInProgress,
}

impl GlobalFailure {
    fn message(self) -> &'static str {
        match self {
            Self::RuntimeUnavailable => "Selected ADB runtime information is unavailable.",
            Self::ServerUnavailable => "The compatible ADB server is unavailable.",
            Self::ServerIncompatible => "The ADB server is incompatible with the selected runtime.",
            Self::DiscoveryStopped => "Device discovery is stopped.",
            Self::DiscoveryStarting => "Device discovery is starting.",
            Self::DiscoveryRetrying => {
                "Device discovery is retrying; a current device listing is unavailable."
            }
            Self::DiscoveryUninitialized => "The current device listing is not initialized.",
            Self::OperationInProgress => {
                "Another ADB operation or lifecycle change is in progress."
            }
        }
    }

    fn outcome(self) -> ExecutionOutcome {
        match self {
            Self::RuntimeUnavailable => ExecutionOutcome::RuntimeUnavailable,
            Self::ServerUnavailable => ExecutionOutcome::ServerUnavailable,
            Self::ServerIncompatible => ExecutionOutcome::ServerIncompatible,
            Self::OperationInProgress => ExecutionOutcome::OperationInProgress,
            Self::DiscoveryStopped
            | Self::DiscoveryStarting
            | Self::DiscoveryRetrying
            | Self::DiscoveryUninitialized => ExecutionOutcome::TrackerUnavailable,
        }
    }
}

async fn run_global_adb(
    operation: GlobalAdbOperation,
    server: Arc<ServerSupervisor>,
    tracker: Arc<TrackerSupervisor>,
    output: Arc<OutputBuffer>,
    mut cancel: watch::Receiver<bool>,
) -> ExecutionOutcome {
    if *cancel.borrow() {
        return ExecutionOutcome::Cancelled;
    }
    let result = tokio::select! {
        biased;
        changed = cancel.changed() => {
            let _ = changed;
            return ExecutionOutcome::Cancelled;
        }
        result = acquire_global_result(operation, server, tracker) => result,
    };

    let write_result = match result {
        Ok(result) => write_global_result(result, operation, &output, cancel.clone()).await,
        Err(failure) => {
            let mut writer = BoundedOutputWriter::new(output.clone(), cancel.clone());
            let message = format!("Error: {}\n", failure.message());
            match writer.write_sanitized(&message).await {
                Ok(()) => match writer.flush().await {
                    Ok(()) => Err(failure.outcome()),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            }
        }
    };

    match write_result {
        Ok(()) => ExecutionOutcome::Completed,
        Err(ExecutionOutcome::Cancelled) => ExecutionOutcome::Cancelled,
        Err(outcome) => outcome,
    }
}

async fn acquire_global_result(
    operation: GlobalAdbOperation,
    server: Arc<ServerSupervisor>,
    tracker: Arc<TrackerSupervisor>,
) -> Result<GlobalResult, GlobalFailure> {
    match operation {
        GlobalAdbOperation::Version => server
            .runtime_manager()
            .selected_runtime()
            .await
            .map(GlobalResult::Runtime)
            .map_err(|_| GlobalFailure::RuntimeUnavailable),
        GlobalAdbOperation::Devices | GlobalAdbOperation::DevicesExpanded => {
            let admission = server
                .admit()
                .await
                .map_err(|error| map_admission_error(&server, error))?;
            let snapshot = tracker.snapshot();
            let result = current_devices(snapshot)?;
            drop(admission);
            Ok(GlobalResult::Devices(result))
        }
    }
}

fn map_admission_error(server: &ServerSupervisor, error: AdbError) -> GlobalFailure {
    match error {
        AdbError::OperationInProgress => GlobalFailure::OperationInProgress,
        _ if server
            .snapshot()
            .status
            .is_some_and(|status| status.compatibility_mismatch) =>
        {
            GlobalFailure::ServerIncompatible
        }
        _ => GlobalFailure::ServerUnavailable,
    }
}

fn current_devices(snapshot: TrackerSnapshot) -> Result<Vec<AdbDevice>, GlobalFailure> {
    match snapshot.status {
        TrackerStatus::Running if snapshot.initialized => Ok(snapshot.devices),
        TrackerStatus::Retrying => Err(GlobalFailure::DiscoveryRetrying),
        TrackerStatus::Starting => Err(GlobalFailure::DiscoveryStarting),
        TrackerStatus::Stopped => Err(GlobalFailure::DiscoveryStopped),
        TrackerStatus::Running => Err(GlobalFailure::DiscoveryUninitialized),
    }
}

async fn write_global_result(
    result: GlobalResult,
    operation: GlobalAdbOperation,
    output: &Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
) -> Result<(), ExecutionOutcome> {
    let mut writer = BoundedOutputWriter::new(output.clone(), cancel);
    match result {
        GlobalResult::Runtime(runtime) => {
            writer.write_sanitized("Selected ADB runtime\n").await?;
            writer
                .write_sanitized(&format!(
                    "Source: {}\n",
                    runtime_source_label(runtime.source)
                ))
                .await?;
            writer.write_sanitized("Version: ").await?;
            writer.write_field(&runtime.version).await?;
            writer.write_sanitized("\nProtocol: ").await?;
            writer.write_field(&runtime.protocol_version).await?;
            writer.write_sanitized("\nSelected executable: ").await?;
            writer.write_field(&runtime.path.to_string_lossy()).await?;
            writer.write_sanitized("\n").await?;
        }
        GlobalResult::Devices(devices) => {
            writer
                .write_sanitized("ADB Workbench current device registry\n")
                .await?;
            if devices.is_empty() {
                writer.write_sanitized("No devices\n").await?;
            } else {
                for device in &devices {
                    writer.write_field(&device.serial).await?;
                    writer.write_sanitized("\t").await?;
                    writer.write_field(&device.state).await?;
                    if matches!(operation, GlobalAdbOperation::DevicesExpanded) {
                        write_optional_field(&mut writer, "product", device.product.as_deref())
                            .await?;
                        write_optional_field(&mut writer, "model", device.model.as_deref()).await?;
                        write_optional_field(&mut writer, "device", device.device.as_deref())
                            .await?;
                        if let Some(transport_id) = device.transport_id {
                            writer
                                .write_sanitized(&format!("\ttransport_id:{transport_id}"))
                                .await?;
                        }
                        write_optional_field(&mut writer, "usb", device.usb.as_deref()).await?;
                    }
                    writer.write_sanitized("\n").await?;
                }
            }
        }
    }
    writer.flush().await
}

async fn write_optional_field(
    writer: &mut BoundedOutputWriter,
    name: &str,
    value: Option<&str>,
) -> Result<(), ExecutionOutcome> {
    if let Some(value) = value {
        writer.write_sanitized(&format!("\t{name}:")).await?;
        writer.write_field(value).await?;
    }
    Ok(())
}

fn runtime_source_label(source: RuntimeSource) -> &'static str {
    match source {
        RuntimeSource::System => "System",
        RuntimeSource::Managed => "Managed",
        RuntimeSource::Custom => "Custom",
    }
}

struct BoundedOutputWriter {
    output: Arc<OutputBuffer>,
    cancel: watch::Receiver<bool>,
    channel: OutputChannel,
    chunk: Vec<u8>,
    total: usize,
}

impl BoundedOutputWriter {
    fn new(output: Arc<OutputBuffer>, cancel: watch::Receiver<bool>) -> Self {
        Self::with_channel(output, cancel, OutputChannel::Workbench)
    }

    fn with_channel(
        output: Arc<OutputBuffer>,
        cancel: watch::Receiver<bool>,
        channel: OutputChannel,
    ) -> Self {
        Self {
            output,
            cancel,
            channel,
            chunk: Vec::with_capacity(OUTPUT_LINE_CAPACITY),
            total: 0,
        }
    }

    async fn write_sanitized(&mut self, text: &str) -> Result<(), ExecutionOutcome> {
        for character in text.chars() {
            if character.is_control() && character != '\n' && character != '\t' {
                for escaped in character.escape_default() {
                    self.write_char(escaped).await?;
                }
            } else {
                self.write_char(character).await?;
            }
        }
        Ok(())
    }

    async fn write_field(&mut self, text: &str) -> Result<(), ExecutionOutcome> {
        for character in text.chars() {
            if character.is_control() || character == '\n' || character == '\t' {
                for escaped in character.escape_default() {
                    self.write_char(escaped).await?;
                }
            } else {
                self.write_char(character).await?;
            }
        }
        Ok(())
    }

    async fn write_char(&mut self, character: char) -> Result<(), ExecutionOutcome> {
        let mut encoded = [0; 4];
        let bytes = character.encode_utf8(&mut encoded).as_bytes();
        if self.total.saturating_add(bytes.len()) > MAX_EXECUTION_OUTPUT {
            self.output.fail(DeliveryFailure::OutputLimitExceeded);
            return Err(ExecutionOutcome::OutputDeliveryFailed);
        }
        if self.chunk.len().saturating_add(bytes.len()) > MAX_OUTPUT_CHUNK {
            self.flush().await?;
        }
        for byte in bytes {
            self.chunk.push(*byte);
            self.total += 1;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), ExecutionOutcome> {
        if self.chunk.is_empty() {
            return Ok(());
        }
        let bytes = std::mem::replace(&mut self.chunk, Vec::with_capacity(OUTPUT_LINE_CAPACITY));
        self.output
            .push(bytes, self.channel, self.cancel.clone())
            .await
            .map_err(|failure| {
                if failure == DeliveryFailure::WorkerFailed && *self.cancel.borrow() {
                    ExecutionOutcome::Cancelled
                } else {
                    ExecutionOutcome::OutputDeliveryFailed
                }
            })
    }
}

struct WorkerCompletionGuard {
    output: Arc<OutputBuffer>,
    status: watch::Sender<ExecutionSnapshot>,
    done: watch::Sender<bool>,
    native_cleanup_owner: bool,
}

impl Drop for WorkerCompletionGuard {
    fn drop(&mut self) {
        let current = *self.status.borrow();
        if current.cleanup != CleanupState::Completed {
            self.output.fail(DeliveryFailure::WorkerFailed);
            self.status.send_modify(|snapshot| {
                if snapshot.cleanup != CleanupState::Completed {
                    if self.native_cleanup_owner {
                        // The native PTY owner publishes completion only after it has reaped
                        // the child, dropped the PTY descriptors and returned from its thread.
                        snapshot.cleanup = CleanupState::Unresolved;
                    } else {
                        snapshot.cleanup = CleanupState::Completed;
                        snapshot.outcome.get_or_insert(
                            if current.cleanup == CleanupState::CancellationRequested {
                                ExecutionOutcome::Cancelled
                            } else {
                                ExecutionOutcome::Failed
                            },
                        );
                    }
                    if !self.native_cleanup_owner {
                        snapshot.cleanup = CleanupState::Completed;
                        snapshot.outcome.get_or_insert(
                            if current.cleanup == CleanupState::CancellationRequested {
                                ExecutionOutcome::Cancelled
                            } else {
                                ExecutionOutcome::Failed
                            },
                        );
                    }
                }
            });
        }
        if !self.native_cleanup_owner || current.cleanup == CleanupState::Completed {
            self.done.send_replace(true);
        }
    }
}

async fn join_worker(
    task: Arc<Mutex<Option<JoinHandle<()>>>>,
    mut worker_done: watch::Receiver<bool>,
    joined: watch::Sender<bool>,
    status: watch::Sender<ExecutionSnapshot>,
    local_control: Option<Arc<local::LocalShellControl>>,
    limit: Duration,
) -> Result<(), ()> {
    timeout(limit, async {
        let mut native_settled = false;
        if let Some(control) = &local_control {
            let outcome = control.wait_native_exit().await;
            let native_join = control.join_native().await;
            let outcome = outcome?;
            native_join?;
            status.send_modify(|snapshot| {
                snapshot.cleanup = CleanupState::Completed;
                snapshot.outcome = Some(outcome);
            });
            native_settled = true;
        }
        while !native_settled && !*worker_done.borrow() {
            worker_done.changed().await.map_err(|_| ())?;
        }
        loop {
            if *joined.borrow() {
                return Ok(());
            }
            let handle = {
                let mut slot = task.lock().await;
                if slot.as_ref().is_some_and(JoinHandle::is_finished) {
                    slot.take()
                } else {
                    None
                }
            };
            if let Some(handle) = handle {
                // Do not remove a handle until Tokio confirms the task is finished. This
                // prevents a join timeout from detaching a task between cleanup and join.
                let _ = handle.await;
                joined.send_replace(true);
                return Ok(());
            }
            if task.lock().await.is_none() {
                let mut joined_rx = joined.subscribe();
                if !*joined_rx.borrow() {
                    joined_rx.changed().await.map_err(|_| ())?;
                }
            } else {
                tokio::task::yield_now().await;
            }
        }
    })
    .await
    .map_err(|_| ())?
}

#[cfg(test)]
async fn run_synthetic(
    plan: SyntheticPlan,
    output: Arc<OutputBuffer>,
    mut cancel: watch::Receiver<bool>,
) -> ExecutionOutcome {
    struct ResourceDrop {
        observed: Option<tokio::sync::oneshot::Sender<()>>,
    }
    impl Drop for ResourceDrop {
        fn drop(&mut self) {
            if let Some(sender) = self.observed.take() {
                let _ = sender.send(());
            }
        }
    }
    let SyntheticPlan {
        chunks,
        behavior,
        cleanup_observed,
    } = plan;
    let _resource = ResourceDrop {
        observed: cleanup_observed,
    };
    for chunk in chunks {
        let writer_cancel = cancel.clone();
        tokio::select! {
            _ = cancel.changed() => return ExecutionOutcome::Cancelled,
            result = output.push(chunk, OutputChannel::Workbench, writer_cancel) => if result.is_err() {
                return if *cancel.borrow() { ExecutionOutcome::Cancelled } else { ExecutionOutcome::OutputDeliveryFailed };
            },
        }
    }
    match behavior {
        SyntheticBehavior::Complete => ExecutionOutcome::Completed,
        SyntheticBehavior::Fail => ExecutionOutcome::Failed,
        SyntheticBehavior::WaitForCancellation => {
            let _ = cancel.changed().await;
            ExecutionOutcome::Cancelled
        }
        SyntheticBehavior::Gate { ready, release } => {
            let _ = ready.send(());
            tokio::select! {
                _ = cancel.changed() => ExecutionOutcome::Cancelled,
                _ = release => ExecutionOutcome::Completed,
            }
        }
        SyntheticBehavior::HoldForCleanup { ready, release } => {
            let _ = ready.send(());
            let _ = release.await;
            ExecutionOutcome::Completed
        }
        SyntheticBehavior::Stall { ready } => {
            let _ = ready.send(());
            std::future::pending::<()>().await;
            ExecutionOutcome::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::supervisor::{TrackerSnapshot, TrackerStatus};
    use std::{ffi::OsString, net::SocketAddr, sync::MutexGuard};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        time::{Duration, timeout},
    };

    const INTEGRATION_TIMEOUT: Duration = Duration::from_secs(3);
    static TEST_SERVER_ENDPOINT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct TestServerEndpoint {
        _guard: MutexGuard<'static, ()>,
        old_socket: Option<OsString>,
        old_address: Option<OsString>,
        old_port: Option<OsString>,
    }

    impl TestServerEndpoint {
        fn install(address: SocketAddr) -> Self {
            let guard = TEST_SERVER_ENDPOINT_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let old_socket = std::env::var_os("ADB_SERVER_SOCKET");
            let old_address = std::env::var_os("ANDROID_ADB_SERVER_ADDRESS");
            let old_port = std::env::var_os("ANDROID_ADB_SERVER_PORT");
            // The backend resolves its established process environment configuration on every
            // protocol operation. Tests run serially so this synthetic loopback endpoint cannot
            // race another test's endpoint resolution.
            unsafe {
                std::env::set_var(
                    "ADB_SERVER_SOCKET",
                    format!("tcp:{}:{}", address.ip(), address.port()),
                );
                std::env::remove_var("ANDROID_ADB_SERVER_ADDRESS");
                std::env::remove_var("ANDROID_ADB_SERVER_PORT");
            }
            Self {
                _guard: guard,
                old_socket,
                old_address,
                old_port,
            }
        }
    }

    impl Drop for TestServerEndpoint {
        fn drop(&mut self) {
            // Restore exactly the endpoint environment that was present before the fixture.
            unsafe {
                match self.old_socket.take() {
                    Some(value) => std::env::set_var("ADB_SERVER_SOCKET", value),
                    None => std::env::remove_var("ADB_SERVER_SOCKET"),
                }
                match self.old_address.take() {
                    Some(value) => std::env::set_var("ANDROID_ADB_SERVER_ADDRESS", value),
                    None => std::env::remove_var("ANDROID_ADB_SERVER_ADDRESS"),
                }
                match self.old_port.take() {
                    Some(value) => std::env::set_var("ANDROID_ADB_SERVER_PORT", value),
                    None => std::env::remove_var("ANDROID_ADB_SERVER_PORT"),
                }
            }
        }
    }

    async fn fixture_listener() -> (TcpListener, TestServerEndpoint) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let endpoint = TestServerEndpoint::install(listener.local_addr().unwrap());
        (listener, endpoint)
    }

    async fn read_smart_request(stream: &mut TcpStream) -> Vec<u8> {
        timeout(INTEGRATION_TIMEOUT, async {
            let mut header = [0; 4];
            stream.read_exact(&mut header).await.unwrap();
            let length = usize::from_str_radix(std::str::from_utf8(&header).unwrap(), 16).unwrap();
            let mut payload = vec![0; length];
            stream.read_exact(&mut payload).await.unwrap();
            payload
        })
        .await
        .expect("synthetic smart-socket request was not completed")
    }

    async fn write_smart_frame(stream: &mut TcpStream, status: &[u8; 4], payload: &[u8]) {
        stream.write_all(status).await.unwrap();
        stream
            .write_all(format!("{:04x}", payload.len()).as_bytes())
            .await
            .unwrap();
        stream.write_all(payload).await.unwrap();
    }

    fn fixture_tracker(devices: &[(&str, u32)]) -> Arc<TrackerSupervisor> {
        let tracker = Arc::new(TrackerSupervisor::new());
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: devices
                .iter()
                .map(|(serial, transport_id)| {
                    let mut device = device(serial, "device");
                    device.transport_id = Some(*transport_id);
                    device
                })
                .collect(),
            ..TrackerSnapshot::default()
        });
        tracker
    }

    fn manager_with_event_capture(
        events: Arc<std::sync::Mutex<Vec<MappingInvalidationEvent>>>,
    ) -> TerminalManager {
        let emitter: MappingInvalidationEmitter = Arc::new(move |event| {
            events.lock().unwrap().push(event);
        });
        TerminalManager::with_invalidation_emitter(
            ConnectivityOperationGate::default(),
            Some(emitter),
        )
    }

    async fn finish_global_command(
        manager: &TerminalManager,
        session: SessionId,
        execution: ExecutionId,
        mut output: OutputStream,
    ) -> ExecutionSnapshot {
        timeout(INTEGRATION_TIMEOUT, async {
            while let Some(chunk) = output.next().await {
                chunk.ack();
            }
            let _ = output.finish().await;
            manager
                .wait_execution_cleanup(session, execution)
                .await
                .unwrap()
        })
        .await
        .expect("global command worker did not settle within the fixture bound")
    }

    fn device(serial: &str, state: &str) -> AdbDevice {
        AdbDevice {
            serial: serial.into(),
            state: state.into(),
            product: None,
            model: None,
            device: None,
            transport_id: None,
            usb: None,
        }
    }

    fn test_server() -> Arc<ServerSupervisor> {
        let runtime = crate::adb::runtime::tests::manager_with_unavailable_custom_runtime(
            "terminal-server-fixture",
        );
        let server = Arc::new(ServerSupervisor::new(Arc::new(runtime)));
        server.mark_test_running();
        server
    }

    #[cfg(target_os = "linux")]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct FixtureProcessIdentity {
        pid: libc::pid_t,
        process_group: libc::pid_t,
        session: libc::pid_t,
        start_time: u64,
    }

    #[cfg(target_os = "linux")]
    fn read_fixture_process(pid: libc::pid_t) -> Option<(FixtureProcessIdentity, char)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, fields) = stat.rsplit_once(") ")?;
        let fields = fields.split_whitespace().collect::<Vec<_>>();
        Some((
            FixtureProcessIdentity {
                pid,
                process_group: fields.get(2)?.parse().ok()?,
                session: fields.get(3)?.parse().ok()?,
                start_time: fields.get(19)?.parse().ok()?,
            },
            fields.first()?.chars().next()?,
        ))
    }

    #[cfg(target_os = "linux")]
    fn fixture_process_matches(identity: FixtureProcessIdentity) -> bool {
        read_fixture_process(identity.pid).is_some_and(|(current, _)| current == identity)
    }

    #[cfg(target_os = "linux")]
    struct ExactFixtureProcess(Option<FixtureProcessIdentity>);

    #[cfg(target_os = "linux")]
    impl ExactFixtureProcess {
        async fn terminate_and_wait(&mut self) {
            let Some(identity) = self.0 else {
                return;
            };
            if let Some((current, state)) = read_fixture_process(identity.pid)
                && current == identity
                && state != 'Z'
            {
                // This test-owned process is signalled only while PID, process group, session
                // and kernel start time still match the identity captured from the fixture.
                unsafe {
                    libc::kill(identity.pid, libc::SIGKILL);
                }
            }
            timeout(Duration::from_secs(2), async {
                loop {
                    match read_fixture_process(identity.pid) {
                        Some((current, state)) if current == identity && state != 'Z' => {
                            tokio::task::yield_now().await;
                        }
                        _ => break,
                    }
                }
            })
            .await
            .expect("exact fixture process must stop within its watchdog");
            self.0 = None;
        }

        async fn assert_stopped(&self) {
            let Some(identity) = self.0 else {
                return;
            };
            timeout(Duration::from_secs(2), async {
                loop {
                    match read_fixture_process(identity.pid) {
                        Some((current, state)) if current == identity && state != 'Z' => {
                            tokio::task::yield_now().await;
                        }
                        _ => break,
                    }
                }
            })
            .await
            .expect("exact fixture process must stop within its watchdog");
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for ExactFixtureProcess {
        fn drop(&mut self) {
            let Some(identity) = self.0 else {
                return;
            };
            if let Some((current, state)) = read_fixture_process(identity.pid)
                && current == identity
                && state != 'Z'
            {
                unsafe {
                    libc::kill(identity.pid, libc::SIGKILL);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    async fn assert_fixture_process_reaped(identity: FixtureProcessIdentity) {
        timeout(Duration::from_secs(2), async {
            loop {
                if !fixture_process_matches(identity) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("direct fixture child should be reaped by its PTY worker");
    }

    #[cfg(target_os = "linux")]
    async fn assert_session_snapshot_settles(
        manager: &TerminalManager,
        session: SessionId,
        execution: ExecutionId,
    ) -> ExecutionSnapshot {
        timeout(
            Duration::from_secs(3),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .expect("PTY worker cleanup exceeded its fixture deadline")
        .unwrap()
    }

    #[cfg(target_os = "linux")]
    fn assert_background_retains_slave(fixture: &BackgroundTerminalFixture) {
        let identity = fixture.background.0.unwrap();
        let (current, state) = read_fixture_process(identity.pid).expect("job must still exist");
        assert_eq!(current, identity);
        assert_ne!(state, 'Z', "background job must still be running");
        let slave = std::fs::read_link(format!("/proc/{}/fd/1", identity.pid)).unwrap();
        assert!(
            slave.starts_with("/dev/pts/"),
            "background job must retain its PTY slave, got {slave:?}"
        );
    }

    #[cfg(target_os = "linux")]
    struct BackgroundTerminalFixture {
        session: SessionId,
        execution: ExecutionId,
        stream: OutputStream,
        shell: ExactFixtureProcess,
        background: ExactFixtureProcess,
        shell_group: libc::pid_t,
        terminal_foreground_group: libc::pid_t,
        terminal_session: libc::pid_t,
    }

    #[cfg(target_os = "linux")]
    async fn start_background_terminal_fixture(
        manager: &TerminalManager,
        mode: &'static str,
    ) -> BackgroundTerminalFixture {
        let program = std::env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            "terminal::local::linux_impl::pty_fixture_child".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ];
        let (session, execution, mut stream) = manager
            .create_local_shell_fixture(program, args, mode)
            .await
            .unwrap();
        let mut transcript = Vec::new();
        let (parent_line, child_line) = timeout(Duration::from_secs(4), async {
            loop {
                let chunk = stream.next().await.unwrap_or_else(|| {
                    panic!(
                        "background fixture output ended before reporting both identities: {}",
                        String::from_utf8_lossy(&transcript)
                    )
                });
                assert!(chunk.bytes().len() <= MAX_OUTPUT_CHUNK);
                transcript.extend_from_slice(chunk.bytes());
                chunk.ack();
                let text = String::from_utf8_lossy(&transcript);
                let parent = text
                    .lines()
                    .find(|line| line.starts_with("PTY_FIXTURE_BACKGROUND_PARENT "));
                let child = text
                    .lines()
                    .find(|line| line.starts_with("PTY_FIXTURE_BACKGROUND_CHILD "));
                if let (Some(parent), Some(child)) = (parent, child) {
                    break (parent.to_owned(), child.to_owned());
                }
            }
        })
        .await
        .expect("background fixture startup exceeded its watchdog");
        let field = |line: &str, name: &str| -> i64 {
            line.split_whitespace()
                .find_map(|field| field.strip_prefix(&format!("{name}=")))
                .unwrap_or_else(|| panic!("fixture omitted {name}: {line}"))
                .parse()
                .unwrap()
        };
        let shell = FixtureProcessIdentity {
            pid: field(&parent_line, "pid") as libc::pid_t,
            process_group: field(&parent_line, "pgrp") as libc::pid_t,
            session: field(&parent_line, "sid") as libc::pid_t,
            start_time: field(&parent_line, "start") as u64,
        };
        let background_pid = field(&child_line, "pid") as libc::pid_t;
        let child_group = field(&child_line, "pgrp") as libc::pid_t;
        let child_session = field(&child_line, "sid") as libc::pid_t;
        let tty_session = field(&child_line, "tty_sid") as libc::pid_t;
        let background = timeout(Duration::from_secs(1), async {
            loop {
                if let Some((identity, state)) = read_fixture_process(background_pid)
                    && state != 'Z'
                {
                    break identity;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background fixture process was not observable");
        assert_eq!(background.process_group, child_group);
        assert_eq!(background.session, child_session);
        assert_eq!(background.process_group, background.pid);
        assert_ne!(background.process_group, shell.process_group);
        assert_ne!(
            background.process_group,
            field(&parent_line, "fg") as libc::pid_t
        );
        assert_eq!(background.session, shell.session);
        assert_eq!(tty_session, shell.session);
        assert_eq!(field(&parent_line, "child"), i64::from(background.pid));
        if let Some((current, _)) = read_fixture_process(shell.pid) {
            assert_eq!(current, shell, "fixture shell PID must not be reused");
        }

        BackgroundTerminalFixture {
            session,
            execution,
            stream,
            shell: ExactFixtureProcess(Some(shell)),
            background: ExactFixtureProcess(Some(background)),
            shell_group: shell.process_group,
            terminal_foreground_group: field(&parent_line, "fg") as libc::pid_t,
            terminal_session: shell.session,
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn normal_shell_exit_reaps_shell_and_releases_pty_while_background_group_survives() {
        let manager = TerminalManager::new();
        let mut fixture =
            start_background_terminal_fixture(&manager, "background-group-parent-exit").await;
        assert_eq!(fixture.shell_group, fixture.terminal_foreground_group);
        assert_eq!(
            fixture.terminal_session,
            fixture.background.0.unwrap().session
        );

        let snapshot =
            assert_session_snapshot_settles(&manager, fixture.session, fixture.execution).await;
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Completed));
        assert_fixture_process_reaped(fixture.shell.0.unwrap()).await;
        assert_background_retains_slave(&fixture);

        timeout(Duration::from_secs(2), async {
            while let Some(chunk) = fixture.stream.next().await {
                chunk.ack();
            }
        })
        .await
        .expect("output stream must settle after PTY master closure");
        assert_eq!(fixture.stream.finish().await, DeliveryOutcome::Completed);
        assert_eq!(
            manager
                .execution_snapshot(fixture.session, fixture.execution)
                .await
                .unwrap()
                .delivery,
            DeliveryOutcome::Completed
        );

        fixture.background.terminate_and_wait().await;
        fixture.shell.assert_stopped().await;
        manager.close_session(fixture.session).await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancellation_reaps_shell_and_releases_pty_without_killing_background_group() {
        let manager = TerminalManager::new();
        let mut fixture =
            start_background_terminal_fixture(&manager, "background-group-parent-wait").await;
        assert_eq!(fixture.shell_group, fixture.terminal_foreground_group);
        assert!(
            manager
                .cancel_execution(fixture.session, fixture.execution)
                .await
                .unwrap()
        );

        let snapshot =
            assert_session_snapshot_settles(&manager, fixture.session, fixture.execution).await;
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Cancelled));
        assert_fixture_process_reaped(fixture.shell.0.unwrap()).await;
        assert_background_retains_slave(&fixture);

        timeout(Duration::from_secs(2), async {
            while let Some(chunk) = fixture.stream.next().await {
                chunk.ack();
            }
        })
        .await
        .expect("cancelled execution output must close");
        assert_eq!(fixture.stream.finish().await, DeliveryOutcome::Completed);
        fixture.background.terminate_and_wait().await;
        fixture.shell.assert_stopped().await;
        assert_eq!(
            manager.close_session(fixture.session).await.unwrap(),
            CloseOutcome::Closed
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn session_close_reaps_shell_but_does_not_claim_background_group_cleanup() {
        let manager = TerminalManager::new();
        let mut fixture =
            start_background_terminal_fixture(&manager, "background-group-parent-wait").await;
        let (mut status, delivery) = {
            let state = manager.state.lock().await;
            let record = state.sessions[&fixture.session].execution.as_ref().unwrap();
            (record.snapshot.clone(), record.delivery.clone())
        };

        assert_eq!(
            manager.close_session(fixture.session).await.unwrap(),
            CloseOutcome::Closed
        );
        while status.borrow().cleanup != CleanupState::Completed {
            status.changed().await.unwrap();
        }
        assert_eq!(
            *delivery.borrow(),
            DeliveryOutcome::Failed(DeliveryFailure::ManagerShutdown)
        );
        assert_fixture_process_reaped(fixture.shell.0.unwrap()).await;
        assert_background_retains_slave(&fixture);
        assert_eq!(
            fixture.stream.finish().await,
            DeliveryOutcome::Failed(DeliveryFailure::ManagerShutdown)
        );

        fixture.background.terminate_and_wait().await;
        fixture.shell.assert_stopped().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn manager_shutdown_reaps_shell_but_does_not_claim_background_group_cleanup() {
        let manager = TerminalManager::new();
        let mut fixture =
            start_background_terminal_fixture(&manager, "background-group-parent-wait").await;
        let (mut status, delivery) = {
            let state = manager.state.lock().await;
            let record = state.sessions[&fixture.session].execution.as_ref().unwrap();
            (record.snapshot.clone(), record.delivery.clone())
        };

        let report = manager.shutdown().await;
        assert_eq!(report.unresolved_sessions, 0);
        assert_eq!(report.cleaned_sessions, 1);
        while status.borrow().cleanup != CleanupState::Completed {
            status.changed().await.unwrap();
        }
        assert_eq!(
            *delivery.borrow(),
            DeliveryOutcome::Failed(DeliveryFailure::ManagerShutdown)
        );
        assert_fixture_process_reaped(fixture.shell.0.unwrap()).await;
        assert_background_retains_slave(&fixture);
        assert_eq!(
            fixture.stream.finish().await,
            DeliveryOutcome::Failed(DeliveryFailure::ManagerShutdown)
        );

        fixture.background.terminate_and_wait().await;
        fixture.shell.assert_stopped().await;
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[tokio::test]
    async fn local_shell_sessions_share_the_application_session_limit() {
        let manager = TerminalManager::new();
        for _ in 0..MAX_SESSIONS {
            manager
                .create_session_kind(SessionKind::LocalInteractiveShell)
                .await
                .unwrap();
        }
        assert_eq!(
            manager
                .create_session_kind(SessionKind::LocalInteractiveShell)
                .await,
            Err(TerminalError::SessionLimit)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn local_shell_spawn_failure_releases_partially_initialized_pty() {
        let manager = TerminalManager::new();
        let (session, execution, mut stream) = manager
            .create_local_shell_fixture(
                std::path::PathBuf::from("/definitely/not/a/real/fixture"),
                Vec::new(),
                "io",
            )
            .await
            .unwrap();
        let snapshot = timeout(
            Duration::from_secs(2),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Failed));
        assert!(stream.next().await.is_none());
        let _ = stream.finish().await;
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            CloseOutcome::Closed
        );
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_conpty_fixture_transfers_bytes_and_settles_owned_job() {
        if !local::conpty_available() {
            return;
        }
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let (session, execution, mut stream) = timeout(
            Duration::from_secs(8),
            manager.create_local_shell_fixture(program, Vec::new(), "echo"),
        )
        .await
        .unwrap()
        .unwrap();

        let mut captured = Vec::new();
        timeout(Duration::from_secs(8), async {
            while !captured
                .windows(b"PTY_FIXTURE_READY".len())
                .any(|part| part == b"PTY_FIXTURE_READY")
            {
                let chunk = stream.next().await.expect("fixture announces readiness");
                captured.extend_from_slice(chunk.bytes());
                chunk.ack();
            }
        })
        .await
        .unwrap();

        let accepted = manager
            .queue_local_shell_input(session, execution, b"abcd\n")
            .await
            .unwrap();
        timeout(
            Duration::from_secs(8),
            manager.wait_local_shell_input_written(session, execution, accepted),
        )
        .await
        .unwrap()
        .unwrap();
        timeout(Duration::from_secs(8), async {
            while !captured
                .windows(b"PTY_FIXTURE_ECHO:abcd".len())
                .any(|part| part == b"PTY_FIXTURE_ECHO:abcd")
            {
                let Some(chunk) = stream.next().await else {
                    break;
                };
                captured.extend_from_slice(chunk.bytes());
                chunk.ack();
            }
        })
        .await
        .unwrap();
        assert!(
            captured
                .windows(b"PTY_FIXTURE_ECHO:abcd".len())
                .any(|part| part == b"PTY_FIXTURE_ECHO:abcd")
        );

        while let Some(chunk) = timeout(Duration::from_secs(8), stream.next())
            .await
            .unwrap()
        {
            chunk.ack();
        }
        let snapshot = timeout(
            Duration::from_secs(8),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Completed));
        manager.close_session(session).await.unwrap();
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_conpty_cancellation_settles_idle_fixture() {
        if !local::conpty_available() {
            return;
        }
        let manager = TerminalManager::new();
        let (session, execution, mut stream) = timeout(
            Duration::from_secs(8),
            manager.create_local_shell_fixture(
                std::env::current_exe().unwrap(),
                Vec::new(),
                "idle",
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(manager.cancel_execution(session, execution).await.unwrap());
        let snapshot = timeout(
            Duration::from_secs(8),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Cancelled));
        while let Some(chunk) = timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
        {
            chunk.ack();
        }
        let _ = stream.finish().await;
        manager.close_session(session).await.unwrap();
    }

    #[cfg(target_os = "windows")]
    async fn windows_wait_for_marker(stream: &mut OutputStream, marker: &[u8]) -> Vec<u8> {
        let mut captured = Vec::new();
        timeout(Duration::from_secs(12), async {
            loop {
                let chunk = stream.next().await.expect("fixture output marker");
                assert!(chunk.bytes().len() <= MAX_OUTPUT_CHUNK);
                captured.extend_from_slice(chunk.bytes());
                chunk.ack();
                if captured.windows(marker.len()).any(|part| part == marker) {
                    return;
                }
            }
        })
        .await
        .expect("native fixture marker timed out");
        captured
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_conpty_concurrent_sessions_keep_input_and_output_isolated() {
        if !local::conpty_available() {
            return;
        }
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let (first_session, first_execution, mut first_stream) = timeout(
            Duration::from_secs(8),
            manager.create_local_shell_fixture(program.clone(), Vec::new(), "echo"),
        )
        .await
        .unwrap()
        .unwrap();
        let (second_session, second_execution, mut second_stream) = timeout(
            Duration::from_secs(8),
            manager.create_local_shell_fixture(program, Vec::new(), "echo"),
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(first_session, second_session);
        assert_ne!(first_execution, second_execution);
        windows_wait_for_marker(&mut first_stream, b"PTY_FIXTURE_READY").await;
        windows_wait_for_marker(&mut second_stream, b"PTY_FIXTURE_READY").await;

        for (session, execution, bytes) in [
            (first_session, first_execution, b"AAAAA\n".as_slice()),
            (second_session, second_execution, b"BBBBB\n".as_slice()),
        ] {
            let sequence = manager
                .queue_local_shell_input(session, execution, bytes)
                .await
                .unwrap();
            timeout(
                Duration::from_secs(8),
                manager.wait_local_shell_input_written(session, execution, sequence),
            )
            .await
            .unwrap()
            .unwrap();
        }
        let first_echo =
            windows_wait_for_marker(&mut first_stream, b"PTY_FIXTURE_ECHO:AAAAA").await;
        let second_echo =
            windows_wait_for_marker(&mut second_stream, b"PTY_FIXTURE_ECHO:BBBBB").await;
        assert!(
            !first_echo
                .windows(b"PTY_FIXTURE_ECHO:BBBBB".len())
                .any(|part| part == b"PTY_FIXTURE_ECHO:BBBBB")
        );
        assert!(
            !second_echo
                .windows(b"PTY_FIXTURE_ECHO:AAAAA".len())
                .any(|part| part == b"PTY_FIXTURE_ECHO:AAAAA")
        );

        for (session, execution, stream) in [
            (first_session, first_execution, &mut first_stream),
            (second_session, second_execution, &mut second_stream),
        ] {
            while let Some(chunk) = timeout(Duration::from_secs(8), stream.next())
                .await
                .unwrap()
            {
                chunk.ack();
            }
            let snapshot = timeout(
                Duration::from_secs(8),
                manager.wait_execution_cleanup(session, execution),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(snapshot.cleanup, CleanupState::Completed);
        }
        manager.close_session(first_session).await.unwrap();
        manager.close_session(second_session).await.unwrap();
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_conpty_resizes_the_native_screen_and_coalesces_requests() {
        if !local::conpty_available() {
            return;
        }
        let manager = TerminalManager::new();
        let (session, execution, mut stream) = timeout(
            Duration::from_secs(8),
            manager.create_local_shell_fixture(
                std::env::current_exe().unwrap(),
                Vec::new(),
                "resize",
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let (second_session, second_execution, mut second_stream) = timeout(
            Duration::from_secs(8),
            manager.create_local_shell_fixture(
                std::env::current_exe().unwrap(),
                Vec::new(),
                "resize",
            ),
        )
        .await
        .unwrap()
        .unwrap();
        windows_wait_for_marker(&mut stream, b"PTY_FIXTURE_SIZE_INITIAL:24:80").await;
        windows_wait_for_marker(&mut second_stream, b"PTY_FIXTURE_SIZE_INITIAL:24:80").await;
        assert!(
            manager
                .resize_local_shell(session, execution, 40, 120)
                .await
                .unwrap()
        );
        assert!(
            !manager
                .resize_local_shell(session, execution, 40, 120)
                .await
                .unwrap()
        );
        assert!(
            manager
                .resize_local_shell(session, execution, 31, 101)
                .await
                .unwrap()
        );
        assert!(
            manager
                .resize_local_shell(second_session, second_execution, 42, 122)
                .await
                .unwrap()
        );
        let changed =
            windows_wait_for_marker(&mut stream, b"PTY_FIXTURE_SIZE_CHANGED:31:101").await;
        assert!(String::from_utf8_lossy(&changed).contains("PTY_FIXTURE_SIZE_CHANGED:31:101"));
        let second_changed =
            windows_wait_for_marker(&mut second_stream, b"PTY_FIXTURE_SIZE_CHANGED:42:122").await;
        assert!(
            String::from_utf8_lossy(&second_changed).contains("PTY_FIXTURE_SIZE_CHANGED:42:122")
        );
        assert_eq!(
            manager.resize_local_shell(session, execution, 0, 80).await,
            Err(TerminalError::InvalidTerminalSize)
        );
        while let Some(chunk) = timeout(Duration::from_secs(8), stream.next())
            .await
            .unwrap()
        {
            chunk.ack();
        }
        while let Some(chunk) = timeout(Duration::from_secs(8), second_stream.next())
            .await
            .unwrap()
        {
            chunk.ack();
        }
        timeout(
            Duration::from_secs(8),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .unwrap()
        .unwrap();
        timeout(
            Duration::from_secs(8),
            manager.wait_execution_cleanup(second_session, second_execution),
        )
        .await
        .unwrap()
        .unwrap();
        manager.close_session(session).await.unwrap();
        manager.close_session(second_session).await.unwrap();
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_conpty_terminates_owned_descendant_and_waits_for_job_settlement() {
        if !local::conpty_available() {
            return;
        }
        use windows_sys::Win32::{
            Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
            Storage::FileSystem::SYNCHRONIZE,
            System::{
                JobObjects::IsProcessInJob,
                Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
            },
        };

        struct ProcessHandle(HANDLE);
        impl Drop for ProcessHandle {
            fn drop(&mut self) {
                unsafe { CloseHandle(self.0) };
            }
        }

        let manager = TerminalManager::new();
        let (session, execution, mut stream) = timeout(
            Duration::from_secs(8),
            manager.create_local_shell_fixture(
                std::env::current_exe().unwrap(),
                Vec::new(),
                "descendant",
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let mut transcript =
            windows_wait_for_marker(&mut stream, b"PTY_FIXTURE_DESCENDANT_PID=").await;
        while !transcript
            .windows(2)
            .any(|window| window == b"\r\n" || window == b"\n\n")
            && !transcript.ends_with(b"\n")
        {
            let chunk = timeout(Duration::from_secs(8), stream.next())
                .await
                .unwrap()
                .expect("fixture completes descendant identity line");
            transcript.extend_from_slice(chunk.bytes());
            chunk.ack();
        }
        let transcript = String::from_utf8_lossy(&transcript);
        let pid = transcript
            .split("PTY_FIXTURE_DESCENDANT_PID=")
            .nth(1)
            .and_then(|tail| tail.split_whitespace().next())
            .expect("fixture reports the exact descendant PID")
            .parse::<u32>()
            .unwrap();
        let handle = ProcessHandle(unsafe {
            OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)
        });
        assert!(!handle.0.is_null() && handle.0 != INVALID_HANDLE_VALUE);
        let mut in_job = 0;
        assert_ne!(
            unsafe { IsProcessInJob(handle.0, std::ptr::null_mut(), &mut in_job) },
            0,
            "the exact reported descendant must be queryable"
        );
        assert_ne!(
            in_job, 0,
            "descendant inherited execution Job Object ownership"
        );

        let sequence = manager
            .queue_local_shell_input(session, execution, b"x\n")
            .await
            .unwrap();
        timeout(
            Duration::from_secs(8),
            manager.wait_local_shell_input_written(session, execution, sequence),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(handle.0, 8_000) },
            WAIT_OBJECT_0,
            "normal fixture shell exit must settle the owned descendant"
        );
        let snapshot = timeout(
            Duration::from_secs(8),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        while let Some(chunk) = timeout(Duration::from_secs(8), stream.next())
            .await
            .unwrap()
        {
            chunk.ack();
        }
        assert_eq!(stream.finish().await, DeliveryOutcome::Completed);
        manager.close_session(session).await.unwrap();
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_conpty_cancellation_is_independent_between_active_sessions() {
        if !local::conpty_available() {
            return;
        }
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let (first_session, first_execution, mut first_stream) = manager
            .create_local_shell_fixture(program.clone(), Vec::new(), "idle")
            .await
            .unwrap();
        let (second_session, second_execution, mut second_stream) = manager
            .create_local_shell_fixture(program, Vec::new(), "idle")
            .await
            .unwrap();
        assert!(
            manager
                .cancel_execution(first_session, first_execution)
                .await
                .unwrap()
        );
        let first = timeout(
            Duration::from_secs(8),
            manager.wait_execution_cleanup(first_session, first_execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(first.cleanup, CleanupState::Completed);
        assert_eq!(
            manager
                .execution_snapshot(second_session, second_execution)
                .await
                .unwrap()
                .cleanup,
            CleanupState::Running
        );
        assert!(
            manager
                .cancel_execution(second_session, second_execution)
                .await
                .unwrap()
        );
        for (session, execution, stream) in [
            (first_session, first_execution, &mut first_stream),
            (second_session, second_execution, &mut second_stream),
        ] {
            while let Some(chunk) = timeout(Duration::from_secs(3), stream.next())
                .await
                .unwrap()
            {
                chunk.ack();
            }
            assert_eq!(
                timeout(
                    Duration::from_secs(8),
                    manager.wait_execution_cleanup(session, execution),
                )
                .await
                .unwrap()
                .unwrap()
                .cleanup,
                CleanupState::Completed
            );
            manager.close_session(session).await.unwrap();
        }
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_conpty_output_saturation_cancels_and_cleans_up_before_delivery_settles() {
        if !local::conpty_available() {
            return;
        }
        let manager = TerminalManager::new();
        let (session, execution, mut stream) = manager
            .create_local_shell_fixture(std::env::current_exe().unwrap(), Vec::new(), "flood")
            .await
            .unwrap();
        let output = {
            let state = manager.state.lock().await;
            state
                .sessions
                .get(&session)
                .and_then(|session| session.execution.as_ref())
                .expect("fixture execution is registered")
                .output
                .clone()
        };
        let mut held = Vec::new();
        timeout(Duration::from_secs(12), async {
            while output.budget.available_permits() > 0 {
                held.push(
                    stream
                        .next()
                        .await
                        .expect("flood output while credits remain"),
                );
            }
        })
        .await
        .expect("fixture should saturate the existing byte-credit budget");
        assert_eq!(output.budget.available_permits(), 0);
        assert!(
            held.iter()
                .all(|chunk| chunk.bytes().len() <= MAX_OUTPUT_CHUNK)
        );

        assert!(manager.cancel_execution(session, execution).await.unwrap());
        let snapshot = timeout(
            Duration::from_secs(8),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        drop(held);
        drop(stream);
        assert!(matches!(
            manager
                .execution_snapshot(session, execution)
                .await
                .unwrap()
                .delivery,
            DeliveryOutcome::Failed(_)
        ));
        manager.close_session(session).await.unwrap();
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_conpty_manager_shutdown_settles_multiple_native_workers() {
        if !local::conpty_available() {
            return;
        }
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let mut executions = vec![
            manager
                .create_local_shell_fixture(program.clone(), Vec::new(), "flood")
                .await
                .unwrap(),
            manager
                .create_local_shell_fixture(program.clone(), Vec::new(), "idle")
                .await
                .unwrap(),
            manager
                .create_local_shell_fixture(program.clone(), Vec::new(), "idle")
                .await
                .unwrap(),
        ];

        let flood_output = {
            let state = manager.state.lock().await;
            state
                .sessions
                .get(&executions[0].0)
                .and_then(|session| session.execution.as_ref())
                .expect("flood execution is registered")
                .output
                .clone()
        };
        timeout(Duration::from_secs(12), async {
            while flood_output.budget.available_permits() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("unconsumed flood must reach bounded output backpressure");

        let (input_session, input_execution, _) = &executions[1];
        let input = vec![b'I'; 16 * 1024];
        let mut last_input_sequence = 0;
        for _ in 0..4 {
            last_input_sequence = manager
                .queue_local_shell_input(*input_session, *input_execution, &input)
                .await
                .expect("bounded fixture input is accepted before shutdown");
        }
        assert!(
            timeout(
                Duration::from_millis(250),
                manager.wait_local_shell_input_written(
                    *input_session,
                    *input_execution,
                    last_input_sequence
                )
            )
            .await
            .is_err(),
            "non-reading fixture should retain an input write at shutdown"
        );

        let ids = executions
            .iter()
            .map(|(session, execution, _)| (*session, *execution))
            .collect::<Vec<_>>();
        assert_eq!(
            ids.iter()
                .map(|(session, _)| *session)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            3
        );
        let shutdown = timeout(Duration::from_secs(5), manager.shutdown())
            .await
            .expect("shared shutdown deadline must bound all ConPTY workers");
        assert_eq!(shutdown.cleaned_sessions, 3);
        assert_eq!(shutdown.unresolved_sessions, 0);
        assert!(!shutdown.deadline_reached);
        for (_, _, stream) in executions.drain(..) {
            drop(stream);
        }
        for (session, execution) in ids {
            let snapshot = manager.execution_snapshot(session, execution).await;
            // Successful shutdown disposes session records. Native settlement was reflected
            // in the report before disposal, so a missing post-shutdown snapshot is expected.
            assert!(matches!(snapshot, Err(TerminalError::InvalidSession)));
        }
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_conpty_partial_startup_failures_settle_owned_resources() {
        if !local::conpty_available() {
            return;
        }
        for fault in [
            "fault-after-pseudoconsole",
            "fault-assign-process",
            "fault-resume-thread",
        ] {
            let manager = TerminalManager::new();
            let (session, execution, mut stream) = timeout(
                Duration::from_secs(8),
                manager.create_local_shell_fixture(
                    std::env::current_exe().unwrap(),
                    Vec::new(),
                    fault,
                ),
            )
            .await
            .unwrap()
            .unwrap();
            let snapshot = timeout(
                Duration::from_secs(8),
                manager.wait_execution_cleanup(session, execution),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(snapshot.cleanup, CleanupState::Completed);
            assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Failed));
            assert!(stream.next().await.is_none());
            let _ = stream.finish().await;
            manager.close_session(session).await.unwrap();
        }
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_conpty_flood_is_consumed_incrementally_above_sixteen_mib() {
        if !local::conpty_available() {
            return;
        }
        let manager = TerminalManager::new();
        let (session, execution, mut stream) = timeout(
            Duration::from_secs(8),
            manager.create_local_shell_fixture(
                std::env::current_exe().unwrap(),
                Vec::new(),
                "flood",
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let bytes_read = timeout(Duration::from_secs(45), async {
            let mut bytes_read = 0usize;
            while let Some(chunk) = stream.next().await {
                bytes_read += chunk.bytes().len();
                chunk.ack();
            }
            bytes_read
        })
        .await
        .unwrap();
        assert!(bytes_read >= 16 * 1024 * 1024);
        let snapshot = timeout(
            Duration::from_secs(8),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Completed));
        manager.close_session(session).await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn local_shell_fixture_transfers_bytes_and_reaps_without_adb_services() {
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            "terminal::local::linux_impl::pty_fixture_child".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ];
        let (session, execution, mut stream) = timeout(
            Duration::from_secs(3),
            manager.create_local_shell_fixture(program, args, "io"),
        )
        .await
        .unwrap()
        .unwrap();

        let mut captured: Vec<u8> = Vec::new();
        timeout(Duration::from_secs(3), async {
            while !captured
                .windows(b"PTY_FIXTURE_READY".len())
                .any(|part| part == b"PTY_FIXTURE_READY")
            {
                let chunk = stream
                    .next()
                    .await
                    .expect("fixture should announce readiness");
                captured.extend_from_slice(chunk.bytes());
                chunk.ack();
            }
        })
        .await
        .unwrap();

        let accepted = manager
            .queue_local_shell_input(session, execution, b"abcd\n")
            .await
            .unwrap();
        timeout(
            Duration::from_secs(2),
            manager.wait_local_shell_input_written(session, execution, accepted),
        )
        .await
        .unwrap()
        .unwrap();
        timeout(Duration::from_secs(3), async {
            while !captured
                .windows(b"PTY_FIXTURE_ECHO:abcd".len())
                .any(|part| part == b"PTY_FIXTURE_ECHO:abcd")
            {
                let Some(chunk) = stream.next().await else {
                    break;
                };
                captured.extend_from_slice(chunk.bytes());
                chunk.ack();
            }
        })
        .await
        .unwrap();
        assert!(
            captured
                .windows(b"PTY_FIXTURE_ECHO:abcd".len())
                .any(|part| part == b"PTY_FIXTURE_ECHO:abcd")
        );
        while let Some(chunk) = timeout(Duration::from_secs(3), stream.next())
            .await
            .unwrap()
        {
            chunk.ack();
        }
        let execution_state = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(execution_state.cleanup, CleanupState::Completed);
        assert_eq!(execution_state.outcome, Some(ExecutionOutcome::Completed));
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            CloseOutcome::Closed
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn local_shell_cancellation_settles_native_owner() {
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            "terminal::local::linux_impl::pty_fixture_child".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ];
        let (session, execution, mut stream) = timeout(
            Duration::from_secs(3),
            manager.create_local_shell_fixture(program, args, "raw"),
        )
        .await
        .unwrap()
        .unwrap();
        let mut ready = Vec::new();
        timeout(Duration::from_secs(3), async {
            while !ready
                .windows(b"PTY_FIXTURE_READY".len())
                .any(|part| part == b"PTY_FIXTURE_READY")
            {
                let chunk = stream
                    .next()
                    .await
                    .expect("fixture should announce readiness");
                ready.extend_from_slice(chunk.bytes());
                chunk.ack();
            }
        })
        .await
        .unwrap();
        assert!(manager.cancel_execution(session, execution).await.unwrap());
        let result = timeout(
            Duration::from_secs(2),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.cleanup, CleanupState::Completed);
        assert_eq!(result.outcome, Some(ExecutionOutcome::Cancelled));
        while let Some(chunk) = timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
        {
            chunk.ack();
        }
        let _ = stream.finish().await;
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            CloseOutcome::Closed
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn concurrent_local_shell_sessions_keep_streams_isolated() {
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let args = || {
            vec![
                "--exact".into(),
                "terminal::local::linux_impl::pty_fixture_child".into(),
                "--nocapture".into(),
                "--test-threads=1".into(),
            ]
        };
        let (first_session, first_execution, mut first) = manager
            .create_local_shell_fixture(program.clone(), args(), "io")
            .await
            .unwrap();
        let (second_session, second_execution, mut second) = manager
            .create_local_shell_fixture(program, args(), "io")
            .await
            .unwrap();

        async fn consume_until(stream: &mut OutputStream, marker: &[u8]) -> Vec<u8> {
            let mut output = Vec::new();
            timeout(Duration::from_secs(3), async {
                while !output.windows(marker.len()).any(|part| part == marker) {
                    let chunk = stream.next().await.expect("fixture output should arrive");
                    output.extend_from_slice(chunk.bytes());
                    chunk.ack();
                }
            })
            .await
            .unwrap();
            output
        }
        let _ = consume_until(&mut first, b"PTY_FIXTURE_READY").await;
        let mut second_output = consume_until(&mut second, b"PTY_FIXTURE_READY").await;
        let sequence = manager
            .queue_local_shell_input(second_session, second_execution, b"WXYZ\n")
            .await
            .unwrap();
        timeout(
            Duration::from_secs(2),
            manager.wait_local_shell_input_written(second_session, second_execution, sequence),
        )
        .await
        .unwrap()
        .unwrap();
        second_output.extend(consume_until(&mut second, b"PTY_FIXTURE_ECHO:WXYZ").await);
        assert!(
            second_output
                .windows(b"PTY_FIXTURE_ECHO:WXYZ".len())
                .any(|part| part == b"PTY_FIXTURE_ECHO:WXYZ")
        );
        assert!(
            !second_output
                .windows(b"PTY_FIXTURE_ECHO:abcd".len())
                .any(|part| part == b"PTY_FIXTURE_ECHO:abcd")
        );

        assert!(
            manager
                .cancel_execution(first_session, first_execution)
                .await
                .unwrap()
        );
        let first_result = timeout(
            Duration::from_secs(2),
            manager.wait_execution_cleanup(first_session, first_execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(first_result.outcome, Some(ExecutionOutcome::Cancelled));
        while let Some(chunk) = timeout(Duration::from_secs(2), second.next())
            .await
            .unwrap()
        {
            chunk.ack();
        }
        while let Some(chunk) = timeout(Duration::from_secs(2), first.next()).await.unwrap() {
            chunk.ack();
        }
        let _ = first.finish().await;
        let _ = second.finish().await;
        assert_eq!(
            manager.close_session(first_session).await.unwrap(),
            CloseOutcome::Closed
        );
        assert_eq!(
            manager.close_session(second_session).await.unwrap(),
            CloseOutcome::Closed
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn local_shell_resize_changes_native_pty_dimensions() {
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            "terminal::local::linux_impl::pty_fixture_child".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ];
        let (session, execution, mut stream) = manager
            .create_local_shell_fixture(program, args, "resize")
            .await
            .unwrap();

        async fn consume_size(stream: &mut OutputStream, marker: &[u8]) {
            let mut output = Vec::new();
            timeout(Duration::from_secs(3), async {
                while !output.windows(marker.len()).any(|part| part == marker) {
                    let chunk = stream.next().await.expect("PTY size should be reported");
                    output.extend_from_slice(chunk.bytes());
                    chunk.ack();
                }
            })
            .await
            .expect("PTY resize fixture must respond within its deadline");
        }

        consume_size(&mut stream, b"PTY_FIXTURE_SIZE:24:80").await;
        assert!(
            manager
                .resize_local_shell(session, execution, 31, 101)
                .await
                .unwrap()
        );
        consume_size(&mut stream, b"PTY_FIXTURE_SIZE:31:101").await;
        assert!(
            !manager
                .resize_local_shell(session, execution, 31, 101)
                .await
                .unwrap()
        );
        assert!(manager.cancel_execution(session, execution).await.unwrap());
        let snapshot = timeout(
            Duration::from_secs(2),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        while let Some(chunk) = stream.next().await {
            chunk.ack();
        }
        let _ = stream.finish().await;
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            CloseOutcome::Closed
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn local_shell_streams_sixteen_mib_incrementally() {
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            "terminal::local::linux_impl::pty_fixture_child".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ];
        let (session, execution, mut stream) = manager
            .create_local_shell_fixture(program, args, "flood")
            .await
            .unwrap();
        let received = timeout(Duration::from_secs(15), async {
            let mut received = 0usize;
            while let Some(chunk) = stream.next().await {
                assert!(chunk.bytes().len() <= MAX_OUTPUT_CHUNK);
                received += chunk.bytes().len();
                chunk.ack();
            }
            received
        })
        .await
        .expect("incremental PTY stream should complete within the fixture deadline");
        assert!(received >= 16 * 1024 * 1024);
        assert_eq!(
            manager
                .wait_execution_cleanup(session, execution)
                .await
                .unwrap()
                .cleanup,
            CleanupState::Completed
        );
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            CloseOutcome::Closed
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn local_shell_cancellation_is_independent_of_saturated_output_budget() {
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            "terminal::local::linux_impl::pty_fixture_child".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ];
        let (session, execution, mut stream) = manager
            .create_local_shell_fixture(program, args, "flood")
            .await
            .unwrap();
        let output = {
            let state = manager.state.lock().await;
            state.sessions[&session]
                .execution
                .as_ref()
                .unwrap()
                .output
                .clone()
        };
        let mut held = Vec::new();
        timeout(Duration::from_secs(3), async {
            while output.budget.available_permits() >= MAX_OUTPUT_CHUNK {
                if let Some(chunk) = stream.next().await {
                    held.push(chunk);
                }
            }
        })
        .await
        .expect("fixture should fill the bounded output budget");
        assert!(output.budget.available_permits() < MAX_OUTPUT_CHUNK);
        assert!(manager.cancel_execution(session, execution).await.unwrap());
        let result = timeout(
            Duration::from_secs(2),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.cleanup, CleanupState::Completed);
        assert_eq!(result.outcome, Some(ExecutionOutcome::Cancelled));
        drop(held);
        while let Some(chunk) = timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
        {
            chunk.ack();
        }
        let _ = stream.finish().await;
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            CloseOutcome::Closed
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn child_exit_closes_a_slave_retained_by_owned_foreground_descendant() {
        let manager = TerminalManager::new();
        let program = std::env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            "terminal::local::linux_impl::pty_fixture_child".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ];
        let (session, execution, mut stream) = manager
            .create_local_shell_fixture(program, args, "descendant-parent")
            .await
            .unwrap();
        let mut captured: Vec<u8> = Vec::new();
        let pid = timeout(Duration::from_secs(3), async {
            loop {
                if let Some(start) = captured
                    .windows(b"PTY_FIXTURE_DESCENDANT_PID=".len())
                    .position(|part| part == b"PTY_FIXTURE_DESCENDANT_PID=")
                {
                    let tail = &captured[start + b"PTY_FIXTURE_DESCENDANT_PID=".len()..];
                    if let Some(end) = tail.iter().position(|byte| !byte.is_ascii_digit()) {
                        return std::str::from_utf8(&tail[..end])
                            .unwrap()
                            .parse::<libc::pid_t>()
                            .unwrap();
                    }
                }
                let chunk = stream
                    .next()
                    .await
                    .expect("parent fixture must report its child PID");
                captured.extend_from_slice(chunk.bytes());
                chunk.ack();
            }
        })
        .await
        .unwrap();
        let foreground_identity = timeout(Duration::from_secs(1), async {
            loop {
                if let Some((identity, state)) = read_fixture_process(pid)
                    && state != 'Z'
                {
                    break identity;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("foreground descendant identity must be observable");
        assert_eq!(
            foreground_identity.process_group,
            foreground_identity.session
        );
        let mut fixture_process = ExactFixtureProcess(Some(foreground_identity));

        timeout(Duration::from_secs(3), async {
            while let Some(chunk) = stream.next().await {
                chunk.ack();
            }
        })
        .await
        .expect("worker should close the PTY after the direct child exits");
        let result = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(result.cleanup, CleanupState::Completed);

        fixture_process.assert_stopped().await;
        fixture_process.0 = None;
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            CloseOutcome::Closed
        );
    }

    #[test]
    fn production_ids_are_lossless_canonical_decimal_strings() {
        let session: SessionId = serde_json::from_str("\"9007199254740993\"").unwrap();
        assert_eq!(
            serde_json::to_string(&session).unwrap(),
            "\"9007199254740993\""
        );
        let execution: ExecutionId = serde_json::from_str("\"18446744073709551615\"").unwrap();
        assert_eq!(
            serde_json::to_string(&execution).unwrap(),
            "\"18446744073709551615\""
        );
        assert!(serde_json::from_str::<SessionId>("9007199254740993").is_err());
        assert!(serde_json::from_str::<ExecutionId>("\"01\"").is_err());
        assert!(serde_json::from_str::<ExecutionId>("\"0\"").is_err());
    }

    async fn next_bytes(stream: &mut OutputStream) -> Option<Vec<u8>> {
        stream.next().await.map(|chunk| {
            let bytes = chunk.bytes().to_vec();
            chunk.ack();
            bytes
        })
    }

    #[tokio::test]
    async fn sessions_have_unique_ids_and_enforce_capacity() {
        let manager = TerminalManager::new();
        let mut ids = Vec::new();
        for _ in 0..MAX_SESSIONS {
            ids.push(manager.create_session().await.unwrap());
        }
        assert_eq!(
            ids.iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            MAX_SESSIONS
        );
        assert_eq!(
            manager.create_session().await,
            Err(TerminalError::SessionLimit)
        );
        manager.close_session(ids[3]).await.unwrap();
        let replacement = manager.create_session().await.unwrap();
        assert!(replacement > *ids.last().unwrap());
        assert_eq!(
            manager.inspect_session(ids[3]).await,
            Err(TerminalError::InvalidSession)
        );
    }

    #[tokio::test]
    async fn execution_ids_are_unique_and_streams_keep_execution_boundaries() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (first, mut output) = manager
            .start_synthetic(session, SyntheticPlan::complete(vec![b"one".to_vec()]))
            .await
            .unwrap();
        assert_eq!(next_bytes(&mut output).await, Some(b"one".to_vec()));
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
        assert_eq!(
            manager
                .execution_snapshot(session, first)
                .await
                .unwrap()
                .outcome,
            Some(ExecutionOutcome::Completed)
        );
        let (second, mut next) = manager
            .start_synthetic(session, SyntheticPlan::complete(vec![b"two".to_vec()]))
            .await
            .unwrap();
        assert_ne!(first, second);
        assert_eq!(
            manager.cancel_execution(session, first).await,
            Err(TerminalError::InvalidExecution)
        );
        assert_eq!(next_bytes(&mut next).await, Some(b"two".to_vec()));
        assert_eq!(next.finish().await, DeliveryOutcome::Completed);
    }

    #[tokio::test]
    async fn sessions_execute_concurrently_but_reject_same_session_overlap() {
        let manager = TerminalManager::new();
        let first = manager.create_session().await.unwrap();
        let second = manager.create_session().await.unwrap();
        let (first_execution, first_stream) = manager
            .start_synthetic(first, SyntheticPlan::wait_for_cancellation())
            .await
            .unwrap();
        assert_eq!(
            manager
                .start_synthetic(first, SyntheticPlan::complete(vec![]))
                .await
                .err(),
            Some(TerminalError::ExecutionBusy)
        );
        let (second_execution, second_stream) = manager
            .start_synthetic(second, SyntheticPlan::complete(vec![]))
            .await
            .unwrap();
        assert_ne!(first_execution, second_execution);
        assert_eq!(second_stream.finish().await, DeliveryOutcome::Completed);
        manager
            .cancel_execution(first, first_execution)
            .await
            .unwrap();
        assert_eq!(first_stream.finish().await, DeliveryOutcome::Completed);
        assert_eq!(
            manager
                .wait_execution_cleanup(first, first_execution)
                .await
                .unwrap()
                .outcome,
            Some(ExecutionOutcome::Cancelled)
        );
        let (next_execution, mut next_stream) = manager
            .start_synthetic(first, SyntheticPlan::complete(vec![b"next".to_vec()]))
            .await
            .unwrap();
        assert_ne!(first_execution, next_execution);
        assert_eq!(
            manager.cancel_execution(first, first_execution).await,
            Err(TerminalError::InvalidExecution)
        );
        assert_eq!(next_bytes(&mut next_stream).await, Some(b"next".to_vec()));
        assert_eq!(next_stream.finish().await, DeliveryOutcome::Completed);
        manager.close_session(first).await.unwrap();
    }

    #[tokio::test]
    async fn preserves_binary_bytes_and_output_order() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let bytes = vec![vec![0xff, 0x00, b'a'], vec![0x80, 0xfe]];
        let (id, mut output) = manager
            .start_synthetic(session, SyntheticPlan::complete(bytes.clone()))
            .await
            .unwrap();
        assert_eq!(next_bytes(&mut output).await, Some(bytes[0].clone()));
        assert_eq!(next_bytes(&mut output).await, Some(bytes[1].clone()));
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
        assert_eq!(
            manager
                .execution_snapshot(session, id)
                .await
                .unwrap()
                .cleanup,
            CleanupState::Completed
        );
    }

    #[tokio::test]
    async fn failed_execution_keeps_session_usable_after_delivery_settles() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (id, mut output) = manager
            .start_synthetic(
                session,
                SyntheticPlan {
                    chunks: vec![b"before failure".to_vec()],
                    behavior: SyntheticBehavior::Fail,
                    cleanup_observed: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            next_bytes(&mut output).await,
            Some(b"before failure".to_vec())
        );
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
        assert_eq!(
            manager
                .execution_snapshot(session, id)
                .await
                .unwrap()
                .outcome,
            Some(ExecutionOutcome::Failed)
        );
        let (next_id, next_output) = manager
            .start_synthetic(session, SyntheticPlan::complete(vec![]))
            .await
            .unwrap();
        assert_ne!(id, next_id);
        assert_eq!(next_output.finish().await, DeliveryOutcome::Completed);
    }

    #[tokio::test]
    async fn rejects_oversized_chunks_without_starting_worker() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let plan = SyntheticPlan::complete(vec![vec![0; MAX_OUTPUT_CHUNK + 1]]);
        assert_eq!(
            manager.start_synthetic(session, plan).await.err(),
            Some(TerminalError::OutputChunkTooLarge)
        );
        assert_eq!(
            manager
                .inspect_session(session)
                .await
                .unwrap()
                .latest_execution,
            None
        );
        let too_much = SyntheticPlan::complete(vec![vec![0; MAX_OUTPUT_CHUNK]; MAX_SESSIONS + 1]);
        assert_eq!(
            manager.start_synthetic(session, too_much).await.err(),
            Some(TerminalError::OutputPlanTooLarge)
        );
    }

    #[tokio::test]
    async fn output_budget_bounds_queued_and_handed_off_chunks_and_cancel_stays_live() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel();
        let plan = SyntheticPlan {
            chunks: vec![vec![7; MAX_OUTPUT_CHUNK]; OUTPUT_BUDGET / MAX_OUTPUT_CHUNK],
            behavior: SyntheticBehavior::WaitForCancellation,
            cleanup_observed: Some(cleanup_tx),
        };
        let (id, mut output) = manager.start_synthetic(session, plan).await.unwrap();
        // Let the producer fill the byte budget and block on the next chunk.
        timeout(Duration::from_secs(1), async {
            while output.buffer.budget.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("producer should fill the configured byte budget");
        assert_eq!(output.buffer.budget.available_permits(), 0);
        assert_eq!(manager.cancel_execution(session, id).await, Ok(true));
        timeout(Duration::from_secs(1), cleanup_rx)
            .await
            .unwrap()
            .unwrap();
        let snapshot = manager.execution_snapshot(session, id).await.unwrap();
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Cancelled));
        drop(output.next().await);
        output.buffer.clear_for_shutdown().await;
        assert_eq!(
            output.finish().await,
            DeliveryOutcome::Failed(DeliveryFailure::ManagerShutdown)
        );
    }

    #[tokio::test]
    async fn worker_cleanup_precedes_delayed_output_acknowledgement() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel();
        let plan = SyntheticPlan {
            chunks: vec![b"queued".to_vec()],
            behavior: SyntheticBehavior::Complete,
            cleanup_observed: Some(cleanup_tx),
        };
        let (id, mut output) = manager.start_synthetic(session, plan).await.unwrap();
        timeout(Duration::from_secs(1), cleanup_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            manager
                .execution_snapshot(session, id)
                .await
                .unwrap()
                .cleanup,
            CleanupState::Completed
        );
        assert_eq!(next_bytes(&mut output).await, Some(b"queued".to_vec()));
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
    }

    #[tokio::test]
    async fn closing_active_session_cancels_and_disposes_only_after_cleanup() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel();
        let mut plan = SyntheticPlan::wait_for_cancellation();
        plan.cleanup_observed = Some(cleanup_tx);
        let (_execution, stream) = manager.start_synthetic(session, plan).await.unwrap();
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            CloseOutcome::Closed
        );
        timeout(Duration::from_secs(1), cleanup_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            manager.inspect_session(session).await,
            Err(TerminalError::InvalidSession)
        );
        drop(stream);
    }

    #[tokio::test]
    async fn concurrent_close_requests_wait_for_the_same_worker_join() {
        let manager = Arc::new(TerminalManager::new());
        let session = manager.create_session().await.unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (_id, _stream) = manager
            .start_synthetic(
                session,
                SyntheticPlan {
                    chunks: vec![],
                    behavior: SyntheticBehavior::Stall { ready: ready_tx },
                    cleanup_observed: None,
                },
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(1), ready_rx)
            .await
            .unwrap()
            .unwrap();
        let (first, second) = tokio::join!(
            manager.close_session(session),
            manager.close_session(session),
        );
        assert_ne!(first.unwrap(), CloseOutcome::CleanupUnresolved);
        assert_ne!(second.unwrap(), CloseOutcome::CleanupUnresolved);
        assert_eq!(
            manager.inspect_session(session).await,
            Err(TerminalError::InvalidSession)
        );
    }

    #[tokio::test]
    async fn closing_during_gated_startup_waits_for_worker_cleanup() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (_release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel();
        let plan = SyntheticPlan {
            chunks: vec![],
            behavior: SyntheticBehavior::Gate {
                ready: ready_tx,
                release: release_rx,
            },
            cleanup_observed: Some(cleanup_tx),
        };
        let (_execution, stream) = manager.start_synthetic(session, plan).await.unwrap();
        timeout(Duration::from_secs(1), ready_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            manager.close_session(session).await.unwrap(),
            CloseOutcome::Closed
        );
        timeout(Duration::from_secs(1), cleanup_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            manager.inspect_session(session).await,
            Err(TerminalError::InvalidSession)
        );
        assert_eq!(
            stream.finish().await,
            DeliveryOutcome::Failed(DeliveryFailure::ManagerShutdown)
        );
    }

    #[tokio::test]
    async fn shutdown_is_idempotent_bounded_and_rejects_new_work() {
        let manager = TerminalManager::new();
        let one = manager.create_session().await.unwrap();
        let two = manager.create_session().await.unwrap();
        let (_a, _stream_a) = manager
            .start_synthetic(one, SyntheticPlan::wait_for_cancellation())
            .await
            .unwrap();
        let (_b, _stream_b) = manager
            .start_synthetic(two, SyntheticPlan::wait_for_cancellation())
            .await
            .unwrap();
        let report = timeout(Duration::from_secs(2), manager.shutdown())
            .await
            .unwrap();
        assert_eq!(report.unresolved_sessions, 0);
        assert_eq!(
            manager.create_session().await,
            Err(TerminalError::ShuttingDown)
        );
        assert!(manager.shutdown().await.unresolved_sessions == 0);
    }

    #[tokio::test]
    async fn shutdown_forces_stalled_worker_disposal_and_observes_resource_drop() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel();
        let plan = SyntheticPlan {
            chunks: vec![],
            behavior: SyntheticBehavior::Stall { ready: ready_tx },
            cleanup_observed: Some(cleanup_tx),
        };
        let (_id, _stream) = manager.start_synthetic(session, plan).await.unwrap();
        timeout(Duration::from_secs(1), ready_rx)
            .await
            .unwrap()
            .unwrap();
        let report = timeout(Duration::from_secs(4), manager.shutdown())
            .await
            .unwrap();
        assert_eq!(report.unresolved_sessions, 0);
        assert!(report.deadline_reached);
        timeout(Duration::from_secs(1), cleanup_rx)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn shutdown_deadline_is_shared_across_many_stalled_workers() {
        let manager = TerminalManager::new();
        let mut ready = Vec::new();
        for _ in 0..8 {
            let session = manager.create_session().await.unwrap();
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            manager
                .start_synthetic(
                    session,
                    SyntheticPlan {
                        chunks: vec![],
                        behavior: SyntheticBehavior::Stall { ready: ready_tx },
                        cleanup_observed: None,
                    },
                )
                .await
                .unwrap();
            ready.push(ready_rx);
        }
        for signal in ready {
            timeout(Duration::from_secs(1), signal)
                .await
                .unwrap()
                .unwrap();
        }
        let started = tokio::time::Instant::now();
        let report = timeout(Duration::from_secs(4), manager.shutdown())
            .await
            .expect("shutdown policy must be global, not per worker");
        assert!(report.deadline_reached);
        assert_eq!(report.unresolved_sessions, 0);
        assert!(started.elapsed() < Duration::from_millis(3600));
    }

    #[tokio::test]
    async fn abandoned_consumer_has_explicit_delivery_failure_and_worker_cleans_up() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel();
        let plan = SyntheticPlan {
            chunks: vec![b"unread".to_vec()],
            behavior: SyntheticBehavior::Complete,
            cleanup_observed: Some(cleanup_tx),
        };
        let (id, stream) = manager.start_synthetic(session, plan).await.unwrap();
        drop(stream);
        timeout(Duration::from_secs(1), cleanup_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            manager
                .execution_snapshot(session, id)
                .await
                .unwrap()
                .delivery,
            DeliveryOutcome::Failed(DeliveryFailure::ConsumerAbandoned)
        );
    }

    #[tokio::test]
    async fn stalled_consumer_is_reported_without_holding_execution_cleanup() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (id, mut stream) = manager
            .start_synthetic(session, SyntheticPlan::complete(vec![b"held".to_vec()]))
            .await
            .unwrap();
        let held = stream.next().await.unwrap();
        assert_eq!(
            manager
                .wait_execution_cleanup(session, id)
                .await
                .unwrap()
                .cleanup,
            CleanupState::Completed
        );
        assert_eq!(
            stream.finish().await,
            DeliveryOutcome::Failed(DeliveryFailure::ConsumerStalled)
        );
        drop(held);
        assert_eq!(
            manager
                .execution_snapshot(session, id)
                .await
                .unwrap()
                .cleanup,
            CleanupState::Completed
        );
    }

    #[tokio::test]
    async fn cancellation_publishes_unresolved_and_late_cleanup_settles_same_execution() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let mut metadata = manager.subscribe_metadata();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (resource_tx, mut resource_rx) = tokio::sync::oneshot::channel();
        let plan = SyntheticPlan {
            chunks: Vec::new(),
            behavior: SyntheticBehavior::HoldForCleanup {
                ready: ready_tx,
                release: release_rx,
            },
            cleanup_observed: Some(resource_tx),
        };
        let (execution, stream) = manager.start_synthetic(session, plan).await.unwrap();
        timeout(Duration::from_secs(1), ready_rx)
            .await
            .unwrap()
            .unwrap();

        assert!(manager.cancel_execution(session, execution).await.unwrap());
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        // Repeating cancellation is idempotent and does not restart the first deadline.
        assert!(manager.cancel_execution(session, execution).await.unwrap());

        timeout(Duration::from_millis(1_200), async {
            loop {
                metadata.changed().await.unwrap();
                if manager
                    .execution_snapshot(session, execution)
                    .await
                    .unwrap()
                    .cleanup
                    == CleanupState::Unresolved
                {
                    break;
                }
            }
        })
        .await
        .expect("unresolved state must be published without closing the session");

        assert_eq!(
            manager
                .inspect_session(session)
                .await
                .unwrap()
                .latest_execution
                .unwrap()
                .cleanup,
            CleanupState::Unresolved
        );
        assert!(matches!(
            resource_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(
            manager
                .execution_snapshot(session, execution)
                .await
                .unwrap()
                .delivery,
            DeliveryOutcome::Pending
        );
        assert!(matches!(
            manager
                .start_synthetic(session, SyntheticPlan::complete(Vec::new()))
                .await,
            Err(TerminalError::ExecutionBusy)
        ));

        assert_eq!(
            manager
                .cancel_execution(session, ExecutionId(execution.0 + 1))
                .await,
            Err(TerminalError::InvalidExecution)
        );

        // A late, positively observed worker settlement may advance Unresolved to Completed.
        let _ = release_tx.send(());
        assert_eq!(
            timeout(
                Duration::from_secs(1),
                manager.wait_execution_cleanup(session, execution)
            )
            .await
            .unwrap()
            .unwrap()
            .cleanup,
            CleanupState::Completed
        );
        assert_eq!(
            manager
                .execution_snapshot(session, execution)
                .await
                .unwrap()
                .delivery,
            DeliveryOutcome::Pending,
            "cleanup settlement is independent of output delivery"
        );
        timeout(Duration::from_secs(1), &mut resource_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stream.finish().await, DeliveryOutcome::Completed);
        assert!(matches!(
            manager.cancel_execution(session, execution).await,
            Ok(false)
        ));

        let (next_execution, next_output) = manager
            .start_synthetic(session, SyntheticPlan::complete(Vec::new()))
            .await
            .unwrap();
        assert_ne!(next_execution, execution);
        assert_eq!(
            manager.cancel_execution(session, execution).await,
            Err(TerminalError::InvalidExecution)
        );
        assert_eq!(next_output.finish().await, DeliveryOutcome::Completed);
    }

    #[test]
    fn cleanup_deadline_cannot_regress_completed_or_replace_unresolved() {
        let (completed, _) = watch::channel(ExecutionSnapshot {
            id: ExecutionId(1),
            cleanup: CleanupState::Completed,
            outcome: Some(ExecutionOutcome::Completed),
            delivery: DeliveryOutcome::Pending,
        });
        assert!(!mark_cleanup_unresolved_if_pending(&completed));
        assert_eq!(completed.borrow().cleanup, CleanupState::Completed);

        let (unresolved, _) = watch::channel(ExecutionSnapshot {
            id: ExecutionId(2),
            cleanup: CleanupState::Unresolved,
            outcome: Some(ExecutionOutcome::Cancelled),
            delivery: DeliveryOutcome::Pending,
        });
        assert!(!mark_cleanup_unresolved_if_pending(&unresolved));
        assert_eq!(unresolved.borrow().cleanup, CleanupState::Unresolved);
    }

    #[tokio::test]
    async fn cancellation_racing_close_uses_one_cleanup_transition() {
        let manager = Arc::new(TerminalManager::new());
        let session = manager.create_session().await.unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (execution, _stream) = manager
            .start_synthetic(
                session,
                SyntheticPlan {
                    chunks: Vec::new(),
                    behavior: SyntheticBehavior::HoldForCleanup {
                        ready: ready_tx,
                        release: release_rx,
                    },
                    cleanup_observed: None,
                },
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(1), ready_rx)
            .await
            .unwrap()
            .unwrap();
        let close_manager = manager.clone();
        let closing = tokio::spawn(async move { close_manager.close_session(session).await });
        timeout(Duration::from_secs(1), async {
            loop {
                if manager.inspect_session(session).await.unwrap().lifecycle
                    == SessionLifecycle::Closing
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("close request did not enter its cleanup phase");
        assert!(manager.cancel_execution(session, execution).await.unwrap());
        let _ = release_tx.send(());
        assert_eq!(closing.await.unwrap().unwrap(), CloseOutcome::Closed);
    }

    #[tokio::test]
    async fn cancellation_racing_shutdown_keeps_shutdown_deadline_and_settlement() {
        let manager = Arc::new(TerminalManager::new());
        let session = manager.create_session().await.unwrap();
        let (execution, _stream) = manager
            .start_synthetic(session, SyntheticPlan::wait_for_cancellation())
            .await
            .unwrap();
        let (cancelled, shutdown) = tokio::join!(
            manager.cancel_execution(session, execution),
            manager.shutdown(),
        );
        assert!(cancelled.is_ok());
        assert_eq!(shutdown.unresolved_sessions, 0);
        assert_eq!(
            manager.execution_snapshot(session, execution).await,
            Err(TerminalError::InvalidSession)
        );
    }

    #[tokio::test]
    async fn shutdown_reports_unconsumed_output_as_failed_delivery() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (id, stream) = manager
            .start_synthetic(session, SyntheticPlan::complete(vec![b"pending".to_vec()]))
            .await
            .unwrap();
        assert_eq!(
            manager
                .wait_execution_cleanup(session, id)
                .await
                .unwrap()
                .cleanup,
            CleanupState::Completed
        );
        assert_eq!(manager.shutdown().await.unresolved_sessions, 0);
        assert_eq!(
            stream.finish().await,
            DeliveryOutcome::Failed(DeliveryFailure::ManagerShutdown)
        );
    }

    #[tokio::test]
    async fn cancellation_during_gated_startup_and_completion_race_are_safe() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let plan = SyntheticPlan {
            chunks: vec![],
            behavior: SyntheticBehavior::Gate {
                ready: ready_tx,
                release: release_rx,
            },
            cleanup_observed: None,
        };
        let (execution, output) = manager.start_synthetic(session, plan).await.unwrap();
        timeout(Duration::from_secs(1), ready_rx)
            .await
            .unwrap()
            .unwrap();
        let cancel = manager.cancel_execution(session, execution).await.unwrap();
        let _ = release_tx.send(());
        assert!(cancel);
        let completed = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(completed.cleanup, CleanupState::Completed);
        assert!(matches!(
            completed.outcome,
            Some(ExecutionOutcome::Cancelled | ExecutionOutcome::Completed)
        ));
        let _ = output.finish().await;
    }

    #[test]
    fn global_command_parser_accepts_only_approved_exact_operations() {
        assert_eq!(
            parse_global_adb_command("  adb   version\t"),
            Ok(GlobalAdbOperation::Version)
        );
        assert_eq!(
            parse_global_adb_command("adb devices"),
            Ok(GlobalAdbOperation::Devices)
        );
        assert_eq!(
            parse_global_adb_command("\nadb devices   -l  "),
            Ok(GlobalAdbOperation::DevicesExpanded)
        );
        assert_eq!(parse_global_adb_command(""), Err(CommandParseError::Empty));
        for command in [
            "ADB version",
            "adb start-server",
            "adb kill-server",
            "adb connect host:5555",
            "adb disconnect host:5555",
            "adb pair host:5555 123456",
            "adb -H 10.0.0.1 devices",
            "adb -P 5038 devices",
            "adb -L tcp:127.0.0.1:5037 devices",
            "adb shell",
            "adb logcat",
            "adb forward tcp:1 tcp:2",
            "adb reverse tcp:1 tcp:2",
            "adb devices; adb kill-server",
            "$(adb devices)",
            "/tmp/adb devices",
            "echo hello",
        ] {
            assert_eq!(
                parse_global_adb_command(command),
                Err(CommandParseError::Unsupported),
                "unexpected parser acceptance: {command}"
            );
        }
        assert_eq!(
            parse_global_adb_command(&" ".repeat(MAX_COMMAND_BYTES + 1)),
            Err(CommandParseError::TooLong)
        );
        assert_eq!(
            parse_managed_adb_command("adb -s serial devices"),
            Err(CommandParseError::ExplicitDeviceSelection)
        );
        for command in [
            "adb devices -l extra",
            "adb devices --unknown",
            "adb devices -t 1",
            "adb shell getprop ro.serialno",
        ] {
            assert_eq!(
                parse_managed_adb_command(command),
                Err(CommandParseError::InvalidArguments),
                "expected invalid arguments: {command}"
            );
        }
        assert_eq!(
            parse_managed_adb_command("adb shell rm /data/file"),
            Err(CommandParseError::Unsupported)
        );
    }

    #[test]
    fn global_target_parser_accepts_only_approved_device_operations() {
        for (command, serial, operation) in [
            (
                "adb -s serial-a get-state",
                "serial-a",
                DeviceAdbOperation::GetState,
            ),
            (
                "adb -s serial-b shell wm size",
                "serial-b",
                DeviceAdbOperation::WindowSize,
            ),
            (
                "adb -s serial-c shell getprop",
                "serial-c",
                DeviceAdbOperation::GetProp,
            ),
            (
                "adb -s serial-d forward --list",
                "serial-d",
                DeviceAdbOperation::ForwardList,
            ),
            (
                "adb -s serial-e reverse --list",
                "serial-e",
                DeviceAdbOperation::ReverseList,
            ),
        ] {
            assert_eq!(
                parse_global_adb_request(command),
                Ok(GlobalAdbRequest::Targeted {
                    serial: serial.to_owned(),
                    operation: GlobalTargetedOperation::Device(operation),
                }),
                "targeted parser command: {command}"
            );
        }
        for command in [
            "adb -s get-state",
            "adb -s serial-a devices",
            "adb -s serial-a shell",
            "adb -s serial-a shell setprop x y",
            "adb --serial=serial-a get-state",
            "adb get-state -s serial-a",
            "adb -H host -s serial-a get-state",
            "adb -s serial-a shell wm size extra",
        ] {
            assert!(
                parse_global_adb_request(command).is_err(),
                "unexpected global target parser acceptance: {command}"
            );
        }
        for command in [
            "adb -s serial-a logcat",
            "adb -s serial-a forward tcp:80 tcp:81",
            "adb -s serial-a reverse tcp:80 tcp:81",
            "adb -s serial-a forward --remove tcp:80",
            "adb -s serial-a reverse --remove tcp:80",
        ] {
            assert!(parse_global_adb_request(command).is_ok(), "{command}");
        }
        assert_eq!(
            parse_global_adb_request(&format!(
                "adb -s serial-a get-state{}",
                " ".repeat(MAX_COMMAND_BYTES)
            )),
            Err(CommandParseError::TooLong)
        );
        for command in [
            "adb -s serial-a get-state",
            "adb -s serial-a shell wm size",
            "adb -s serial-a shell getprop",
            "adb -s serial-a forward --list",
            "adb -s serial-a reverse --list",
        ] {
            assert_eq!(
                parse_managed_adb_command(command),
                Err(CommandParseError::ExplicitDeviceSelection),
                "device console must remain bound: {command}"
            );
        }
    }

    #[tokio::test]
    async fn targeted_global_request_resolves_to_execution_scoped_device_work() {
        let mut selected = device("serial-b", "device");
        selected.transport_id = Some(8);
        let tracker = Arc::new(TrackerSupervisor::new());
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: vec![device("serial-a", "device"), selected],
            ..TrackerSnapshot::default()
        });
        let work = resolve_global_request(
            parse_global_adb_request("adb -s serial-b get-state").unwrap(),
            test_server(),
            tracker,
            ConnectivityOperationGate::default(),
        )
        .await
        .unwrap();
        match work {
            ExecutionWork::GlobalTargetedDeviceAdb { operation, binding } => {
                assert_eq!(operation, DeviceAdbOperation::GetState);
                let identity = device::binding_snapshot(&binding);
                assert_eq!(identity.serial, "serial-b");
                assert_eq!(identity.transport_id, 8);
            }
            _ => panic!("targeted global request did not resolve to device execution work"),
        }
    }

    #[tokio::test]
    async fn targeted_global_mapping_and_logcat_reuse_existing_execution_workers() {
        use device::MappingMutationRequest as Request;

        let mut selected = device("serial-b", "device");
        selected.transport_id = Some(8);
        let tracker = Arc::new(TrackerSupervisor::new());
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: vec![selected],
            ..TrackerSnapshot::default()
        });
        let server = test_server();
        let gate = ConnectivityOperationGate::default();

        let logcat = resolve_global_request(
            parse_global_adb_request("adb -s serial-b logcat").unwrap(),
            server.clone(),
            tracker.clone(),
            gate.clone(),
        )
        .await
        .unwrap();
        assert!(matches!(
            logcat,
            ExecutionWork::GlobalTargetedDeviceAdb {
                operation: DeviceAdbOperation::Logcat,
                ..
            }
        ));

        let mapping = resolve_global_request(
            parse_global_adb_request("adb -s serial-b forward tcp:6000 tcp:7000").unwrap(),
            server,
            tracker,
            gate,
        )
        .await
        .unwrap();
        assert!(matches!(
            mapping,
            ExecutionWork::GlobalTargetedDeviceMappingMutation {
                request: Request::CreateForward {
                    local_port: 6000,
                    remote_port: 7000,
                },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn global_mapping_commands_dispatch_exact_targets_preserve_ownership_and_reuse_session() {
        let (listener, _endpoint) = fixture_listener().await;
        let protocol = tokio::spawn(async move {
            // Device A's existing source endpoint is rejected by ADB's norebind rule.
            let (mut stream, _) = timeout(INTEGRATION_TIMEOUT, listener.accept())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                read_smart_request(&mut stream).await,
                b"host:transport-id:7"
            );
            stream.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_smart_request(&mut stream).await,
                b"host:forward:norebind:tcp:9100;tcp:80"
            );
            write_smart_frame(&mut stream, b"FAIL", b"cannot rebind existing socket").await;
            drop(stream);

            // The same unbound global session then targets device B and succeeds.
            let (mut stream, _) = timeout(INTEGRATION_TIMEOUT, listener.accept())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                read_smart_request(&mut stream).await,
                b"host:transport-id:8"
            );
            stream.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_smart_request(&mut stream).await,
                b"host:forward:norebind:tcp:9101;tcp:81"
            );
            stream.write_all(b"OKAYOKAY").await.unwrap();
            drop(stream);

            // The source inspection includes another device's same local port. The production
            // owner must retain only B's exact row and remove that selected TCP source.
            let (mut list_stream, _) = timeout(INTEGRATION_TIMEOUT, listener.accept())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                read_smart_request(&mut list_stream).await,
                b"host:list-forward"
            );
            write_smart_frame(
                &mut list_stream,
                b"OKAY",
                b"serial-a tcp:9100 tcp:80\nserial-b tcp:9100 tcp:81\n",
            )
            .await;
            drop(list_stream);

            let (mut remove_stream, _) = timeout(INTEGRATION_TIMEOUT, listener.accept())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                read_smart_request(&mut remove_stream).await,
                b"host:transport-id:8"
            );
            remove_stream.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_smart_request(&mut remove_stream).await,
                b"host:killforward:tcp:9100"
            );
            remove_stream.write_all(b"OKAYOKAY").await.unwrap();
        });

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let manager = manager_with_event_capture(events.clone());
        let session = manager.create_session().await.unwrap();
        let server = test_server();
        let tracker = fixture_tracker(&[("serial-a", 7), ("serial-b", 8)]);

        let (execution, output) = manager
            .start_global_command(
                session,
                "adb -s serial-a forward tcp:9100 tcp:80",
                server.clone(),
                tracker.clone(),
            )
            .await
            .unwrap();
        let collision = finish_global_command(&manager, session, execution, output).await;
        assert_eq!(
            collision.outcome,
            Some(ExecutionOutcome::MappingMutation {
                direction: MappingDirection::Forward,
                outcome: MappingOperationOutcome::Conflict,
            })
        );
        assert!(events.lock().unwrap().is_empty());

        let (execution, output) = manager
            .start_global_command(
                session,
                "adb -s serial-b forward tcp:9101 tcp:81",
                server.clone(),
                tracker.clone(),
            )
            .await
            .unwrap();
        let created = finish_global_command(&manager, session, execution, output).await;
        assert_eq!(
            created.outcome,
            Some(ExecutionOutcome::MappingMutation {
                direction: MappingDirection::Forward,
                outcome: MappingOperationOutcome::Created,
            })
        );
        {
            let events = events.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].serial, "serial-b");
            assert_eq!(events[0].transport_id, 8);
            assert_eq!(events[0].direction, MappingDirection::Forward);
        }

        let (execution, output) = manager
            .start_global_command(
                session,
                "adb -s serial-b forward --remove tcp:9100",
                server.clone(),
                tracker.clone(),
            )
            .await
            .unwrap();
        let removed = finish_global_command(&manager, session, execution, output).await;
        assert_eq!(
            removed.outcome,
            Some(ExecutionOutcome::MappingMutation {
                direction: MappingDirection::Forward,
                outcome: MappingOperationOutcome::Removed,
            })
        );
        {
            let events = events.lock().unwrap();
            assert_eq!(events.len(), 2);
            assert!(events.iter().all(|event| {
                event.serial == "serial-b"
                    && event.transport_id == 8
                    && event.direction == MappingDirection::Forward
            }));
        }
        {
            let state = manager.state.lock().await;
            assert!(state.sessions.get(&session).unwrap().binding.is_none());
        }
        timeout(INTEGRATION_TIMEOUT, protocol)
            .await
            .expect("synthetic server did not finish")
            .unwrap();
        manager.close_session(session).await.unwrap();
    }

    #[tokio::test]
    async fn global_mapping_cancelled_before_submission_sends_no_request() {
        let (listener, _endpoint) = fixture_listener().await;
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let server = test_server();
        let tracker = fixture_tracker(&[("serial-a", 7)]);
        let (execution, output) = manager
            .start_global_command(
                session,
                "adb -s serial-a forward tcp:9100 tcp:80",
                server.clone(),
                tracker,
            )
            .await
            .unwrap();
        // On this current-thread runtime the spawned worker cannot run until this future yields;
        // Stop therefore wins before admission, gate acquisition or protocol submission.
        assert!(manager.cancel_execution(session, execution).await.unwrap());
        let _ = output.abandon(DeliveryFailure::ConsumerAbandoned).await;
        let snapshot = timeout(
            INTEGRATION_TIMEOUT,
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .expect("cancelled pre-submit execution did not clean up")
        .unwrap();
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Cancelled));
        let listener = listener.into_std().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(matches!(
            listener.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
        assert!(manager.connectivity_gate.acquire().await.is_ok());
        assert!(server.try_test_lifecycle_admission().is_ok());
        manager.close_session(session).await.unwrap();
    }

    #[tokio::test]
    async fn global_mapping_stop_and_consumer_loss_after_submission_keep_typed_settlement() {
        let (listener, _endpoint) = fixture_listener().await;
        let (submitted_tx, submitted_rx) = tokio::sync::oneshot::channel();
        let (settle_tx, settle_rx) = tokio::sync::oneshot::channel();
        let protocol = tokio::spawn(async move {
            let (mut stream, _) = timeout(INTEGRATION_TIMEOUT, listener.accept())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                read_smart_request(&mut stream).await,
                b"host:transport-id:7"
            );
            stream.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_smart_request(&mut stream).await,
                b"host:forward:norebind:tcp:9100;tcp:80"
            );
            submitted_tx.send(()).unwrap();
            settle_rx.await.unwrap();
            stream.write_all(b"OKAYOKAY").await.unwrap();
        });
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let manager = manager_with_event_capture(events.clone());
        let session = manager.create_session().await.unwrap();
        let server = test_server();
        let tracker = fixture_tracker(&[("serial-a", 7)]);
        let (execution, output) = manager
            .start_global_command(
                session,
                "adb -s serial-a forward tcp:9100 tcp:80",
                server.clone(),
                tracker,
            )
            .await
            .unwrap();
        timeout(INTEGRATION_TIMEOUT, submitted_rx)
            .await
            .expect("mutation submission was not observed")
            .unwrap();
        assert!(manager.cancel_execution(session, execution).await.unwrap());
        let delivery = output.abandon(DeliveryFailure::ConsumerAbandoned).await;
        assert_eq!(
            delivery,
            DeliveryOutcome::Failed(DeliveryFailure::ConsumerAbandoned)
        );
        assert_eq!(
            manager
                .execution_snapshot(session, execution)
                .await
                .unwrap()
                .outcome,
            Some(ExecutionOutcome::MappingMutationSettling)
        );
        assert!(manager.connectivity_gate.acquire().await.is_err());
        assert!(server.try_test_lifecycle_admission().is_err());

        settle_tx.send(()).unwrap();
        let settled = timeout(
            INTEGRATION_TIMEOUT,
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .expect("submitted mapping did not settle")
        .unwrap();
        assert_eq!(
            settled.outcome,
            Some(ExecutionOutcome::MappingMutation {
                direction: MappingDirection::Forward,
                outcome: MappingOperationOutcome::Created,
            })
        );
        assert_eq!(
            settled.delivery,
            DeliveryOutcome::Failed(DeliveryFailure::ConsumerAbandoned)
        );
        {
            let events = events.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].serial, "serial-a");
            assert_eq!(events[0].transport_id, 7);
        }
        assert!(manager.connectivity_gate.acquire().await.is_ok());
        assert!(server.try_test_lifecycle_admission().is_ok());
        timeout(INTEGRATION_TIMEOUT, protocol)
            .await
            .expect("synthetic server did not finish")
            .unwrap();
        manager.close_session(session).await.unwrap();
    }

    #[tokio::test]
    async fn global_mapping_incomplete_post_submit_response_is_unconfirmed_without_retry() {
        let (listener, _endpoint) = fixture_listener().await;
        let (settled_tx, settled_rx) = tokio::sync::oneshot::channel();
        let protocol = tokio::spawn(async move {
            let (mut stream, _) = timeout(INTEGRATION_TIMEOUT, listener.accept())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                read_smart_request(&mut stream).await,
                b"host:transport-id:7"
            );
            stream.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_smart_request(&mut stream).await,
                b"host:forward:norebind:tcp:9100;tcp:80"
            );
            // The request was transmitted, but the server closes before a complete reply.
            stream.write_all(b"OK").await.unwrap();
            drop(stream);
            settled_rx.await.unwrap();
            assert!(
                timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err(),
                "no second smart-socket connection may be submitted"
            );
        });
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let manager = manager_with_event_capture(events.clone());
        let session = manager.create_session().await.unwrap();
        let server = test_server();
        let tracker = fixture_tracker(&[("serial-a", 7)]);
        let (execution, output) = manager
            .start_global_command(
                session,
                "adb -s serial-a forward tcp:9100 tcp:80",
                server.clone(),
                tracker,
            )
            .await
            .unwrap();
        let result = finish_global_command(&manager, session, execution, output).await;
        assert_eq!(
            result.outcome,
            Some(ExecutionOutcome::MappingMutation {
                direction: MappingDirection::Forward,
                outcome: MappingOperationOutcome::Unconfirmed,
            })
        );
        settled_tx.send(()).unwrap();
        assert_eq!(events.lock().unwrap().len(), 1);
        assert!(manager.connectivity_gate.acquire().await.is_ok());
        assert!(server.try_test_lifecycle_admission().is_ok());
        timeout(INTEGRATION_TIMEOUT, protocol)
            .await
            .expect("synthetic server did not finish")
            .unwrap();
        manager.close_session(session).await.unwrap();
    }

    #[tokio::test]
    async fn global_mapping_fails_closed_when_tracker_continuity_changes_before_submit() {
        let (listener, _endpoint) = fixture_listener().await;
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let server = test_server();
        let tracker = fixture_tracker(&[("serial-a", 7)]);
        let command = parse_global_adb_request("adb -s serial-a forward tcp:9100 tcp:80")
            .expect("approved global command should parse");
        let work = resolve_global_request(
            command,
            server.clone(),
            tracker.clone(),
            manager.connectivity_gate.clone(),
        )
        .await
        .expect("current serial should resolve before the injected continuity change");
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: {
                let mut changed = device("serial-a", "device");
                changed.transport_id = Some(99);
                vec![changed]
            },
            ..TrackerSnapshot::default()
        });
        assert!(matches!(
            manager.start_work(session, work).await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::Invalidated(_)
            ))
        ));
        let current_work = resolve_global_request(
            parse_global_adb_request("adb -s serial-a forward tcp:9100 tcp:80").unwrap(),
            server.clone(),
            tracker.clone(),
            manager.connectivity_gate.clone(),
        )
        .await
        .expect("changed transport should resolve as a new current execution target");
        server.mark_test_incompatible();
        let server_change = manager.start_work(session, current_work).await;
        assert!(
            matches!(
                server_change.as_ref(),
                Err(TerminalError::DeviceBinding(
                    DeviceBindingError::Invalidated(_)
                        | DeviceBindingError::TemporarilyUnavailable(_)
                ))
            ),
            "server continuity change must invalidate the resolved binding: {:?}",
            server_change.as_ref().err()
        );
        let listener = listener.into_std().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(matches!(
            listener.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
        assert!(manager.connectivity_gate.acquire().await.is_ok());
        assert!(server.try_test_lifecycle_admission().is_ok());
        manager.close_session(session).await.unwrap();
    }

    #[tokio::test]
    async fn rejected_target_does_not_bind_or_disable_global_session() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let tracker = Arc::new(TrackerSupervisor::new());
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: vec![],
            ..TrackerSnapshot::default()
        });
        assert!(matches!(
            manager
                .start_global_command(
                    session,
                    "adb -s missing get-state",
                    test_server(),
                    tracker.clone(),
                )
                .await,
            Err(TerminalError::DeviceBinding(
                DeviceBindingError::TargetNotFound
            ))
        ));
        assert_eq!(
            manager
                .metadata_snapshot()
                .await
                .sessions
                .iter()
                .find(|candidate| candidate.id == session)
                .unwrap()
                .device_binding,
            None,
            "a targeted execution must not bind the global session"
        );

        let (execution, mut output) = manager
            .start_global_command(session, "adb devices", test_server(), tracker)
            .await
            .unwrap();
        assert!(next_bytes(&mut output).await.is_some());
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
        let result = manager
            .wait_execution_cleanup(session, execution)
            .await
            .unwrap();
        assert_eq!(result.outcome, Some(ExecutionOutcome::Completed));
        assert_eq!(
            manager
                .metadata_snapshot()
                .await
                .sessions
                .iter()
                .find(|candidate| candidate.id == session)
                .unwrap()
                .device_binding,
            None
        );
        manager.close_session(session).await.unwrap();
    }

    #[test]
    fn global_failures_keep_actionable_typed_completion_categories() {
        assert_eq!(
            GlobalFailure::RuntimeUnavailable.outcome(),
            ExecutionOutcome::RuntimeUnavailable
        );
        assert_eq!(
            GlobalFailure::ServerUnavailable.outcome(),
            ExecutionOutcome::ServerUnavailable
        );
        assert_eq!(
            GlobalFailure::ServerIncompatible.outcome(),
            ExecutionOutcome::ServerIncompatible
        );
        assert_eq!(
            GlobalFailure::DiscoveryRetrying.outcome(),
            ExecutionOutcome::TrackerUnavailable
        );
        assert_eq!(
            GlobalFailure::OperationInProgress.outcome(),
            ExecutionOutcome::OperationInProgress
        );
    }

    #[test]
    fn device_parser_accepts_only_fixed_shell_v2_commands() {
        assert_eq!(
            parse_managed_adb_command(" adb   shell\tgetprop "),
            Ok(ManagedAdbOperation::Device(DeviceAdbOperation::GetProp))
        );
        assert_eq!(
            parse_managed_adb_command("adb shell wm size"),
            Ok(ManagedAdbOperation::Device(DeviceAdbOperation::WindowSize))
        );
        assert_eq!(
            parse_managed_adb_command("adb logcat"),
            Ok(ManagedAdbOperation::Device(DeviceAdbOperation::Logcat))
        );
        for command in ["adb shell setprop x y", "adb shell getprop; adb logcat"] {
            assert_eq!(
                parse_managed_adb_command(command),
                Err(CommandParseError::Unsupported),
                "unexpected parser acceptance: {command}"
            );
        }
        for command in [
            "adb shell getprop ro.serialno",
            "adb shell wm size -d 2",
            "adb logcat -c",
        ] {
            assert_eq!(
                parse_managed_adb_command(command),
                Err(CommandParseError::InvalidArguments)
            );
        }
        assert_eq!(
            parse_managed_adb_command("adb -s serial shell getprop"),
            Err(CommandParseError::ExplicitDeviceSelection)
        );
    }

    #[test]
    fn managed_parser_accepts_only_approved_tcp_mapping_mutations() {
        use device::MappingMutationRequest as Request;

        for (command, expected) in [
            (
                "adb forward tcp:5038 tcp:5039",
                Request::CreateForward {
                    local_port: 5038,
                    remote_port: 5039,
                },
            ),
            (
                "adb reverse tcp:5040 tcp:5041",
                Request::CreateReverse {
                    device_port: 5040,
                    host_port: 5041,
                },
            ),
            (
                "adb forward --remove tcp:5038",
                Request::RemoveForward { source_port: 5038 },
            ),
            (
                "adb reverse --remove tcp:5040",
                Request::RemoveReverse { source_port: 5040 },
            ),
        ] {
            assert_eq!(
                parse_managed_adb_command(command),
                Ok(ManagedAdbOperation::MappingMutation(expected)),
                "accepted command: {command}"
            );
        }
        for command in [
            "adb forward tcp:0 tcp:80",
            "adb forward tcp:65536 tcp:80",
            "adb reverse tcp:80 tcp:abc",
            "adb forward localabstract:name tcp:80",
            "adb reverse tcp:80 local:/tmp/socket",
            "adb forward --remove local:/tmp/socket",
            "adb forward --remove-all",
            "adb forward --no-rebind tcp:80 tcp:81",
            "adb -s device forward tcp:80 tcp:81",
        ] {
            assert!(
                matches!(
                    parse_managed_adb_command(command),
                    Err(CommandParseError::InvalidArguments
                        | CommandParseError::ExplicitDeviceSelection)
                ),
                "unexpected parser result for {command:?}: {:?}",
                parse_managed_adb_command(command)
            );
        }
        assert_eq!(
            parse_managed_adb_command("adb forward --list"),
            Ok(ManagedAdbOperation::Device(DeviceAdbOperation::ForwardList))
        );
        assert_eq!(
            parse_managed_adb_command("adb reverse --list"),
            Ok(ManagedAdbOperation::Device(DeviceAdbOperation::ReverseList))
        );
    }

    #[test]
    fn tracker_listing_requires_initialized_running_current_state() {
        let empty = TrackerSnapshot {
            revision: 1,
            status: TrackerStatus::Running,
            devices: vec![],
            initialized: true,
            error: None,
            retry_in_ms: None,
            ..TrackerSnapshot::default()
        };
        assert!(current_devices(empty).unwrap().is_empty());
        for (status, initialized, expected) in [
            (
                TrackerStatus::Stopped,
                true,
                GlobalFailure::DiscoveryStopped,
            ),
            (
                TrackerStatus::Starting,
                false,
                GlobalFailure::DiscoveryStarting,
            ),
            (
                TrackerStatus::Retrying,
                true,
                GlobalFailure::DiscoveryRetrying,
            ),
            (
                TrackerStatus::Running,
                false,
                GlobalFailure::DiscoveryUninitialized,
            ),
        ] {
            let stale_row = TrackerSnapshot {
                revision: 2,
                status,
                devices: vec![device("stale-row", "device")],
                initialized,
                error: None,
                retry_in_ms: None,
                ..TrackerSnapshot::default()
            };
            let actual = current_devices(stale_row).unwrap_err();
            assert_eq!(actual.message(), expected.message());
        }
    }

    #[tokio::test]
    async fn managed_global_devices_listing_uses_current_tracker_snapshot() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let tracker = Arc::new(TrackerSupervisor::new());
        tracker.set_test_snapshot(TrackerSnapshot {
            revision: 0,
            status: TrackerStatus::Running,
            devices: vec![device("usb-1", "device"), device("offline-2", "offline")],
            initialized: true,
            error: None,
            retry_in_ms: None,
            ..TrackerSnapshot::default()
        });
        let (execution, mut output) = manager
            .start_global_command(session, "adb devices", test_server(), tracker)
            .await
            .unwrap();
        let mut received = Vec::new();
        while let Some(chunk) = output.next().await {
            received.extend_from_slice(chunk.bytes());
            chunk.ack();
        }
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
        assert_eq!(
            String::from_utf8(received).unwrap(),
            "ADB Workbench current device registry\nusb-1\tdevice\noffline-2\toffline\n"
        );
        assert_eq!(
            manager
                .wait_execution_cleanup(session, execution)
                .await
                .unwrap()
                .outcome,
            Some(ExecutionOutcome::Completed)
        );
    }

    #[tokio::test]
    async fn device_admission_is_released_before_output_is_consumed() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let server = test_server();
        let tracker = Arc::new(TrackerSupervisor::new());
        tracker.set_test_snapshot(TrackerSnapshot {
            revision: 0,
            status: TrackerStatus::Running,
            devices: vec![device("usb-1", "device")],
            initialized: true,
            error: None,
            retry_in_ms: None,
            ..TrackerSnapshot::default()
        });
        let (execution, output) = manager
            .start_global_command(session, "adb devices", server.clone(), tracker)
            .await
            .unwrap();
        timeout(
            Duration::from_secs(1),
            manager.wait_execution_cleanup(session, execution),
        )
        .await
        .expect("registry snapshot and output production should finish")
        .unwrap();
        let admission = server
            .admit()
            .await
            .expect("terminal output delivery must not retain server admission");
        drop(admission);
        drop(output);
    }

    #[tokio::test]
    async fn version_uses_selected_runtime_without_server_admission() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let runtime = Arc::new(
            crate::adb::runtime::tests::manager_with_selected_custom_runtime("terminal-version")
                .await,
        );
        let selected_path = runtime
            .snapshot()
            .path
            .expect("fixture selection publishes the selected executable");
        let server = Arc::new(ServerSupervisor::new(runtime));
        let (execution, mut output) = manager
            .start_global_command(
                session,
                "adb version",
                server,
                Arc::new(TrackerSupervisor::new()),
            )
            .await
            .unwrap();
        let mut received = Vec::new();
        while let Some(chunk) = output.next().await {
            received.extend_from_slice(chunk.bytes());
            chunk.ack();
        }
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
        let text = String::from_utf8(received).unwrap();
        assert!(text.contains("Source: Custom\n"));
        assert!(text.contains("Version: 35.0.2-12147458\n"));
        assert!(text.contains("Protocol: 1.0.41\n"));
        assert!(text.contains(&selected_path));
        assert_eq!(
            manager
                .wait_execution_cleanup(session, execution)
                .await
                .unwrap()
                .outcome,
            Some(ExecutionOutcome::Completed)
        );
    }

    #[tokio::test]
    async fn missing_runtime_reports_failure_without_server_dependency() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let runtime = crate::adb::runtime::tests::manager_with_missing_custom_runtime(
            "terminal-missing-runtime",
        );
        let server = Arc::new(ServerSupervisor::new(Arc::new(runtime)));
        let (execution, mut output) = manager
            .start_global_command(
                session,
                "adb version",
                server,
                Arc::new(TrackerSupervisor::new()),
            )
            .await
            .unwrap();
        let mut received = Vec::new();
        while let Some(chunk) = output.next().await {
            received.extend_from_slice(chunk.bytes());
            chunk.ack();
        }
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
        assert_eq!(
            String::from_utf8(received).unwrap(),
            "Error: Selected ADB runtime information is unavailable.\n"
        );
        assert_eq!(
            manager
                .wait_execution_cleanup(session, execution)
                .await
                .unwrap()
                .outcome,
            Some(ExecutionOutcome::RuntimeUnavailable)
        );
    }

    #[tokio::test]
    async fn device_listing_fails_closed_when_server_admission_is_unavailable() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let tracker = Arc::new(TrackerSupervisor::new());
        tracker.set_test_snapshot(TrackerSnapshot {
            revision: 0,
            status: TrackerStatus::Running,
            devices: vec![device("current", "device")],
            initialized: true,
            error: None,
            retry_in_ms: None,
            ..TrackerSnapshot::default()
        });
        let runtime = crate::adb::runtime::tests::manager_with_unavailable_custom_runtime(
            "terminal-server-unavailable",
        );
        let server = Arc::new(ServerSupervisor::new(Arc::new(runtime)));
        let (_execution, mut output) = manager
            .start_global_command(session, "adb devices", server, tracker)
            .await
            .unwrap();
        let mut received = Vec::new();
        while let Some(chunk) = output.next().await {
            received.extend_from_slice(chunk.bytes());
            chunk.ack();
        }
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
        let text = String::from_utf8(received).unwrap();
        assert_eq!(text, "Error: The compatible ADB server is unavailable.\n");
        assert!(!text.contains("current"));
    }

    #[tokio::test]
    async fn device_listing_fails_closed_for_incompatible_server() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let tracker = Arc::new(TrackerSupervisor::new());
        tracker.set_test_snapshot(TrackerSnapshot {
            revision: 0,
            status: TrackerStatus::Running,
            devices: vec![device("current", "device")],
            initialized: true,
            error: None,
            retry_in_ms: None,
            ..TrackerSnapshot::default()
        });
        let runtime = crate::adb::runtime::tests::manager_with_unavailable_custom_runtime(
            "terminal-server-incompatible",
        );
        let server = Arc::new(ServerSupervisor::new(Arc::new(runtime)));
        server.mark_test_incompatible();
        let (_execution, mut output) = manager
            .start_global_command(session, "adb devices", server, tracker)
            .await
            .unwrap();
        let mut received = Vec::new();
        while let Some(chunk) = output.next().await {
            received.extend_from_slice(chunk.bytes());
            chunk.ack();
        }
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
        let text = String::from_utf8(received).unwrap();
        assert_eq!(
            text,
            "Error: The ADB server is incompatible with the selected runtime.\n"
        );
        assert!(!text.contains("current"));
    }

    #[tokio::test]
    async fn expanded_listing_escapes_untrusted_metadata_and_handles_missing_fields() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let tracker = Arc::new(TrackerSupervisor::new());
        let mut row = device("serial\nspoof", "unauthorized");
        row.model = Some("model\tspoof\u{0001}".into());
        row.product = Some("product".into());
        tracker.set_test_snapshot(TrackerSnapshot {
            revision: 0,
            status: TrackerStatus::Running,
            devices: vec![row],
            initialized: true,
            error: None,
            retry_in_ms: None,
            ..TrackerSnapshot::default()
        });
        let (_execution, mut output) = manager
            .start_global_command(session, "adb devices -l", test_server(), tracker)
            .await
            .unwrap();
        let mut received = Vec::new();
        while let Some(chunk) = output.next().await {
            received.extend_from_slice(chunk.bytes());
            chunk.ack();
        }
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
        let text = String::from_utf8(received).unwrap();
        assert!(text.contains("serial\\nspoof\tunauthorized"));
        assert!(text.contains("product:product"));
        assert!(text.contains("model:model\\tspoof\\u{1}"));
        assert_eq!(
            text.lines().count(),
            2,
            "device metadata spoofed another row"
        );
    }

    #[tokio::test]
    async fn formatted_multibyte_metadata_never_exceeds_chunk_limit() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        let tracker = Arc::new(TrackerSupervisor::new());
        let mut row = device("serial", "device");
        row.model = Some("é".repeat(9000));
        tracker.set_test_snapshot(TrackerSnapshot {
            revision: 0,
            status: TrackerStatus::Running,
            devices: vec![row],
            initialized: true,
            error: None,
            retry_in_ms: None,
            ..TrackerSnapshot::default()
        });
        let (_execution, mut output) = manager
            .start_global_command(session, "adb devices -l", test_server(), tracker)
            .await
            .unwrap();
        let mut chunks = 0;
        while let Some(chunk) = output.next().await {
            assert!(chunk.bytes().len() <= MAX_OUTPUT_CHUNK);
            assert!(std::str::from_utf8(chunk.bytes()).is_ok());
            chunks += 1;
            chunk.ack();
        }
        assert!(chunks >= 2);
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
    }

    #[tokio::test]
    async fn uninitialized_and_retrying_discovery_are_reported_as_failures() {
        for status in [TrackerStatus::Stopped, TrackerStatus::Retrying] {
            let manager = TerminalManager::new();
            let session = manager.create_session().await.unwrap();
            let tracker = Arc::new(TrackerSupervisor::new());
            tracker.set_test_snapshot(TrackerSnapshot {
                revision: 0,
                status,
                devices: vec![device("stale", "device")],
                initialized: true,
                error: None,
                retry_in_ms: Some(1000),
                ..TrackerSnapshot::default()
            });
            let (_execution, mut output) = manager
                .start_global_command(session, "adb devices", test_server(), tracker)
                .await
                .unwrap();
            let mut received = Vec::new();
            while let Some(chunk) = output.next().await {
                received.extend_from_slice(chunk.bytes());
                chunk.ack();
            }
            assert_eq!(output.finish().await, DeliveryOutcome::Completed);
            let text = String::from_utf8(received).unwrap();
            assert!(text.starts_with("Error: Device discovery is "), "{text:?}");
            assert!(!text.contains("stale"));
        }
    }

    #[tokio::test]
    async fn global_command_rejects_before_allocating_execution_and_keeps_session_usable() {
        let manager = TerminalManager::new();
        let session = manager.create_session().await.unwrap();
        assert!(matches!(
            manager
                .start_global_command(
                    session,
                    "adb kill-server",
                    test_server(),
                    Arc::new(TrackerSupervisor::new())
                )
                .await,
            Err(TerminalError::InvalidCommand(
                CommandParseError::Unsupported
            ))
        ));
        let (execution, mut output) = manager
            .start_synthetic(session, SyntheticPlan::complete(vec![]))
            .await
            .unwrap();
        assert!(execution.0 > 0);
        while let Some(chunk) = output.next().await {
            chunk.ack();
        }
        assert_eq!(output.finish().await, DeliveryOutcome::Completed);
    }
}
