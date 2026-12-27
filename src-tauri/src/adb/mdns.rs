use std::collections::HashSet;
use std::future::Future;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::time::timeout;

use super::{
    device_endpoint::DeviceEndpoint,
    error::AdbError,
    protocol::{read_status_frame, write_request},
    server::{self, ServerContinuityContext, ServerSupervisor},
};

const MDNS_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_INSTANCE_LENGTH: usize = 255;
const MAX_SERVICE_TYPE_LENGTH: usize = 128;
const MAX_ENDPOINT_LENGTH: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MdnsAvailability {
    Available,
    /// The check service succeeded but did not report a recognized backend status.
    Indeterminate,
    Unsupported,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MdnsAction {
    Connect,
    Pair,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MdnsService {
    /// Stable identity includes instance, exact service type and endpoint.
    pub id: String,
    pub instance_name: String,
    pub service_type: String,
    /// Original server value, retained for safe display when it cannot be used.
    pub advertised_endpoint: String,
    /// Canonical validated endpoint. Present only when safely actionable.
    pub endpoint: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub action: Option<MdnsAction>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MdnsSnapshot {
    pub availability: MdnsAvailability,
    pub services: Vec<MdnsService>,
    pub skipped_records: usize,
}

/// A single discovery result paired with the server epoch that produced it.
/// This evidence stays backend-only and is intended for immediate correlation.
#[derive(Debug, Clone)]
pub(crate) struct MdnsObservation {
    pub(crate) snapshot: MdnsSnapshot,
    pub(crate) server_context: ServerContinuityContext,
    pub(crate) observed_at: Instant,
    pub(crate) observed_at_unix_ms: u64,
    pub(crate) server_context_current: bool,
}

pub async fn discover(supervisor: &ServerSupervisor) -> Result<MdnsObservation, AdbError> {
    let server_context = supervisor
        .correlation_context()
        .ok_or(AdbError::ServerUnavailable)?;
    let endpoint = server::resolve_endpoint()?;
    if endpoint.display() != server_context.endpoint {
        return Err(AdbError::ServerUnavailable);
    }
    let snapshot = timeout(
        MDNS_TIMEOUT,
        discover_with_connector(|| server::connect(&endpoint)),
    )
    .await
    .map_err(|_| AdbError::Timeout)??;
    let server_context_current = supervisor.correlation_context().as_ref() == Some(&server_context);
    Ok(MdnsObservation {
        snapshot,
        server_context,
        observed_at: Instant::now(),
        observed_at_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64,
        server_context_current,
    })
}

async fn discover_with_connector<S, C, F>(mut connect: C) -> Result<MdnsSnapshot, AdbError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    C: FnMut() -> F,
    F: Future<Output = Result<S, AdbError>>,
{
    let mut check_stream = connect().await?;
    let check = request_text(&mut check_stream, "host:mdns:check").await?;
    drop(check_stream);
    if matches!(check, TextResponse::Unsupported) {
        return Ok(MdnsSnapshot {
            availability: MdnsAvailability::Unsupported,
            services: Vec::new(),
            skipped_records: 0,
        });
    }
    let TextResponse::Payload(check_payload) = check else {
        unreachable!();
    };
    let availability = classify_check(&check_payload)?;
    let mut services_stream = connect().await?;
    let services_response = request_text(&mut services_stream, "host:mdns:services").await?;
    let payload = match services_response {
        TextResponse::Payload(payload) => payload,
        TextResponse::Unsupported => {
            return Ok(MdnsSnapshot {
                availability: MdnsAvailability::Unsupported,
                services: Vec::new(),
                skipped_records: 0,
            });
        }
    };
    let (services, skipped_records) = parse_services_response(&payload)?;
    Ok(MdnsSnapshot {
        availability,
        services,
        skipped_records,
    })
}

enum TextResponse {
    Payload(Vec<u8>),
    Unsupported,
}

async fn request_text<S>(stream: &mut S, service: &str) -> Result<TextResponse, AdbError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    write_request(stream, service).await?;
    let (okay, payload) = read_status_frame(stream).await?;
    if okay {
        Ok(TextResponse::Payload(payload))
    } else if is_unknown_service(&payload) {
        Ok(TextResponse::Unsupported)
    } else {
        // The error body belongs to the server and is intentionally discarded.
        Err(AdbError::ServiceRejected)
    }
}

fn is_unknown_service(payload: &[u8]) -> bool {
    payload.starts_with(b"unknown host service")
}

fn classify_check(payload: &[u8]) -> Result<MdnsAvailability, AdbError> {
    if payload.is_empty() {
        return Ok(MdnsAvailability::Indeterminate);
    }
    let text = std::str::from_utf8(payload)
        .map_err(|_| AdbError::InvalidResponse("Invalid mDNS status response".into()))?;
    if text.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(AdbError::InvalidResponse(
            "Invalid mDNS status response".into(),
        ));
    }
    if let Some(backend) = text
        .strip_prefix("mdns daemon version [")
        .and_then(|value| value.strip_suffix(']'))
        && (backend == "Openscreen discovery 0.0.0"
            || backend == "adb discovery 0.0.0"
            || (!backend.is_empty()
                && backend.len() <= 10
                && backend.bytes().all(|byte| byte.is_ascii_digit())))
    {
        return Ok(MdnsAvailability::Available);
    }
    if text == "ERROR: mdns discovery disabled" || text == "ERROR: mdns daemon unavailable" {
        return Ok(MdnsAvailability::Unavailable);
    }
    Err(AdbError::InvalidResponse(
        "Unrecognized mDNS status response".into(),
    ))
}

fn parse_services_response(payload: &[u8]) -> Result<(Vec<MdnsService>, usize), AdbError> {
    let text = std::str::from_utf8(payload)
        .map_err(|_| AdbError::InvalidResponse("Invalid mDNS services response".into()))?;
    if text
        .bytes()
        .any(|byte| byte.is_ascii_control() && !matches!(byte, b'\n' | b'\r' | b'\t'))
    {
        return Err(AdbError::InvalidResponse(
            "Invalid mDNS services response".into(),
        ));
    }
    let mut services = Vec::new();
    let mut identities = HashSet::new();
    let mut skipped = 0;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if line == "List of discovered mdns services" {
            continue;
        }
        match parse_service_line(line) {
            Some(service) => {
                if identities.insert(service.id.clone()) {
                    services.push(service);
                }
            }
            None => skipped += 1,
        }
    }
    if skipped > 0 && services.is_empty() {
        return Err(AdbError::InvalidResponse(
            "No valid mDNS service records were returned".into(),
        ));
    }
    Ok((services, skipped))
}

