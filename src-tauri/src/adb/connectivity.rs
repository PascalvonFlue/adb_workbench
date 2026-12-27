use std::{sync::Arc, time::Duration};

use serde::Serialize;
use tokio::{io::AsyncWriteExt, sync::Mutex, time::timeout};

use super::{
    device_endpoint::DeviceEndpoint,
    error::AdbError,
    protocol::{read_status_frame, write_request},
    server::{self, ServerEndpoint},
    supervisor::{TrackerSnapshot, TrackerStatus},
};

const OPERATION_TIMEOUT: Duration = Duration::from_secs(20);
const PAIRING_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ConnectivityOutcome {
    Connected,
    AlreadyConnected,
    ConnectionFailed,
    Disconnected,
    NotConnected,
    ServiceUnsupported,
    Paired,
    PairingFailed,
    Unconfirmed,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectivityResult {
    pub outcome: ConnectivityOutcome,
    pub target: String,
    pub message: String,
}

#[derive(Clone, Default)]
pub struct ConnectivityOperationGate {
    lock: Arc<Mutex<()>>,
}

/// Holds the one-shot code only for the duration of the command. It is never
/// serialized, logged, or included in Debug output.
pub struct PairingRequest {
    endpoint: DeviceEndpoint,
    code: String,
}

pub fn validate_pairing_request(
    host: &str,
    port: &str,
    code: String,
) -> Result<PairingRequest, AdbError> {
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(AdbError::InvalidConfiguration(
            "Pairing code must contain exactly six ASCII digits".into(),
        ));
    }
    let endpoint = DeviceEndpoint::parse(host, port)?;
    Ok(PairingRequest { endpoint, code })
}

impl ConnectivityOperationGate {
    pub async fn acquire(&self) -> Result<tokio::sync::OwnedMutexGuard<()>, AdbError> {
        self.lock.clone().try_lock_owned().map_err(|_| {
            AdbError::InvalidConfiguration("Another connectivity operation is in progress".into())
        })
    }
}

pub async fn connect_device(host: &str, port: &str) -> Result<ConnectivityResult, AdbError> {
    let endpoint = DeviceEndpoint::parse(host, port)?;
    let target = endpoint.protocol_address();
    let server = server::resolve_endpoint()?;
    execute(&server, &target, "connect", true).await
}

pub async fn disconnect_device(
    serial: &str,
    transport_id: u32,
    snapshot: &TrackerSnapshot,
) -> Result<ConnectivityResult, AdbError> {
    validate_disconnect_target(serial, transport_id, snapshot)?;
    let target = match DeviceEndpoint::from_serial(serial) {
        Ok(endpoint) => endpoint.protocol_address(),
        Err(_) if is_supported_tls_serial(serial) => serial.to_string(),
        Err(error) => return Err(error),
    };
    let server = server::resolve_endpoint()?;
    execute(&server, &target, "disconnect", false).await
}

pub async fn pair_device(request: PairingRequest) -> Result<ConnectivityResult, AdbError> {
    let target = request.endpoint.protocol_address();
    let server = server::resolve_endpoint()?;
    let mut request_attempted = false;
    let work = async {
        let mut stream = server::connect(&server).await?;
        request_attempted = true;
        perform_pair_on_stream(&mut stream, &target, request.code).await
    };

    match timeout(PAIRING_TIMEOUT, work).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(AdbError::ServiceRejected)) if request_attempted => Ok(result(
            ConnectivityOutcome::ServiceUnsupported,
            &target,
            "This ADB server does not support wireless pairing; Workbench did not replace it.",
        )),
        Ok(Err(error)) if request_attempted => Ok(result(
            ConnectivityOutcome::Unconfirmed,
            &target,
            safe_error(&error),
        )),
        Ok(Err(error)) => Err(error),
        Err(_) => deadline_result_with(
            &target,
            request_attempted,
            "Pairing timed out after transmission began; pairing may have completed on the server.",
        ),
    }
}

fn deadline_result_with(
    target: &str,
    request_attempted: bool,
    message: &'static str,
) -> Result<ConnectivityResult, AdbError> {
    if request_attempted {
        Ok(result(ConnectivityOutcome::Unconfirmed, target, message))
    } else {
        Err(AdbError::Timeout)
    }
}

async fn perform_pair_on_stream<S>(
    stream: &mut S,
    target: &str,
    code: String,
) -> Result<ConnectivityResult, AdbError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let frame = encode_pairing_request(target, code)?;
    stream
        .write_all(&frame)
        .await
        .map_err(|_| AdbError::ServerUnavailable)?;
    let (okay, payload) = read_status_frame(stream).await?;
    Ok(classify_pairing_response(target, okay, &payload))
}

