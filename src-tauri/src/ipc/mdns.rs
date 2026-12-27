use crate::adb::{
    correlation::{self, ServiceCorrelation},
    error::AdbError,
    mdns::{self, MdnsSnapshot},
    server::{ServerContinuityContext, ServerSupervisor},
    supervisor::{TrackerSnapshot, TrackerStatus, TrackerSupervisor},
};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MdnsDiscoveryResponse {
    pub snapshot: MdnsSnapshot,
    pub correlations: Vec<ServiceCorrelation>,
    pub evidence: Option<MdnsCorrelationEvidence>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MdnsCorrelationEvidence {
    pub server_continuity_id: String,
    pub server_endpoint: String,
    pub tracker_continuity_id: String,
    /// Publication revision for provenance only; it is never an identity token.
    pub tracker_revision: u64,
    pub observed_at_unix_ms: u64,
}

fn correlation_evidence(
    observation: &mdns::MdnsObservation,
    current_server_context: Option<&ServerContinuityContext>,
    final_server_context: Option<&ServerContinuityContext>,
    tracker: &TrackerSnapshot,
) -> Option<MdnsCorrelationEvidence> {
    let context = current_server_context?;
    let context_stable = current_server_context == final_server_context
        && context == &observation.server_context
        && observation.server_context_current;
    (context_stable
        && tracker.status == TrackerStatus::Running
        && tracker.initialized
        && tracker.server_continuity_id == Some(context.continuity_generation.to_string())
        && tracker.server_endpoint.as_deref() == Some(context.endpoint.as_str()))
    .then(|| MdnsCorrelationEvidence {
        server_continuity_id: context.continuity_generation.to_string(),
        server_endpoint: context.endpoint.clone(),
        tracker_continuity_id: tracker.continuity_id.clone(),
        tracker_revision: tracker.revision,
        observed_at_unix_ms: observation.observed_at_unix_ms,
    })
}

#[tauri::command]
pub async fn adb_mdns_discover(
    server: tauri::State<'_, Arc<ServerSupervisor>>,
    tracker: tauri::State<'_, Arc<TrackerSupervisor>>,
) -> Result<MdnsDiscoveryResponse, AdbError> {
    let _availability = server.admit().await?;
    let result = match mdns::discover(server.inner().as_ref()).await {
        Ok(observation) => {
            let current_server_context = server.correlation_context();
            let tracker_snapshot = tracker.snapshot();
            let mut correlations = correlation::correlate_observation_services(
                &observation,
                current_server_context.as_ref(),
                &tracker_snapshot,
                std::time::Instant::now(),
            );
            let final_server_context = server.correlation_context();
            let context_stable = current_server_context == final_server_context
                && current_server_context.as_ref() == Some(&observation.server_context);
            if !context_stable {
                correlations = correlation::correlate_observation_services(
                    &observation,
                    None,
                    &tracker_snapshot,
                    std::time::Instant::now(),
                );
            }
            let evidence = correlation_evidence(
                &observation,
                current_server_context.as_ref(),
                final_server_context.as_ref(),
                &tracker_snapshot,
            );
            Ok(MdnsDiscoveryResponse {
                snapshot: observation.snapshot,
                correlations,
                evidence,
            })
        }
        Err(error) => Err(error),
    };
    if let Err(error) = &result {
        server.verify_after_error(error).await;
    }
    result
}

use std::sync::Arc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::{
        mdns::{MdnsAvailability, MdnsSnapshot},
        server::ServerContinuityContext,
    };
    use std::time::Instant;

    fn context(generation: u64) -> ServerContinuityContext {
        ServerContinuityContext {
            continuity_generation: generation,
            endpoint: "127.0.0.1:5037".into(),
        }
    }

    fn observation(context: &ServerContinuityContext) -> crate::adb::mdns::MdnsObservation {
        crate::adb::mdns::MdnsObservation {
            snapshot: MdnsSnapshot {
                availability: MdnsAvailability::Available,
                services: Vec::new(),
                skipped_records: 0,
            },
            server_context: context.clone(),
            observed_at: Instant::now(),
            observed_at_unix_ms: 1_700_000_000_000,
            server_context_current: true,
        }
    }

    #[test]
    fn response_evidence_serializes_exact_shared_context_and_tracker_watermark() {
        let server_context = context(4);
        let observation = observation(&server_context);
        let tracker = TrackerSnapshot {
            revision: 27,
            continuity_id: "9".into(),
            server_continuity_id: Some("4".into()),
            server_endpoint: Some(server_context.endpoint.clone()),
            status: TrackerStatus::Running,
            initialized: true,
            ..TrackerSnapshot::default()
        };
        let evidence = correlation_evidence(
            &observation,
            Some(&server_context),
            Some(&server_context),
            &tracker,
        )
        .expect("matching authoritative evidence is exposed");
        let serialized = serde_json::to_value(evidence).unwrap();
        assert_eq!(serialized["serverContinuityId"], "4");
        assert_eq!(serialized["serverEndpoint"], "127.0.0.1:5037");
        assert_eq!(serialized["trackerContinuityId"], "9");
        assert_eq!(serialized["trackerRevision"], 27);
        assert_eq!(serialized["observedAtUnixMs"], 1_700_000_000_000u64);

        let changed_server = context(5);
        assert!(
            correlation_evidence(
                &observation,
                Some(&server_context),
                Some(&changed_server),
                &tracker
            )
            .is_none()
        );
        let changed_tracker_context = TrackerSnapshot {
            server_endpoint: Some("127.0.0.1:5038".into()),
            ..tracker
        };
        assert!(
            correlation_evidence(
                &observation,
                Some(&server_context),
                Some(&server_context),
                &changed_tracker_context
            )
            .is_none()
        );
    }
}
