use serde::Serialize;
use std::future::Future;
use std::sync::Arc;
use tauri::State;

use crate::adb::{
    connectivity::{self, ConnectivityOperationGate, ConnectivityOutcome, ConnectivityResult},
    correlation::{self, CorrelationResult, DiscoverySubmissionDecision},
    error::AdbError,
    mdns,
    server::ServerSupervisor,
    supervisor::TrackerSupervisor,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DiscoveryConnectOutcome {
    Submitted,
    ExistingConnections,
    ServiceChanged,
    CorrelationUnavailable,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryConnectResult {
    pub outcome: DiscoveryConnectOutcome,
    pub correlation: CorrelationResult,
    pub connectivity: Option<ConnectivityResult>,
    pub message: String,
}

#[tauri::command]
pub async fn adb_connect_device(
    host: String,
    port: String,
    gate: State<'_, ConnectivityOperationGate>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> Result<ConnectivityResult, AdbError> {
    let _availability = server.admit().await?;
    let _operation = gate.acquire().await?;
    let result = connectivity::connect_device(&host, &port).await;
    if let Err(error) = &result {
        server.verify_after_error(error).await;
    }
    if result.as_ref().is_ok_and(|value| {
        value.outcome == crate::adb::connectivity::ConnectivityOutcome::Unconfirmed
    }) {
        server.check().await;
    }
    result
}

/// Revalidates a discovery-originated endpoint and current tracker relationship
/// under one existing server admission and connectivity mutation gate.
#[tauri::command]
pub async fn adb_connect_discovered_device(
    service_id: String,
    authorized_endpoint: String,
    gate: State<'_, ConnectivityOperationGate>,
    tracker: State<'_, Arc<TrackerSupervisor>>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> Result<DiscoveryConnectResult, AdbError> {
    let _availability = server.admit().await?;
    let _operation = gate.acquire().await?;
    let observation = match mdns::discover(server.inner().as_ref()).await {
        Ok(observation) => observation,
        Err(error) => {
            server.verify_after_error(&error).await;
            let reason = match error {
                AdbError::ServerUnavailable | AdbError::ConnectionFailed => {
                    crate::adb::correlation::CorrelationUnavailableReason::ServerNotCurrent
                }
                AdbError::Timeout => {
                    crate::adb::correlation::CorrelationUnavailableReason::StaleDiscovery
                }
                _ => {
                    crate::adb::correlation::CorrelationUnavailableReason::DiscoveryNotAuthoritative
                }
            };
            return Ok(DiscoveryConnectResult {
                outcome: DiscoveryConnectOutcome::CorrelationUnavailable,
                correlation: correlation::unavailable_result(reason),
                connectivity: None,
                message: "Discovery could not be revalidated. Choose the manual connection route to continue.".into(),
            });
        }
    };
    let current_server_context = server.correlation_context();
    let assessment = correlation::assess_discovery_submission(
        &observation,
        &service_id,
        &authorized_endpoint,
        current_server_context.as_ref(),
        &tracker.snapshot(),
        std::time::Instant::now(),
    );
    let result = execute_discovery_assessment(assessment, |host, port| async move {
        connectivity::connect_device(&host, &port.to_string()).await
    })
    .await;
    if let Err(error) = &result {
        server.verify_after_error(error).await;
    }
    let result = result?;
    if result
        .connectivity
        .as_ref()
        .is_some_and(|value| value.outcome == ConnectivityOutcome::Unconfirmed)
    {
        server.check().await;
    }
    Ok(result)
}

async fn execute_discovery_assessment<F, Fut>(
    assessment: crate::adb::correlation::DiscoverySubmissionAssessment,
    submit: F,
) -> Result<DiscoveryConnectResult, AdbError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = Result<ConnectivityResult, AdbError>>,
{
    let (outcome, message) = match assessment.decision {
        DiscoverySubmissionDecision::Existing => (
            DiscoveryConnectOutcome::ExistingConnections,
            "A matching connection is already present. Select it to open the existing device.",
        ),
        DiscoverySubmissionDecision::ServiceChanged => (
            DiscoveryConnectOutcome::ServiceChanged,
            "This advertised service or endpoint changed. Refresh nearby devices before continuing.",
        ),
        DiscoverySubmissionDecision::Unavailable => (
            DiscoveryConnectOutcome::CorrelationUnavailable,
            "The current server or tracker evidence is unavailable. Choose the manual connection route to continue.",
        ),
        DiscoverySubmissionDecision::Submit => {
            let endpoint = assessment
                .endpoint
                .as_deref()
                .and_then(|endpoint| {
                    crate::adb::device_endpoint::DeviceEndpoint::from_serial(endpoint).ok()
                })
                .ok_or_else(|| {
                    AdbError::InvalidConfiguration("Invalid discovered endpoint".into())
                })?;
            let connectivity = submit(endpoint.host().to_owned(), endpoint.port()).await?;
            return Ok(DiscoveryConnectResult {
                outcome: DiscoveryConnectOutcome::Submitted,
                correlation: assessment.correlation,
                connectivity: Some(connectivity),
                message: "The selected discovery endpoint was submitted for connection.".into(),
            });
        }
    };
    Ok(DiscoveryConnectResult {
        outcome,
        correlation: assessment.correlation,
        connectivity: None,
        message: message.into(),
    })
}

#[tauri::command]
pub async fn adb_disconnect_device(
    serial: String,
    transport_id: u32,
    gate: State<'_, ConnectivityOperationGate>,
    tracker: State<'_, Arc<TrackerSupervisor>>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> Result<ConnectivityResult, AdbError> {
    let _availability = server.admit().await?;
    let _operation = gate.acquire().await?;
    let result = connectivity::disconnect_device(&serial, transport_id, &tracker.snapshot()).await;
    if let Err(error) = &result {
        server.verify_after_error(error).await;
    }
    if result.as_ref().is_ok_and(|value| {
        value.outcome == crate::adb::connectivity::ConnectivityOutcome::Unconfirmed
    }) {
        server.check().await;
    }
    result
}

#[tauri::command]
pub async fn adb_pair_device(
    host: String,
    port: String,
    pairing_code: String,
    gate: State<'_, ConnectivityOperationGate>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> Result<ConnectivityResult, AdbError> {
    let _availability = server.admit().await?;
    let request = connectivity::validate_pairing_request(&host, &port, pairing_code)?;
    let _operation = gate.acquire().await?;
    let result = connectivity::pair_device(request).await;
    if let Err(error) = &result {
        server.verify_after_error(error).await;
    }
    if result.as_ref().is_ok_and(|value| {
        value.outcome == crate::adb::connectivity::ConnectivityOutcome::Unconfirmed
    }) {
        server.check().await;
    }
    result
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use crate::adb::correlation::{
        CorrelatedTransport, CorrelationOutcome, CorrelationUnavailableReason,
        DiscoverySubmissionAssessment, TransportUsability,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn assessment(decision: DiscoverySubmissionDecision) -> DiscoverySubmissionAssessment {
        let correlation = match decision {
            DiscoverySubmissionDecision::Unavailable => {
                correlation::unavailable_result(CorrelationUnavailableReason::TrackerNotCurrent)
            }
            DiscoverySubmissionDecision::Existing => CorrelationResult {
                outcome: CorrelationOutcome::OneMatch,
                unavailable_reason: None,
                matches: vec![CorrelatedTransport {
                    serial: "synthetic-device._adb-tls-connect._tcp".into(),
                    transport_id: 9,
                    continuity_id: None,
                    state: "device".into(),
                    usability: TransportUsability::Usable,
                }],
            },
            _ => CorrelationResult {
                outcome: CorrelationOutcome::NoVerifiedMatch,
                unavailable_reason: None,
                matches: Vec::new(),
            },
        };
        DiscoverySubmissionAssessment {
            decision,
            correlation,
            endpoint: (decision == DiscoverySubmissionDecision::Submit)
                .then(|| "192.0.2.10:37001".into()),
        }
    }

    #[tokio::test]
    async fn only_current_no_match_evidence_invokes_the_connect_operation() {
        for (decision, expected) in [
            (
                DiscoverySubmissionDecision::Existing,
                DiscoveryConnectOutcome::ExistingConnections,
            ),
            (
                DiscoverySubmissionDecision::ServiceChanged,
                DiscoveryConnectOutcome::ServiceChanged,
            ),
            (
                DiscoverySubmissionDecision::Unavailable,
                DiscoveryConnectOutcome::CorrelationUnavailable,
            ),
        ] {
            let calls = AtomicUsize::new(0);
            let result = execute_discovery_assessment(assessment(decision), |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                async {
                    Ok(ConnectivityResult {
                        outcome: ConnectivityOutcome::Connected,
                        target: "192.0.2.10:37001".into(),
                        message: "connected".into(),
                    })
                }
            })
            .await
            .unwrap();
            assert_eq!(result.outcome, expected);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }

        let calls = AtomicUsize::new(0);
        let result = execute_discovery_assessment(
            assessment(DiscoverySubmissionDecision::Submit),
            |host, port| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(host, "192.0.2.10");
                    assert_eq!(port, 37001);
                    Ok(ConnectivityResult {
                        outcome: ConnectivityOutcome::Connected,
                        target: format!("{host}:{port}"),
                        message: "connected".into(),
                    })
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(result.outcome, DiscoveryConnectOutcome::Submitted);
        assert_eq!(result.connectivity.unwrap().target, "192.0.2.10:37001");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