/// Builds the verified host:pair request in the moved code allocation, avoiding
/// an additional formatted service string. This is not a secure-erasure promise.
fn encode_pairing_request(target: &str, code: String) -> Result<Vec<u8>, AdbError> {
    const PREFIX: &[u8] = b"host:pair:";
    const CODE_LENGTH: usize = 6;
    if code.len() != CODE_LENGTH || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(AdbError::InvalidConfiguration(
            "Pairing code must contain exactly six ASCII digits".into(),
        ));
    }
    let mut frame = code.into_bytes();
    frame.extend_from_slice(b":");
    frame.extend_from_slice(target.as_bytes());
    let body_length = frame.len();
    let payload_length = PREFIX.len() + frame.len();
    if payload_length > crate::adb::protocol::MAX_FRAME_LENGTH {
        return Err(AdbError::InvalidConfiguration(
            "Pairing request exceeds the protocol limit".into(),
        ));
    }
    frame.resize(payload_length, 0);
    frame.copy_within(6..body_length, PREFIX.len() + 6);
    frame.copy_within(0..6, PREFIX.len());
    frame[..PREFIX.len()].copy_from_slice(PREFIX);
    frame.resize(payload_length + 4, 0);
    frame.copy_within(0..payload_length, 4);
    let header = format!("{payload_length:04x}");
    frame[..4].copy_from_slice(header.as_bytes());
    Ok(frame)
}

fn classify_pairing_response(target: &str, okay: bool, payload: &[u8]) -> ConnectivityResult {
    let text = match std::str::from_utf8(payload) {
        Ok(text) if !text.bytes().any(|byte| byte.is_ascii_control()) => text,
        _ => {
            return result(
                ConnectivityOutcome::Unconfirmed,
                target,
                "ADB server returned an invalid pairing response; check the paired-device list before retrying.",
            );
        }
    };
    if !okay {
        if text.starts_with("unknown host service") {
            return result(
                ConnectivityOutcome::ServiceUnsupported,
                target,
                "This ADB server does not support wireless pairing; Workbench did not replace it.",
            );
        }
        return result(
            ConnectivityOutcome::Unconfirmed,
            target,
            "ADB rejected pairing without a recognized result; check the paired-device list before retrying.",
        );
    }

    let success_prefix = format!("Successfully paired to {target} [guid=");
    if text.starts_with(&success_prefix)
        && text.ends_with(']')
        && text.len() > success_prefix.len() + 1
    {
        return result(
            ConnectivityOutcome::Paired,
            target,
            "Paired successfully. ADB may connect to the device automatically; pairing does not guarantee an authorized connection.",
        );
    }
    if text == "Failed: unable to create pairing client."
        || text == "Failed: Unable to start pairing client."
    {
        return result(
            ConnectivityOutcome::PairingFailed,
            target,
            "ADB could not start the pairing operation. Check the pairing endpoint and port, then request a fresh code.",
        );
    }
    if text == "Failed: Wrong password or connection was dropped."
        || text.starts_with("Failed: Successfully paired but server returned unknown response=")
    {
        return result(
            ConnectivityOutcome::Unconfirmed,
            target,
            "ADB could not confirm the pairing outcome. Check Android's paired-device list and Workbench's tracker before trying again.",
        );
    }
    result(
        ConnectivityOutcome::Unconfirmed,
        target,
        "ADB returned an unrecognized pairing response. Check the paired-device list before retrying.",
    )
}

fn validate_disconnect_target(
    serial: &str,
    transport_id: u32,
    snapshot: &TrackerSnapshot,
) -> Result<(), AdbError> {
    if !snapshot.initialized || snapshot.status != TrackerStatus::Running {
        return Err(AdbError::InvalidConfiguration(
            "Device discovery is not current".into(),
        ));
    }
    if serial.is_empty() || serial.starts_with("emulator-") {
        return Err(AdbError::InvalidConfiguration(
            "This device transport cannot be disconnected individually".into(),
        ));
    }
    let matches: Vec<_> = snapshot
        .devices
        .iter()
        .filter(|device| device.serial == serial)
        .collect();
    if matches.len() != 1 {
        return Err(AdbError::InvalidConfiguration(
            "Device is missing, stale, or ambiguous in the current snapshot".into(),
        ));
    }
    let device = matches[0];
    if device.usb.is_some() || device.transport_id != Some(transport_id) {
        return Err(AdbError::InvalidConfiguration(
            "Device transport changed or is not a supported network target".into(),
        ));
    }
    if DeviceEndpoint::from_serial(serial).is_err() && !is_supported_tls_serial(serial) {
        return Err(AdbError::InvalidConfiguration(
            "This network transport has no supported individual disconnect target".into(),
        ));
    }
    Ok(())
}

