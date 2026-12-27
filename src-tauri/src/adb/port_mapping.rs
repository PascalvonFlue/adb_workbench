use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite},
    time::timeout,
};

use super::{
    devices::AdbDevice,
    error::AdbError,
    protocol::{read_frame, read_status_frame, write_request},
    server,
    supervisor::{TrackerSnapshot, TrackerStatus},
};

const INSPECTION_TIMEOUT: Duration = Duration::from_secs(12);
const MUTATION_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_MAPPING_FIELD_LENGTH: usize = 512;
const MAX_ENDPOINT_TYPE_LENGTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MappingDirection {
    Forward,
    Reverse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MappingAvailability {
    Available,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MappingEndpoint {
    /// Untrusted server-provided endpoint, retained only as escaped text.
    pub raw: String,
    pub endpoint_type: String,
    pub tcp_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortMapping {
    pub id: String,
    pub direction: MappingDirection,
    /// Present when the listing or transport selection identifies a device.
    pub device_serial: Option<String>,
    /// Forward rows only contain a serial. This is set for reverse rows because
    /// their request was bound to this exact transport ID.
    pub transport_id: Option<u32>,
    pub source: MappingEndpoint,
    pub destination: MappingEndpoint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortMappingSnapshot {
    pub direction: MappingDirection,
    pub availability: MappingAvailability,
    pub mappings: Vec<PortMapping>,
    pub skipped_rows: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedDeviceIdentity {
    pub serial: String,
    pub transport_id: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MappingOperationOutcome {
    Created,
    Removed,
    Conflict,
    Unsupported,
    Failed,
    Unconfirmed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MappingOperationResult {
    pub outcome: MappingOperationOutcome,
    pub direction: MappingDirection,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MappingSubmissionState {
    Preflight,
    CancelledBeforeSubmission,
    Submitted { cancellation_requested: bool },
}

/// Cancellation and submission share one lock so exactly one side wins the preflight race.
#[derive(Debug, Clone)]
pub struct MappingSubmissionControl {
    state: Arc<Mutex<MappingSubmissionState>>,
}

impl Default for MappingSubmissionControl {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(MappingSubmissionState::Preflight)),
        }
    }
}

impl MappingSubmissionControl {
    /// Returns true when submission already began; those requests must settle instead of cancel.
    pub fn request_cancel(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .expect("mapping submission state poisoned");
        match *state {
            MappingSubmissionState::Preflight => {
                *state = MappingSubmissionState::CancelledBeforeSubmission;
                false
            }
            MappingSubmissionState::CancelledBeforeSubmission => false,
            MappingSubmissionState::Submitted { .. } => {
                *state = MappingSubmissionState::Submitted {
                    cancellation_requested: true,
                };
                true
            }
        }
    }

    /// Atomically fences a pending cancellation before any mutation bytes are written.
    fn begin_submission(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .expect("mapping submission state poisoned");
        match *state {
            MappingSubmissionState::Preflight => {
                *state = MappingSubmissionState::Submitted {
                    cancellation_requested: false,
                };
                true
            }
            MappingSubmissionState::CancelledBeforeSubmission => false,
            MappingSubmissionState::Submitted { .. } => true,
        }
    }

    #[cfg(test)]
    pub(crate) fn begin_test_submission(&self) -> bool {
        self.begin_submission()
    }

    pub fn has_submitted(&self) -> bool {
        matches!(
            *self
                .state
                .lock()
                .expect("mapping submission state poisoned"),
            MappingSubmissionState::Submitted { .. }
        )
    }

    pub fn is_cancelled_before_submission(&self) -> bool {
        matches!(
            *self
                .state
                .lock()
                .expect("mapping submission state poisoned"),
            MappingSubmissionState::CancelledBeforeSubmission
        )
    }

    #[cfg(test)]
    pub fn cancellation_requested_after_submission(&self) -> bool {
        matches!(
            *self
                .state
                .lock()
                .expect("mapping submission state poisoned"),
            MappingSubmissionState::Submitted {
                cancellation_requested: true
            }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MappingMutationCompletion {
    CancelledBeforeSubmission,
    Settled(MappingOperationResult),
}

pub fn validate_tcp_port(value: &str) -> Result<u16, AdbError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(AdbError::InvalidConfiguration(
            "Port must be an integer from 1 to 65535".into(),
        ));
    }
    let port = value.parse::<u16>().map_err(|_| {
        AdbError::InvalidConfiguration("Port must be an integer from 1 to 65535".into())
    })?;
    if port == 0 {
        return Err(AdbError::InvalidConfiguration(
            "Port must be an integer from 1 to 65535".into(),
        ));
    }
    Ok(port)
}

pub fn is_removable_local_endpoint(raw: &str) -> bool {
    let Some((kind, value)) = raw.split_once(':') else {
        return false;
    };
    if kind == "tcp" {
        return value.parse::<u16>().is_ok_and(|port| port > 0)
            && value.bytes().all(|b| b.is_ascii_digit());
    }
    matches!(
        kind,
        "local" | "localabstract" | "localreserved" | "localfilesystem"
    ) && !value.is_empty()
        && value.len() <= MAX_MAPPING_FIELD_LENGTH
        && value.is_ascii()
        && !value
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b';')
}

pub async fn create_forward(
    serial: &str,
    transport_id: u32,
    host_port: &str,
    device_port: &str,
    tracker: &TrackerSnapshot,
) -> Result<MappingOperationResult, AdbError> {
    match create_forward_with_control(
        serial,
        transport_id,
        host_port,
        device_port,
        tracker,
        &MappingSubmissionControl::default(),
    )
    .await?
    {
        MappingMutationCompletion::Settled(value) => Ok(value),
        MappingMutationCompletion::CancelledBeforeSubmission => {
            unreachable!("private control is not cancelled")
        }
    }
}

pub async fn create_forward_with_control(
    serial: &str,
    transport_id: u32,
    host_port: &str,
    device_port: &str,
    tracker: &TrackerSnapshot,
    control: &MappingSubmissionControl,
) -> Result<MappingMutationCompletion, AdbError> {
    let host_port = validate_tcp_port(host_port)?;
    let device_port = validate_tcp_port(device_port)?;
    mutate(
        MappingDirection::Forward,
        serial,
        transport_id,
        tracker,
        format!("host:forward:norebind:tcp:{host_port};tcp:{device_port}"),
        true,
        control,
    )
    .await
}

pub async fn create_reverse(
    serial: &str,
    transport_id: u32,
    device_port: &str,
    host_port: &str,
    tracker: &TrackerSnapshot,
) -> Result<MappingOperationResult, AdbError> {
    match create_reverse_with_control(
        serial,
        transport_id,
        device_port,
        host_port,
        tracker,
        &MappingSubmissionControl::default(),
    )
    .await?
    {
        MappingMutationCompletion::Settled(value) => Ok(value),
        MappingMutationCompletion::CancelledBeforeSubmission => {
            unreachable!("private control is not cancelled")
        }
    }
}

pub async fn create_reverse_with_control(
    serial: &str,
    transport_id: u32,
    device_port: &str,
    host_port: &str,
    tracker: &TrackerSnapshot,
    control: &MappingSubmissionControl,
) -> Result<MappingMutationCompletion, AdbError> {
    let device_port = validate_tcp_port(device_port)?;
    let host_port = validate_tcp_port(host_port)?;
    mutate(
        MappingDirection::Reverse,
        serial,
        transport_id,
        tracker,
        format!("reverse:forward:norebind:tcp:{device_port};tcp:{host_port}"),
        true,
        control,
    )
    .await
}

pub async fn remove_forward(
    serial: &str,
    transport_id: u32,
    mapping_id: &str,
    tracker: &TrackerSnapshot,
) -> Result<MappingOperationResult, AdbError> {
    match remove_mapping_with_control(
        MappingDirection::Forward,
        serial,
        transport_id,
        mapping_id,
        tracker,
        &MappingSubmissionControl::default(),
    )
    .await?
    {
        MappingMutationCompletion::Settled(value) => Ok(value),
        MappingMutationCompletion::CancelledBeforeSubmission => {
            unreachable!("private control is not cancelled")
        }
    }
}

pub async fn remove_reverse(
    serial: &str,
    transport_id: u32,
    mapping_id: &str,
    tracker: &TrackerSnapshot,
) -> Result<MappingOperationResult, AdbError> {
    match remove_mapping_with_control(
        MappingDirection::Reverse,
        serial,
        transport_id,
        mapping_id,
        tracker,
        &MappingSubmissionControl::default(),
    )
    .await?
    {
        MappingMutationCompletion::Settled(value) => Ok(value),
        MappingMutationCompletion::CancelledBeforeSubmission => {
            unreachable!("private control is not cancelled")
        }
    }
}

pub async fn remove_mapping_with_control(
    direction: MappingDirection,
    serial: &str,
    transport_id: u32,
    mapping_id: &str,
    tracker: &TrackerSnapshot,
    control: &MappingSubmissionControl,
) -> Result<MappingMutationCompletion, AdbError> {
    if control.is_cancelled_before_submission() {
        return Ok(MappingMutationCompletion::CancelledBeforeSubmission);
    }
    let identity = validate_device_identity(serial, transport_id, tracker)?;
    let snapshot = match direction {
        MappingDirection::Forward => list_forward_for_device(serial, transport_id, tracker).await?,
        MappingDirection::Reverse => list_reverse_for_device(serial, transport_id, tracker).await?,
    };
    if control.is_cancelled_before_submission() {
        return Ok(MappingMutationCompletion::CancelledBeforeSubmission);
    }
    if snapshot.availability == MappingAvailability::Unsupported {
        return Ok(MappingMutationCompletion::Settled(operation_result(
            direction,
            MappingOperationOutcome::Unsupported,
        )));
    }
    let Some(mapping) = snapshot
        .mappings
        .iter()
        .find(|mapping| mapping.id == mapping_id)
    else {
        return Ok(MappingMutationCompletion::Settled(operation_result(
            direction,
            MappingOperationOutcome::Conflict,
        )));
    };
    if !is_removable_local_endpoint(&mapping.source.raw) {
        return Err(AdbError::InvalidConfiguration(
            "This mapping endpoint cannot be removed safely".into(),
        ));
    }
    let service = match direction {
        MappingDirection::Forward => format!("host:killforward:{}", mapping.source.raw),
        MappingDirection::Reverse => format!("reverse:killforward:{}", mapping.source.raw),
    };
    mutate_validated(direction, &identity, service, false, control).await
}

/// Removes exactly one currently listed TCP mapping whose source port matches the request.
/// Listing and identity validation remain authoritative; ambiguous matches fail closed.
pub async fn remove_tcp_source_with_control(
    direction: MappingDirection,
    serial: &str,
    transport_id: u32,
    source_port: u16,
    tracker: &TrackerSnapshot,
    control: &MappingSubmissionControl,
) -> Result<MappingMutationCompletion, AdbError> {
    if source_port == 0 {
        return Err(AdbError::InvalidConfiguration(
            "TCP mapping source port must be between 1 and 65535".into(),
        ));
    }
    if control.is_cancelled_before_submission() {
        return Ok(MappingMutationCompletion::CancelledBeforeSubmission);
    }
    let identity = validate_device_identity(serial, transport_id, tracker)?;
    let snapshot = match direction {
        MappingDirection::Forward => list_forward_for_device(serial, transport_id, tracker).await?,
        MappingDirection::Reverse => list_reverse_for_device(serial, transport_id, tracker).await?,
    };
    if control.is_cancelled_before_submission() {
        return Ok(MappingMutationCompletion::CancelledBeforeSubmission);
    }
    if snapshot.availability == MappingAvailability::Unsupported {
        return Ok(MappingMutationCompletion::Settled(operation_result(
            direction,
            MappingOperationOutcome::Unsupported,
        )));
    }
    let Some(mapping) = unique_tcp_source_mapping(&snapshot.mappings, source_port) else {
        return Ok(MappingMutationCompletion::Settled(operation_result(
            direction,
            MappingOperationOutcome::Conflict,
        )));
    };
    if !is_removable_local_endpoint(&mapping.source.raw) {
        return Ok(MappingMutationCompletion::Settled(operation_result(
            direction,
            MappingOperationOutcome::Conflict,
        )));
    }
    let service = match direction {
        MappingDirection::Forward => format!("host:killforward:{}", mapping.source.raw),
        MappingDirection::Reverse => format!("reverse:killforward:{}", mapping.source.raw),
    };
    mutate_validated(direction, &identity, service, false, control).await
}

fn unique_tcp_source_mapping(mappings: &[PortMapping], source_port: u16) -> Option<&PortMapping> {
    let source = format!("tcp:{source_port}");
    let mut matches = mappings
        .iter()
        .filter(|mapping| mapping.source.raw == source);
    let mapping = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(mapping)
}

async fn mutate(
    direction: MappingDirection,
    serial: &str,
    transport_id: u32,
    tracker: &TrackerSnapshot,
    service: String,
    create: bool,
    control: &MappingSubmissionControl,
) -> Result<MappingMutationCompletion, AdbError> {
    let identity = validate_device_identity(serial, transport_id, tracker)?;
    mutate_validated(direction, &identity, service, create, control).await
}

async fn mutate_validated(
    direction: MappingDirection,
    identity: &ValidatedDeviceIdentity,
    service: String,
    create: bool,
    control: &MappingSubmissionControl,
) -> Result<MappingMutationCompletion, AdbError> {
    let endpoint = server::resolve_endpoint()?;
    let mut attempted = false;
    let work = async {
        let mut stream = server::connect(&endpoint).await?;
        mutate_on_stream_controlled(
            &mut stream,
            direction,
            identity.transport_id,
            &service,
            create,
            control,
            &mut attempted,
        )
        .await
    };
    match timeout(MUTATION_TIMEOUT, work).await {
        Ok(Ok(Some(result))) => Ok(MappingMutationCompletion::Settled(result)),
        Ok(Ok(None)) => Ok(MappingMutationCompletion::CancelledBeforeSubmission),
        Ok(Err(_error)) if attempted => Ok(MappingMutationCompletion::Settled(operation_result(
            direction,
            MappingOperationOutcome::Unconfirmed,
        ))),
        Ok(Err(error)) => Err(error),
        Err(_) => {
            classify_mutation_timeout(direction, attempted).map(MappingMutationCompletion::Settled)
        }
    }
}

fn classify_mutation_timeout(
    direction: MappingDirection,
    attempted: bool,
) -> Result<MappingOperationResult, AdbError> {
    if attempted {
        Ok(operation_result(
            direction,
            MappingOperationOutcome::Unconfirmed,
        ))
    } else {
        Err(AdbError::Timeout)
    }
}

#[cfg(test)]
fn classify_mutation_exchange(
    direction: MappingDirection,
    attempted: bool,
    result: Result<MappingOperationResult, AdbError>,
) -> Result<MappingOperationResult, AdbError> {
    match result {
        Ok(value) => Ok(value),
        Err(_) if attempted => Ok(operation_result(
            direction,
            MappingOperationOutcome::Unconfirmed,
        )),
        Err(error) => Err(error),
    }
}

enum MutationStatus {
    Okay,
    Fail(Vec<u8>),
}

#[cfg(test)]
async fn mutate_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    direction: MappingDirection,
    transport_id: u32,
    service: &str,
    create: bool,
    attempted: &mut bool,
) -> Result<MappingOperationResult, AdbError> {
    mutate_on_stream_controlled(
        stream,
        direction,
        transport_id,
        service,
        create,
        &MappingSubmissionControl::default(),
        attempted,
    )
    .await?
    .ok_or(AdbError::Timeout)
}

async fn mutate_on_stream_controlled<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    direction: MappingDirection,
    transport_id: u32,
    service: &str,
    create: bool,
    control: &MappingSubmissionControl,
    attempted: &mut bool,
) -> Result<Option<MappingOperationResult>, AdbError> {
    write_request(stream, &format!("host:transport-id:{transport_id}")).await?;
    match read_mutation_status(stream).await? {
        MutationStatus::Okay => {}
        MutationStatus::Fail(payload) if is_unknown_service(&payload) => {
            return Ok(Some(operation_result(
                direction,
                MappingOperationOutcome::Unsupported,
            )));
        }
        MutationStatus::Fail(_) => return Err(AdbError::InvalidDeviceIdentity),
    }

    if !control.begin_submission() {
        return Ok(None);
    }
    *attempted = true;
    write_request(stream, service).await?;
    match read_mutation_status(stream).await? {
        MutationStatus::Fail(payload) => Ok(Some(classify_mutation_failure(direction, &payload))),
        MutationStatus::Okay => match read_mutation_status(stream).await? {
            MutationStatus::Okay => Ok(Some(operation_result(
                direction,
                if create {
                    MappingOperationOutcome::Created
                } else {
                    MappingOperationOutcome::Removed
                },
            ))),
            MutationStatus::Fail(payload) => {
                Ok(Some(classify_mutation_failure(direction, &payload)))
            }
        },
    }
}

async fn read_mutation_status<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<MutationStatus, AdbError> {
    let mut status = [0; 4];
    reader
        .read_exact(&mut status)
        .await
        .map_err(map_read_error)?;
    match &status {
        b"OKAY" => Ok(MutationStatus::Okay),
        b"FAIL" => Ok(MutationStatus::Fail(read_frame(reader).await?)),
        _ => Err(AdbError::InvalidResponse(
            "Invalid mapping operation response".into(),
        )),
    }
}

fn classify_mutation_failure(
    direction: MappingDirection,
    payload: &[u8],
) -> MappingOperationResult {
    let text = std::str::from_utf8(payload).unwrap_or("");
    let outcome = if text.starts_with("unknown host service")
        || text.starts_with("not a reverse forwarding command")
    {
        MappingOperationOutcome::Unsupported
    } else if text == "cannot rebind existing socket" {
        return MappingOperationResult {
            outcome: MappingOperationOutcome::Conflict,
            direction,
            message: "A mapping already uses this source endpoint. Workbench will not replace it."
                .into(),
        };
    } else if text.starts_with("cannot bind listener: ") {
        return MappingOperationResult {
            outcome: MappingOperationOutcome::Conflict,
            direction,
            message: "The host port could not be opened; it may already be in use.".into(),
        };
    } else {
        MappingOperationOutcome::Failed
    };
    operation_result(direction, outcome)
}

fn operation_result(
    direction: MappingDirection,
    outcome: MappingOperationOutcome,
) -> MappingOperationResult {
    let message = match outcome {
        MappingOperationOutcome::Created => "Mapping created.",
        MappingOperationOutcome::Removed => "Mapping removed.",
        MappingOperationOutcome::Conflict => {
            "The mapping changed or no longer exists. Refresh before retrying."
        }
        MappingOperationOutcome::Unsupported => {
            "This ADB server or device does not support the operation."
        }
        MappingOperationOutcome::Failed => "ADB could not complete the mapping operation.",
        MappingOperationOutcome::Unconfirmed => {
            "The operation outcome is uncertain; refresh mappings before retrying."
        }
    };
    MappingOperationResult {
        outcome,
        direction,
        message: message.into(),
    }
}

pub fn validate_device_identity(
    serial: &str,
    transport_id: u32,
    snapshot: &TrackerSnapshot,
) -> Result<ValidatedDeviceIdentity, AdbError> {
    if !snapshot.initialized || snapshot.status != TrackerStatus::Running {
        return Err(AdbError::InvalidDeviceIdentity);
    }

    let matches: Vec<&AdbDevice> = snapshot
        .devices
        .iter()
        .filter(|device| device.serial == serial)
        .collect();
    if matches.len() != 1 {
        return Err(AdbError::InvalidDeviceIdentity);
    }
    let device = matches[0];
    if device.transport_id != Some(transport_id)
        || snapshot
            .devices
            .iter()
            .filter(|candidate| candidate.transport_id == Some(transport_id))
            .count()
            != 1
    {
        return Err(AdbError::InvalidDeviceIdentity);
    }
    if device.state != "device" {
        return Err(AdbError::InvalidDeviceIdentity);
    }

    Ok(ValidatedDeviceIdentity {
        serial: serial.to_string(),
        transport_id,
    })
}

pub async fn list_forward_for_device(
    serial: &str,
    transport_id: u32,
    tracker: &TrackerSnapshot,
) -> Result<PortMappingSnapshot, AdbError> {
    let identity = validate_device_identity(serial, transport_id, tracker)?;
    let endpoint = server::resolve_endpoint()?;
    timeout(INSPECTION_TIMEOUT, async {
        let mut stream = server::connect(&endpoint).await?;
        let mut snapshot = list_forward_on_stream(&mut stream).await?;
        snapshot.mappings = select_forward_mappings(snapshot.mappings, &identity);
        Ok(snapshot)
    })
    .await
    .map_err(|_| AdbError::Timeout)?
}

pub async fn list_reverse_for_device(
    serial: &str,
    transport_id: u32,
    tracker: &TrackerSnapshot,
) -> Result<PortMappingSnapshot, AdbError> {
    let identity = validate_device_identity(serial, transport_id, tracker)?;
    let endpoint = server::resolve_endpoint()?;
    timeout(INSPECTION_TIMEOUT, async {
        let mut stream = server::connect(&endpoint).await?;
        list_reverse_on_stream(&mut stream, &identity).await
    })
    .await
    .map_err(|_| AdbError::Timeout)?
}

async fn list_forward_on_stream<S>(stream: &mut S) -> Result<PortMappingSnapshot, AdbError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_request(stream, "host:list-forward").await?;
    let (okay, payload) = read_status_frame(stream).await?;
    if !okay {
        return if is_unknown_service(&payload) {
            Ok(unsupported_snapshot(MappingDirection::Forward))
        } else {
            Err(AdbError::ServiceRejected)
        };
    }

    let (mappings, skipped_rows) = parse_forward_listing(&payload)?;
    Ok(PortMappingSnapshot {
        direction: MappingDirection::Forward,
        availability: MappingAvailability::Available,
        mappings,
        skipped_rows,
    })
}

async fn list_reverse_on_stream<S>(
    stream: &mut S,
    identity: &ValidatedDeviceIdentity,
) -> Result<PortMappingSnapshot, AdbError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let selector = format!("host:transport-id:{}", identity.transport_id);
    write_request(stream, &selector).await?;
    match read_transport_selection_status(stream).await? {
        TransportSelectionStatus::Selected => {}
        TransportSelectionStatus::Unsupported => {
            return Ok(unsupported_snapshot(MappingDirection::Reverse));
        }
    }

    // The transport selector's OKAY acknowledges selection. The reverse
    // service then has its own status before the framed listing payload.
    write_request(stream, "reverse:list-forward").await?;
    let (okay, payload) = read_status_frame(stream).await?;
    if !okay {
        return if is_unknown_service(&payload) {
            Ok(unsupported_snapshot(MappingDirection::Reverse))
        } else {
            Err(AdbError::ServiceRejected)
        };
    }
    let (mappings, skipped_rows) = parse_reverse_listing(&payload, identity)?;
    Ok(PortMappingSnapshot {
        direction: MappingDirection::Reverse,
        availability: MappingAvailability::Available,
        mappings,
        skipped_rows,
    })
}

enum TransportSelectionStatus {
    Selected,
    Unsupported,
}

async fn read_transport_selection_status<R>(
    reader: &mut R,
) -> Result<TransportSelectionStatus, AdbError>
where
    R: AsyncRead + Unpin,
{
    let mut status = [0u8; 4];
    reader
        .read_exact(&mut status)
        .await
        .map_err(map_read_error)?;
    match &status {
        b"OKAY" => Ok(TransportSelectionStatus::Selected),
        b"FAIL" => {
            let payload = read_frame(reader).await?;
            if is_unknown_service(&payload) {
                Ok(TransportSelectionStatus::Unsupported)
            } else {
                Err(AdbError::ServiceRejected)
            }
        }
        _ => Err(AdbError::InvalidResponse(
            "Invalid transport selection response".into(),
        )),
    }
}

fn parse_forward_listing(payload: &[u8]) -> Result<(Vec<PortMapping>, usize), AdbError> {
    let rows = parse_listing_rows(payload)?;
    let mut mappings = Vec::new();
    let mut identities = HashSet::new();
    let mut skipped_rows = rows.skipped_rows;
    for fields in rows.rows {
        let [serial, local, remote] = fields.as_slice() else {
            skipped_rows += 1;
            continue;
        };
        if !valid_field(serial) {
            skipped_rows += 1;
            continue;
        }
        let identity = format!(
            "forward:{}:{serial}{}:{local}{}:{remote}",
            serial.len(),
            local.len(),
            remote.len()
        );
        if identities.insert(identity.clone()) {
            mappings.push(PortMapping {
                id: identity,
                direction: MappingDirection::Forward,
                device_serial: Some(serial.clone()),
                transport_id: None,
                source: parse_endpoint(local),
                destination: parse_endpoint(remote),
            });
        }
    }
    validate_partial_result(payload, &mappings, skipped_rows)?;
    Ok((mappings, skipped_rows))
}

fn parse_reverse_listing(
    payload: &[u8],
    identity: &ValidatedDeviceIdentity,
) -> Result<(Vec<PortMapping>, usize), AdbError> {
    let rows = parse_listing_rows(payload)?;
    let mut mappings = Vec::new();
    let mut identities = HashSet::new();
    let mut skipped_rows = rows.skipped_rows;
    for fields in rows.rows {
        let [listener_id, device_endpoint, host_endpoint] = fields.as_slice() else {
            skipped_rows += 1;
            continue;
        };
        // This field is a server-side listener/transport label, not the
        // selected Android device identity. AOSP documents `host`, emits
        // `(reverse)` when the listener has no serial, and socket transports
        // may expose synthetic serials such as `host-23`.
        if !valid_reverse_listener_id(listener_id)
            || !valid_mapping_endpoint(device_endpoint)
            || !valid_mapping_endpoint(host_endpoint)
        {
            skipped_rows += 1;
            continue;
        }
        let mapping_id = format!(
            "reverse:{}:{}:{}:{}:{}:{}:{}",
            identity.serial.len(),
            identity.serial,
            identity.transport_id,
            device_endpoint.len(),
            device_endpoint,
            host_endpoint.len(),
            host_endpoint
        );
        if identities.insert(mapping_id.clone()) {
            mappings.push(PortMapping {
                id: mapping_id,
                direction: MappingDirection::Reverse,
                device_serial: Some(identity.serial.clone()),
                transport_id: Some(identity.transport_id),
                source: parse_endpoint(device_endpoint),
                destination: parse_endpoint(host_endpoint),
            });
        }
    }
    validate_partial_result(payload, &mappings, skipped_rows)?;
    Ok((mappings, skipped_rows))
}

fn select_forward_mappings(
    mappings: Vec<PortMapping>,
    identity: &ValidatedDeviceIdentity,
) -> Vec<PortMapping> {
    mappings
        .into_iter()
        .filter(|mapping| mapping.device_serial.as_deref() == Some(identity.serial.as_str()))
        .collect()
}

struct ParsedRows {
    rows: Vec<Vec<String>>,
    skipped_rows: usize,
}

fn parse_listing_rows(payload: &[u8]) -> Result<ParsedRows, AdbError> {
    let text = std::str::from_utf8(payload)
        .map_err(|_| AdbError::InvalidResponse("Invalid port mapping response encoding".into()))?;
    if text
        .bytes()
        .any(|byte| byte.is_ascii_control() && !matches!(byte, b'\n' | b'\r'))
    {
        return Err(AdbError::InvalidResponse(
            "Invalid control character in port mapping response".into(),
        ));
    }

    let mut rows = Vec::new();
    let mut skipped_rows = 0;
    let mut seen = HashSet::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() != 3 || fields.iter().any(|field| !valid_field(field)) {
            skipped_rows += 1;
            continue;
        }
        let row_key = fields.join(" ");
        if seen.insert(row_key) {
            rows.push(fields.into_iter().map(str::to_string).collect());
        }
    }
    Ok(ParsedRows { rows, skipped_rows })
}

