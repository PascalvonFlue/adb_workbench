use std::{collections::HashMap, time::Duration};

use serde::Serialize;
use tokio::sync::{Mutex, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;

use super::error::AdbError;
use super::tracker;
use super::{
    devices::AdbDevice,
    server::{ServerContinuityContext, ServerSupervisor},
};

const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const STABLE_CONNECTION_DURATION: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TrackerStatus {
    Stopped,
    Starting,
    Running,
    Retrying,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerSnapshot {
    pub revision: u64,
    /// Opaque tracker-stream continuity identity, distinct from the publication revision.
    pub continuity_id: String,
    /// Server continuity identity used by this tracker stream when authoritative.
    pub server_continuity_id: Option<String>,
    /// Endpoint component of the same backend server continuity context.
    pub server_endpoint: Option<String>,
    /// Current, unique, eligible transport identities only.
    pub device_continuity: Vec<DeviceContinuityEvidence>,
    /// Advances when a live tracking stream becomes uncertain; retained internally as a counter.
    #[serde(skip)]
    pub(crate) continuity_generation: u64,
    /// Current valid device identities and their non-reused continuity tokens.
    #[serde(skip)]
    pub(crate) device_generations: HashMap<String, DeviceContinuityToken>,
    /// High-water mark retained after obsolete current-device entries are reclaimed.
    #[serde(skip)]
    pub(crate) device_generation_counter: u64,
    /// Server epoch used by the active tracker stream; backend-only correlation evidence.
    #[serde(skip)]
    pub(crate) server_context: Option<Box<ServerContinuityContext>>,
    pub status: TrackerStatus,
    pub devices: Vec<AdbDevice>,
    pub initialized: bool,
    pub error: Option<AdbError>,
    pub retry_in_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceContinuityToken {
    pub(crate) generation: u64,
    transport_id: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceContinuityEvidence {
    pub serial: String,
    pub transport_id: u32,
    pub continuity_id: String,
}

impl Default for TrackerSnapshot {
    fn default() -> Self {
        Self {
            revision: 0,
            continuity_id: "0".into(),
            server_continuity_id: None,
            server_endpoint: None,
            device_continuity: Vec::new(),
            continuity_generation: 0,
            device_generations: HashMap::new(),
            device_generation_counter: 0,
            server_context: None,
            status: TrackerStatus::Stopped,
            devices: Vec::new(),
            initialized: false,
            error: None,
            retry_in_ms: None,
        }
    }
}

impl TrackerSnapshot {
    pub(crate) fn confirms_current_device_identity(&self, serial: &str, transport_id: u32) -> bool {
        self.device_generations
            .get(serial)
            .is_some_and(|token| token.transport_id == transport_id)
    }

    pub(crate) fn device_continuity_id(&self, serial: &str, transport_id: u32) -> Option<String> {
        self.device_generations
            .get(serial)
            .filter(|token| token.transport_id == transport_id)
            .map(|token| token.generation.to_string())
    }
}

struct TrackerTask {
    cancellation: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
}

struct SupervisorState {
    task: Option<TrackerTask>,
    shutting_down: bool,
}

pub struct TrackerSupervisor {
    state: Mutex<SupervisorState>,
    snapshot: watch::Sender<TrackerSnapshot>,
}

impl Default for TrackerSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackerSupervisor {
    pub fn new() -> Self {
        let (snapshot, _) = watch::channel(TrackerSnapshot::default());

        Self {
            state: Mutex::new(SupervisorState {
                task: None,
                shutting_down: false,
            }),
            snapshot,
        }
    }

    pub fn snapshot(&self) -> TrackerSnapshot {
        self.snapshot.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<TrackerSnapshot> {
        self.snapshot.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn device_generation(&self, serial: &str) -> u64 {
        self.snapshot
            .borrow()
            .device_generations
            .get(serial)
            .map(|token| token.generation)
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn set_test_snapshot(&self, mut snapshot: TrackerSnapshot) {
        let server_context = snapshot.server_context.take();
        update_snapshot(&self.snapshot, |current| {
            current.status = snapshot.status;
            current.devices = std::mem::take(&mut snapshot.devices);
            current.initialized = snapshot.initialized;
            current.error = snapshot.error.take();
            current.retry_in_ms = snapshot.retry_in_ms;
            current.server_context = server_context;
        });
    }

    pub async fn start(&self, server: std::sync::Arc<ServerSupervisor>) -> bool {
        let mut state = self.state.lock().await;

        if state.shutting_down {
            return false;
        }

        if let Some(existing) = state.task.as_ref()
            && !existing.handle.is_finished()
        {
            return false;
        }

        if let Some(previous) = state.task.take() {
            let _ = previous.handle.await;
        }

        let (cancellation, receiver) = oneshot::channel();

        let snapshot = self.snapshot.clone();
        let server = server.clone();

        update_snapshot(&snapshot, |snapshot| {
            snapshot.status = TrackerStatus::Starting;
            snapshot.error = None;
            snapshot.retry_in_ms = None;
        });

        let handle = tokio::spawn(async move {
            supervise(receiver, snapshot, server).await;
        });

        state.task = Some(TrackerTask {
            cancellation: Some(cancellation),
            handle,
        });

        true
    }

    pub async fn stop(&self) -> bool {
        let mut state = self.state.lock().await;

        self.stop_task(&mut state).await
    }

    pub async fn shutdown(&self) {
        let mut state = self.state.lock().await;

        state.shutting_down = true;

        self.stop_task(&mut state).await;
    }

    async fn stop_task(&self, state: &mut SupervisorState) -> bool {
        let Some(running) = state.task.as_mut() else {
            return false;
        };

        if let Some(cancellation) = running.cancellation.take() {
            let _ = cancellation.send(());
        }

        let result = (&mut running.handle).await;

        state.task = None;

        update_snapshot(&self.snapshot, |snapshot| {
            snapshot.status = TrackerStatus::Stopped;
            snapshot.retry_in_ms = None;

            if result.is_err() {
                snapshot.error = Some(AdbError::ExecutionFailed(
                    "Tracker task terminated unexpectedly".into(),
                ));
            }
        });

        true
    }
}

async fn supervise(
    mut cancellation: oneshot::Receiver<()>,
    snapshot: watch::Sender<TrackerSnapshot>,
    server: std::sync::Arc<ServerSupervisor>,
) {
    let mut retry_delay = INITIAL_RETRY_DELAY;

    loop {
        let Some(server_context) = wait_for_server_context(&server, &mut cancellation).await else {
            break;
        };

        update_snapshot(&snapshot, |state| {
            state.status = TrackerStatus::Starting;
            state.retry_in_ms = None;
            state.server_context = None;
        });

        let (tracker_cancel, tracker_receiver) = oneshot::channel();

        let mut running_since = None;

        let result = {
            let tracking = tracker::track_devices(
                tracker_receiver,
                server.clone(),
                server_context,
                |devices, server_context| {
                    if running_since.is_none() {
                        running_since = Some(tokio::time::Instant::now());
                    }

                    update_snapshot(&snapshot, |state| {
                        state.status = TrackerStatus::Running;
                        state.devices = devices;
                        state.initialized = true;
                        state.error = None;
                        state.retry_in_ms = None;
                        state.server_context = server_context.map(Box::new);
                    });
                },
            );

            tokio::pin!(tracking);

            tokio::select! {
                biased;

                _ = &mut cancellation => {
                    let _ = tracker_cancel.send(());

                    let result = tracking.await;

                    if let Err(error) = result {
                        update_snapshot(&snapshot, |state| {
                            state.error = Some(error);
                            state.server_context = None;
                        });
                    }

                    break;
                }

                result = &mut tracking => {
                    result
                }
            }
        };

        let error = match result {
            Err(error) => error,
            Ok(()) => AdbError::ExecutionFailed("ADB tracker stopped unexpectedly".into()),
        };

        if running_since.is_some_and(|started| started.elapsed() >= STABLE_CONNECTION_DURATION) {
            retry_delay = INITIAL_RETRY_DELAY;
        }

        update_snapshot(&snapshot, |state| {
            state.status = TrackerStatus::Retrying;
            state.error = Some(error);
            state.retry_in_ms = Some(retry_delay.as_millis() as u64);
            state.server_context = None;
        });

        tokio::select! {
            biased;

            _ = &mut cancellation => {
                break;
            }

            _ = sleep(retry_delay) => {}
        }

        retry_delay = next_retry_delay(retry_delay);
    }

    update_snapshot(&snapshot, |state| {
        state.status = TrackerStatus::Stopped;
        state.retry_in_ms = None;
        state.server_context = None;
    });
}

async fn wait_for_server_context(
    server: &ServerSupervisor,
    cancellation: &mut oneshot::Receiver<()>,
) -> Option<ServerContinuityContext> {
    let mut receiver = server.subscribe();
    loop {
        if let Some(context) = server.correlation_context() {
            return Some(context);
        }
        tokio::select! {
            biased;
            _ = &mut *cancellation => return None,
            changed = receiver.changed() => {
                if changed.is_err() {
                    return None;
                }
            }
        }
    }
}

fn next_retry_delay(current: Duration) -> Duration {
    current.saturating_mul(2).min(MAX_RETRY_DELAY)
}

fn update_snapshot<F>(snapshot: &watch::Sender<TrackerSnapshot>, update: F)
where
    F: FnOnce(&mut TrackerSnapshot),
{
    snapshot.send_modify(|state| {
        let previous_status = state.status;
        let previous_initialized = state.initialized;
        let previous_devices = state.devices.clone();
        let previous_device_generations = state.device_generations.clone();
        update(state);
        let now_authoritative = state.status == TrackerStatus::Running && state.initialized;
        if previous_status == TrackerStatus::Running && previous_initialized && !now_authoritative {
            state.continuity_generation = state
                .continuity_generation
                .checked_add(1)
                .expect("tracker continuity generation exhausted");
        }
        if now_authoritative {
            record_current_device_tokens(state, &previous_devices, &previous_device_generations);
        } else {
            // Last-known rows remain available as stale display data, but their identity
            // tokens are reclaimed and cannot authorize a binding after recovery.
            state.device_generations.clear();
            state.server_context = None;
        }
        state.revision += 1;
        state.continuity_id = state.continuity_generation.to_string();
        state.server_continuity_id = state
            .server_context
            .as_ref()
            .map(|context| context.continuity_generation.to_string());
        state.server_endpoint = state
            .server_context
            .as_ref()
            .map(|context| context.endpoint.clone());
        state.device_continuity = state
            .device_generations
            .iter()
            .filter_map(|(serial, token)| {
                state
                    .devices
                    .iter()
                    .find(|device| {
                        device.serial == *serial
                            && device.transport_id == Some(token.transport_id)
                            && device.state == "device"
                    })
                    .map(|_| DeviceContinuityEvidence {
                        serial: serial.clone(),
                        transport_id: token.transport_id,
                        continuity_id: token.generation.to_string(),
                    })
            })
            .collect();
        state
            .device_continuity
            .sort_by(|left, right| left.serial.cmp(&right.serial));
    });
}

fn record_current_device_tokens(
    state: &mut TrackerSnapshot,
    previous_devices: &[AdbDevice],
    previous_tokens: &HashMap<String, DeviceContinuityToken>,
) {
    let mut previous_valid = HashMap::<&str, &AdbDevice>::new();
    let mut previous_counts = HashMap::<&str, usize>::new();
    for device in previous_devices {
        *previous_counts.entry(&device.serial).or_default() += 1;
    }
    for device in previous_devices {
        if previous_counts.get(device.serial.as_str()) == Some(&1)
            && device.state == "device"
            && device.transport_id.is_some()
        {
            previous_valid.insert(&device.serial, device);
        }
    }

    let mut current_transport_counts = HashMap::<u32, usize>::new();
    for device in &state.devices {
        if let Some(transport_id) = device.transport_id {
            *current_transport_counts.entry(transport_id).or_default() += 1;
        }
    }

    let mut current_serial_counts = HashMap::<&str, usize>::new();
    for device in &state.devices {
        *current_serial_counts.entry(&device.serial).or_default() += 1;
    }

    let mut current_tokens = HashMap::new();
    for device in &state.devices {
        let Some(transport_id) = device.transport_id else {
            continue;
        };
        if device.state != "device"
            || current_serial_counts.get(device.serial.as_str()) != Some(&1)
            || current_transport_counts.get(&transport_id) != Some(&1)
        {
            continue;
        }

        let existing = previous_valid
            .get(device.serial.as_str())
            .filter(|previous| previous.transport_id == Some(transport_id))
            .and_then(|_| previous_tokens.get(device.serial.as_str()))
            .filter(|token| token.transport_id == transport_id)
            .copied();
        let token = existing.unwrap_or_else(|| {
            state.device_generation_counter = state
                .device_generation_counter
                .checked_add(1)
                .expect("device continuity generation exhausted");
            DeviceContinuityToken {
                generation: state.device_generation_counter,
                transport_id,
            }
        });
        current_tokens.insert(device.serial.clone(), token);
    }
    state.device_generations = current_tokens;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_device(state: &str, transport_id: u32, model: Option<&str>) -> AdbDevice {
        AdbDevice {
            serial: "SYNTHETIC_BINDING".into(),
            state: state.into(),
            product: None,
            model: model.map(str::to_owned),
            device: None,
            transport_id: Some(transport_id),
            usb: None,
        }
    }

    #[test]
    fn tracker_continuity_ledger_survives_coalesced_removal_and_reappearance() {
        let tracker = TrackerSupervisor::new();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![test_device("device", 5, Some("before"))],
            initialized: true,
            ..TrackerSnapshot::default()
        });
        let original_tracker_generation = tracker.snapshot().continuity_generation;
        let original_device_generation = tracker.device_generation("SYNTHETIC_BINDING");

        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![test_device("device", 5, Some("metadata changed"))],
            initialized: true,
            ..TrackerSnapshot::default()
        });
        assert_eq!(
            tracker.snapshot().continuity_generation,
            original_tracker_generation,
            "ordinary metadata updates must preserve continuity"
        );
        assert_eq!(
            tracker.device_generation("SYNTHETIC_BINDING"),
            original_device_generation
        );

        let mut observer = tracker.subscribe();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![],
            initialized: true,
            ..TrackerSnapshot::default()
        });
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![test_device("device", 5, Some("reappeared"))],
            initialized: true,
            ..TrackerSnapshot::default()
        });
        let latest = observer.borrow_and_update().clone();
        assert_eq!(latest.devices.len(), 1);
        assert_eq!(
            latest
                .device_generations
                .get("SYNTHETIC_BINDING")
                .map(|token| token.generation),
            Some(original_device_generation + 1),
            "coalesced watch delivery must retain the observed removal generation"
        );
    }

    #[test]
    fn continuity_ledger_retains_only_current_valid_devices_and_never_reuses_tokens() {
        let tracker = TrackerSupervisor::new();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![test_device("device", 5, None)],
            initialized: true,
            ..TrackerSnapshot::default()
        });
        let original = tracker.device_generation("SYNTHETIC_BINDING");

        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Retrying,
            devices: vec![test_device("device", 5, None)],
            initialized: true,
            ..TrackerSnapshot::default()
        });
        assert!(tracker.snapshot().device_generations.is_empty());

        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![test_device("device", 5, None)],
            initialized: true,
            ..TrackerSnapshot::default()
        });
        let recovered = tracker.device_generation("SYNTHETIC_BINDING");
        assert_ne!(recovered, original);

        for index in 0..128u32 {
            tracker.set_test_snapshot(TrackerSnapshot {
                status: TrackerStatus::Running,
                devices: vec![AdbDevice {
                    serial: format!("churn-{index}"),
                    state: "device".into(),
                    product: None,
                    model: None,
                    device: None,
                    transport_id: Some(index + 100),
                    usb: None,
                }],
                initialized: true,
                ..TrackerSnapshot::default()
            });
            assert_eq!(tracker.snapshot().device_generations.len(), 1);
        }
        assert!(tracker.snapshot().device_generation_counter > recovered);
    }

    #[test]
    fn serialized_continuity_is_opaque_and_only_lists_unique_eligible_transports() {
        let tracker = TrackerSupervisor::new();
        let context = ServerContinuityContext {
            continuity_generation: 42,
            endpoint: "127.0.0.1:5037".into(),
        };
        let active = AdbDevice {
            serial: "192.0.2.10:5555".into(),
            state: "device".into(),
            product: None,
            model: Some("before".into()),
            device: None,
            transport_id: Some(31),
            usb: None,
        };
        let offline = AdbDevice {
            serial: "offline-device".into(),
            state: "offline".into(),
            product: None,
            model: None,
            device: None,
            transport_id: Some(32),
            usb: None,
        };
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![active.clone(), offline],
            initialized: true,
            server_context: Some(Box::new(context)),
            ..TrackerSnapshot::default()
        });
        let first = tracker.snapshot();
        let serialized = serde_json::to_value(&first).unwrap();
        assert_eq!(
            serialized["continuityId"],
            first.continuity_generation.to_string()
        );
        assert_eq!(serialized["serverContinuityId"], "42");
        assert_eq!(serialized["serverEndpoint"], "127.0.0.1:5037");
        assert!(serialized.get("continuityGeneration").is_none());
        assert_eq!(first.device_continuity.len(), 1);
        assert_eq!(first.device_continuity[0].serial, active.serial);
        assert_eq!(first.device_continuity[0].transport_id, 31);
        assert_eq!(first.device_continuity[0].continuity_id, "1");
        assert_eq!(serialized["deviceContinuity"][0]["continuityId"], "1");

        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![AdbDevice {
                model: Some("metadata changed".into()),
                ..active.clone()
            }],
            initialized: true,
            server_context: first.server_context.clone(),
            ..TrackerSnapshot::default()
        });
        assert_eq!(tracker.snapshot().device_continuity[0].continuity_id, "1");

        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![AdbDevice {
                state: "unauthorized".into(),
                ..active
            }],
            initialized: true,
            server_context: first.server_context.clone(),
            ..TrackerSnapshot::default()
        });
        assert!(tracker.snapshot().device_continuity.is_empty());

        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![
                AdbDevice {
                    serial: "duplicate-serial".into(),
                    ..test_device("device", 40, None)
                },
                AdbDevice {
                    serial: "duplicate-serial".into(),
                    ..test_device("device", 41, None)
                },
            ],
            initialized: true,
            server_context: first.server_context.clone(),
            ..TrackerSnapshot::default()
        });
        assert!(tracker.snapshot().device_continuity.is_empty());

        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![
                AdbDevice {
                    serial: "transport-a".into(),
                    ..test_device("device", 50, None)
                },
                AdbDevice {
                    serial: "transport-b".into(),
                    ..test_device("device", 50, None)
                },
            ],
            initialized: true,
            server_context: first.server_context,
            ..TrackerSnapshot::default()
        });
        assert!(tracker.snapshot().device_continuity.is_empty());
    }

    #[test]
    fn tracker_uncertainty_advances_continuity_before_publishing_status() {
        let tracker = TrackerSupervisor::new();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            devices: vec![test_device("device", 5, None)],
            initialized: true,
            ..TrackerSnapshot::default()
        });
        let prior = tracker.snapshot().continuity_generation;
        let mut observer = tracker.subscribe();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Retrying,
            devices: vec![test_device("device", 5, None)],
            initialized: true,
            ..TrackerSnapshot::default()
        });
        assert!(observer.has_changed().unwrap());
        let latest = observer.borrow_and_update();
        assert_eq!(latest.status, TrackerStatus::Retrying);
        assert_eq!(latest.continuity_generation, prior + 1);
    }

    #[test]
    fn initializes_as_stopped() {
        let supervisor = TrackerSupervisor::new();

        let snapshot = supervisor.snapshot();

        assert_eq!(snapshot.status, TrackerStatus::Stopped);
        assert!(snapshot.devices.is_empty());
        assert!(!snapshot.initialized);
        assert!(snapshot.error.is_none());
        assert!(snapshot.retry_in_ms.is_none());
    }

    #[test]
    fn exposes_initial_snapshot_to_subscribers() {
        let supervisor = TrackerSupervisor::new();

        let receiver = supervisor.subscribe();

        assert_eq!(receiver.borrow().status, TrackerStatus::Stopped);
    }

    #[tokio::test]
    async fn publishes_snapshot_changes() {
        let supervisor = TrackerSupervisor::new();

        let mut receiver = supervisor.subscribe();

        update_snapshot(&supervisor.snapshot, |state| {
            state.status = TrackerStatus::Starting;
        });

        receiver.changed().await.unwrap();

        assert_eq!(receiver.borrow().status, TrackerStatus::Starting);
    }

    #[test]
    fn retains_snapshot_without_subscribers() {
        let supervisor = TrackerSupervisor::new();

        update_snapshot(&supervisor.snapshot, |state| {
            state.status = TrackerStatus::Running;
            state.initialized = true;
        });

        let snapshot = supervisor.snapshot();

        assert_eq!(snapshot.status, TrackerStatus::Running);
        assert!(snapshot.initialized);
    }

    #[test]
    fn failed_discovery_preserves_last_known_devices_as_stale_state() {
        let supervisor = TrackerSupervisor::new();
        let device = AdbDevice {
            serial: "SYNTHETIC_1".into(),
            state: "device".into(),
            product: None,
            model: Some("Mock".into()),
            device: None,
            transport_id: Some(1),
            usb: None,
        };

        update_snapshot(&supervisor.snapshot, |snapshot| {
            snapshot.status = TrackerStatus::Running;
            snapshot.devices = vec![device.clone()];
            snapshot.initialized = true;
        });
        update_snapshot(&supervisor.snapshot, |snapshot| {
            snapshot.status = TrackerStatus::Retrying;
            snapshot.error = Some(AdbError::ServerUnavailable);
            snapshot.retry_in_ms = Some(INITIAL_RETRY_DELAY.as_millis() as u64);
        });

        let snapshot = supervisor.snapshot();
        assert_eq!(snapshot.devices.len(), 1);
        assert_eq!(snapshot.devices[0].serial, "SYNTHETIC_1");
        assert!(snapshot.initialized);
        assert_eq!(snapshot.status, TrackerStatus::Retrying);
        assert!(matches!(snapshot.error, Some(AdbError::ServerUnavailable)));
        assert_eq!(snapshot.retry_in_ms, Some(1000));
    }

    #[tokio::test]
    async fn stopping_inactive_supervisor_is_safe() {
        let supervisor = TrackerSupervisor::new();

        assert!(!supervisor.stop().await);

        assert_eq!(supervisor.snapshot().status, TrackerStatus::Stopped);
    }

    #[test]
    fn doubles_retry_delay() {
        assert_eq!(
            next_retry_delay(Duration::from_secs(1)),
            Duration::from_secs(2)
        );

        assert_eq!(
            next_retry_delay(Duration::from_secs(4)),
            Duration::from_secs(8)
        );
    }

    #[test]
    fn caps_retry_delay() {
        assert_eq!(next_retry_delay(Duration::from_secs(16)), MAX_RETRY_DELAY);

        assert_eq!(next_retry_delay(MAX_RETRY_DELAY), MAX_RETRY_DELAY);
    }

    #[test]
    fn serializes_tracker_status() {
        let value = serde_json::to_value(TrackerStatus::Running).unwrap();

        assert_eq!(value, serde_json::json!("running"));
    }

    #[test]
    fn serializes_initial_snapshot() {
        let snapshot = TrackerSnapshot::default();

        let value = serde_json::to_value(snapshot).unwrap();

        assert_eq!(
            value,
            serde_json::json!({
                "revision": 0,
                "continuityId": "0",
                "serverContinuityId": null,
                "serverEndpoint": null,
                "deviceContinuity": [],
                "status": "stopped",
                "devices": [],
                "initialized": false,
                "error": null,
                "retryInMs": null
            })
        );
    }

    #[test]
    fn initializes_revision_at_zero() {
        let supervisor = TrackerSupervisor::new();

        assert_eq!(supervisor.snapshot().revision, 0);
    }

    #[test]
    fn increments_revision_on_update() {
        let supervisor = TrackerSupervisor::new();

        update_snapshot(&supervisor.snapshot, |state| {
            state.status = TrackerStatus::Starting;
        });

        let snapshot = supervisor.snapshot();

        assert_eq!(snapshot.revision, 1);
        assert_eq!(snapshot.status, TrackerStatus::Starting);
    }

    #[test]
    fn increments_revision_across_multiple_updates() {
        let supervisor = TrackerSupervisor::new();

        update_snapshot(&supervisor.snapshot, |state| {
            state.status = TrackerStatus::Starting;
        });

        update_snapshot(&supervisor.snapshot, |state| {
            state.status = TrackerStatus::Running;
            state.initialized = true;
        });

        update_snapshot(&supervisor.snapshot, |state| {
            state.status = TrackerStatus::Stopped;
        });

        let snapshot = supervisor.snapshot();

        assert_eq!(snapshot.revision, 3);
        assert_eq!(snapshot.status, TrackerStatus::Stopped);
        assert!(snapshot.initialized);
    }

    #[test]
    fn publishes_revision_to_subscribers() {
        let supervisor = TrackerSupervisor::new();

        let mut receiver = supervisor.subscribe();

        update_snapshot(&supervisor.snapshot, |state| {
            state.status = TrackerStatus::Starting;
        });

        assert!(receiver.has_changed().unwrap());

        let snapshot = receiver.borrow_and_update();

        assert_eq!(snapshot.revision, 1);
        assert_eq!(snapshot.status, TrackerStatus::Starting);
    }

    #[tokio::test]
    async fn shutdown_prevents_future_starts() {
        let supervisor = TrackerSupervisor::new();

        supervisor.shutdown().await;

        assert!(
            !supervisor
                .start(std::sync::Arc::new(
                    super::super::server::ServerSupervisor::default()
                ))
                .await
        );
        assert_eq!(supervisor.snapshot().status, TrackerStatus::Stopped);
    }

    #[tokio::test]
    async fn repeated_shutdown_is_safe() {
        let supervisor = TrackerSupervisor::new();

        supervisor.shutdown().await;
        supervisor.shutdown().await;

        assert!(
            !supervisor
                .start(std::sync::Arc::new(
                    super::super::server::ServerSupervisor::default()
                ))
                .await
        );
        assert!(!supervisor.stop().await);
    }

    #[tokio::test]
    async fn shutdown_cancels_active_task() {
        let supervisor = TrackerSupervisor::new();

        let (cancellation, receiver) = oneshot::channel();

        let handle = tokio::spawn(async move {
            receiver.await.expect("Cancellation not received");
        });

        {
            let mut state = supervisor.state.lock().await;

            state.task = Some(TrackerTask {
                cancellation: Some(cancellation),
                handle,
            });
        }

        supervisor.shutdown().await;

        let state = supervisor.state.lock().await;

        assert!(state.shutting_down);
        assert!(state.task.is_none());

        assert_eq!(supervisor.snapshot().status, TrackerStatus::Stopped);

        assert!(supervisor.snapshot().error.is_none());
    }

    #[tokio::test]
    async fn normal_stop_does_not_enable_shutdown() {
        let supervisor = TrackerSupervisor::new();

        let (cancellation, receiver) = oneshot::channel();

        let handle = tokio::spawn(async move {
            receiver.await.expect("Cancellation not received");
        });

        {
            let mut state = supervisor.state.lock().await;

            state.task = Some(TrackerTask {
                cancellation: Some(cancellation),
                handle,
            });
        }

        assert!(supervisor.stop().await);

        let state = supervisor.state.lock().await;

        assert!(!state.shutting_down);
        assert!(state.task.is_none());
    }
}