pub(crate) fn is_supported_tls_serial(serial: &str) -> bool {
    const SUFFIX: &str = "._adb-tls-connect._tcp";
    let serial = serial.strip_suffix('.').unwrap_or(serial);
    let Some(instance) = serial.strip_suffix(SUFFIX) else {
        return false;
    };
    !instance.is_empty()
        && instance.len() <= 200
        && !instance.ends_with('.')
        && instance
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

async fn execute(
    server_endpoint: &ServerEndpoint,
    target: &str,
    operation: &str,
    is_connect: bool,
) -> Result<ConnectivityResult, AdbError> {
    let mut request_attempted = false;
    let work = async {
        let mut stream = server::connect(server_endpoint).await?;
        request_attempted = true;
        perform_on_stream(&mut stream, target, operation, is_connect).await
    };

    match timeout(OPERATION_TIMEOUT, work).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(AdbError::ServiceRejected)) if request_attempted => Ok(result(
            ConnectivityOutcome::ServiceUnsupported,
            target,
            "ADB server does not support this operation",
        )),
        Ok(Err(error)) if request_attempted => Ok(result(
            ConnectivityOutcome::Unconfirmed,
            target,
            safe_error(&error),
        )),
        Ok(Err(error)) => Err(error),
        Err(_) => deadline_result(target, request_attempted),
    }
}

fn deadline_result(target: &str, request_attempted: bool) -> Result<ConnectivityResult, AdbError> {
    if request_attempted {
        Ok(result(
            ConnectivityOutcome::Unconfirmed,
            target,
            "Operation timed out; the server may have completed it",
        ))
    } else {
        Err(AdbError::Timeout)
    }
}

async fn perform_on_stream<S>(
    stream: &mut S,
    target: &str,
    operation: &str,
    is_connect: bool,
) -> Result<ConnectivityResult, AdbError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let service = format!("host:{operation}:{target}");
    write_request(stream, &service).await?;
    let (okay, payload) = read_status_frame(stream).await?;
    Ok(classify_response(target, is_connect, okay, &payload))
}

fn classify_response(
    target: &str,
    is_connect: bool,
    okay: bool,
    payload: &[u8],
) -> ConnectivityResult {
    let text = match std::str::from_utf8(payload) {
        Ok(text) => text,
        Err(_) => {
            return result(
                ConnectivityOutcome::Unconfirmed,
                target,
                "ADB server returned a non-text operation response; the outcome is uncertain",
            );
        }
    };
    if text.bytes().any(|byte| byte.is_ascii_control()) {
        return result(
            ConnectivityOutcome::Unconfirmed,
            target,
            "ADB server returned an operation response with control characters; the outcome is uncertain",
        );
    }
    if !okay {
        let (outcome, message) = if text.starts_with("unknown host service") {
            (
                ConnectivityOutcome::ServiceUnsupported,
                "ADB server does not support this operation",
            )
        } else if text.starts_with("no such device") || text.starts_with("not found") {
            (
                ConnectivityOutcome::NotConnected,
                "The requested device was not connected",
            )
        } else if is_connect && is_known_connect_failure(target, text) {
            (
                ConnectivityOutcome::ConnectionFailed,
                "ADB server could not connect to the device endpoint",
            )
        } else {
            (
                ConnectivityOutcome::Unconfirmed,
                "ADB server rejected the operation with an unrecognized response",
            )
        };
        return result(outcome, target, message);
    }

    let outcome = if is_connect {
        if text == format!("connected to {target}") {
            Some((
                ConnectivityOutcome::Connected,
                "Connection request succeeded; device authorization is not implied",
            ))
        } else if text == format!("already connected to {target}") {
            Some((
                ConnectivityOutcome::AlreadyConnected,
                "Device endpoint was already connected",
            ))
        } else if is_known_connect_failure(target, text) {
            Some((
                ConnectivityOutcome::ConnectionFailed,
                "ADB server could not connect to the device endpoint",
            ))
        } else {
            None
        }
    } else if text == format!("disconnected {target}") {
        Some((
            ConnectivityOutcome::Disconnected,
            "Device disconnect request succeeded",
        ))
    } else {
        None
    };
    outcome.map_or_else(
        || {
            let message = if is_connect && text.is_empty() {
                "ADB server returned an empty operation response; the connection outcome is uncertain"
            } else if is_connect
                && (text.starts_with("connected to ") || text.starts_with("already connected to "))
            {
                "ADB server reported a connection result for a different endpoint; the outcome is uncertain"
            } else if is_connect {
                "ADB server returned an unrecognized operation response; the connection outcome is uncertain"
            } else {
                "ADB server returned an unrecognized operation response; the operation outcome is uncertain"
            };
            result(
                ConnectivityOutcome::Unconfirmed,
                target,
                message,
            )
        },
        |(outcome, message)| result(outcome, target, message),
    )
}