fn validate_partial_result(
    payload: &[u8],
    mappings: &[PortMapping],
    skipped_rows: usize,
) -> Result<(), AdbError> {
    if !payload.is_empty() && mappings.is_empty() && skipped_rows > 0 {
        return Err(AdbError::InvalidResponse(
            "Port mapping response contained no valid rows".into(),
        ));
    }
    Ok(())
}

fn parse_endpoint(raw: &str) -> MappingEndpoint {
    let (endpoint_type, value) = raw.split_once(':').unwrap_or(("other", ""));
    let endpoint_type = if endpoint_type.len() <= MAX_ENDPOINT_TYPE_LENGTH
        && !endpoint_type.is_empty()
        && endpoint_type
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        endpoint_type.to_string()
    } else {
        "other".into()
    };
    let tcp_port = if endpoint_type == "tcp" && value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse::<u16>().ok()
    } else {
        None
    };
    MappingEndpoint {
        raw: raw.to_string(),
        endpoint_type,
        tcp_port,
    }
}

fn valid_field(field: &str) -> bool {
    !field.is_empty()
        && field.len() <= MAX_MAPPING_FIELD_LENGTH
        && !field
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
}

fn valid_reverse_listener_id(value: &str) -> bool {
    if !valid_field(value) {
        return false;
    }
    if matches!(value, "host" | "(reverse)") {
        return true;
    }
    value.strip_prefix("host-").is_some_and(|descriptor| {
        !descriptor.is_empty() && descriptor.bytes().all(|b| b.is_ascii_digit())
    })
}