fn parse_service_line(line: &str) -> Option<MdnsService> {
    let fields = if line.contains('\t') {
        let mut parts = line.splitn(3, '\t');
        [parts.next()?, parts.next()?, parts.next()?]
    } else {
        let parts = line.split_whitespace().collect::<Vec<_>>();
        if parts.len() != 3 {
            return None;
        }
        [parts[0], parts[1], parts[2]]
    };
    let instance_name = fields[0].trim();
    let service_type = fields[1].trim();
    let advertised_endpoint = fields[2].trim();
    if instance_name.is_empty()
        || instance_name.len() > MAX_INSTANCE_LENGTH
        || service_type.is_empty()
        || service_type.len() > MAX_SERVICE_TYPE_LENGTH
        || advertised_endpoint.is_empty()
        || advertised_endpoint.len() > MAX_ENDPOINT_LENGTH
        || instance_name.bytes().any(|byte| byte.is_ascii_control())
        || service_type
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        || advertised_endpoint
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return None;
    }
    let (host, port, endpoint) = parse_actionable_endpoint(advertised_endpoint);
    let action = match service_type {
        "_adb._tcp" | "_adb-tls-connect._tcp" if endpoint.is_some() => Some(MdnsAction::Connect),
        "_adb-tls-pairing._tcp" if endpoint.is_some() => Some(MdnsAction::Pair),
        _ => None,
    };
    let id = format!("{instance_name}\0{service_type}\0{advertised_endpoint}");
    Some(MdnsService {
        id,
        instance_name: instance_name.to_string(),
        service_type: service_type.to_string(),
        advertised_endpoint: advertised_endpoint.to_string(),
        endpoint,
        host,
        port,
        action,
    })
}