/// Recognizes operation-level failure text emitted by supported ADB server
/// generations. The returned endpoint must match the request; server-controlled
/// error details are intentionally not exposed to the UI.
fn is_known_connect_failure(target: &str, text: &str) -> bool {
    let direct_prefixes = [
        format!("unable to connect to {target}"),
        format!("failed to authenticate to {target}"),
        format!("failed to connect to {target}"),
    ];
    if direct_prefixes.iter().any(|prefix| {
        text == prefix
            || text
                .strip_prefix(prefix.as_str())
                .is_some_and(|suffix| suffix.starts_with(": "))
    }) {
        return true;
    }

    // ADB 34.0.4's socket_spec_connect failure text formats IPv6 host and port
    // without IPv6 brackets, even though its transport serial uses brackets.
    let Some((host, port)) = split_protocol_target(target) else {
        return false;
    };
    let host_and_port = format!("{host}:{port}");
    let socket_error_prefix = format!("failed to connect to '{host_and_port}': ");
    let resolution_error_prefix = format!("failed to resolve host: '{host}': ");
    text.starts_with(&socket_error_prefix) || text.starts_with(&resolution_error_prefix)
}

fn split_protocol_target(target: &str) -> Option<(&str, &str)> {
    if let Some(bracketed) = target.strip_prefix('[') {
        let (host, port) = bracketed.split_once("]:")?;
        (!host.is_empty() && !port.is_empty()).then_some((host, port))
    } else {
        let (host, port) = target.rsplit_once(':')?;
        (!host.is_empty() && !port.is_empty() && !host.contains(':')).then_some((host, port))
    }
}

fn result(outcome: ConnectivityOutcome, target: &str, message: &str) -> ConnectivityResult {
    ConnectivityResult {
        outcome,
        target: target.to_string(),
        message: message.to_string(),
    }
}