fn valid_mapping_endpoint(value: &str) -> bool {
    let Some((kind, address)) = value.split_once(':') else {
        return false;
    };
    if kind.is_empty()
        || kind.len() > MAX_ENDPOINT_TYPE_LENGTH
        || !kind
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        || address.is_empty()
        || !address.is_ascii()
        || !valid_field(address)
        || address.contains(';')
    {
        return false;
    }
    if kind == "tcp" {
        return address.parse::<u16>().is_ok_and(|port| port > 0)
            && address.bytes().all(|byte| byte.is_ascii_digit());
    }
    true
}

fn is_unknown_service(payload: &[u8]) -> bool {
    payload.starts_with(b"unknown host service")
}

fn unsupported_snapshot(direction: MappingDirection) -> PortMappingSnapshot {
    PortMappingSnapshot {
        direction,
        availability: MappingAvailability::Unsupported,
        mappings: Vec::new(),
        skipped_rows: 0,
    }
}

fn map_read_error(error: std::io::Error) -> AdbError {
    match error.kind() {
        std::io::ErrorKind::UnexpectedEof => {
            AdbError::InvalidResponse("ADB server closed a partial port mapping response".into())
        }
        std::io::ErrorKind::TimedOut => AdbError::Timeout,
        _ => AdbError::ServerUnavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    #[test]
    fn cancellation_and_submission_fence_have_one_winner() {
        let before = MappingSubmissionControl::default();
        assert!(!before.request_cancel());
        assert!(before.is_cancelled_before_submission());
        assert!(!before.begin_submission());
        assert!(!before.has_submitted());

        let after = MappingSubmissionControl::default();
        assert!(after.begin_submission());
        assert!(after.request_cancel());
        assert!(after.has_submitted());
        assert!(after.cancellation_requested_after_submission());
    }

    #[tokio::test]
    async fn cancellation_after_wire_submission_retains_confirmed_result() {
        let (mut client, mut mock) = duplex(512);
        let control = MappingSubmissionControl::default();
        let server_control = control.clone();
        let mock_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:transport-id:17"
            );
            mock.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:forward:norebind:tcp:9000;tcp:80"
            );
            assert!(server_control.request_cancel());
            mock.write_all(b"OKAYOKAY").await.unwrap();
        });
        let mut attempted = false;
        let result = mutate_on_stream_controlled(
            &mut client,
            MappingDirection::Forward,
            17,
            "host:forward:norebind:tcp:9000;tcp:80",
            true,
            &control,
            &mut attempted,
        )
        .await
        .unwrap();
        drop(client);
        mock_task.await.unwrap();
        assert!(attempted);
        assert!(
            matches!(result, Some(result) if result.outcome == MappingOperationOutcome::Created)
        );
        assert!(control.cancellation_requested_after_submission());
    }

    #[tokio::test]
    async fn cancellation_before_wire_submission_sends_no_mutation_request() {
        let (mut client, mut mock) = duplex(512);
        let control = MappingSubmissionControl::default();
        assert!(!control.request_cancel());
        let mock_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:transport-id:17"
            );
            mock.write_all(b"OKAY").await.unwrap();
            let mut byte = [0];
            assert_eq!(mock.read(&mut byte).await.unwrap(), 0);
        });
        let mut attempted = false;
        let result = mutate_on_stream_controlled(
            &mut client,
            MappingDirection::Forward,
            17,
            "host:forward:norebind:tcp:9000;tcp:80",
            true,
            &control,
            &mut attempted,
        )
        .await
        .unwrap();
        drop(client);
        mock_task.await.unwrap();
        assert_eq!(result, None);
        assert!(!attempted);
    }

    fn frame(status: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut result = status.to_vec();
        result.extend(crate::adb::protocol::encode_frame(payload).unwrap());
        result
    }

    fn tracker(devices: Vec<AdbDevice>) -> TrackerSnapshot {
        TrackerSnapshot {
            revision: 1,
            status: TrackerStatus::Running,
            devices,
            initialized: true,
            error: None,
            retry_in_ms: None,
            ..TrackerSnapshot::default()
        }
    }

    fn device(serial: &str, transport_id: Option<u32>, state: &str) -> AdbDevice {
        AdbDevice {
            serial: serial.into(),
            state: state.into(),
            product: None,
            model: None,
            device: None,
            transport_id,
            usb: None,
        }
    }

    fn forward_mapping(source: &str, id: &str) -> PortMapping {
        PortMapping {
            id: id.into(),
            direction: MappingDirection::Forward,
            device_serial: Some("serial-a".into()),
            transport_id: None,
            source: parse_endpoint(source),
            destination: parse_endpoint("tcp:80"),
        }
    }

    #[test]
    fn remove_by_tcp_source_selects_only_one_exact_mapping() {
        let exact = forward_mapping("tcp:9000", "serial-a:tcp:9000");
        let other = forward_mapping("tcp:9001", "serial-a:tcp:9001");
        let rows = [exact.clone(), other];
        assert_eq!(unique_tcp_source_mapping(&rows, 9000), Some(&exact));
        assert_eq!(unique_tcp_source_mapping(&rows, 9002), None);

        let duplicate = [
            exact.clone(),
            forward_mapping("tcp:9000", "serial-b:tcp:9000"),
        ];
        assert_eq!(unique_tcp_source_mapping(&duplicate, 9000), None);
        let non_tcp = [forward_mapping("localabstract:9000", "localabstract:9000")];
        assert_eq!(unique_tcp_source_mapping(&non_tcp, 9000), None);
    }

    #[test]
    fn validates_tcp_mapping_ports_and_safe_removal_endpoints() {
        assert_eq!(validate_tcp_port("1").unwrap(), 1);
        assert_eq!(validate_tcp_port("65535").unwrap(), 65535);
        for invalid in ["", "0", "65536", "1.5", "+1", " 1", "port"] {
            assert!(validate_tcp_port(invalid).is_err(), "{invalid:?}");
        }
        for valid in [
            "tcp:80",
            "local:/tmp/workbench.sock",
            "localabstract:workbench",
            "localreserved:workbench",
            "localfilesystem:/tmp/workbench.sock",
        ] {
            assert!(is_removable_local_endpoint(valid), "{valid}");
        }
        for invalid in [
            "tcp:0",
            "tcp:65536",
            "jdwp:123",
            "localabstract:",
            "local:bad;host:killforward",
        ] {
            assert!(!is_removable_local_endpoint(invalid), "{invalid}");
        }
    }

    #[tokio::test]
    async fn forward_create_uses_exact_transport_selection_no_rebind_and_two_statuses() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:transport-id:17"
            );
            mock.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:forward:norebind:tcp:9000;tcp:80"
            );
            mock.write_all(b"OKAYOKAY").await.unwrap();
        });
        let mut attempted = false;
        let result = mutate_on_stream(
            &mut client,
            MappingDirection::Forward,
            17,
            "host:forward:norebind:tcp:9000;tcp:80",
            true,
            &mut attempted,
        )
        .await
        .unwrap();
        assert!(attempted);
        assert_eq!(result.outcome, MappingOperationOutcome::Created);
        mock_task.await.unwrap();
    }

    #[tokio::test]
    async fn reverse_create_uses_explicit_transport_and_norebind_endpoint_orientation() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:transport-id:42"
            );
            mock.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"reverse:forward:norebind:tcp:3000;tcp:9000"
            );
            mock.write_all(b"OKAYOKAY").await.unwrap();
        });
        let mut attempted = false;
        let result = mutate_on_stream(
            &mut client,
            MappingDirection::Reverse,
            42,
            "reverse:forward:norebind:tcp:3000;tcp:9000",
            true,
            &mut attempted,
        )
        .await
        .unwrap();
        assert_eq!(result.outcome, MappingOperationOutcome::Created);
        mock_task.await.unwrap();
    }

    #[tokio::test]
    async fn removals_target_only_the_selected_mapping_endpoint() {
        for (direction, service) in [
            (MappingDirection::Forward, "host:killforward:tcp:9000"),
            (
                MappingDirection::Forward,
                "host:killforward:localabstract:workbench",
            ),
            (MappingDirection::Reverse, "reverse:killforward:tcp:3000"),
            (
                MappingDirection::Reverse,
                "reverse:killforward:localabstract:workbench",
            ),
        ] {
            let (mut client, mut mock) = duplex(512);
            let expected_service = service.to_owned();
            let mock_task = tokio::spawn(async move {
                assert_eq!(
                    read_frame(&mut mock).await.unwrap(),
                    b"host:transport-id:42"
                );
                mock.write_all(b"OKAY").await.unwrap();
                assert_eq!(
                    read_frame(&mut mock).await.unwrap(),
                    expected_service.as_bytes()
                );
                mock.write_all(b"OKAYOKAY").await.unwrap();
            });
            let mut attempted = false;
            let result =
                mutate_on_stream(&mut client, direction, 42, service, false, &mut attempted)
                    .await
                    .unwrap();
            assert_eq!(result.outcome, MappingOperationOutcome::Removed);
            mock_task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn conflict_unsupported_and_confirmed_failure_are_classified_without_raw_text() {
        for (payload, expected) in [
            (
                b"cannot rebind existing socket".as_slice(),
                MappingOperationOutcome::Conflict,
            ),
            (
                b"unknown host service".as_slice(),
                MappingOperationOutcome::Unsupported,
            ),
            (
                b"listener not found".as_slice(),
                MappingOperationOutcome::Failed,
            ),
        ] {
            let (mut client, mut mock) = duplex(512);
            let payload = payload.to_vec();
            let mock_task = tokio::spawn(async move {
                let _ = read_frame(&mut mock).await.unwrap();
                mock.write_all(b"OKAY").await.unwrap();
                let _ = read_frame(&mut mock).await.unwrap();
                mock.write_all(&frame(b"FAIL", &payload)).await.unwrap();
            });
            let mut attempted = false;
            let result = mutate_on_stream(
                &mut client,
                MappingDirection::Forward,
                1,
                "host:forward:norebind:tcp:8000;tcp:80",
                true,
                &mut attempted,
            )
            .await
            .unwrap();
            assert_eq!(result.outcome, expected);
            assert!(!result.message.contains("listener not found"));
            mock_task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn truncated_post_transmission_response_is_uncertain_and_never_retried() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            let _ = read_frame(&mut mock).await.unwrap();
            mock.write_all(b"OKAY").await.unwrap();
            let _ = read_frame(&mut mock).await.unwrap();
            mock.write_all(b"OK").await.unwrap();
        });
        let mut attempted = false;
        let exchange = mutate_on_stream(
            &mut client,
            MappingDirection::Forward,
            1,
            "host:forward:norebind:tcp:8000;tcp:80",
            true,
            &mut attempted,
        )
        .await;
        assert!(attempted);
        let result =
            classify_mutation_exchange(MappingDirection::Forward, attempted, exchange).unwrap();
        assert_eq!(result.outcome, MappingOperationOutcome::Unconfirmed);
        assert!(result.message.contains("uncertain"));
        mock_task.await.unwrap();
    }

    #[tokio::test]
    async fn transport_selection_failure_never_sends_a_mapping_service() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:transport-id:42"
            );
            mock.write_all(&frame(b"FAIL", b"device not found"))
                .await
                .unwrap();
            let mut extra = [0; 1];
            assert_eq!(mock.read(&mut extra).await.unwrap(), 0);
        });
        let mut attempted = false;
        let result = mutate_on_stream(
            &mut client,
            MappingDirection::Reverse,
            42,
            "reverse:forward:norebind:tcp:3000;tcp:9000",
            true,
            &mut attempted,
        )
        .await;
        assert!(matches!(result, Err(AdbError::InvalidDeviceIdentity)));
        assert!(!attempted);
        drop(client);
        mock_task.await.unwrap();
    }

    #[tokio::test]
    async fn fragmented_success_statuses_are_read_exactly() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            let _ = read_frame(&mut mock).await.unwrap();
            for byte in b"OKAY" {
                mock.write_all(&[*byte]).await.unwrap();
            }
            let _ = read_frame(&mut mock).await.unwrap();
            for byte in b"OKAYOKAY" {
                mock.write_all(&[*byte]).await.unwrap();
            }
        });
        let mut attempted = false;
        let result = mutate_on_stream(
            &mut client,
            MappingDirection::Forward,
            17,
            "host:forward:norebind:tcp:9000;tcp:80",
            true,
            &mut attempted,
        )
        .await
        .unwrap();
        assert_eq!(result.outcome, MappingOperationOutcome::Created);
        mock_task.await.unwrap();
    }

    #[test]
    fn timeout_before_mutation_is_an_error_but_after_transmission_is_uncertain() {
        assert!(matches!(
            classify_mutation_timeout(MappingDirection::Reverse, false),
            Err(AdbError::Timeout)
        ));
        assert_eq!(
            classify_mutation_timeout(MappingDirection::Reverse, true)
                .unwrap()
                .outcome,
            MappingOperationOutcome::Unconfirmed
        );
    }

    #[test]
    fn validates_only_a_unique_current_online_transport() {
        let current = tracker(vec![device("SYNTHETIC_SERIAL", Some(7), "device")]);
        assert_eq!(
            validate_device_identity("SYNTHETIC_SERIAL", 7, &current).unwrap(),
            ValidatedDeviceIdentity {
                serial: "SYNTHETIC_SERIAL".into(),
                transport_id: 7,
            }
        );
        assert!(validate_device_identity("MISSING", 7, &current).is_err());
        assert!(validate_device_identity("SYNTHETIC_SERIAL", 8, &current).is_err());
        assert!(
            validate_device_identity(
                "SYNTHETIC_SERIAL",
                0,
                &tracker(vec![device("SYNTHETIC_SERIAL", None, "device")])
            )
            .is_err()
        );
        assert!(
            validate_device_identity(
                "SYNTHETIC_SERIAL",
                7,
                &tracker(vec![
                    device("SYNTHETIC_SERIAL", Some(7), "device"),
                    device("SYNTHETIC_SERIAL", Some(9), "device")
                ])
            )
            .is_err()
        );
        assert!(
            validate_device_identity(
                "SYNTHETIC_SERIAL",
                7,
                &tracker(vec![
                    device("SYNTHETIC_SERIAL", Some(7), "device"),
                    device("OTHER", Some(7), "device")
                ])
            )
            .is_err()
        );
        assert!(
            validate_device_identity(
                "SYNTHETIC_SERIAL",
                7,
                &tracker(vec![device("SYNTHETIC_SERIAL", Some(7), "offline")])
            )
            .is_err()
        );

        let mut stale = current.clone();
        stale.status = TrackerStatus::Retrying;
        assert!(validate_device_identity("SYNTHETIC_SERIAL", 7, &stale).is_err());
        let mut uninitialized = current.clone();
        uninitialized.initialized = false;
        assert!(validate_device_identity("SYNTHETIC_SERIAL", 7, &uninitialized).is_err());
        let mut stopped = current;
        stopped.status = TrackerStatus::Stopped;
        assert!(validate_device_identity("SYNTHETIC_SERIAL", 7, &stopped).is_err());
    }

    #[test]
    fn parses_forward_tcp_multiple_devices_and_unknown_endpoint_types() {
        let payload = b"SYNTHETIC_A tcp:8080 tcp:80\nSYNTHETIC_B localabstract:workbench jdwp:123\nSYNTHETIC_A tcp:8081 vsock:3:90\n";
        let (mappings, skipped) = parse_forward_listing(payload).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(mappings.len(), 3);
        assert_eq!(mappings[0].source.raw, "tcp:8080");
        assert_eq!(mappings[0].destination.raw, "tcp:80");
        assert_eq!(mappings[0].source.tcp_port, Some(8080));
        assert_eq!(mappings[0].transport_id, None);
        assert_eq!(mappings[1].source.endpoint_type, "localabstract");
        assert_eq!(mappings[1].destination.endpoint_type, "jdwp");
        assert_eq!(mappings[2].destination.endpoint_type, "vsock");
        assert_eq!(mappings[1].device_serial.as_deref(), Some("SYNTHETIC_B"));
    }

    #[test]
    fn parses_reverse_orientation_and_associates_only_the_selected_transport() {
        let identity = ValidatedDeviceIdentity {
            serial: "SYNTHETIC_SERIAL".into(),
            transport_id: 27,
        };
        let (mappings, skipped) = parse_reverse_listing(
            b"host tcp:9000 tcp:3000\nhost localabstract:device-socket localfilesystem:/tmp/workbench\n",
            &identity,
        )
        .unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(mappings.len(), 2);
        assert_eq!(mappings[0].direction, MappingDirection::Reverse);
        assert_eq!(mappings[0].source.raw, "tcp:9000");
        assert_eq!(mappings[0].destination.raw, "tcp:3000");
        assert_eq!(
            mappings[0].device_serial.as_deref(),
            Some("SYNTHETIC_SERIAL")
        );
        assert_eq!(mappings[0].transport_id, Some(27));
    }

    #[test]
    fn parses_runtime_host_descriptor_without_using_it_as_device_identity() {
        let identity = ValidatedDeviceIdentity {
            serial: "SYNTHETIC_SERIAL".into(),
            transport_id: 42,
        };
        let payload = b"host-23 tcp:5173 tcp:5173\n";
        assert_eq!(payload.len(), 26);
        let (mappings, skipped) = parse_reverse_listing(payload, &identity).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].source.raw, "tcp:5173");
        assert_eq!(mappings[0].destination.raw, "tcp:5173");
        assert_eq!(
            mappings[0].device_serial.as_deref(),
            Some("SYNTHETIC_SERIAL")
        );
        assert_eq!(mappings[0].transport_id, Some(42));
        assert!(!mappings[0].id.contains("host-23"));

        // ADB 34 emits `(reverse)` for listener rows without a transport
        // serial; SERVICES.TXT documents the historical `host` label.
        let (source_formats, skipped) = parse_reverse_listing(
            b"host tcp:5173 tcp:5173\n(reverse) localabstract:device localabstract:host\nhost-0 tcp:6000 tcp:6001\n",
            &identity,
        )
        .unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(source_formats.len(), 3);
        assert_eq!(
            source_formats[0].device_serial.as_deref(),
            Some("SYNTHETIC_SERIAL")
        );
    }

    #[test]
    fn reverse_rows_keep_valid_mappings_and_reject_malformed_identifiers_or_endpoints() {
        let identity = ValidatedDeviceIdentity {
            serial: "SYNTHETIC_SERIAL".into(),
            transport_id: 42,
        };
        let (mappings, skipped) = parse_reverse_listing(
            b"host-23 tcp:5173 tcp:5173\nhost-xyz tcp:5174 tcp:5174\nhost tcp:0 tcp:80\nhost tcp:80\n",
            &identity,
        )
        .unwrap();
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].source.raw, "tcp:5173");
        assert_eq!(skipped, 3);
        assert!(parse_reverse_listing(b"host-xyz tcp:5173 tcp:5173\n", &identity).is_err());
        assert!(parse_reverse_listing(b"host tcp:99999 tcp:5173\n", &identity).is_err());
        assert!(parse_reverse_listing(b"host tcp:5173;bad tcp:5173\n", &identity).is_err());
        assert!(
            parse_reverse_listing("host localabstract:服务 tcp:5173\n".as_bytes(), &identity)
                .is_err()
        );
        assert!(parse_reverse_listing(b"host tcp:5173 tcp:5173\x01\n", &identity).is_err());
    }

    #[test]
    fn reverse_mapping_identity_is_transport_scoped_not_listener_label_scoped() {
        let identity = ValidatedDeviceIdentity {
            serial: "SYNTHETIC_SERIAL".into(),
            transport_id: 42,
        };
        let (first, _) = parse_reverse_listing(b"host-23 tcp:5173 tcp:5173\n", &identity).unwrap();
        let (second, _) = parse_reverse_listing(b"host-91 tcp:5173 tcp:5173\n", &identity).unwrap();
        assert_eq!(first[0].id, second[0].id);
        assert_ne!(
            first[0].id,
            parse_reverse_listing(
                b"host-23 tcp:5173 tcp:5173\n",
                &ValidatedDeviceIdentity {
                    serial: "SYNTHETIC_SERIAL".into(),
                    transport_id: 43,
                }
            )
            .unwrap()
            .0[0]
                .id
        );
    }

    #[test]
    fn malformed_rows_are_counted_valid_rows_retained_and_duplicates_deduplicated() {
        let (mappings, skipped) = parse_forward_listing(
            b"SYNTHETIC_SERIAL tcp:8000 tcp:80\nmalformed row\nSYNTHETIC_SERIAL tcp:8000 tcp:80\n",
        )
        .unwrap();
        assert_eq!(mappings.len(), 1);
        assert_eq!(skipped, 1);
        assert!(parse_forward_listing(b"malformed row\n").is_err());
        assert!(parse_forward_listing(b"SERIAL\ttcp:80\ttcp:80\n").is_err());
        assert!(
            parse_reverse_listing(
                b"wrong-host tcp:8000 tcp:80\n",
                &ValidatedDeviceIdentity {
                    serial: "SYNTHETIC_SERIAL".into(),
                    transport_id: 27,
                }
            )
            .is_err()
        );
    }

    #[test]
    fn filters_forward_rows_only_by_selected_serial() {
        let (mappings, _) =
            parse_forward_listing(b"SYNTHETIC_A tcp:8000 tcp:80\nSYNTHETIC_B tcp:8001 tcp:81\n")
                .unwrap();
        let selected = select_forward_mappings(
            mappings,
            &ValidatedDeviceIdentity {
                serial: "SYNTHETIC_B".into(),
                transport_id: 9,
            },
        );
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].device_serial.as_deref(), Some("SYNTHETIC_B"));
        assert_eq!(selected[0].transport_id, None);
    }

    #[test]
    fn rejects_control_characters_and_overlong_fields() {
        assert!(parse_forward_listing(b"SYNTHETIC\x7f tcp:80 tcp:80\n").is_err());
        let long_field = format!(
            "SYNTHETIC {} tcp:80\n",
            "x".repeat(MAX_MAPPING_FIELD_LENGTH + 1)
        );
        assert!(parse_forward_listing(long_field.as_bytes()).is_err());
    }

    #[tokio::test]
    async fn forward_request_is_exact_and_empty_success_is_available() {
        let (mut client, mut mock) = duplex(256);
        let mock_task = tokio::spawn(async move {
            assert_eq!(read_frame(&mut mock).await.unwrap(), b"host:list-forward");
            mock.write_all(&frame(b"OKAY", b"")).await.unwrap();
        });
        let snapshot = list_forward_on_stream(&mut client).await.unwrap();
        assert_eq!(snapshot.availability, MappingAvailability::Available);
        assert_eq!(snapshot.direction, MappingDirection::Forward);
        assert!(snapshot.mappings.is_empty());
        mock_task.await.unwrap();
    }

    #[tokio::test]
    async fn forward_listing_unsupported_and_rejected_are_independent_results() {
        let (mut unsupported_client, mut unsupported_mock) = duplex(256);
        let unsupported_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut unsupported_mock).await.unwrap(),
                b"host:list-forward"
            );
            unsupported_mock
                .write_all(&frame(b"FAIL", b"unknown host service"))
                .await
                .unwrap();
        });
        let unsupported = list_forward_on_stream(&mut unsupported_client)
            .await
            .unwrap();
        assert_eq!(unsupported.availability, MappingAvailability::Unsupported);
        unsupported_task.await.unwrap();

        let (mut rejected_client, mut rejected_mock) = duplex(256);
        let rejected_task = tokio::spawn(async move {
            let _ = read_frame(&mut rejected_mock).await.unwrap();
            rejected_mock
                .write_all(&frame(b"FAIL", b"synthetic rejection"))
                .await
                .unwrap();
        });
        assert!(matches!(
            list_forward_on_stream(&mut rejected_client).await,
            Err(AdbError::ServiceRejected)
        ));
        rejected_task.await.unwrap();
    }

    #[tokio::test]
    async fn reverse_uses_transport_id_ack_then_raw_framed_reverse_service() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:transport-id:42"
            );
            mock.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"reverse:list-forward"
            );
            mock.write_all(&frame(b"OKAY", b"")).await.unwrap();
        });
        let snapshot = list_reverse_on_stream(
            &mut client,
            &ValidatedDeviceIdentity {
                serial: "SYNTHETIC_SERIAL".into(),
                transport_id: 42,
            },
        )
        .await
        .unwrap();
        assert_eq!(snapshot.direction, MappingDirection::Reverse);
        assert_eq!(snapshot.availability, MappingAvailability::Available);
        assert!(snapshot.mappings.is_empty());
        mock_task.await.unwrap();
    }

    #[tokio::test]
    async fn reverse_runtime_response_has_one_service_okay_then_length_prefixed_payload() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:transport-id:42"
            );
            mock.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"reverse:list-forward"
            );
            // Captured runtime framing: no second operation OKAY appears
            // between the service status and the length-prefixed payload.
            mock.write_all(b"OKAY001ahost-23 tcp:5173 tcp:5173\n")
                .await
                .unwrap();
        });
        let snapshot = list_reverse_on_stream(
            &mut client,
            &ValidatedDeviceIdentity {
                serial: "SYNTHETIC_SERIAL".into(),
                transport_id: 42,
            },
        )
        .await
        .unwrap();
        assert_eq!(snapshot.availability, MappingAvailability::Available);
        assert_eq!(snapshot.mappings.len(), 1);
        assert_eq!(snapshot.mappings[0].source.raw, "tcp:5173");
        assert_eq!(snapshot.mappings[0].destination.raw, "tcp:5173");
        mock_task.await.unwrap();
    }

    #[tokio::test]
    async fn reverse_transport_selection_never_falls_back_and_reports_unsupported() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:transport-id:42"
            );
            mock.write_all(&frame(b"FAIL", b"unknown host service"))
                .await
                .unwrap();
            // The client must not send reverse:list-forward or use serial/default selection.
            let mut tail = [0u8; 1];
            assert_eq!(mock.read(&mut tail).await.unwrap(), 0);
        });
        let snapshot = list_reverse_on_stream(
            &mut client,
            &ValidatedDeviceIdentity {
                serial: "SYNTHETIC_SERIAL".into(),
                transport_id: 42,
            },
        )
        .await
        .unwrap();
        assert_eq!(snapshot.availability, MappingAvailability::Unsupported);
        drop(client);
        mock_task.await.unwrap();
    }

    #[tokio::test]
    async fn reverse_invalid_selection_and_malformed_response_are_rejected() {
        let (mut bad_status_client, mut bad_status_mock) = duplex(256);
        let bad_status_task = tokio::spawn(async move {
            let _ = read_frame(&mut bad_status_mock).await.unwrap();
            bad_status_mock.write_all(b"NOPE").await.unwrap();
        });
        assert!(matches!(
            list_reverse_on_stream(
                &mut bad_status_client,
                &ValidatedDeviceIdentity {
                    serial: "SYNTHETIC_SERIAL".into(),
                    transport_id: 42,
                }
            )
            .await,
            Err(AdbError::InvalidResponse(_))
        ));
        bad_status_task.await.unwrap();

        let (mut malformed_client, mut malformed_mock) = duplex(256);
        let malformed_task = tokio::spawn(async move {
            let _ = read_frame(&mut malformed_mock).await.unwrap();
            malformed_mock.write_all(b"OKAY").await.unwrap();
            let _ = read_frame(&mut malformed_mock).await.unwrap();
            malformed_mock.write_all(b"NOPE").await.unwrap();
        });
        assert!(matches!(
            list_reverse_on_stream(
                &mut malformed_client,
                &ValidatedDeviceIdentity {
                    serial: "SYNTHETIC_SERIAL".into(),
                    transport_id: 42,
                }
            )
            .await,
            Err(AdbError::InvalidResponse(_))
        ));
        malformed_task.await.unwrap();
    }

    #[tokio::test]
    async fn reverse_unexpected_eof_invalid_utf8_and_timeout_are_errors() {
        let (mut eof_client, mut eof_mock) = duplex(256);
        let eof_task = tokio::spawn(async move {
            let _ = read_frame(&mut eof_mock).await.unwrap();
            eof_mock.write_all(b"OKAY").await.unwrap();
            let _ = read_frame(&mut eof_mock).await.unwrap();
            eof_mock.write_all(b"OKAY").await.unwrap();
            eof_mock.shutdown().await.unwrap();
        });
        assert!(matches!(
            list_reverse_on_stream(
                &mut eof_client,
                &ValidatedDeviceIdentity {
                    serial: "SYNTHETIC_SERIAL".into(),
                    transport_id: 42,
                }
            )
            .await,
            Err(AdbError::InvalidResponse(_))
        ));
        eof_task.await.unwrap();

        let (mut utf8_client, mut utf8_mock) = duplex(256);
        let utf8_task = tokio::spawn(async move {
            let _ = read_frame(&mut utf8_mock).await.unwrap();
            utf8_mock.write_all(b"OKAY").await.unwrap();
            let _ = read_frame(&mut utf8_mock).await.unwrap();
            utf8_mock.write_all(b"OKAY").await.unwrap();
            utf8_mock
                .write_all(&crate::adb::protocol::encode_frame(b"\xff").unwrap())
                .await
                .unwrap();
        });
        assert!(matches!(
            list_reverse_on_stream(
                &mut utf8_client,
                &ValidatedDeviceIdentity {
                    serial: "SYNTHETIC_SERIAL".into(),
                    transport_id: 42,
                }
            )
            .await,
            Err(AdbError::InvalidResponse(_))
        ));
        utf8_task.await.unwrap();

        let (mut timeout_client, _timeout_mock) = duplex(256);
        let timed = timeout(
            Duration::from_millis(1),
            list_reverse_on_stream(
                &mut timeout_client,
                &ValidatedDeviceIdentity {
                    serial: "SYNTHETIC_SERIAL".into(),
                    transport_id: 42,
                },
            ),
        )
        .await;
        assert!(timed.is_err());
    }

    #[tokio::test]
    async fn forward_fragmented_payload_and_invalid_utf8_are_handled_strictly() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            let _ = read_frame(&mut mock).await.unwrap();
            for chunk in [b"OK".as_slice(), b"AY001bSYNTHETIC_A ", b"tcp:80 tcp:443\n"] {
                mock.write_all(chunk).await.unwrap();
            }
        });
        let result = list_forward_on_stream(&mut client).await.unwrap();
        assert_eq!(result.mappings.len(), 1);
        mock_task.await.unwrap();

        let (mut bad_client, mut bad_mock) = duplex(256);
        let bad_task = tokio::spawn(async move {
            let _ = read_frame(&mut bad_mock).await.unwrap();
            bad_mock.write_all(&frame(b"OKAY", b"\xff")).await.unwrap();
        });
        assert!(matches!(
            list_forward_on_stream(&mut bad_client).await,
            Err(AdbError::InvalidResponse(_))
        ));
        bad_task.await.unwrap();
    }

    #[tokio::test]
    async fn reverse_partial_rows_preserve_valid_rows_with_skip_count() {
        let identity = ValidatedDeviceIdentity {
            serial: "SYNTHETIC_SERIAL".into(),
            transport_id: 42,
        };
        let (mappings, skipped) =
            parse_reverse_listing(b"host tcp:8000 tcp:80\nmalformed row\n", &identity).unwrap();
        assert_eq!(mappings.len(), 1);
        assert_eq!(skipped, 1);
    }

    #[tokio::test]
    async fn reverse_listing_rejection_is_distinct_from_transport_selection() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:transport-id:42"
            );
            mock.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"reverse:list-forward"
            );
            mock.write_all(&frame(b"FAIL", b"unknown host service"))
                .await
                .unwrap();
        });
        let snapshot = list_reverse_on_stream(
            &mut client,
            &ValidatedDeviceIdentity {
                serial: "SYNTHETIC_SERIAL".into(),
                transport_id: 42,
            },
        )
        .await
        .unwrap();
        assert_eq!(snapshot.availability, MappingAvailability::Unsupported);
        mock_task.await.unwrap();
    }

    #[tokio::test]
    async fn reverse_listing_rejects_malformed_payload_frame() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:transport-id:42"
            );
            mock.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"reverse:list-forward"
            );
            mock.write_all(b"OKAYZZZZ").await.unwrap();
        });
        assert!(matches!(
            list_reverse_on_stream(
                &mut client,
                &ValidatedDeviceIdentity {
                    serial: "SYNTHETIC_SERIAL".into(),
                    transport_id: 42,
                }
            )
            .await,
            Err(AdbError::InvalidResponse(_))
        ));
        mock_task.await.unwrap();
    }
}