pub(crate) fn parse_actionable_endpoint(
    value: &str,
) -> (Option<String>, Option<u16>, Option<String>) {
    let (host, port, was_bracketed) = if let Some(bracketed) = value.strip_prefix('[') {
        let Some((host, port)) = bracketed.split_once("]:") else {
            return (None, None, None);
        };
        if host.contains(']') {
            return (None, None, None);
        }
        (host, port, true)
    } else {
        let Some((host, port)) = value.rsplit_once(':') else {
            return (None, None, None);
        };
        (host, port, false)
    };
    if was_bracketed && !host.parse::<std::net::Ipv6Addr>().is_ok() {
        return (None, None, None);
    }
    let port_num = match port.parse::<u16>() {
        Ok(port) if port != 0 => port,
        _ => return (None, None, None),
    };
    let Ok(endpoint) = DeviceEndpoint::parse(host, port) else {
        return (None, None, None);
    };
    let normalized = endpoint.protocol_address();
    let normalized_host = normalized
        .strip_prefix('[')
        .and_then(|value| value.split_once("]:").map(|pair| pair.0.to_string()))
        .or_else(|| normalized.rsplit_once(':').map(|pair| pair.0.to_string()));
    (normalized_host, Some(port_num), Some(normalized))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::protocol::{encode_frame, read_frame};
    use crate::adb::{connectivity::ConnectivityOperationGate, runtime::RuntimeManager};
    use std::{cell::Cell, collections::VecDeque, future::ready};
    use tokio::io::{AsyncWriteExt, duplex};

    struct TestEndpointEnvironment {
        old_socket: Option<std::ffi::OsString>,
        old_address: Option<std::ffi::OsString>,
        old_port: Option<std::ffi::OsString>,
    }

    impl TestEndpointEnvironment {
        fn install() -> Self {
            let old_socket = std::env::var_os("ADB_SERVER_SOCKET");
            let old_address = std::env::var_os("ANDROID_ADB_SERVER_ADDRESS");
            let old_port = std::env::var_os("ANDROID_ADB_SERVER_PORT");
            // SAFETY: this is a serial synthetic unit test and restores the exact
            // prior process endpoint in Drop. It does not open a network socket.
            unsafe {
                std::env::set_var("ADB_SERVER_SOCKET", "tcp:127.0.0.1:5037");
                std::env::remove_var("ANDROID_ADB_SERVER_ADDRESS");
                std::env::remove_var("ANDROID_ADB_SERVER_PORT");
            }
            Self {
                old_socket,
                old_address,
                old_port,
            }
        }
    }

    impl Drop for TestEndpointEnvironment {
        fn drop(&mut self) {
            // SAFETY: restore the exact endpoint values installed by this fixture.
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

    fn percentile(sorted: &[u128], fraction: f64) -> u128 {
        sorted[((sorted.len() - 1) as f64 * fraction).round() as usize]
    }

    /// Runs the production mDNS request/parser and production admission/gate
    /// owners over Tokio in-memory protocol streams. The fixture excludes TCP
    /// connect and external server scheduling; it isolates response delay and
    /// Workbench-side ownership without requiring loopback socket permissions.
    /// Run with `cargo test --locked --offline --manifest-path src-tauri/Cargo.toml
    /// adb::mdns::tests::benchmark_discovery_gate_hold -- --ignored --nocapture
    /// --test-threads=1`.
    #[tokio::test]
    #[ignore = "controlled synthetic timing benchmark; run explicitly with --ignored --nocapture"]
    async fn benchmark_discovery_gate_hold() {
        use std::{sync::Arc, time::Instant};
        use tokio::time::sleep;

        const WARMUP: usize = 3;
        const SAMPLES: usize = 31;
        let _environment = TestEndpointEnvironment::install();
        let server = Arc::new(ServerSupervisor::new(Arc::new(RuntimeManager::default())));
        server.mark_test_running();
        let gate = ConnectivityOperationGate::default();
        let mut observations = Vec::new();

        for response_delay_ms in [0_u64, 2, 15] {
            let mut total_us = Vec::with_capacity(SAMPLES);
            let mut admission_us = Vec::with_capacity(SAMPLES);
            let mut gate_acquire_us = Vec::with_capacity(SAMPLES);
            let mut discovery_us = Vec::with_capacity(SAMPLES);
            let mut gate_hold_us = Vec::with_capacity(SAMPLES);
            let mut contention_batch_us = None;
            for iteration in 0..WARMUP + SAMPLES + 1 {
                let (check_client, mut check_server) = duplex(2048);
                let (services_client, mut services_server) = duplex(2048);
                let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                let check_task = tokio::spawn(async move {
                    assert_eq!(
                        read_frame(&mut check_server).await.unwrap(),
                        b"host:mdns:check"
                    );
                    check_server
                        .write_all(&status_response(b"OKAY", b"mdns daemon version [5]"))
                        .await
                        .unwrap();
                });
                let services_task = tokio::spawn(async move {
                    assert_eq!(
                        read_frame(&mut services_server).await.unwrap(),
                        b"host:mdns:services"
                    );
                    let _ = entered_tx.send(());
                    release_rx.await.unwrap();
                    if response_delay_ms != 0 {
                        sleep(Duration::from_millis(response_delay_ms)).await;
                    }
                    services_server
                        .write_all(&status_response(b"OKAY", b""))
                        .await
                        .unwrap();
                });

                let started = Instant::now();
                let mut client_streams = VecDeque::from([check_client, services_client]);
                let discovery = async {
                    let admission_started = Instant::now();
                    let _availability = server.admit().await.unwrap();
                    let admission_elapsed = admission_started.elapsed().as_micros();
                    let gate_started = Instant::now();
                    let _operation = gate.acquire().await.unwrap();
                    let gate_acquire_elapsed = gate_started.elapsed().as_micros();
                    let gate_hold_started = Instant::now();
                    let discovery_started = Instant::now();
                    let observation = discover_with_connector(|| {
                        ready(
                            client_streams
                                .pop_front()
                                .ok_or(AdbError::ServerUnavailable),
                        )
                    })
                    .await;
                    (
                        observation,
                        admission_elapsed,
                        gate_acquire_elapsed,
                        discovery_started.elapsed().as_micros(),
                        gate_hold_started.elapsed().as_micros(),
                    )
                };
                tokio::pin!(discovery);
                tokio::select! {
                    result = &mut discovery => panic!("discovery returned before controlled response: {result:?}"),
                    entered = entered_rx => {
                        entered.unwrap();
                        if iteration == WARMUP {
                            let _other_admission = server.admit().await.unwrap();
                            let attempt_started = Instant::now();
                            let mut contenders = tokio::task::JoinSet::new();
                            for _ in 0..8 {
                                let contender_gate = gate.clone();
                                contenders.spawn(async move { contender_gate.acquire().await });
                            }
                            let mut rejected = 0;
                            while let Some(result) = contenders.join_next().await {
                                assert!(matches!(result.unwrap(), Err(AdbError::InvalidConfiguration(message)) if message == "Another connectivity operation is in progress"));
                                rejected += 1;
                            }
                            assert_eq!(rejected, 8);
                            contention_batch_us = Some(attempt_started.elapsed().as_micros());
                        }
                        release_tx.send(()).unwrap();
                        let (result, admission, gate_acquire, discovery, gate_hold) =
                            discovery.await;
                        result.unwrap();
                        if iteration > WARMUP {
                            admission_us.push(admission);
                            gate_acquire_us.push(gate_acquire);
                            discovery_us.push(discovery);
                            gate_hold_us.push(gate_hold);
                        }
                    }
                }
                check_task.await.unwrap();
                services_task.await.unwrap();
                if iteration > WARMUP {
                    total_us.push(started.elapsed().as_micros());
                }
            }
            total_us.sort_unstable();
            admission_us.sort_unstable();
            gate_acquire_us.sort_unstable();
            discovery_us.sort_unstable();
            gate_hold_us.sort_unstable();
            observations.push((
                response_delay_ms,
                total_us,
                admission_us,
                gate_acquire_us,
                discovery_us,
                gate_hold_us,
                contention_batch_us,
            ));
        }

        for (delay, total, admission, gate_acquire, discovery, gate_hold, contention_batch) in
            observations
        {
            eprintln!(
                "AUD-04 in-memory delay={delay}ms n={}; total_us={}/{}/{}/{}; admission_median_us={}; gate_acquire_median_us={}; discovery_median_us={}; gate_hold_median_us={}; eight_competing_gate_attempts_us={contention_batch:?}",
                total.len(),
                total[0],
                percentile(&total, 0.5),
                percentile(&total, 0.95),
                total[total.len() - 1],
                percentile(&admission, 0.5),
                percentile(&gate_acquire, 0.5),
                percentile(&discovery, 0.5),
                percentile(&gate_hold, 0.5)
            );
        }
    }

    fn status_response(status: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut response = status.to_vec();
        response.extend(encode_frame(payload).unwrap());
        response
    }

    /// Opt-in parser scaling benchmark using the production mDNS record parser.
    /// Run with `cargo test --release --locked --offline --manifest-path src-tauri/Cargo.toml adb::mdns::tests::benchmark_mdns_service_parser -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "opt-in synthetic mDNS parser benchmark"]
    fn benchmark_mdns_service_parser() {
        use std::time::Instant;

        const WARMUPS: usize = 2;
        const SAMPLES: usize = 31;
        let mut maximum_payload = Vec::from(&b"List of discovered mdns services\n"[..]);
        let mut service_index = 0usize;
        while maximum_payload.len() + 80 < crate::adb::protocol::MAX_FRAME_LENGTH {
            let line = format!(
                "service-{service_index}\t_adb._tcp\t198.51.100.1:{}\n",
                10_000 + service_index
            );
            if maximum_payload.len() + line.len() + 600 > crate::adb::protocol::MAX_FRAME_LENGTH {
                break;
            }
            maximum_payload.extend_from_slice(line.as_bytes());
            service_index += 1;
        }
        let long_record = format!("stress-endpoint\t_adb._tcp\t{}\n", "x".repeat(512));
        maximum_payload.extend_from_slice(long_record.as_bytes());
        maximum_payload.resize(crate::adb::protocol::MAX_FRAME_LENGTH, b'\n');
        let inputs = [
            ("empty", Vec::new(), 0usize),
            (
                "ordinary-16",
                (0..16)
                    .map(|index| {
                        format!(
                            "service-{index}\t_adb._tcp\t198.51.100.1:{}\n",
                            10_000 + index
                        )
                    })
                    .collect::<String>()
                    .into_bytes(),
                16,
            ),
            (
                "ordinary-64",
                (0..64)
                    .map(|index| {
                        format!(
                            "service-{index}\t_adb._tcp\t198.51.100.1:{}\n",
                            10_000 + index
                        )
                    })
                    .collect::<String>()
                    .into_bytes(),
                64,
            ),
            ("max-frame", maximum_payload, service_index + 1),
        ];

        for (name, payload, expected_services) in inputs {
            let mut timings = Vec::with_capacity(SAMPLES);
            for sample in 0..WARMUPS + SAMPLES {
                let started = Instant::now();
                let parsed = parse_services_response(&payload).unwrap();
                let elapsed = started.elapsed();
                assert_eq!(parsed.0.len(), expected_services);
                if sample >= WARMUPS {
                    timings.push(elapsed.as_micros());
                }
                std::hint::black_box(parsed);
            }
            timings.sort_unstable();
            eprintln!(
                "mdns_parse workload={name} payload_bytes={} services={expected_services} warmups={WARMUPS} samples={SAMPLES} median_us={} p95_us={} min_us={} max_us={}",
                payload.len(),
                timings[SAMPLES / 2],
                timings[((SAMPLES - 1) as f64 * 0.95).round() as usize],
                timings[0],
                timings[SAMPLES - 1]
            );
        }
    }

    async fn run_discovery_fixture(
        check_response: Vec<u8>,
        services_response: Option<Vec<u8>>,
    ) -> (Result<MdnsSnapshot, AdbError>, Vec<Vec<u8>>, usize) {
        let (check_client, mut check_server) = duplex(2048);
        let check_task = tokio::spawn(async move {
            let request = read_frame(&mut check_server).await.unwrap();
            check_server.write_all(&check_response).await.unwrap();
            request
        });

        let mut client_streams = VecDeque::from([check_client]);
        let services_task = if let Some(response) = services_response {
            let (services_client, mut services_server) = duplex(2048);
            client_streams.push_back(services_client);
            Some(tokio::spawn(async move {
                let request = read_frame(&mut services_server).await.unwrap();
                services_server.write_all(&response).await.unwrap();
                request
            }))
        } else {
            None
        };

        let connection_count = Cell::new(0);
        let result = discover_with_connector(|| {
            connection_count.set(connection_count.get() + 1);
            ready(
                client_streams
                    .pop_front()
                    .ok_or(AdbError::ServerUnavailable),
            )
        })
        .await;

        let mut requests = vec![check_task.await.unwrap()];
        if let Some(task) = services_task {
            requests.push(task.await.unwrap());
        }
        (result, requests, connection_count.get())
    }

    #[test]
    fn classifies_mdns_check_without_using_empty_results_as_unsupported() {
        assert_eq!(
            classify_check(b"mdns daemon version [Openscreen discovery 0.0.0]").unwrap(),
            MdnsAvailability::Available
        );
        assert_eq!(
            classify_check(b"mdns daemon version [5]").unwrap(),
            MdnsAvailability::Available
        );
        assert_eq!(
            classify_check(b"ERROR: mdns daemon unavailable").unwrap(),
            MdnsAvailability::Unavailable
        );
        assert_eq!(
            classify_check(b"").unwrap(),
            MdnsAvailability::Indeterminate
        );
        assert!(classify_check(b"unexpected").is_err());
        assert_eq!(parse_services_response(b"").unwrap().0.len(), 0);
    }

    #[tokio::test]
    async fn accepts_modern_libadbmdns_status_with_empty_service_list() {
        const MODERN_STATUS: &[u8] = b"mdns daemon version [adb discovery 0.0.0]";
        assert_eq!(MODERN_STATUS.len(), 41);
        assert_eq!(
            classify_check(MODERN_STATUS).unwrap(),
            MdnsAvailability::Available
        );

        let (result, requests, connections) = run_discovery_fixture(
            status_response(b"OKAY", MODERN_STATUS),
            Some(status_response(b"OKAY", b"")),
        )
        .await;

        let snapshot = result.unwrap();
        assert_eq!(snapshot.availability, MdnsAvailability::Available);
        assert!(snapshot.services.is_empty());
        assert_eq!(
            requests,
            [b"host:mdns:check".to_vec(), b"host:mdns:services".to_vec()]
        );
        assert_eq!(connections, 2);
    }

    #[tokio::test]
    async fn empty_status_requests_service_snapshot_and_accepts_empty_list() {
        let (result, requests, connections) = run_discovery_fixture(
            status_response(b"OKAY", b""),
            Some(status_response(b"OKAY", b"")),
        )
        .await;

        let snapshot = result.unwrap();
        assert_eq!(snapshot.availability, MdnsAvailability::Indeterminate);
        assert!(snapshot.services.is_empty());
        assert_eq!(
            requests,
            [b"host:mdns:check".to_vec(), b"host:mdns:services".to_vec()]
        );
        assert_eq!(connections, 2);
    }

    #[tokio::test]
    async fn empty_status_preserves_a_valid_populated_service_snapshot() {
        let services = b"tablet._adb._tcp\t_adb._tcp\t192.0.2.10:5555\n";
        let (result, requests, connections) = run_discovery_fixture(
            status_response(b"OKAY", b""),
            Some(status_response(b"OKAY", services)),
        )
        .await;

        let snapshot = result.unwrap();
        assert_eq!(snapshot.availability, MdnsAvailability::Indeterminate);
        assert_eq!(snapshot.services.len(), 1);
        assert_eq!(
            snapshot.services[0].endpoint.as_deref(),
            Some("192.0.2.10:5555")
        );
        assert_eq!(
            requests,
            [b"host:mdns:check".to_vec(), b"host:mdns:services".to_vec()]
        );
        assert_eq!(connections, 2);
    }

    #[tokio::test]
    async fn recognized_available_status_accepts_empty_and_populated_service_lists() {
        let check = status_response(b"OKAY", b"mdns daemon version [5]");
        for services in [
            b"".as_slice(),
            b"tablet\t_adb._tcp\t192.0.2.10:5555\n".as_slice(),
        ] {
            let (result, requests, connections) =
                run_discovery_fixture(check.clone(), Some(status_response(b"OKAY", services)))
                    .await;
            let snapshot = result.unwrap();
            assert_eq!(snapshot.availability, MdnsAvailability::Available);
            assert_eq!(snapshot.services.len(), usize::from(!services.is_empty()));
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0], b"host:mdns:check");
            assert_eq!(requests[1], b"host:mdns:services");
            assert_eq!(connections, 2);
        }
    }

    #[tokio::test]
    async fn explicit_disabled_and_unavailable_statuses_still_return_service_results() {
        for status_text in [
            b"ERROR: mdns discovery disabled".as_slice(),
            b"ERROR: mdns daemon unavailable".as_slice(),
        ] {
            let services = b"tablet\t_adb._tcp\t192.0.2.10:5555\n";
            let (result, requests, connections) = run_discovery_fixture(
                status_response(b"OKAY", status_text),
                Some(status_response(b"OKAY", services)),
            )
            .await;
            let snapshot = result.unwrap();
            assert_eq!(snapshot.availability, MdnsAvailability::Unavailable);
            assert_eq!(snapshot.services.len(), 1);
            assert_eq!(requests.len(), 2);
            assert_eq!(connections, 2);
        }
    }

    #[tokio::test]
    async fn unsupported_check_and_service_responses_remain_explicit() {
        let (check_result, check_requests, check_connections) =
            run_discovery_fixture(status_response(b"FAIL", b"unknown host service"), None).await;
        assert_eq!(
            check_result.unwrap().availability,
            MdnsAvailability::Unsupported
        );
        assert_eq!(check_requests, [b"host:mdns:check".to_vec()]);
        assert_eq!(check_connections, 1);

        let (services_result, services_requests, services_connections) = run_discovery_fixture(
            status_response(b"OKAY", b""),
            Some(status_response(b"FAIL", b"unknown host service")),
        )
        .await;
        assert_eq!(
            services_result.unwrap().availability,
            MdnsAvailability::Unsupported
        );
        assert_eq!(services_requests.len(), 2);
        assert_eq!(services_connections, 2);
    }

    #[tokio::test]
    async fn empty_status_does_not_hide_rejected_or_malformed_service_responses() {
        let (rejected, rejected_requests, rejected_connections) = run_discovery_fixture(
            status_response(b"OKAY", b""),
            Some(status_response(b"FAIL", b"permission denied")),
        )
        .await;
        assert!(matches!(rejected, Err(AdbError::ServiceRejected)));
        assert_eq!(rejected_requests.len(), 2);
        assert_eq!(rejected_connections, 2);

        let (malformed, malformed_requests, malformed_connections) =
            run_discovery_fixture(status_response(b"OKAY", b""), Some(b"OKAYzzzz".to_vec())).await;
        assert!(matches!(malformed, Err(AdbError::InvalidResponse(_))));
        assert_eq!(malformed_requests.len(), 2);
        assert_eq!(malformed_connections, 2);
    }

    #[tokio::test]
    async fn unknown_nonempty_status_is_rejected_before_listing_request() {
        let (result, requests, connections) =
            run_discovery_fixture(status_response(b"OKAY", b"backend maybe available"), None).await;

        assert!(matches!(result, Err(AdbError::InvalidResponse(_))));
        assert_eq!(requests, [b"host:mdns:check".to_vec()]);
        assert_eq!(connections, 1);
    }

    #[tokio::test]
    async fn malformed_check_status_and_payload_remain_errors() {
        let (bad_status, status_requests, status_connections) =
            run_discovery_fixture(b"NOPE0000".to_vec(), None).await;
        assert!(matches!(bad_status, Err(AdbError::InvalidResponse(_))));
        assert_eq!(status_requests, [b"host:mdns:check".to_vec()]);
        assert_eq!(status_connections, 1);

        let (bad_payload, payload_requests, payload_connections) = run_discovery_fixture(
            status_response(b"OKAY", b""),
            Some(status_response(b"OKAY", b"\xff")),
        )
        .await;
        assert!(matches!(bad_payload, Err(AdbError::InvalidResponse(_))));
        assert_eq!(payload_requests.len(), 2);
        assert_eq!(payload_connections, 2);
    }

    #[test]
    fn parses_supported_and_unknown_records_as_typed_services() {
        let payload = b"List of discovered mdns services\n\
            adb-one\t_adb._tcp\t192.0.2.10:5555\n\
            adb-two\t_adb-tls-pairing._tcp\t[2001:db8::10]:43421\n\
            adb-three\t_adb-tls-connect._tcp\tdebug.example:37123\n\
            unknown\t_other._tcp\t192.0.2.11:9000\n";
        let (services, skipped) = parse_services_response(payload).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(services.len(), 4);
        assert_eq!(services[0].action, Some(MdnsAction::Connect));
        assert_eq!(services[1].action, Some(MdnsAction::Pair));
        assert_eq!(
            services[1].endpoint.as_deref(),
            Some("[2001:db8::10]:43421")
        );
        assert_eq!(services[2].host.as_deref(), Some("debug.example"));
        assert_eq!(services[3].action, None);
    }

    #[test]
    fn deduplicates_equal_records_but_keeps_different_types_and_endpoints() {
        let payload = b"dev\t_adb._tcp\t192.0.2.10:5555\n\
            dev\t_adb._tcp\t192.0.2.10:5555\n\
            dev\t_adb-tls-connect._tcp\t192.0.2.10:5555\n\
            dev\t_adb._tcp\t192.0.2.10:5556\n";
        let (services, skipped) = parse_services_response(payload).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(services.len(), 3);
        assert_ne!(services[0].id, services[1].id);
        assert_ne!(services[0].id, services[2].id);
    }

    #[test]
    fn scoped_ipv6_and_invalid_ports_are_visible_but_not_actionable() {
        let (services, _) = parse_services_response(
            b"scoped\t_adb-tls-connect._tcp\t[fe80::1%en0]:5555\n\
              bad-port\t_adb._tcp\t192.0.2.10:0\n\
              invalid-brackets\t_adb._tcp\t[192.0.2.10]:5555\n",
        )
        .unwrap();
        assert!(services.iter().all(|service| service.action.is_none()));
        assert!(services.iter().all(|service| service.endpoint.is_none()));
        assert_eq!(services[0].advertised_endpoint, "[fe80::1%en0]:5555");
    }

    #[test]
    fn counts_partial_rows_and_rejects_entirely_malformed_payloads() {
        let (services, skipped) =
            parse_services_response(b"valid\t_adb._tcp\t192.0.2.10:5555\nmalformed row\n").unwrap();
        assert_eq!(services.len(), 1);
        assert_eq!(skipped, 1);
        assert!(parse_services_response(b"malformed row\n").is_err());
        assert!(parse_services_response(b"valid\0row").is_err());
        assert!(parse_services_response(b"\xff").is_err());
    }

    #[test]
    fn result_contract_is_typed_and_does_not_include_raw_server_text() {
        let value = serde_json::to_value(MdnsSnapshot {
            availability: MdnsAvailability::Unsupported,
            services: vec![],
            skipped_records: 0,
        })
        .unwrap();
        assert_eq!(value["availability"], "unsupported");
        assert!(value.get("rawResponse").is_none());
        assert!(is_unknown_service(
            b"unknown host service 'host:mdns:services'"
        ));
    }

    #[tokio::test]
    async fn sends_exact_read_only_service_and_reads_fragmented_response() {
        let (mut client, mut mock) = duplex(512);
        let mock_task = tokio::spawn(async move {
            assert_eq!(read_frame(&mut mock).await.unwrap(), b"host:mdns:services");
            for chunk in [b"OK".as_slice(), b"AY00", b"04", b"done"] {
                mock.write_all(chunk).await.unwrap();
            }
            mock.shutdown().await.unwrap();
        });
        match request_text(&mut client, "host:mdns:services")
            .await
            .unwrap()
        {
            TextResponse::Payload(payload) => assert_eq!(payload, b"done"),
            TextResponse::Unsupported => panic!("synthetic service unexpectedly unsupported"),
        }
        mock_task.await.unwrap();
    }

    #[tokio::test]
    async fn recognizes_unknown_service_without_returning_server_text() {
        let (mut client, mut mock) = duplex(128);
        let mock_task = tokio::spawn(async move {
            assert_eq!(read_frame(&mut mock).await.unwrap(), b"host:mdns:check");
            mock.write_all(b"FAIL0014unknown host service")
                .await
                .unwrap();
        });
        assert!(matches!(
            request_text(&mut client, "host:mdns:check").await.unwrap(),
            TextResponse::Unsupported
        ));
        mock_task.await.unwrap();
    }
}