fn safe_error(error: &AdbError) -> &'static str {
    match error {
        AdbError::Timeout => "Operation timed out; the server may have completed it",
        AdbError::ServiceRejected => "ADB server rejected the operation",
        AdbError::InvalidResponse(_) => {
            "ADB server returned an invalid response; outcome is unconfirmed"
        }
        _ => "Connection outcome could not be confirmed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::{devices::AdbDevice, supervisor::TrackerSnapshot};

    fn snapshot(devices: Vec<AdbDevice>) -> TrackerSnapshot {
        TrackerSnapshot {
            revision: 2,
            status: TrackerStatus::Running,
            devices,
            initialized: true,
            error: None,
            retry_in_ms: None,
            ..TrackerSnapshot::default()
        }
    }
    fn network(serial: &str, id: Option<u32>, usb: Option<&str>) -> AdbDevice {
        AdbDevice {
            serial: serial.into(),
            state: "device".into(),
            product: None,
            model: None,
            device: None,
            transport_id: id,
            usb: usb.map(str::to_string),
        }
    }

    #[test]
    fn validates_specific_fresh_network_targets_only() {
        assert!(
            validate_disconnect_target(
                "192.0.2.10:5555",
                4,
                &snapshot(vec![network("192.0.2.10:5555", Some(4), None)])
            )
            .is_ok()
        );
        for (serial, id, usb, devices) in [
            ("192.0.2.10:5555", 4, None, vec![]),
            (
                "192.0.2.10:5555",
                9,
                None,
                vec![network("192.0.2.10:5555", Some(4), None)],
            ),
            (
                "192.0.2.10:5555",
                4,
                Some("1-1"),
                vec![network("192.0.2.10:5555", Some(4), Some("1-1"))],
            ),
            (
                "emulator-5554",
                4,
                None,
                vec![network("emulator-5554", Some(4), None)],
            ),
            ("", 4, None, vec![]),
        ] {
            let _ = usb;
            let device = if devices.is_empty() { vec![] } else { devices };
            assert!(validate_disconnect_target(serial, id, &snapshot(device)).is_err());
        }
    }

    #[test]
    fn allows_only_recognized_tls_transport_serials_for_exact_lookup() {
        assert!(is_supported_tls_serial(
            "synthetic-device._adb-tls-connect._tcp."
        ));
        assert!(is_supported_tls_serial(
            "synthetic-device._adb-tls-connect._tcp"
        ));
        for serial in [
            "._adb-tls-connect._tcp.",
            "._adb-tls-connect._tcp",
            "synthetic device._adb-tls-connect._tcp.",
            "synthetic-device._adb-tls-connect._tcp..",
            "other._adb-tls-pairing._tcp.",
            "arbitrary:serial:5555",
        ] {
            assert!(!is_supported_tls_serial(serial), "{serial}");
        }
    }

    #[test]
    fn tls_disconnect_validation_preserves_exact_serial_and_transport_id() {
        for serial in [
            "synthetic-device._adb-tls-connect._tcp",
            "synthetic-device._adb-tls-connect._tcp.",
        ] {
            assert!(
                validate_disconnect_target(
                    serial,
                    7,
                    &snapshot(vec![network(serial, Some(7), None)])
                )
                .is_ok()
            );
            assert!(
                validate_disconnect_target(
                    serial,
                    8,
                    &snapshot(vec![network(serial, Some(7), None)])
                )
                .is_err()
            );
        }
    }

    #[test]
    fn only_classifies_known_full_operation_messages() {
        assert_eq!(
            classify_response(
                "192.0.2.10:5555",
                true,
                true,
                b"connected to 192.0.2.10:5555"
            )
            .outcome,
            ConnectivityOutcome::Connected
        );
        assert_eq!(
            classify_response(
                "192.0.2.10:5555",
                true,
                true,
                b"already connected to 192.0.2.10:5555"
            )
            .outcome,
            ConnectivityOutcome::AlreadyConnected
        );
        assert_eq!(
            classify_response(
                "192.0.2.10:5555",
                true,
                true,
                b"unable to connect to 192.0.2.10:5555: synthetic error"
            )
            .outcome,
            ConnectivityOutcome::ConnectionFailed
        );
        assert_eq!(
            classify_response(
                "192.0.2.10:5555",
                false,
                true,
                b"disconnected 192.0.2.10:5555"
            )
            .outcome,
            ConnectivityOutcome::Disconnected
        );
        assert_eq!(
            classify_response("192.0.2.10:5555", true, true, b"surprise").outcome,
            ConnectivityOutcome::Unconfirmed
        );
    }

    #[test]
    fn classifies_target_specific_android_34_connect_failures() {
        let target = "192.0.2.10:5555";
        for response in [
            "unable to connect to 192.0.2.10:5555: synthetic failure",
            "failed to authenticate to 192.0.2.10:5555",
            "failed to connect to 192.0.2.10:5555",
            "failed to connect to '192.0.2.10:5555': Connection refused",
            "failed to resolve host: '192.0.2.10': synthetic resolution failure",
        ] {
            assert_eq!(
                classify_response(target, true, true, response.as_bytes()).outcome,
                ConnectivityOutcome::ConnectionFailed,
                "{response}"
            );
        }

        assert_eq!(
            classify_response(
                "[2001:db8::10]:5555",
                true,
                true,
                b"failed to connect to '2001:db8::10:5555': Connection refused"
            )
            .outcome,
            ConnectivityOutcome::ConnectionFailed
        );

        for response in [
            "failed to connect to 192.0.2.11:5555",
            "failed to authenticate to 192.0.2.11:5555",
            "failed to connect to '192.0.2.11:5555': Connection refused",
        ] {
            assert_eq!(
                classify_response(target, true, true, response.as_bytes()).outcome,
                ConnectivityOutcome::Unconfirmed,
                "wrong-target response {response} must remain uncertain"
            );
        }
    }

    #[test]
    fn keeps_empty_unknown_invalid_utf8_and_control_responses_unconfirmed() {
        let target = "192.0.2.10:5555";
        for response in [
            &b""[..],
            b"surprise",
            b"connected to 192.0.2.10:5555 ",
            b"\xff",
        ] {
            assert_eq!(
                classify_response(target, true, true, response).outcome,
                ConnectivityOutcome::Unconfirmed
            );
        }
        assert_eq!(
            classify_response(target, true, true, b"connected to 192.0.2.10:5555\n").outcome,
            ConnectivityOutcome::Unconfirmed
        );
    }

    #[test]
    fn endpoint_normalization_matches_request_targets_used_for_response_checks() {
        assert_eq!(
            DeviceEndpoint::parse("Device.Example", "05555")
                .unwrap()
                .protocol_address(),
            "device.example:5555"
        );
        assert_eq!(
            DeviceEndpoint::parse("2001:0db8:0:0:0:0:0:10", "5555")
                .unwrap()
                .protocol_address(),
            "[2001:db8::10]:5555"
        );
        assert_eq!(
            DeviceEndpoint::parse("192.0.2.10", "5555")
                .unwrap()
                .protocol_address(),
            "192.0.2.10:5555"
        );
    }

    #[test]
    fn request_framing_is_exact_and_empty_disconnect_target_is_rejected() {
        use crate::adb::protocol::encode_frame;
        assert_eq!(
            encode_frame(b"host:connect:192.0.2.10:5555").unwrap(),
            b"001chost:connect:192.0.2.10:5555"
        );
        assert_eq!(
            encode_frame(b"host:disconnect:[2001:db8::10]:5555").unwrap(),
            b"0023host:disconnect:[2001:db8::10]:5555"
        );
        assert!(DeviceEndpoint::from_serial("").is_err());
        assert!(validate_disconnect_target("", 4, &snapshot(vec![])).is_err());
    }

    #[tokio::test]
    async fn mutation_gate_rejects_overlapping_requests() {
        let gate = ConnectivityOperationGate::default();
        let _first = gate.acquire().await.unwrap();
        assert!(gate.acquire().await.is_err());
    }

    #[test]
    fn connectivity_result_serializes_as_typed_camel_case_ipc() {
        let serialized = serde_json::to_value(ConnectivityResult {
            outcome: ConnectivityOutcome::AlreadyConnected,
            target: "192.0.2.10:5555".into(),
            message: "Device endpoint was already connected".into(),
        })
        .unwrap();
        assert_eq!(serialized["outcome"], "alreadyConnected");
        assert_eq!(serialized["target"], "192.0.2.10:5555");
        assert!(serialized.get("rawResponse").is_none());
    }

    #[test]
    fn validates_six_ascii_digits_preserving_leading_zeroes() {
        let request = validate_pairing_request("192.0.2.10", "38765", "001234".into()).unwrap();
        assert!(request.code.as_bytes() == b"001234");
        assert_eq!(request.endpoint.protocol_address(), "192.0.2.10:38765");
    }

    #[test]
    fn rejects_invalid_pairing_codes_without_echoing_them() {
        for code in [
            "",
            "12345",
            "1234567",
            "12a456",
            "12 456",
            "12\n456",
            "１２３４５６",
            "123:56",
        ] {
            let error = match validate_pairing_request("192.0.2.10", "38765", code.into()) {
                Err(error) => error,
                Ok(_) => panic!("invalid pairing code unexpectedly passed validation"),
            };
            assert!(code.is_empty() || !error.to_string().contains(code));
        }
        assert!(validate_pairing_request("192.0.2.10", "", "001234".into()).is_err());
        assert!(validate_pairing_request("192.0.2.10", "65536", "001234".into()).is_err());
        assert!(validate_pairing_request("bad/path", "38765", "001234".into()).is_err());
    }

    #[test]
    fn encodes_only_the_aosp_pair_service_and_preserves_leading_zeroes() {
        let frame = encode_pairing_request("192.0.2.10:38765", "001234".into()).unwrap();
        assert!(frame == b"0021host:pair:001234:192.0.2.10:38765");
        let ipv6 = encode_pairing_request("[2001:db8::10]:38765", "654321".into()).unwrap();
        assert!(ipv6.ends_with(b"host:pair:654321:[2001:db8::10]:38765"));
    }

    #[test]
    fn classifies_pairing_responses_without_exposing_server_text_or_code() {
        let target = "192.0.2.10:38765";
        let success = classify_pairing_response(
            target,
            true,
            b"Successfully paired to 192.0.2.10:38765 [guid=synthetic-guid]",
        );
        assert_eq!(success.outcome, ConnectivityOutcome::Paired);
        let serialized = serde_json::to_string(&success).unwrap();
        assert!(!serialized.contains("synthetic-guid"));
        assert!(!serialized.contains("001234"));

        assert_eq!(
            classify_pairing_response(target, true, b"Failed: unable to create pairing client.")
                .outcome,
            ConnectivityOutcome::PairingFailed
        );
        assert_eq!(
            classify_pairing_response(
                target,
                true,
                b"Failed: Wrong password or connection was dropped."
            )
            .outcome,
            ConnectivityOutcome::Unconfirmed
        );
        assert_eq!(
            classify_pairing_response(target, false, b"unknown host service").outcome,
            ConnectivityOutcome::ServiceUnsupported
        );
        assert_eq!(
            classify_pairing_response(target, true, b"unexpected response").outcome,
            ConnectivityOutcome::Unconfirmed
        );
        let code_bearing = classify_pairing_response(
            target,
            true,
            b"Failure detail included synthetic code 001234",
        );
        let sanitized = serde_json::to_string(&code_bearing).unwrap();
        assert!(!sanitized.contains("001234"));
        assert!(!sanitized.contains("Failure detail"));
    }

    #[test]
    fn pairing_timeout_distinguishes_pretransmission_from_uncertain_completion() {
        assert!(matches!(
            deadline_result_with("192.0.2.10:38765", false, "timeout"),
            Err(AdbError::Timeout)
        ));
        let result = deadline_result_with("192.0.2.10:38765", true, "timeout after send").unwrap();
        assert_eq!(result.outcome, ConnectivityOutcome::Unconfirmed);
        assert!(!result.message.contains("001234"));
    }

    #[tokio::test]
    async fn pairing_timeout_after_request_is_unconfirmed_without_retry() {
        use crate::adb::protocol::read_frame;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::{io::AsyncReadExt, sync::oneshot, time::timeout};

        let (mut client, mut mock) = tokio::io::duplex(256);
        let (sent, received) = oneshot::channel();
        let mock_server = tokio::spawn(async move {
            let request = read_frame(&mut mock).await.unwrap();
            assert!(request == b"host:pair:001234:192.0.2.10:38765");
            sent.send(()).unwrap();
            let mut next = [0u8; 1];
            assert_eq!(mock.read(&mut next).await.unwrap(), 0);
        });
        let attempted = Arc::new(AtomicBool::new(false));
        let operation_attempted = attempted.clone();
        let operation = tokio::spawn(async move {
            operation_attempted.store(true, Ordering::SeqCst);
            match timeout(
                Duration::from_millis(10),
                perform_pair_on_stream(&mut client, "192.0.2.10:38765", "001234".into()),
            )
            .await
            {
                Err(_) => deadline_result_with(
                    "192.0.2.10:38765",
                    operation_attempted.load(Ordering::SeqCst),
                    "Pairing may have completed",
                )
                .unwrap(),
                Ok(Ok(result)) => result,
                Ok(Err(error)) => panic!("unexpected synthetic pairing error: {error}"),
            }
        });
        received.await.unwrap();
        assert_eq!(
            operation.await.unwrap().outcome,
            ConnectivityOutcome::Unconfirmed
        );
        assert!(attempted.load(Ordering::SeqCst));
        mock_server.await.unwrap();
    }

    #[tokio::test]
    async fn pairing_mock_asserts_exact_request_and_returns_sanitized_success() {
        use crate::adb::protocol::{encode_frame, read_frame};
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

        let (mut client, mut mock) = duplex(256);
        let mock_server = tokio::spawn(async move {
            let received = read_frame(&mut mock).await.unwrap();
            assert!(received == b"host:pair:001234:[2001:db8::10]:38765");
            mock.write_all(b"OK").await.unwrap();
            mock.write_all(b"AY").await.unwrap();
            let payload =
                encode_frame(b"Successfully paired to [2001:db8::10]:38765 [guid=synthetic-guid]")
                    .unwrap();
            for part in payload.chunks(5) {
                mock.write_all(part).await.unwrap();
                tokio::task::yield_now().await;
            }
            let mut second_request = [0u8; 1];
            assert_eq!(mock.read(&mut second_request).await.unwrap(), 0);
        });
        let outcome = perform_pair_on_stream(&mut client, "[2001:db8::10]:38765", "001234".into())
            .await
            .unwrap();
        assert_eq!(outcome.outcome, ConnectivityOutcome::Paired);
        assert!(!outcome.message.contains("synthetic-guid"));
        drop(client);
        mock_server.await.unwrap();
    }

    #[tokio::test]
    async fn loopback_mock_accepts_exact_connect_request_and_response() {
        use crate::adb::protocol::{encode_frame, read_frame};
        use tokio::{io::AsyncWriteExt, net::TcpListener};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(
                read_frame(&mut stream).await.unwrap(),
                b"host:connect:192.0.2.10:5555"
            );
            stream.write_all(b"OKAY").await.unwrap();
            stream
                .write_all(&encode_frame(b"connected to 192.0.2.10:5555").unwrap())
                .await
                .unwrap();
        });
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let result = perform_on_stream(&mut stream, "192.0.2.10:5555", "connect", true)
            .await
            .unwrap();
        assert_eq!(result.outcome, ConnectivityOutcome::Connected);
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn synthetic_smart_socket_classifies_34_0_4_failure_without_exposing_server_text() {
        use crate::adb::protocol::{encode_frame, read_frame};
        use tokio::io::{AsyncWriteExt, duplex};

        let (mut client, mut mock) = duplex(256);
        let mock_server = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:connect:192.0.2.10:5555"
            );
            mock.write_all(b"OKAY").await.unwrap();
            mock.write_all(
                &encode_frame(b"failed to connect to '192.0.2.10:5555': Connection refused")
                    .unwrap(),
            )
            .await
            .unwrap();
        });

        let result = perform_on_stream(&mut client, "192.0.2.10:5555", "connect", true)
            .await
            .unwrap();
        assert_eq!(result.outcome, ConnectivityOutcome::ConnectionFailed);
        assert!(!result.message.contains("Connection refused"));
        mock_server.await.unwrap();
    }

    #[tokio::test]
    async fn smart_socket_connects_normalized_ipv4_hostname_and_bracketed_ipv6_targets() {
        use crate::adb::protocol::{encode_frame, read_frame};
        use tokio::io::{AsyncWriteExt, duplex};

        for (input_host, input_port, target) in [
            ("192.0.2.10", "05555", "192.0.2.10:5555"),
            ("Device.Example", "5555", "device.example:5555"),
            ("2001:0db8::10", "5555", "[2001:db8::10]:5555"),
        ] {
            let endpoint = DeviceEndpoint::parse(input_host, input_port).unwrap();
            assert_eq!(endpoint.protocol_address(), target);
            let (mut client, mut mock) = duplex(256);
            let expected_request = format!("host:connect:{target}").into_bytes();
            let expected_response = format!("already connected to {target}");
            let server = tokio::spawn(async move {
                assert_eq!(read_frame(&mut mock).await.unwrap(), expected_request);
                mock.write_all(b"OKAY").await.unwrap();
                mock.write_all(&encode_frame(expected_response.as_bytes()).unwrap())
                    .await
                    .unwrap();
            });

            let result = perform_on_stream(&mut client, target, "connect", true)
                .await
                .unwrap();
            assert_eq!(result.outcome, ConnectivityOutcome::AlreadyConnected);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn timeout_after_request_transmission_is_unconfirmed_and_not_retried() {
        use crate::adb::protocol::read_frame;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::{io::AsyncReadExt, sync::oneshot, time::timeout};

        let (mut client, mut mock) = tokio::io::duplex(128);
        let (sent, received) = oneshot::channel();
        let server = tokio::spawn(async move {
            assert_eq!(
                read_frame(&mut mock).await.unwrap(),
                b"host:connect:192.0.2.10:5555"
            );
            sent.send(()).unwrap();
            let mut never = [0u8; 1];
            let _ = mock.read(&mut never).await;
        });
        let attempted = Arc::new(AtomicBool::new(false));
        let operation_attempted = attempted.clone();
        let operation = tokio::spawn(async move {
            operation_attempted.store(true, Ordering::SeqCst);
            match timeout(
                Duration::from_millis(10),
                perform_on_stream(&mut client, "192.0.2.10:5555", "connect", true),
            )
            .await
            {
                Err(_) => deadline_result(
                    "192.0.2.10:5555",
                    operation_attempted.load(Ordering::SeqCst),
                )
                .unwrap(),
                Ok(Ok(result)) => result,
                Ok(Err(error)) => panic!("unexpected mock protocol error: {error}"),
            }
        });
        received.await.unwrap();
        assert_eq!(
            operation.await.unwrap().outcome,
            ConnectivityOutcome::Unconfirmed
        );
        assert!(attempted.load(Ordering::SeqCst));
        server.abort();
    }

    #[test]
    fn timeout_before_request_transmission_remains_a_timeout_error() {
        assert!(matches!(
            deadline_result("192.0.2.10:5555", false),
            Err(AdbError::Timeout)
        ));
    }

    #[tokio::test]
    async fn loopback_mock_targets_only_one_disconnect_and_rejects_unknown_target() {
        use crate::adb::protocol::{encode_frame, read_frame};
        use tokio::{io::AsyncWriteExt, net::TcpListener};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(
                read_frame(&mut stream).await.unwrap(),
                b"host:disconnect:[2001:db8::10]:5555"
            );
            stream.write_all(b"FAIL").await.unwrap();
            stream
                .write_all(&encode_frame(b"no such device [2001:db8::10]:5555").unwrap())
                .await
                .unwrap();
        });
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let result = perform_on_stream(&mut stream, "[2001:db8::10]:5555", "disconnect", false)
            .await
            .unwrap();
        assert_eq!(result.outcome, ConnectivityOutcome::NotConnected);
        mock.await.unwrap();
        assert!(DeviceEndpoint::from_serial("").is_err());
    }

    #[tokio::test]
    async fn tls_disconnect_request_preserves_the_exact_tracker_serial() {
        use crate::adb::protocol::{encode_frame, read_frame};
        use tokio::io::{AsyncWriteExt, duplex};

        for target in [
            "synthetic-device._adb-tls-connect._tcp",
            "synthetic-device._adb-tls-connect._tcp.",
        ] {
            let (mut client, mut mock) = duplex(256);
            let expected_request = format!("host:disconnect:{target}").into_bytes();
            let expected_response = format!("disconnected {target}");
            let server = tokio::spawn(async move {
                assert_eq!(read_frame(&mut mock).await.unwrap(), expected_request);
                mock.write_all(b"OKAY").await.unwrap();
                mock.write_all(&encode_frame(expected_response.as_bytes()).unwrap())
                    .await
                    .unwrap();
            });

            let result = perform_on_stream(&mut client, target, "disconnect", false)
                .await
                .unwrap();
            assert_eq!(result.outcome, ConnectivityOutcome::Disconnected);
            assert_eq!(result.target, target);
            server.await.unwrap();
        }
    }
}
