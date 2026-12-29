use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    sync::Mutex as SyncMutex,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tauri::{Emitter, State, ipc::Channel};
use thiserror::Error;
use tokio::{
    sync::{Mutex, Notify, watch},
    task::AbortHandle,
    time::{Instant, sleep_until, timeout},
};

use crate::{
    adb::{server::ServerSupervisor, supervisor::TrackerSupervisor},
    terminal::{
        AndroidShellSessionTarget, CleanupState, DELIVERY_TIMEOUT, DeliveryFailure,
        DeliveryOutcome, ExecutionId, ExecutionOutcome, ExecutionSnapshot, MAX_OUTPUT_CHUNK,
        OutputChannel, OutputChunk, OutputStream, SessionId, SessionKind, SessionSnapshot,
        TerminalError, TerminalManager, TerminalMetadataSnapshot,
    },
};

const TERMINAL_METADATA_EVENT: &str = "adb://terminal-metadata";
const OUTPUT_WINDOW_MESSAGES: usize = 16;
const CONSUMER_LEASE: Duration = Duration::from_secs(15);
const FORCED_BRIDGE_CLEANUP: Duration = Duration::from_millis(500);

#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "details")]
pub enum TerminalIpcError {
    #[error(transparent)]
    Manager(#[from] TerminalError),
    #[error("The terminal consumer identity is invalid or expired")]
    InvalidConsumer,
    #[error("The output acknowledgement is unknown, stale or already applied")]
    InvalidAcknowledgement,
    #[error("This operation is available only to the main application webview")]
    WrongWebview,
    #[error("Terminal IPC is shutting down")]
    ShuttingDown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsumerLease {
    pub consumer_id: String,
    pub lease_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputSubscription {
    pub consumer_id: String,
    pub session_id: SessionId,
    pub execution_id: ExecutionId,
    pub first_sequence: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalOutputEnvelope {
    pub consumer_id: String,
    pub session_id: SessionId,
    pub execution_id: ExecutionId,
    /// Decimal text is lossless in JavaScript.
    pub sequence: String,
    pub message: TerminalOutputMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum TerminalOutputMessage {
    Data {
        channel: OutputChannel,
        /// Serialized as a JSON array of byte values by Tauri 2.13.0.
        bytes: Vec<u8>,
    },
    Finished {
        cleanup: CleanupState,
        outcome: Option<ExecutionOutcome>,
        delivery: DeliveryOutcome,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputAcknowledgement {
    pub consumer_id: String,
    pub session_id: SessionId,
    pub execution_id: ExecutionId,
    pub sequence: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartExecutionRequest {
    pub consumer_id: String,
    pub session_id: SessionId,
    pub command: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateLocalSessionRequest {
    pub consumer_id: String,
    pub rows: u16,
    pub columns: u16,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAndroidShellSessionRequest {
    pub consumer_id: String,
    pub serial: String,
    pub transport_id: u32,
    pub rows: u16,
    pub columns: u16,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteTerminalInputRequest {
    pub consumer_id: String,
    pub session_id: SessionId,
    pub execution_id: ExecutionId,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalInputAcceptance {
    /// Sequence is decimal text so JavaScript preserves it losslessly.
    pub sequence: String,
    /// Queued byte count; this does not imply the shell processed the bytes.
    pub accepted_bytes: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResizeTerminalRequest {
    pub consumer_id: String,
    pub session_id: SessionId,
    pub execution_id: ExecutionId,
    pub rows: u16,
    pub columns: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalResizeResult {
    Queued,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalShellAvailability {
    pub supported: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct StreamKey {
    session_id: SessionId,
    execution_id: ExecutionId,
}

struct ConsumerState {
    id: String,
    deadline: Instant,
    deadline_tx: watch::Sender<Instant>,
}

struct StreamControl {
    activated: watch::Sender<bool>,
    cancelled: watch::Sender<bool>,
    in_flight: Mutex<BTreeMap<u64, OutputChunk>>,
    progress: watch::Sender<Instant>,
    changed: Notify,
    done: watch::Sender<bool>,
}

struct StreamEntry {
    consumer_id: String,
    control: Arc<StreamControl>,
    abort: AbortHandle,
    startup_activation: Option<watch::Sender<bool>>,
}

struct BridgeState {
    shutting_down: bool,
    next_consumer: u64,
    consumer: Option<ConsumerState>,
    streams: HashMap<StreamKey, StreamEntry>,
}

/// Owns only IPC consumers and channel delivery; `TerminalManager` remains the sole
/// authority for sessions and executions.
pub struct TerminalIpcBridge {
    manager: Arc<TerminalManager>,
    state: Mutex<BridgeState>,
    consumer_open: Mutex<()>,
    accepting: AtomicBool,
    admission_gate: SyncMutex<()>,
}

impl TerminalIpcBridge {
    pub fn new(manager: Arc<TerminalManager>) -> Arc<Self> {
        Arc::new(Self {
            manager,
            state: Mutex::new(BridgeState {
                shutting_down: false,
                next_consumer: 1,
                consumer: None,
                streams: HashMap::new(),
            }),
            consumer_open: Mutex::new(()),
            accepting: AtomicBool::new(true),
            admission_gate: SyncMutex::new(()),
        })
    }

    pub fn begin_shutdown(&self) {
        let _gate = self
            .admission_gate
            .lock()
            .expect("terminal IPC gate poisoned");
        self.accepting.store(false, Ordering::Release);
    }

    pub async fn open_consumer(self: &Arc<Self>) -> Result<ConsumerLease, TerminalIpcError> {
        let _opening = self.consumer_open.lock().await;
        if !self.accepting.load(Ordering::Acquire) {
            return Err(TerminalIpcError::ShuttingDown);
        }
        let previous = self
            .state
            .lock()
            .await
            .consumer
            .as_ref()
            .map(|consumer| consumer.id.clone());
        if let Some(previous) = previous {
            self.release_consumer_inner(&previous).await?;
        }
        let (id, deadline_rx) = {
            let mut state = self.state.lock().await;
            let _gate = self
                .admission_gate
                .lock()
                .expect("terminal IPC gate poisoned");
            if state.shutting_down || !self.accepting.load(Ordering::Acquire) {
                return Err(TerminalIpcError::ShuttingDown);
            }
            let id = format!("terminal-consumer-{}", state.next_consumer);
            state.next_consumer = state
                .next_consumer
                .checked_add(1)
                .expect("terminal consumer identity space exhausted");
            let deadline = Instant::now() + CONSUMER_LEASE;
            let (deadline_tx, deadline_rx) = watch::channel(deadline);
            state.consumer = Some(ConsumerState {
                id: id.clone(),
                deadline,
                deadline_tx,
            });
            (id, deadline_rx)
        };
        let weak = Arc::downgrade(self);
        let monitor_id = id.clone();
        tauri::async_runtime::spawn(async move {
            let mut deadline_rx = deadline_rx;
            loop {
                let deadline = *deadline_rx.borrow_and_update();
                tokio::select! {
                    _ = sleep_until(deadline) => {
                        let Some(bridge) = weak.upgrade() else { return; };
                        let expired = {
                            let state = bridge.state.lock().await;
                            state.consumer.as_ref().is_some_and(|consumer|
                                consumer.id == monitor_id && Instant::now() >= consumer.deadline)
                        };
                        if expired {
                            let _ = bridge.release_consumer(&monitor_id).await;
                            return;
                        }
                    }
                    changed = deadline_rx.changed() => {
                        if changed.is_err() { return; }
                    }
                }
            }
        });
        Ok(ConsumerLease {
            consumer_id: id,
            lease_ms: CONSUMER_LEASE.as_millis() as u64,
        })
    }

    pub async fn renew_consumer(&self, consumer_id: &str) -> Result<(), TerminalIpcError> {
        let mut state = self.state.lock().await;
        if state.shutting_down || !self.accepting.load(Ordering::Acquire) {
            return Err(TerminalIpcError::ShuttingDown);
        }
        let consumer = state
            .consumer
            .as_mut()
            .filter(|consumer| consumer.id == consumer_id && Instant::now() < consumer.deadline)
            .ok_or(TerminalIpcError::InvalidConsumer)?;
        let deadline = Instant::now() + CONSUMER_LEASE;
        consumer.deadline = deadline;
        consumer.deadline_tx.send_replace(deadline);
        Ok(())
    }

    async fn validate_consumer(&self, consumer_id: &str) -> Result<(), TerminalIpcError> {
        let state = self.state.lock().await;
        if state.shutting_down || !self.accepting.load(Ordering::Acquire) {
            return Err(TerminalIpcError::ShuttingDown);
        }
        state
            .consumer
            .as_ref()
            .filter(|consumer| consumer.id == consumer_id && Instant::now() < consumer.deadline)
            .map(|_| ())
            .ok_or(TerminalIpcError::InvalidConsumer)
    }

    pub async fn attach_output(
        self: &Arc<Self>,
        consumer_id: &str,
        session_id: SessionId,
        execution_id: ExecutionId,
        stream: OutputStream,
        channel: Channel<TerminalOutputEnvelope>,
    ) -> Result<OutputSubscription, TerminalIpcError> {
        self.attach_output_inner(consumer_id, session_id, execution_id, stream, channel, None)
            .await
    }

    async fn attach_output_with_startup_activation(
        self: &Arc<Self>,
        consumer_id: &str,
        session_id: SessionId,
        execution_id: ExecutionId,
        stream: OutputStream,
        channel: Channel<TerminalOutputEnvelope>,
        startup_activation: watch::Sender<bool>,
    ) -> Result<OutputSubscription, TerminalIpcError> {
        self.attach_output_inner(
            consumer_id,
            session_id,
            execution_id,
            stream,
            channel,
            Some(startup_activation),
        )
        .await
    }

    async fn attach_output_inner(
        self: &Arc<Self>,
        consumer_id: &str,
        session_id: SessionId,
        execution_id: ExecutionId,
        stream: OutputStream,
        channel: Channel<TerminalOutputEnvelope>,
        startup_activation: Option<watch::Sender<bool>>,
    ) -> Result<OutputSubscription, TerminalIpcError> {
        let key = StreamKey {
            session_id,
            execution_id,
        };
        let (activated, _) = watch::channel(false);
        let (cancelled, _) = watch::channel(false);
        let (progress, _) = watch::channel(Instant::now());
        let (done, _) = watch::channel(false);
        let control = Arc::new(StreamControl {
            activated,
            cancelled,
            in_flight: Mutex::new(BTreeMap::new()),
            progress,
            changed: Notify::new(),
            done,
        });
        let mut state = self.state.lock().await;
        let _gate = self
            .admission_gate
            .lock()
            .expect("terminal IPC gate poisoned");
        if state.shutting_down || !self.accepting.load(Ordering::Acquire) {
            drop(state);
            drop(_gate);
            let _ = stream.abandon(DeliveryFailure::ManagerShutdown).await;
            self.manager.note_metadata_changed();
            return Err(TerminalIpcError::ShuttingDown);
        }
        if !state.consumer.as_ref().is_some_and(|consumer| {
            consumer.id == consumer_id && Instant::now() < consumer.deadline
        }) {
            drop(state);
            drop(_gate);
            let _ = stream.abandon(DeliveryFailure::ConsumerAbandoned).await;
            self.manager.note_metadata_changed();
            return Err(TerminalIpcError::InvalidConsumer);
        }
        if state.streams.contains_key(&key) {
            drop(state);
            drop(_gate);
            let _ = stream.abandon(DeliveryFailure::ConsumerAbandoned).await;
            self.manager.note_metadata_changed();
            return Err(TerminalIpcError::InvalidAcknowledgement);
        }
        let bridge = self.clone();
        let pump_control = control.clone();
        let pump_consumer_id = consumer_id.to_owned();
        let task = tokio::spawn(async move {
            bridge
                .pump_output(key, pump_consumer_id, stream, channel, pump_control)
                .await;
        });
        let abort = task.abort_handle();
        state.streams.insert(
            key,
            StreamEntry {
                consumer_id: consumer_id.to_owned(),
                control: control.clone(),
                abort,
                startup_activation,
            },
        );
        drop(state);
        Ok(OutputSubscription {
            consumer_id: consumer_id.to_owned(),
            session_id,
            execution_id,
            first_sequence: "0".into(),
        })
    }

    /// Creates the session, persistent execution and inactive channel registration while
    /// consumer replacement/release is excluded by the ownership gate.
    pub async fn create_local_session(
        self: &Arc<Self>,
        consumer_id: &str,
        rows: u16,
        columns: u16,
        channel: Channel<TerminalOutputEnvelope>,
    ) -> Result<OutputSubscription, TerminalIpcError> {
        let _ownership = self.consumer_open.lock().await;
        self.validate_consumer(consumer_id).await?;
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (rows, columns, channel);
            Err(TerminalError::UnsupportedPlatform.into())
        }
        #[cfg(target_os = "linux")]
        {
            let (session_id, execution_id, stream) = self
                .manager
                .create_local_shell_session_with_size(rows, columns)
                .await?;
            match self
                .attach_output(consumer_id, session_id, execution_id, stream, channel)
                .await
            {
                Ok(subscription) => Ok(subscription),
                Err(error) => {
                    let _ = self
                        .manager
                        .cancel_execution(session_id, execution_id)
                        .await;
                    if self.manager.close_session(session_id).await?
                        == crate::terminal::CloseOutcome::CleanupUnresolved
                    {
                        return Err(TerminalError::CleanupUnresolved.into());
                    }
                    Err(error)
                }
            }
        }
    }

    pub async fn create_android_shell_session(
        self: &Arc<Self>,
        request: CreateAndroidShellSessionRequest,
        channel: Channel<TerminalOutputEnvelope>,
        server: Arc<ServerSupervisor>,
        tracker: Arc<TrackerSupervisor>,
    ) -> Result<OutputSubscription, TerminalIpcError> {
        let _ownership = self.consumer_open.lock().await;
        self.validate_consumer(&request.consumer_id).await?;
        let (startup_activation, activation_rx) = watch::channel(false);
        let (session_id, execution_id, stream) = self
            .manager
            .create_android_shell_session_with_activation(
                AndroidShellSessionTarget {
                    serial: request.serial,
                    transport_id: request.transport_id,
                    rows: request.rows,
                    columns: request.columns,
                },
                server,
                tracker,
                activation_rx,
            )
            .await?;
        match self
            .attach_output_with_startup_activation(
                &request.consumer_id,
                session_id,
                execution_id,
                stream,
                channel,
                startup_activation,
            )
            .await
        {
            Ok(subscription) => Ok(subscription),
            Err(error) => {
                let _ = self
                    .manager
                    .cancel_execution(session_id, execution_id)
                    .await;
                if self.manager.close_session(session_id).await?
                    == crate::terminal::CloseOutcome::CleanupUnresolved
                {
                    return Err(TerminalError::CleanupUnresolved.into());
                }
                Err(error)
            }
        }
    }

    pub async fn write_terminal_input(
        &self,
        request: WriteTerminalInputRequest,
    ) -> Result<TerminalInputAcceptance, TerminalIpcError> {
        let _ownership = self.consumer_open.lock().await;
        self.validate_consumer(&request.consumer_id).await?;
        let accepted_bytes = request.bytes.len();
        let session = self.manager.inspect_session(request.session_id).await?;
        let sequence = match session.kind {
            SessionKind::LocalInteractiveShell => {
                self.manager
                    .queue_local_shell_input(
                        request.session_id,
                        request.execution_id,
                        &request.bytes,
                    )
                    .await?
            }
            SessionKind::InteractiveAndroidShell => {
                self.manager
                    .queue_android_shell_input(
                        request.session_id,
                        request.execution_id,
                        &request.bytes,
                    )
                    .await?
            }
            _ => return Err(TerminalError::WrongSessionScope.into()),
        };
        Ok(TerminalInputAcceptance {
            sequence: sequence.to_string(),
            accepted_bytes,
        })
    }

    pub async fn resize_terminal(
        &self,
        request: ResizeTerminalRequest,
    ) -> Result<TerminalResizeResult, TerminalIpcError> {
        let _ownership = self.consumer_open.lock().await;
        self.validate_consumer(&request.consumer_id).await?;
        let session = self.manager.inspect_session(request.session_id).await?;
        let queued = match session.kind {
            SessionKind::LocalInteractiveShell => {
                self.manager
                    .resize_local_shell(
                        request.session_id,
                        request.execution_id,
                        request.rows,
                        request.columns,
                    )
                    .await?
            }
            SessionKind::InteractiveAndroidShell => {
                self.manager
                    .resize_android_shell(
                        request.session_id,
                        request.execution_id,
                        request.rows,
                        request.columns,
                    )
                    .await?;
                true
            }
            _ => return Err(TerminalError::WrongSessionScope.into()),
        };
        Ok(if queued {
            TerminalResizeResult::Queued
        } else {
            TerminalResizeResult::Unchanged
        })
    }

    pub async fn cancel_owned_execution(
        &self,
        consumer_id: &str,
        session_id: SessionId,
        execution_id: ExecutionId,
    ) -> Result<bool, TerminalIpcError> {
        let _ownership = self.consumer_open.lock().await;
        self.validate_consumer(consumer_id).await?;
        Ok(self
            .manager
            .cancel_execution(session_id, execution_id)
            .await?)
    }

    pub async fn close_owned_session(
        &self,
        consumer_id: &str,
        session_id: SessionId,
    ) -> Result<crate::terminal::CloseOutcome, TerminalIpcError> {
        let _ownership = self.consumer_open.lock().await;
        self.validate_consumer(consumer_id).await?;
        self.close_session(session_id).await;
        Ok(self.manager.close_session(session_id).await?)
    }

    pub async fn activate_output(
        &self,
        consumer_id: &str,
        session_id: SessionId,
        execution_id: ExecutionId,
    ) -> Result<(), TerminalIpcError> {
        let _ownership = self.consumer_open.lock().await;
        self.validate_consumer(consumer_id).await?;
        let state = self.state.lock().await;
        let entry = state
            .streams
            .get(&StreamKey {
                session_id,
                execution_id,
            })
            .filter(|entry| entry.consumer_id == consumer_id)
            .ok_or(TerminalIpcError::InvalidAcknowledgement)?;
        entry.control.activated.send_replace(true);
        if let Some(activation) = &entry.startup_activation {
            activation.send_replace(true);
        }
        Ok(())
    }

    pub async fn acknowledge(
        &self,
        acknowledgement: OutputAcknowledgement,
    ) -> Result<(), TerminalIpcError> {
        let _ownership = self.consumer_open.lock().await;
        self.validate_consumer(&acknowledgement.consumer_id).await?;
        let sequence = parse_sequence(&acknowledgement.sequence)?;
        let state = self.state.lock().await;
        let entry = state
            .streams
            .get(&StreamKey {
                session_id: acknowledgement.session_id,
                execution_id: acknowledgement.execution_id,
            })
            .filter(|entry| entry.consumer_id == acknowledgement.consumer_id)
            .ok_or(TerminalIpcError::InvalidAcknowledgement)?;
        let control = entry.control.clone();
        drop(state);
        let chunk = control
            .in_flight
            .lock()
            .await
            .remove(&sequence)
            .ok_or(TerminalIpcError::InvalidAcknowledgement)?;
        drop(chunk);
        control.progress.send_replace(Instant::now());
        control.changed.notify_waiters();
        Ok(())
    }

    async fn pump_output(
        self: Arc<Self>,
        key: StreamKey,
        consumer_id: String,
        mut stream: OutputStream,
        channel: Channel<TerminalOutputEnvelope>,
        control: Arc<StreamControl>,
    ) {
        let _done = PumpCompletion(control.clone());
        let mut activated = control.activated.subscribe();
        let mut cancelled = control.cancelled.subscribe();
        let activation_deadline = Instant::now() + DELIVERY_TIMEOUT;
        loop {
            if *activated.borrow() {
                break;
            }
            tokio::select! {
                _ = cancelled.changed() => {
                    self.manager.cancel_execution(key.session_id, key.execution_id).await.ok();
                    self.abandon_output(stream, DeliveryFailure::ConsumerAbandoned).await;
                    self.remove_stream(key).await;
                    return;
                }
                _ = sleep_until(activation_deadline) => {
                    self.manager.cancel_execution(key.session_id, key.execution_id).await.ok();
                    self.abandon_output(stream, DeliveryFailure::ConsumerStalled).await;
                    self.remove_stream(key).await;
                    return;
                }
                changed = activated.changed() => if changed.is_err() {
                    self.abandon_output(stream, DeliveryFailure::ConsumerAbandoned).await;
                    self.remove_stream(key).await;
                    return;
                },
            }
        }

        let mut sequence = 0u64;
        loop {
            let next = tokio::select! {
                biased;
                _ = cancelled.changed() => None,
                chunk = stream.next() => chunk,
            };
            let Some(chunk) = next else {
                if *cancelled.borrow() {
                    self.manager
                        .cancel_execution(key.session_id, key.execution_id)
                        .await
                        .ok();
                    self.clear_in_flight(&control).await;
                    self.abandon_output(stream, DeliveryFailure::ConsumerAbandoned)
                        .await;
                    self.remove_stream(key).await;
                    return;
                }
                break;
            };
            if chunk.bytes().len() > MAX_OUTPUT_CHUNK {
                self.manager
                    .cancel_execution(key.session_id, key.execution_id)
                    .await
                    .ok();
                self.clear_in_flight(&control).await;
                self.abandon_output(stream, DeliveryFailure::OutputLimitExceeded)
                    .await;
                self.remove_stream(key).await;
                return;
            }
            let output_channel = chunk.channel().unwrap_or(OutputChannel::Workbench);
            if self
                .wait_for_window(&control, &mut cancelled)
                .await
                .is_err()
            {
                self.manager
                    .cancel_execution(key.session_id, key.execution_id)
                    .await
                    .ok();
                self.clear_in_flight(&control).await;
                self.abandon_output(stream, DeliveryFailure::ConsumerStalled)
                    .await;
                self.remove_stream(key).await;
                return;
            }
            let bytes = chunk.bytes().to_vec();
            let Some(next_sequence) = sequence.checked_add(1) else {
                self.clear_in_flight(&control).await;
                self.abandon_output(stream, DeliveryFailure::OutputLimitExceeded)
                    .await;
                self.remove_stream(key).await;
                return;
            };
            {
                let mut in_flight = control.in_flight.lock().await;
                if in_flight.len() >= OUTPUT_WINDOW_MESSAGES {
                    drop(in_flight);
                    self.manager
                        .cancel_execution(key.session_id, key.execution_id)
                        .await
                        .ok();
                    self.clear_in_flight(&control).await;
                    self.abandon_output(stream, DeliveryFailure::OutputLimitExceeded)
                        .await;
                    self.remove_stream(key).await;
                    return;
                }
                in_flight.insert(sequence, chunk);
            }
            let envelope = TerminalOutputEnvelope {
                consumer_id: consumer_id.clone(),
                session_id: key.session_id,
                execution_id: key.execution_id,
                sequence: sequence.to_string(),
                message: TerminalOutputMessage::Data {
                    channel: output_channel,
                    bytes,
                },
            };
            if channel.send(envelope).is_err() {
                self.manager
                    .cancel_execution(key.session_id, key.execution_id)
                    .await
                    .ok();
                self.clear_in_flight(&control).await;
                self.abandon_output(stream, DeliveryFailure::ConsumerAbandoned)
                    .await;
                self.remove_stream(key).await;
                self.revoke_consumer(&consumer_id).await;
                return;
            }
            sequence = next_sequence;
        }

        if self
            .wait_for_all_acknowledgements(&control, &mut cancelled)
            .await
            .is_err()
        {
            self.manager
                .cancel_execution(key.session_id, key.execution_id)
                .await
                .ok();
            self.clear_in_flight(&control).await;
            self.abandon_output(stream, DeliveryFailure::ConsumerStalled)
                .await;
            self.remove_stream(key).await;
            return;
        }

        let snapshot = match timeout(
            DELIVERY_TIMEOUT,
            self.manager
                .wait_execution_cleanup(key.session_id, key.execution_id),
        )
        .await
        {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(_)) | Err(_) => match self
                .manager
                .execution_snapshot(key.session_id, key.execution_id)
                .await
            {
                Ok(snapshot) => snapshot,
                Err(_) => {
                    self.abandon_output(stream, DeliveryFailure::WorkerFailed)
                        .await;
                    self.remove_stream(key).await;
                    return;
                }
            },
        };
        let final_channel = channel.clone();
        let final_consumer_id = consumer_id.clone();
        let final_send = stream
            .finish_with(move |delivery| {
                final_channel
                    .send(TerminalOutputEnvelope {
                        consumer_id: final_consumer_id,
                        session_id: key.session_id,
                        execution_id: key.execution_id,
                        sequence: sequence.to_string(),
                        message: TerminalOutputMessage::Finished {
                            cleanup: snapshot.cleanup,
                            outcome: snapshot.outcome,
                            delivery,
                        },
                    })
                    .map_err(|_| ())
            })
            .await;
        self.manager.note_metadata_changed();
        if !matches!(final_send, DeliveryOutcome::Completed) {
            self.manager
                .cancel_execution(key.session_id, key.execution_id)
                .await
                .ok();
            if final_send == DeliveryOutcome::Failed(DeliveryFailure::ConsumerAbandoned) {
                self.revoke_consumer(&consumer_id).await;
            }
        }
        self.remove_stream(key).await;
    }

    async fn abandon_output(&self, stream: OutputStream, failure: DeliveryFailure) {
        stream.abandon(failure).await;
        self.manager.note_metadata_changed();
    }

    async fn wait_for_window(
        &self,
        control: &StreamControl,
        cancelled: &mut watch::Receiver<bool>,
    ) -> Result<(), ()> {
        let mut progress = control.progress.subscribe();
        loop {
            if *cancelled.borrow() {
                return Err(());
            }
            if control.in_flight.lock().await.len() < OUTPUT_WINDOW_MESSAGES {
                return Ok(());
            }
            let deadline = *progress.borrow() + DELIVERY_TIMEOUT;
            tokio::select! {
                _ = cancelled.changed() => return Err(()),
                changed = progress.changed() => if changed.is_err() { return Err(()); },
                _ = control.changed.notified() => {},
                _ = sleep_until(deadline) => return Err(()),
            }
        }
    }

    async fn wait_for_all_acknowledgements(
        &self,
        control: &StreamControl,
        cancelled: &mut watch::Receiver<bool>,
    ) -> Result<(), ()> {
        let mut progress = control.progress.subscribe();
        loop {
            if *cancelled.borrow() {
                return Err(());
            }
            if control.in_flight.lock().await.is_empty() {
                return Ok(());
            }
            let deadline = *progress.borrow() + DELIVERY_TIMEOUT;
            tokio::select! {
                _ = cancelled.changed() => return Err(()),
                changed = progress.changed() => if changed.is_err() { return Err(()); },
                _ = control.changed.notified() => {},
                _ = sleep_until(deadline) => return Err(()),
            }
        }
    }

    async fn clear_in_flight(&self, control: &StreamControl) {
        control.in_flight.lock().await.clear();
        control.changed.notify_waiters();
    }

    async fn remove_stream(&self, key: StreamKey) {
        self.state.lock().await.streams.remove(&key);
    }

    pub async fn release_consumer(&self, consumer_id: &str) -> Result<(), TerminalIpcError> {
        let _ownership = self.consumer_open.lock().await;
        self.release_consumer_inner(consumer_id).await
    }

    async fn release_consumer_inner(&self, consumer_id: &str) -> Result<(), TerminalIpcError> {
        let entries = {
            let mut state = self.state.lock().await;
            if state
                .consumer
                .as_ref()
                .is_some_and(|consumer| consumer.id == consumer_id)
            {
                state.consumer = None;
            }
            if state.shutting_down {
                // Shutdown still owns and releases any registrations left in the map.
            }
            let keys: Vec<_> = state
                .streams
                .iter()
                .filter(|(_, entry)| entry.consumer_id == consumer_id)
                .map(|(key, _)| *key)
                .collect();
            keys.into_iter()
                .filter_map(|key| state.streams.remove(&key).map(|entry| (key, entry)))
                .collect::<Vec<_>>()
        };
        self.retire_streams(entries).await;
        Ok(())
    }

    async fn revoke_consumer(&self, consumer_id: &str) {
        // Channel failure is already inside a bridge worker. Avoid taking the
        // creation/control gate while replacement may be waiting for this worker.
        let _ = self.release_consumer_inner(consumer_id).await;
    }

    async fn retire_streams(&self, entries: Vec<(StreamKey, StreamEntry)>) {
        for (key, entry) in &entries {
            self.manager
                .cancel_execution(key.session_id, key.execution_id)
                .await
                .ok();
            entry.control.cancelled.send_replace(true);
            entry.control.activated.send_replace(true);
            self.clear_in_flight(&entry.control).await;
        }
        let deadline = Instant::now() + FORCED_BRIDGE_CLEANUP;
        for (key, entry) in entries {
            let mut done = entry.control.done.subscribe();
            while !*done.borrow() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if timeout(remaining, done.changed()).await.is_err() || done.has_changed().is_err()
                {
                    entry.abort.abort();
                    self.manager
                        .fail_delivery(
                            key.session_id,
                            key.execution_id,
                            DeliveryFailure::ConsumerAbandoned,
                        )
                        .await
                        .ok();
                    self.manager.note_metadata_changed();
                    break;
                }
            }
        }
    }

    pub async fn close_session(&self, session_id: SessionId) {
        let entries = {
            let mut state = self.state.lock().await;
            let keys: Vec<_> = state
                .streams
                .keys()
                .filter(|key| key.session_id == session_id)
                .copied()
                .collect();
            keys.into_iter()
                .filter_map(|key| state.streams.remove(&key).map(|entry| (key, entry)))
                .collect::<Vec<_>>()
        };
        self.retire_streams(entries).await;
    }

    pub async fn shutdown(&self) {
        self.begin_shutdown();
        let entries = {
            let mut state = self.state.lock().await;
            state.shutting_down = true;
            state.consumer = None;
            state.streams.drain().collect::<Vec<_>>()
        };
        self.retire_streams(entries).await;
    }

    async fn start_metadata_bridge(
        self: &Arc<Self>,
        app: tauri::AppHandle,
        server: Arc<ServerSupervisor>,
        tracker: Arc<TrackerSupervisor>,
    ) {
        let mut metadata = self.manager.subscribe_metadata();
        let mut server_changes = server.subscribe();
        let mut tracker_changes = tracker.subscribe();
        let bridge = self.clone();
        tauri::async_runtime::spawn(async move {
            let initial = bridge.manager.metadata_snapshot().await;
            let _ = app.emit(TERMINAL_METADATA_EVENT, initial);
            loop {
                tokio::select! {
                    changed = metadata.changed() => {
                        if changed.is_err() { return; }
                        let _ = metadata.borrow_and_update();
                        let snapshot = bridge.manager.metadata_snapshot().await;
                        let _ = app.emit(TERMINAL_METADATA_EVENT, snapshot);
                    }
                    changed = server_changes.changed() => {
                        if changed.is_err() { return; }
                        let _ = server_changes.borrow_and_update();
                        bridge.manager.reconcile_device_sessions().await;
                    }
                    changed = tracker_changes.changed() => {
                        if changed.is_err() { return; }
                        let _ = tracker_changes.borrow_and_update();
                        bridge.manager.reconcile_device_sessions().await;
                    }
                }
            }
        });
    }
}

struct PumpCompletion(Arc<StreamControl>);

impl Drop for PumpCompletion {
    fn drop(&mut self) {
        self.0.done.send_replace(true);
    }
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_open_consumer(
    window: tauri::WebviewWindow,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
) -> Result<ConsumerLease, TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge.open_consumer().await
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_renew_consumer(
    window: tauri::WebviewWindow,
    consumer_id: String,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
) -> Result<(), TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge.renew_consumer(&consumer_id).await
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_release_consumer(
    window: tauri::WebviewWindow,
    consumer_id: String,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
) -> Result<(), TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge.release_consumer(&consumer_id).await
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_local_shell_availability(
    window: tauri::WebviewWindow,
) -> Result<LocalShellAvailability, TerminalIpcError> {
    ensure_main_window(&window)?;
    Ok(LocalShellAvailability {
        supported: cfg!(target_os = "linux"),
    })
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_create_local_session(
    window: tauri::WebviewWindow,
    request: CreateLocalSessionRequest,
    output: Channel<TerminalOutputEnvelope>,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
) -> Result<OutputSubscription, TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge
        .create_local_session(&request.consumer_id, request.rows, request.columns, output)
        .await
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_create_android_shell_session(
    window: tauri::WebviewWindow,
    request: CreateAndroidShellSessionRequest,
    output: Channel<TerminalOutputEnvelope>,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
    server: State<'_, Arc<ServerSupervisor>>,
    tracker: State<'_, Arc<TrackerSupervisor>>,
) -> Result<OutputSubscription, TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge
        .create_android_shell_session(
            request,
            output,
            server.inner().clone(),
            tracker.inner().clone(),
        )
        .await
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_write_input(
    window: tauri::WebviewWindow,
    request: WriteTerminalInputRequest,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
) -> Result<TerminalInputAcceptance, TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge.write_terminal_input(request).await
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_resize(
    window: tauri::WebviewWindow,
    request: ResizeTerminalRequest,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
) -> Result<TerminalResizeResult, TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge.resize_terminal(request).await
}

#[tauri::command]
pub async fn adb_terminal_create_global_session(
    window: tauri::WebviewWindow,
    manager: State<'_, Arc<TerminalManager>>,
) -> Result<SessionId, TerminalIpcError> {
    ensure_main_window(&window)?;
    Ok(manager.create_session().await?)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_create_device_session(
    window: tauri::WebviewWindow,
    serial: String,
    transport_id: u32,
    manager: State<'_, Arc<TerminalManager>>,
    server: State<'_, Arc<ServerSupervisor>>,
    tracker: State<'_, Arc<TrackerSupervisor>>,
) -> Result<SessionId, TerminalIpcError> {
    ensure_main_window(&window)?;
    Ok(manager
        .create_device_session(
            &serial,
            transport_id,
            server.inner().clone(),
            tracker.inner().clone(),
        )
        .await?)
}

#[tauri::command]
pub async fn adb_terminal_list_sessions(
    window: tauri::WebviewWindow,
    manager: State<'_, Arc<TerminalManager>>,
) -> Result<TerminalMetadataSnapshot, TerminalIpcError> {
    ensure_main_window(&window)?;
    Ok(manager.metadata_snapshot().await)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_inspect_session(
    window: tauri::WebviewWindow,
    session_id: SessionId,
    manager: State<'_, Arc<TerminalManager>>,
) -> Result<SessionSnapshot, TerminalIpcError> {
    ensure_main_window(&window)?;
    Ok(manager.inspect_session(session_id).await?)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_inspect_execution(
    window: tauri::WebviewWindow,
    session_id: SessionId,
    execution_id: ExecutionId,
    manager: State<'_, Arc<TerminalManager>>,
) -> Result<ExecutionSnapshot, TerminalIpcError> {
    ensure_main_window(&window)?;
    Ok(manager.execution_snapshot(session_id, execution_id).await?)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_start_execution(
    window: tauri::WebviewWindow,
    request: StartExecutionRequest,
    output: Channel<TerminalOutputEnvelope>,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
    manager: State<'_, Arc<TerminalManager>>,
    server: State<'_, Arc<ServerSupervisor>>,
    tracker: State<'_, Arc<TrackerSupervisor>>,
) -> Result<OutputSubscription, TerminalIpcError> {
    ensure_main_window(&window)?;
    let _ownership = bridge.consumer_open.lock().await;
    bridge.validate_consumer(&request.consumer_id).await?;
    let session = manager.inspect_session(request.session_id).await?;
    let (execution_id, stream) = match session.kind {
        SessionKind::GlobalAdbConsole => {
            manager
                .start_global_command(
                    request.session_id,
                    &request.command,
                    server.inner().clone(),
                    tracker.inner().clone(),
                )
                .await?
        }
        SessionKind::DeviceAdbConsole => {
            manager
                .start_device_command(request.session_id, &request.command)
                .await?
        }
        // Local shell execution remains unavailable through production IPC in 8.2b.2.
        SessionKind::LocalInteractiveShell => {
            return Err(TerminalError::WrongSessionScope.into());
        }
        // Android shell activation and byte controls are a later IPC milestone.
        SessionKind::InteractiveAndroidShell => {
            return Err(TerminalError::WrongSessionScope.into());
        }
    };
    match bridge
        .attach_output(
            &request.consumer_id,
            request.session_id,
            execution_id,
            stream,
            output,
        )
        .await
    {
        Ok(subscription) => Ok(subscription),
        Err(error) => {
            manager
                .cancel_execution(request.session_id, execution_id)
                .await
                .ok();
            Err(error)
        }
    }
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_activate_output(
    window: tauri::WebviewWindow,
    consumer_id: String,
    session_id: SessionId,
    execution_id: ExecutionId,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
) -> Result<(), TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge
        .activate_output(&consumer_id, session_id, execution_id)
        .await
}

#[tauri::command]
pub async fn adb_terminal_ack_output(
    window: tauri::WebviewWindow,
    acknowledgement: OutputAcknowledgement,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
) -> Result<(), TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge.acknowledge(acknowledgement).await
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_cancel_execution(
    window: tauri::WebviewWindow,
    consumer_id: String,
    session_id: SessionId,
    execution_id: ExecutionId,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
) -> Result<bool, TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge
        .cancel_owned_execution(&consumer_id, session_id, execution_id)
        .await
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_terminal_close_session(
    window: tauri::WebviewWindow,
    consumer_id: String,
    session_id: SessionId,
    bridge: State<'_, Arc<TerminalIpcBridge>>,
) -> Result<crate::terminal::CloseOutcome, TerminalIpcError> {
    ensure_main_window(&window)?;
    bridge.close_owned_session(&consumer_id, session_id).await
}

pub fn setup_event_bridge(
    app: &tauri::AppHandle,
    bridge: &Arc<TerminalIpcBridge>,
    server: Arc<ServerSupervisor>,
    tracker: Arc<TrackerSupervisor>,
) {
    let bridge = bridge.clone();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        bridge.start_metadata_bridge(app, server, tracker).await;
    });
}

fn ensure_main_window(window: &tauri::WebviewWindow) -> Result<(), TerminalIpcError> {
    if window.label() == "main" {
        Ok(())
    } else {
        Err(TerminalIpcError::WrongWebview)
    }
}

fn parse_sequence(value: &str) -> Result<u64, TerminalIpcError> {
    let sequence = value
        .parse::<u64>()
        .map_err(|_| TerminalIpcError::InvalidAcknowledgement)?;
    if sequence.to_string() != value {
        return Err(TerminalIpcError::InvalidAcknowledgement);
    }
    Ok(sequence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::{
        devices::AdbDevice,
        runtime::RuntimeManager,
        server::ServerSupervisor,
        supervisor::TrackerSupervisor,
        supervisor::{TrackerSnapshot, TrackerStatus},
    };
    use crate::terminal::SyntheticPlan;
    use std::sync::{Arc as StdArc, Mutex as StdMutex};

    fn android_binding_fixtures() -> (Arc<ServerSupervisor>, Arc<TrackerSupervisor>) {
        let unique = format!("terminal-ipc-android-{}", std::process::id());
        let runtime = Arc::new(
            RuntimeManager::new(
                std::env::temp_dir().join(format!("{unique}-config")),
                std::env::temp_dir().join(format!("{unique}-data")),
            )
            .expect("temporary runtime manager should initialize"),
        );
        let server = Arc::new(ServerSupervisor::new(runtime));
        server.mark_test_running();
        let tracker = Arc::new(TrackerSupervisor::new());
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices: vec![AdbDevice {
                serial: "synthetic-android".into(),
                state: "device".into(),
                product: None,
                model: None,
                device: None,
                transport_id: Some(41),
                usb: None,
            }],
            ..TrackerSnapshot::default()
        });
        (server, tracker)
    }

    #[tokio::test]
    async fn android_shell_creation_binds_exact_transport_and_waits_for_output_activation() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let (server, tracker) = android_binding_fixtures();
        let channel = Channel::new(|_body| Ok(()));

        let mismatch = bridge
            .create_android_shell_session(
                CreateAndroidShellSessionRequest {
                    consumer_id: lease.consumer_id.clone(),
                    serial: "synthetic-android".into(),
                    transport_id: 42,
                    rows: 24,
                    columns: 80,
                },
                channel.clone(),
                server.clone(),
                tracker.clone(),
            )
            .await;
        assert!(matches!(
            mismatch,
            Err(TerminalIpcError::Manager(TerminalError::DeviceBinding(_)))
        ));
        assert!(manager.metadata_snapshot().await.sessions.is_empty());

        let invalid_size = bridge
            .create_android_shell_session(
                CreateAndroidShellSessionRequest {
                    consumer_id: lease.consumer_id.clone(),
                    serial: "synthetic-android".into(),
                    transport_id: 41,
                    rows: 0,
                    columns: 80,
                },
                channel.clone(),
                server.clone(),
                tracker.clone(),
            )
            .await;
        assert_eq!(
            invalid_size,
            Err(TerminalIpcError::Manager(
                TerminalError::InvalidTerminalSize
            ))
        );

        let subscription = bridge
            .create_android_shell_session(
                CreateAndroidShellSessionRequest {
                    consumer_id: lease.consumer_id.clone(),
                    serial: "synthetic-android".into(),
                    transport_id: 41,
                    rows: 24,
                    columns: 80,
                },
                channel,
                server.clone(),
                tracker.clone(),
            )
            .await
            .expect("valid exact transport should create an inactive session");
        let metadata = manager.metadata_snapshot().await;
        let session = metadata
            .sessions
            .iter()
            .find(|session| session.id == subscription.session_id)
            .expect("created session should be published");
        assert_eq!(session.kind, SessionKind::InteractiveAndroidShell);
        assert_eq!(session.device_binding.as_ref().unwrap().transport_id, 41);
        let duplicate = bridge
            .create_android_shell_session(
                CreateAndroidShellSessionRequest {
                    consumer_id: lease.consumer_id.clone(),
                    serial: "synthetic-android".into(),
                    transport_id: 41,
                    rows: 24,
                    columns: 80,
                },
                Channel::new(|_body| Ok(())),
                server,
                tracker,
            )
            .await;
        assert_eq!(
            duplicate,
            Err(TerminalIpcError::Manager(
                TerminalError::InteractiveAndroidShellAlreadyOpen
            ))
        );
        let stale_input = bridge
            .write_terminal_input(WriteTerminalInputRequest {
                consumer_id: lease.consumer_id.clone(),
                session_id: subscription.session_id,
                execution_id: serde_json::from_str("\"999999\"").unwrap(),
                bytes: vec![0, 255, 3],
            })
            .await;
        assert_eq!(
            stale_input,
            Err(TerminalIpcError::Manager(TerminalError::InvalidExecution))
        );
        let execution = manager
            .execution_snapshot(subscription.session_id, subscription.execution_id)
            .await
            .unwrap();
        assert_eq!(execution.cleanup, CleanupState::Running);

        // Consumer replacement exercises cancellation before output activation; the worker
        // must not establish a transport until the output subscriber is ready.
        let replacement = bridge.open_consumer().await.unwrap();
        assert_ne!(lease.consumer_id, replacement.consumer_id);
        let settled = manager
            .wait_execution_cleanup(subscription.session_id, subscription.execution_id)
            .await
            .unwrap();
        assert_eq!(settled.outcome, Some(ExecutionOutcome::Cancelled));
        assert_eq!(settled.cleanup, CleanupState::Completed);
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn channel_stream_waits_for_activation_and_acknowledges_binary_data_before_final() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let session = manager.create_session().await.unwrap();
        let (execution, stream) = manager
            .start_synthetic(
                session,
                SyntheticPlan::complete(vec![vec![0, 255, 10], b"tail".to_vec()]),
            )
            .await
            .unwrap();

        let messages = StdArc::new(StdMutex::new(Vec::<tauri::ipc::InvokeResponseBody>::new()));
        let wake = StdArc::new(Notify::new());
        let sink_messages = messages.clone();
        let sink_wake = wake.clone();
        let channel = Channel::new(move |body| {
            sink_messages.lock().unwrap().push(body);
            sink_wake.notify_one();
            Ok(())
        });
        let subscription = bridge
            .attach_output(&lease.consumer_id, session, execution, stream, channel)
            .await
            .unwrap();

        assert!(messages.lock().unwrap().is_empty());
        bridge
            .activate_output(&lease.consumer_id, session, execution)
            .await
            .unwrap();
        wait_for_messages(&messages, &wake, 1).await;
        let first = decode_message(messages.lock().unwrap()[0].clone());
        assert_eq!(first.sequence, "0");
        assert_eq!(first.message["kind"], "data");
        assert_eq!(first.message["channel"], "workbench");
        assert_eq!(first.message["bytes"], serde_json::json!([0, 255, 10]));
        let ack = OutputAcknowledgement {
            consumer_id: lease.consumer_id.clone(),
            session_id: session,
            execution_id: execution,
            sequence: first.sequence,
        };
        assert_eq!(
            bridge
                .acknowledge(OutputAcknowledgement {
                    consumer_id: "another-consumer".into(),
                    session_id: session,
                    execution_id: execution,
                    sequence: "0".into(),
                })
                .await,
            Err(TerminalIpcError::InvalidConsumer)
        );
        assert_eq!(
            bridge
                .acknowledge(OutputAcknowledgement {
                    consumer_id: lease.consumer_id.clone(),
                    session_id: session,
                    execution_id: execution,
                    sequence: "99".into(),
                })
                .await,
            Err(TerminalIpcError::InvalidAcknowledgement)
        );
        bridge.acknowledge(ack).await.unwrap();
        assert_eq!(
            bridge
                .acknowledge(OutputAcknowledgement {
                    consumer_id: lease.consumer_id.clone(),
                    session_id: session,
                    execution_id: execution,
                    sequence: "0".into(),
                })
                .await,
            Err(TerminalIpcError::InvalidAcknowledgement)
        );

        wait_for_messages(&messages, &wake, 2).await;
        let second = decode_message(messages.lock().unwrap()[1].clone());
        assert_eq!(second.sequence, "1");
        assert_eq!(second.message["kind"], "data");
        assert_eq!(
            second.message["bytes"],
            serde_json::json!([116, 97, 105, 108])
        );
        bridge
            .acknowledge(OutputAcknowledgement {
                consumer_id: lease.consumer_id.clone(),
                session_id: session,
                execution_id: execution,
                sequence: "1".into(),
            })
            .await
            .unwrap();
        wait_for_messages(&messages, &wake, 3).await;
        let final_message = decode_message(messages.lock().unwrap()[2].clone());
        assert_eq!(final_message.sequence, "2");
        assert_eq!(final_message.message["kind"], "finished");
        assert_eq!(final_message.message["cleanup"], "completed");
        assert_eq!(final_message.message["delivery"]["state"], "completed");
        assert_eq!(subscription.first_sequence, "0");
        assert_eq!(
            manager
                .execution_snapshot(session, execution)
                .await
                .unwrap()
                .cleanup,
            CleanupState::Completed
        );
        bridge.release_consumer(&lease.consumer_id).await.unwrap();
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn channel_stream_delivers_thousands_of_small_chunks_with_exact_acknowledgements() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let session = manager.create_session().await.unwrap();
        let chunks: Vec<Vec<u8>> = (0..4096).map(|index| vec![(index % 251) as u8]).collect();
        let expected: Vec<u8> = chunks.iter().flatten().copied().collect();
        let (execution, output) = manager
            .start_synthetic(session, SyntheticPlan::complete(chunks))
            .await
            .unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(OUTPUT_WINDOW_MESSAGES);
        let channel = Channel::new(move |body| {
            sender
                .try_send(body)
                .map_err(|_| tauri::Error::FailedToReceiveMessage)
        });
        bridge
            .attach_output(&lease.consumer_id, session, execution, output, channel)
            .await
            .unwrap();
        bridge
            .activate_output(&lease.consumer_id, session, execution)
            .await
            .unwrap();

        let mut received = Vec::with_capacity(expected.len());
        for sequence in 0..4096u64 {
            let body = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
                .await
                .expect("small-chunk stream made progress")
                .expect("channel remained open");
            let value: serde_json::Value = body.deserialize().unwrap();
            assert_eq!(value["sequence"], sequence.to_string());
            assert_eq!(value["message"]["kind"], "data");
            received.push(value["message"]["bytes"][0].as_u64().unwrap() as u8);
            bridge
                .acknowledge(OutputAcknowledgement {
                    consumer_id: lease.consumer_id.clone(),
                    session_id: session,
                    execution_id: execution,
                    sequence: sequence.to_string(),
                })
                .await
                .unwrap();
        }
        assert_eq!(received, expected);
        let final_body = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("completion followed all acknowledgements")
            .expect("final message remained available");
        let final_value: serde_json::Value = final_body.deserialize().unwrap();
        assert_eq!(final_value["sequence"], "4096");
        assert_eq!(final_value["message"]["kind"], "finished");
        assert_eq!(final_value["message"]["delivery"]["state"], "completed");
        bridge.release_consumer(&lease.consumer_id).await.unwrap();
        manager.shutdown().await;
    }

    /// Opt-in production-path throughput sample. Run in release mode with
    /// `cargo test --release --offline --manifest-path src-tauri/Cargo.toml terminal_ipc_synthetic_delivery_benchmark -- --ignored --nocapture --test-threads=1`.
    /// The channel callback is Tauri's in-process synthetic boundary, not native WebView IPC.
    #[tokio::test]
    #[ignore = "opt-in synthetic terminal throughput benchmark"]
    async fn terminal_ipc_synthetic_delivery_benchmark() {
        use std::time::Instant as StdInstant;

        for session_count in [1usize, 4, 16] {
            for delayed_ack_ms_per_16_chunks in [0u64, 1] {
                let mut timings = Vec::with_capacity(7);
                let mut max_in_flight = 0usize;
                let mut expected_bytes = 0usize;
                let mut expected_chunks = 0usize;
                for sample in 0..9 {
                    let manager = Arc::new(TerminalManager::new());
                    let bridge = TerminalIpcBridge::new(manager.clone());
                    let lease = bridge.open_consumer().await.unwrap();
                    let chunk_sizes = [256usize, 4 * 1024, MAX_OUTPUT_CHUNK];
                    let mut receivers = Vec::with_capacity(session_count);
                    let mut sample_bytes = 0usize;
                    let mut sample_chunks = 0usize;

                    for session_index in 0..session_count {
                        let session = manager.create_session().await.unwrap();
                        let chunk_size = chunk_sizes[session_index % chunk_sizes.len()];
                        let chunks_per_execution = MAX_OUTPUT_CHUNK / chunk_size;
                        let chunks = (0..chunks_per_execution)
                            .map(|chunk_index| {
                                vec![
                                    (session_index.wrapping_add(chunk_index) % 251) as u8;
                                    chunk_size
                                ]
                            })
                            .collect::<Vec<_>>();
                        sample_bytes += chunks.iter().map(Vec::len).sum::<usize>();
                        sample_chunks += chunks.len();
                        let (execution, output) = manager
                            .start_synthetic(session, SyntheticPlan::complete(chunks))
                            .await
                            .unwrap();
                        let (sender, receiver) = tokio::sync::mpsc::channel(OUTPUT_WINDOW_MESSAGES);
                        let channel = Channel::new(move |body| {
                            sender
                                .try_send(body)
                                .map_err(|_| tauri::Error::FailedToReceiveMessage)
                        });
                        bridge
                            .attach_output(&lease.consumer_id, session, execution, output, channel)
                            .await
                            .unwrap();
                        bridge
                            .activate_output(&lease.consumer_id, session, execution)
                            .await
                            .unwrap();
                        let control = bridge
                            .state
                            .lock()
                            .await
                            .streams
                            .get(&StreamKey {
                                session_id: session,
                                execution_id: execution,
                            })
                            .unwrap()
                            .control
                            .clone();
                        receivers.push((session, execution, receiver, control));
                    }

                    let started = StdInstant::now();
                    let mut delivered_bytes = 0usize;
                    let mut delivered_chunks = 0usize;
                    let mut consumers = Vec::with_capacity(receivers.len());
                    for (session, execution, mut receiver, control) in receivers {
                        let bridge = bridge.clone();
                        let consumer_id = lease.consumer_id.clone();
                        consumers.push(tokio::spawn(async move {
                            let mut sequence = 0u64;
                            let mut bytes_delivered = 0usize;
                            let mut chunks_delivered = 0usize;
                            let mut stream_max_in_flight = 0usize;
                            loop {
                                let body =
                                    tokio::time::timeout(Duration::from_secs(30), receiver.recv())
                                        .await
                                        .expect("synthetic benchmark delivery deadline")
                                        .expect("synthetic benchmark channel stayed open");
                                let value: serde_json::Value = body.deserialize().unwrap();
                                assert_eq!(value["sequence"], sequence.to_string());
                                match value["message"]["kind"].as_str() {
                                    Some("data") => {
                                        let bytes = value["message"]["bytes"].as_array().unwrap();
                                        bytes_delivered += bytes.len();
                                        chunks_delivered += 1;
                                        stream_max_in_flight = stream_max_in_flight
                                            .max(control.in_flight.lock().await.len());
                                        bridge
                                            .acknowledge(OutputAcknowledgement {
                                                consumer_id: consumer_id.clone(),
                                                session_id: session,
                                                execution_id: execution,
                                                sequence: sequence.to_string(),
                                            })
                                            .await
                                            .unwrap();
                                        if delayed_ack_ms_per_16_chunks > 0
                                            && (sequence + 1).is_multiple_of(16)
                                        {
                                            tokio::time::sleep(Duration::from_millis(
                                                delayed_ack_ms_per_16_chunks,
                                            ))
                                            .await;
                                        }
                                    }
                                    Some("finished") => {
                                        return (
                                            bytes_delivered,
                                            chunks_delivered,
                                            stream_max_in_flight,
                                        );
                                    }
                                    other => {
                                        panic!("unexpected synthetic terminal message: {other:?}")
                                    }
                                }
                                sequence += 1;
                            }
                        }));
                    }
                    for consumer in consumers {
                        let (bytes, chunks, pending) = consumer.await.unwrap();
                        delivered_bytes += bytes;
                        delivered_chunks += chunks;
                        max_in_flight = max_in_flight.max(pending);
                    }

                    assert_eq!(delivered_bytes, sample_bytes);
                    assert_eq!(delivered_chunks, sample_chunks);
                    if sample >= 2 {
                        timings.push(started.elapsed().as_secs_f64());
                        expected_bytes = sample_bytes;
                        expected_chunks = sample_chunks;
                    }
                    tokio::time::timeout(Duration::from_secs(1), async {
                        loop {
                            if bridge.state.lock().await.streams.is_empty() {
                                return;
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("completed synthetic streams were removed from the bridge");
                    bridge.release_consumer(&lease.consumer_id).await.unwrap();
                    manager.shutdown().await;
                }
                timings.sort_by(f64::total_cmp);
                let median_seconds = timings[timings.len() / 2];
                let min_seconds = timings[0];
                let max_seconds = timings[timings.len() - 1];
                let mib_per_second = expected_bytes as f64 / (1024.0 * 1024.0) / median_seconds;
                println!(
                    "terminal_ipc_bench sessions={session_count} delayed_ack_ms_per_16_chunks={delayed_ack_ms_per_16_chunks} chunks={expected_chunks} bytes={expected_bytes} warmups=2 samples={} median_ms={:.3} min_ms={:.3} max_ms={:.3} median_mib_per_second={mib_per_second:.2} observed_max_in_flight={max_in_flight} ack_window={OUTPUT_WINDOW_MESSAGES}",
                    timings.len(),
                    median_seconds * 1000.0,
                    min_seconds * 1000.0,
                    max_seconds * 1000.0,
                );
            }
        }
    }

    #[tokio::test]
    async fn full_ack_window_does_not_block_execution_cancellation() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let session = manager.create_session().await.unwrap();
        let chunks = (0..4096).map(|_| vec![0x5a; 64]).collect();
        let (execution, output) = manager
            .start_synthetic(session, SyntheticPlan::complete(chunks))
            .await
            .unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(OUTPUT_WINDOW_MESSAGES);
        let channel = Channel::new(move |body| {
            sender
                .try_send(body)
                .map_err(|_| tauri::Error::FailedToReceiveMessage)
        });
        bridge
            .attach_output(&lease.consumer_id, session, execution, output, channel)
            .await
            .unwrap();
        bridge
            .activate_output(&lease.consumer_id, session, execution)
            .await
            .unwrap();
        for _ in 0..OUTPUT_WINDOW_MESSAGES {
            let body = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                .await
                .expect("output window did not fill")
                .expect("channel closed before window filled");
            let value: serde_json::Value = body.deserialize().unwrap();
            assert_eq!(value["message"]["kind"], "data");
        }
        assert_eq!(bridge.state.lock().await.streams.len(), 1);
        assert!(manager.cancel_execution(session, execution).await.unwrap());

        let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager
                    .execution_snapshot(session, execution)
                    .await
                    .unwrap();
                if snapshot.cleanup == CleanupState::Completed {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancellation waited on output acknowledgement");
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Cancelled));
        assert!(matches!(
            snapshot.delivery,
            DeliveryOutcome::Pending | DeliveryOutcome::Failed(_)
        ));
        bridge.release_consumer(&lease.consumer_id).await.unwrap();
        assert!(matches!(
            manager
                .execution_snapshot(session, execution)
                .await
                .unwrap()
                .delivery,
            DeliveryOutcome::Failed(_)
        ));
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn releasing_consumer_cancels_an_idle_remote_style_stream() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let session = manager.create_session().await.unwrap();
        let (execution, output) = manager
            .start_synthetic(session, SyntheticPlan::wait_for_cancellation())
            .await
            .unwrap();
        let channel = Channel::new(|_body| Ok(()));
        bridge
            .attach_output(&lease.consumer_id, session, execution, output, channel)
            .await
            .unwrap();
        bridge
            .activate_output(&lease.consumer_id, session, execution)
            .await
            .unwrap();

        bridge.release_consumer(&lease.consumer_id).await.unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager
                    .execution_snapshot(session, execution)
                    .await
                    .unwrap();
                if snapshot.cleanup == CleanupState::Completed {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled synthetic worker did not clean up");
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Cancelled));
        assert!(bridge.state.lock().await.streams.is_empty());
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn opening_a_replacement_consumer_invalidates_the_previous_identity() {
        let bridge = TerminalIpcBridge::new(Arc::new(TerminalManager::new()));
        let old = bridge.open_consumer().await.unwrap();
        let current = bridge.open_consumer().await.unwrap();
        assert_ne!(old.consumer_id, current.consumer_id);
        assert_eq!(
            bridge.validate_consumer(&old.consumer_id).await,
            Err(TerminalIpcError::InvalidConsumer)
        );
        bridge
            .validate_consumer(&current.consumer_id)
            .await
            .unwrap();
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn unactivated_output_subscription_expires_and_cleans_up() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let session = manager.create_session().await.unwrap();
        let (execution, output) = manager
            .start_synthetic(session, SyntheticPlan::wait_for_cancellation())
            .await
            .unwrap();
        bridge
            .attach_output(
                &lease.consumer_id,
                session,
                execution,
                output,
                Channel::new(|_| Ok(())),
            )
            .await
            .unwrap();

        let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager
                    .execution_snapshot(session, execution)
                    .await
                    .unwrap();
                if snapshot.cleanup == CleanupState::Completed
                    && snapshot.delivery != DeliveryOutcome::Pending
                {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("unactivated output subscription was not reclaimed");
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Cancelled));
        assert_eq!(
            snapshot.delivery,
            DeliveryOutcome::Failed(DeliveryFailure::ConsumerStalled)
        );
        assert!(bridge.state.lock().await.streams.is_empty());
        bridge.release_consumer(&lease.consumer_id).await.unwrap();
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn failed_channel_submission_fails_delivery_and_releases_consumer_stream() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let session = manager.create_session().await.unwrap();
        let (execution, output) = manager
            .start_synthetic(
                session,
                SyntheticPlan::complete(vec![b"synthetic".to_vec()]),
            )
            .await
            .unwrap();
        let channel =
            Channel::new(|_| Err(tauri::Error::AssetNotFound("test channel failure".into())));
        bridge
            .attach_output(&lease.consumer_id, session, execution, output, channel)
            .await
            .unwrap();
        bridge
            .activate_output(&lease.consumer_id, session, execution)
            .await
            .unwrap();

        let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager
                    .execution_snapshot(session, execution)
                    .await
                    .unwrap();
                if snapshot.cleanup == CleanupState::Completed
                    && snapshot.delivery != DeliveryOutcome::Pending
                {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed channel did not settle execution delivery");
        assert_eq!(
            snapshot.delivery,
            DeliveryOutcome::Failed(DeliveryFailure::ConsumerAbandoned)
        );
        assert!(bridge.state.lock().await.streams.is_empty());
        assert_eq!(
            bridge.validate_consumer(&lease.consumer_id).await,
            Err(TerminalIpcError::InvalidConsumer)
        );
        manager.shutdown().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn local_shell_bridge_preserves_raw_output_and_bounds_input_and_resize() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
        let channel = Channel::new(move |body| {
            tx.send(body.deserialize().unwrap())
                .map_err(|_| tauri::Error::FailedToReceiveMessage)
        });
        let program = std::env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            "terminal::local::linux_impl::pty_fixture_child".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ];
        let (session_id, execution_id, output) = manager
            .create_local_shell_fixture(program, args, "io")
            .await
            .unwrap();
        bridge
            .attach_output(
                &lease.consumer_id,
                session_id,
                execution_id,
                output,
                channel,
            )
            .await
            .unwrap();
        bridge
            .activate_output(&lease.consumer_id, session_id, execution_id)
            .await
            .unwrap();

        let first = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first["message"]["channel"], "terminal");
        assert_eq!(first["message"]["kind"], "data");
        bridge
            .acknowledge(OutputAcknowledgement {
                consumer_id: lease.consumer_id.clone(),
                session_id,
                execution_id,
                sequence: first["sequence"].as_str().unwrap().into(),
            })
            .await
            .unwrap();

        let accepted = bridge
            .write_terminal_input(WriteTerminalInputRequest {
                consumer_id: lease.consumer_id.clone(),
                session_id,
                execution_id,
                bytes: b"hello\n".to_vec(),
            })
            .await
            .unwrap();
        assert_eq!(accepted.sequence, "1");
        assert_eq!(accepted.accepted_bytes, 6);
        assert_eq!(
            bridge
                .resize_terminal(ResizeTerminalRequest {
                    consumer_id: lease.consumer_id.clone(),
                    session_id,
                    execution_id,
                    rows: 24,
                    columns: 80,
                })
                .await
                .unwrap(),
            TerminalResizeResult::Unchanged
        );
        assert_eq!(
            bridge
                .resize_terminal(ResizeTerminalRequest {
                    consumer_id: lease.consumer_id.clone(),
                    session_id,
                    execution_id,
                    rows: 0,
                    columns: 80,
                })
                .await,
            Err(TerminalIpcError::Manager(
                TerminalError::InvalidTerminalSize
            ))
        );

        let mut saw_echo = false;
        loop {
            let envelope = tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if envelope["message"]["kind"] == "finished" {
                assert_eq!(envelope["message"]["cleanup"], "completed");
                break;
            }
            assert_eq!(envelope["message"]["channel"], "terminal");
            let bytes: Vec<u8> =
                serde_json::from_value(envelope["message"]["bytes"].clone()).unwrap();
            saw_echo |= bytes
                .windows(b"PTY_FIXTURE_ECHO:hello".len())
                .any(|window| window == b"PTY_FIXTURE_ECHO:hello");
            bridge
                .acknowledge(OutputAcknowledgement {
                    consumer_id: lease.consumer_id.clone(),
                    session_id,
                    execution_id,
                    sequence: envelope["sequence"].as_str().unwrap().into(),
                })
                .await
                .unwrap();
        }
        assert!(saw_echo, "fixture input was returned as raw PTY output");
        bridge.release_consumer(&lease.consumer_id).await.unwrap();
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn local_session_creation_rejects_unowned_consumer_before_allocating_session() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let result = bridge
            .create_local_session("expired-consumer", 24, 80, Channel::new(|_| Ok(())))
            .await;
        assert_eq!(result, Err(TerminalIpcError::InvalidConsumer));
        assert!(manager.list_sessions().await.is_empty());
        manager.shutdown().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn consumer_release_cancels_local_fixture_and_fences_later_input() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let program = std::env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            "terminal::local::linux_impl::pty_fixture_child".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ];
        let (session, execution, output) = manager
            .create_local_shell_fixture(program, args, "io")
            .await
            .unwrap();
        bridge
            .attach_output(
                &lease.consumer_id,
                session,
                execution,
                output,
                Channel::new(|_| Ok(())),
            )
            .await
            .unwrap();
        bridge
            .activate_output(&lease.consumer_id, session, execution)
            .await
            .unwrap();
        bridge.release_consumer(&lease.consumer_id).await.unwrap();
        assert_eq!(
            bridge
                .write_terminal_input(WriteTerminalInputRequest {
                    consumer_id: lease.consumer_id,
                    session_id: session,
                    execution_id: execution,
                    bytes: b"later".to_vec(),
                })
                .await,
            Err(TerminalIpcError::InvalidConsumer)
        );
        let settled = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager
                    .execution_snapshot(session, execution)
                    .await
                    .unwrap();
                if snapshot.cleanup == CleanupState::Completed {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("consumer loss did not cancel and clean up the native fixture");
        assert_eq!(settled.outcome, Some(ExecutionOutcome::Cancelled));
        manager.shutdown().await;
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_consumer_replacement_cancels_fixture_and_rejects_stale_controls() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
        let channel = Channel::new(move |body| {
            tx.send(body.deserialize().unwrap())
                .map_err(|_| tauri::Error::FailedToReceiveMessage)
        });
        let (session, execution, output) = manager
            .create_local_shell_fixture(std::env::current_exe().unwrap(), Vec::new(), "idle")
            .await
            .unwrap();
        bridge
            .attach_output(&lease.consumer_id, session, execution, output, channel)
            .await
            .unwrap();
        bridge
            .activate_output(&lease.consumer_id, session, execution)
            .await
            .unwrap();
        let replacement = bridge.open_consumer().await.unwrap();
        assert_ne!(replacement.consumer_id, lease.consumer_id);
        assert_eq!(
            bridge
                .write_terminal_input(WriteTerminalInputRequest {
                    consumer_id: lease.consumer_id.clone(),
                    session_id: session,
                    execution_id: execution,
                    bytes: b"stale".to_vec(),
                })
                .await,
            Err(TerminalIpcError::InvalidConsumer)
        );
        assert_eq!(
            bridge
                .resize_terminal(ResizeTerminalRequest {
                    consumer_id: lease.consumer_id,
                    session_id: session,
                    execution_id: execution,
                    rows: 30,
                    columns: 100,
                })
                .await,
            Err(TerminalIpcError::InvalidConsumer)
        );
        let snapshot = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let snapshot = manager
                    .execution_snapshot(session, execution)
                    .await
                    .unwrap();
                if snapshot.cleanup == CleanupState::Completed {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("consumer release did not settle native fixture");
        assert_eq!(snapshot.outcome, Some(ExecutionOutcome::Cancelled));
        bridge
            .release_consumer(&replacement.consumer_id)
            .await
            .unwrap();
        manager.shutdown().await;
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_channel_delivery_failure_cancels_native_fixture() {
        let manager = Arc::new(TerminalManager::new());
        let bridge = TerminalIpcBridge::new(manager.clone());
        let lease = bridge.open_consumer().await.unwrap();
        let (session, execution, output) = manager
            .create_local_shell_fixture(std::env::current_exe().unwrap(), Vec::new(), "flood")
            .await
            .unwrap();
        let channel = Channel::new(|_| {
            Err(tauri::Error::AssetNotFound(
                "fixture channel delivery failure".into(),
            ))
        });
        bridge
            .attach_output(&lease.consumer_id, session, execution, output, channel)
            .await
            .unwrap();
        bridge
            .activate_output(&lease.consumer_id, session, execution)
            .await
            .unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = manager
                    .execution_snapshot(session, execution)
                    .await
                    .unwrap();
                if snapshot.cleanup == CleanupState::Completed
                    && snapshot.delivery != DeliveryOutcome::Pending
                {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed channel delivery did not settle native fixture");
        assert_eq!(snapshot.cleanup, CleanupState::Completed);
        assert!(matches!(snapshot.delivery, DeliveryOutcome::Failed(_)));
        bridge.release_consumer(&lease.consumer_id).await.unwrap();
        manager.shutdown().await;
    }

    struct TestEnvelope {
        sequence: String,
        message: serde_json::Value,
    }

    fn decode_message(body: tauri::ipc::InvokeResponseBody) -> TestEnvelope {
        let value: serde_json::Value = body.deserialize().unwrap();
        TestEnvelope {
            sequence: value["sequence"].as_str().unwrap().to_owned(),
            message: value["message"].clone(),
        }
    }

    async fn wait_for_messages(
        messages: &StdArc<StdMutex<Vec<tauri::ipc::InvokeResponseBody>>>,
        wake: &StdArc<Notify>,
        count: usize,
    ) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if messages.lock().unwrap().len() >= count {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("channel message did not arrive before the test deadline");
    }
}
