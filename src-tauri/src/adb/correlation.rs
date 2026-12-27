use std::time::{Duration, Instant};

use serde::Serialize;

use super::{
    connectivity::is_supported_tls_serial,
    device_endpoint::DeviceEndpoint,
    devices::AdbDevice,
    mdns::{MdnsAction, MdnsAvailability, MdnsObservation, MdnsService, parse_actionable_endpoint},
    server::ServerContinuityContext,
    supervisor::{TrackerSnapshot, TrackerStatus},
};

const MAX_DISCOVERY_AGE: Duration = Duration::from_secs(15);
const TLS_CONNECT_SERVICE: &str = "_adb-tls-connect._tcp";
const TLS_SERIAL_SUFFIX: &str = "._adb-tls-connect._tcp";
const DIRECT_TCP_SERVICE: &str = "_adb._tcp";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CorrelationOutcome {
    NoVerifiedMatch,
    OneMatch,
    MultipleMatches,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CorrelationUnavailableReason {
    StaleDiscovery,
    DiscoveryNotAuthoritative,
    InvalidDiscoveryRecord,
    AmbiguousDiscovery,
    TrackerNotCurrent,
    ServerNotCurrent,
    ServerContextChanged,
    AmbiguousTrackerIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TransportUsability {
    Usable,
    Offline,
    Unauthorized,
    Ineligible,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CorrelatedTransport {
    /// Exact serial from the current tracker row. Never normalized.
    pub serial: String,
    pub transport_id: u32,
    /// Opaque identity evidence for currently eligible rows; never an operation credential.
    pub continuity_id: Option<String>,
    /// Current ADB tracker state, retained for accurate UI wording.
    pub state: String,
    pub usability: TransportUsability,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CorrelationResult {
    pub outcome: CorrelationOutcome,
    pub unavailable_reason: Option<CorrelationUnavailableReason>,
    pub matches: Vec<CorrelatedTransport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceCorrelation {
    pub service_id: String,
    pub result: CorrelationResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscoverySubmissionDecision {
    Submit,
    Existing,
    ServiceChanged,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoverySubmissionAssessment {
    pub(crate) decision: DiscoverySubmissionDecision,
    pub(crate) correlation: CorrelationResult,
    pub(crate) endpoint: Option<String>,
}

pub(crate) fn correlate_observation_services(
    observation: &MdnsObservation,
    current_server_context: Option<&ServerContinuityContext>,
    tracker: &TrackerSnapshot,
    now: Instant,
) -> Vec<ServiceCorrelation> {
    observation
        .snapshot
        .services
        .iter()
        .map(|service| ServiceCorrelation {
            service_id: service.id.clone(),
            result: correlate_discovered_service(
                observation,
                &service.id,
                current_server_context,
                tracker,
                now,
            ),
        })
        .collect()
}

pub(crate) fn assess_discovery_submission(
    observation: &MdnsObservation,
    service_id: &str,
    explicitly_authorized_endpoint: &str,
    current_server_context: Option<&ServerContinuityContext>,
    tracker: &TrackerSnapshot,
    now: Instant,
) -> DiscoverySubmissionAssessment {
    let correlation = correlate_discovered_service(
        observation,
        service_id,
        current_server_context,
        tracker,
        now,
    );
    if correlation.outcome == CorrelationOutcome::Unavailable {
        let decision = if correlation.unavailable_reason
            == Some(CorrelationUnavailableReason::InvalidDiscoveryRecord)
        {
            DiscoverySubmissionDecision::ServiceChanged
        } else {
            DiscoverySubmissionDecision::Unavailable
        };
        return DiscoverySubmissionAssessment {
            decision,
            correlation,
            endpoint: None,
        };
    }

    let matching = observation
        .snapshot
        .services
        .iter()
        .filter(|service| service.id == service_id)
        .collect::<Vec<_>>();
    let authorized = DeviceEndpoint::from_serial(explicitly_authorized_endpoint).ok();
    let current = matching
        .first()
        .and_then(|service| validated_connection_endpoint(service));
    let Some(current) = current else {
        return DiscoverySubmissionAssessment {
            decision: DiscoverySubmissionDecision::ServiceChanged,
            correlation,
            endpoint: None,
        };
    };
    if matching.len() != 1 || authorized.as_ref() != Some(&current) {
        return DiscoverySubmissionAssessment {
            decision: DiscoverySubmissionDecision::ServiceChanged,
            correlation,
            endpoint: Some(current.protocol_address()),
        };
    }

    let decision = match correlation.outcome {
        CorrelationOutcome::NoVerifiedMatch => DiscoverySubmissionDecision::Submit,
        CorrelationOutcome::OneMatch | CorrelationOutcome::MultipleMatches => {
            DiscoverySubmissionDecision::Existing
        }
        CorrelationOutcome::Unavailable => DiscoverySubmissionDecision::Unavailable,
    };
    DiscoverySubmissionAssessment {
        decision,
        correlation,
        endpoint: Some(current.protocol_address()),
    }
}

/// Correlates one record from a backend-created, current discovery observation
/// with current server/tracker authorities. This is informational only: it
/// never connects, disconnects, selects a device, or creates a terminal binding.
pub(crate) fn correlate_discovered_service(
    observation: &MdnsObservation,
    service_id: &str,
    current_server_context: Option<&ServerContinuityContext>,
    tracker: &TrackerSnapshot,
    now: Instant,
) -> CorrelationResult {
    let Some(age) = now.checked_duration_since(observation.observed_at) else {
        return unavailable(CorrelationUnavailableReason::StaleDiscovery);
    };
    if age > MAX_DISCOVERY_AGE {
        return unavailable(CorrelationUnavailableReason::StaleDiscovery);
    }
    if !observation.server_context_current {
        return unavailable(CorrelationUnavailableReason::ServerContextChanged);
    }
    let Some(current_server_context) = current_server_context else {
        return unavailable(CorrelationUnavailableReason::ServerNotCurrent);
    };
    if current_server_context != &observation.server_context {
        return unavailable(CorrelationUnavailableReason::ServerContextChanged);
    }
    if observation.snapshot.availability != MdnsAvailability::Available
        || observation.snapshot.skipped_records != 0
    {
        return unavailable(CorrelationUnavailableReason::DiscoveryNotAuthoritative);
    }
    if tracker.status != TrackerStatus::Running
        || !tracker.initialized
        || tracker.server_context.as_deref() != Some(&observation.server_context)
    {
        return unavailable(CorrelationUnavailableReason::TrackerNotCurrent);
    }

    let matching_records = observation
        .snapshot
        .services
        .iter()
        .filter(|service| service.id == service_id)
        .collect::<Vec<_>>();
    if matching_records.len() != 1 {
        return unavailable(if matching_records.is_empty() {
            CorrelationUnavailableReason::InvalidDiscoveryRecord
        } else {
            CorrelationUnavailableReason::AmbiguousDiscovery
        });
    }
    let service = matching_records[0];
    if observation
        .snapshot
        .services
        .iter()
        .filter(|candidate| {
            candidate.instance_name == service.instance_name
                && candidate.service_type == service.service_type
        })
        .count()
        != 1
    {
        return unavailable(CorrelationUnavailableReason::AmbiguousDiscovery);
    }
    let Some(endpoint) = validated_connection_endpoint(service) else {
        // Pairing advertisements are valid mDNS records, but do not prove an
        // existing debugging transport.
        if service.action == Some(MdnsAction::Pair)
            && service.service_type == "_adb-tls-pairing._tcp"
        {
            return no_match();
        }
        return unavailable(CorrelationUnavailableReason::InvalidDiscoveryRecord);
    };

    let mut matched = Vec::new();
    for device in &tracker.devices {
        let direct_endpoint_match = matches!(
            service.service_type.as_str(),
            DIRECT_TCP_SERVICE | TLS_CONNECT_SERVICE
        ) && DeviceEndpoint::from_serial(&device.serial)
            .is_ok_and(|candidate| candidate == endpoint);
        let tls_service_match = service.service_type == TLS_CONNECT_SERVICE
            && tls_serial_matches_service(&device.serial, service);
        if direct_endpoint_match || tls_service_match {
            matched.push(device);
        }
    }

    if matched.is_empty() {
        return no_match();
    }
    if !matches_are_unambiguous(&matched, &tracker.devices) {
        return unavailable(CorrelationUnavailableReason::AmbiguousTrackerIdentity);
    }
    if matched.iter().any(|device| {
        device.state == "device"
            && device.transport_id.is_none_or(|transport_id| {
                !tracker.confirms_current_device_identity(&device.serial, transport_id)
            })
    }) {
        return unavailable(CorrelationUnavailableReason::AmbiguousTrackerIdentity);
    }

    let matches = matched
        .into_iter()
        .map(|device| {
            let Some(transport_id) = device.transport_id else {
                unreachable!("match validation rejects missing transport IDs")
            };
            CorrelatedTransport {
                serial: device.serial.clone(),
                transport_id,
                continuity_id: tracker.device_continuity_id(&device.serial, transport_id),
                state: device.state.clone(),
                usability: match device.state.as_str() {
                    "device" => TransportUsability::Usable,
                    "offline" => TransportUsability::Offline,
                    "unauthorized" => TransportUsability::Unauthorized,
                    _ => TransportUsability::Ineligible,
                },
            }
        })
        .collect::<Vec<_>>();
    let outcome = if matches.len() == 1 {
        CorrelationOutcome::OneMatch
    } else {
        CorrelationOutcome::MultipleMatches
    };
    CorrelationResult {
        outcome,
        unavailable_reason: None,
        matches,
    }
}

fn validated_connection_endpoint(service: &MdnsService) -> Option<DeviceEndpoint> {
    if service.action != Some(MdnsAction::Connect)
        || !matches!(
            service.service_type.as_str(),
            DIRECT_TCP_SERVICE | TLS_CONNECT_SERVICE
        )
        || service.id
            != format!(
                "{}\0{}\0{}",
                service.instance_name, service.service_type, service.advertised_endpoint
            )
    {
        return None;
    }
    let (host, port, endpoint) = parse_actionable_endpoint(&service.advertised_endpoint);
    let host = host?;
    let port = port?;
    let endpoint = endpoint?;
    if service.host.as_deref() != Some(host.as_str())
        || service.port != Some(port)
        || service.endpoint.as_deref() != Some(endpoint.as_str())
    {
        return None;
    }
    DeviceEndpoint::parse(&host, &port.to_string()).ok()
}

fn tls_serial_matches_service(serial: &str, service: &MdnsService) -> bool {
    [
        format!("{}{}", service.instance_name, TLS_SERIAL_SUFFIX),
        format!("{}{}.", service.instance_name, TLS_SERIAL_SUFFIX),
    ]
    .into_iter()
    .any(|candidate| is_supported_tls_serial(&candidate) && serial == candidate)
}

fn matches_are_unambiguous(matches: &[&AdbDevice], devices: &[AdbDevice]) -> bool {
    matches.iter().all(|candidate| {
        let Some(transport_id) = candidate.transport_id.filter(|id| *id > 0) else {
            return false;
        };
        devices
            .iter()
            .filter(|device| device.serial == candidate.serial)
            .count()
            == 1
            && devices
                .iter()
                .filter(|device| device.transport_id == Some(transport_id))
                .count()
                == 1
    })
}

fn no_match() -> CorrelationResult {
    CorrelationResult {
        outcome: CorrelationOutcome::NoVerifiedMatch,
        unavailable_reason: None,
        matches: Vec::new(),
    }
}

fn unavailable(reason: CorrelationUnavailableReason) -> CorrelationResult {
    CorrelationResult {
        outcome: CorrelationOutcome::Unavailable,
        unavailable_reason: Some(reason),
        matches: Vec::new(),
    }
}

pub(crate) fn unavailable_result(reason: CorrelationUnavailableReason) -> CorrelationResult {
    unavailable(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::{
        devices::AdbDevice,
        mdns::{MdnsSnapshot, parse_actionable_endpoint},
        server::ServerContinuityContext,
        supervisor::TrackerSnapshot,
    };

    fn server_context(generation: u64) -> ServerContinuityContext {
        ServerContinuityContext {
            continuity_generation: generation,
            endpoint: "127.0.0.1:5037".into(),
        }
    }

    fn fixture_service(instance: &str, service_type: &str, endpoint_value: &str) -> MdnsService {
        let (host, port, endpoint) = parse_actionable_endpoint(endpoint_value);
        MdnsService {
            id: format!("{instance}\0{service_type}\0{endpoint_value}"),
            instance_name: instance.into(),
            service_type: service_type.into(),
            advertised_endpoint: endpoint_value.into(),
            endpoint,
            host,
            port,
            action: match service_type {
                "_adb._tcp" | TLS_CONNECT_SERVICE => Some(MdnsAction::Connect),
                "_adb-tls-pairing._tcp" => Some(MdnsAction::Pair),
                _ => None,
            },
        }
    }

    fn device(
        serial: &str,
        transport_id: Option<u32>,
        state: &str,
        model: Option<&str>,
    ) -> AdbDevice {
        AdbDevice {
            serial: serial.into(),
            state: state.into(),
            product: None,
            model: model.map(str::to_owned),
            device: None,
            transport_id,
            usb: None,
        }
    }

    fn tracker(devices: Vec<AdbDevice>, context: &ServerContinuityContext) -> TrackerSnapshot {
        let supervisor = crate::adb::supervisor::TrackerSupervisor::new();
        supervisor.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            devices,
            ..TrackerSnapshot::default()
        });
        let mut snapshot = supervisor.snapshot();
        snapshot.server_context = Some(Box::new(context.clone()));
        snapshot
    }

    fn observation(
        services: Vec<MdnsService>,
        context: &ServerContinuityContext,
    ) -> MdnsObservation {
        MdnsObservation {
            snapshot: MdnsSnapshot {
                availability: MdnsAvailability::Available,
                services,
                skipped_records: 0,
            },
            server_context: context.clone(),
            observed_at: Instant::now(),
            observed_at_unix_ms: 1_700_000_000_000,
            server_context_current: true,
        }
    }

    fn correlate(
        observation: &MdnsObservation,
        service: &MdnsService,
        context: &ServerContinuityContext,
        tracker: &TrackerSnapshot,
    ) -> CorrelationResult {
        correlate_discovered_service(
            observation,
            &service.id,
            Some(context),
            tracker,
            Instant::now(),
        )
    }

    #[test]
    fn matches_exact_direct_endpoint_after_canonicalization() {
        let context = server_context(4);
        let service = fixture_service("adb-device", DIRECT_TCP_SERVICE, "192.0.2.10:5555");
        let observation = observation(vec![service.clone()], &context);
        let tracker = tracker(
            vec![device(
                "192.0.2.10:5555",
                Some(5),
                "device",
                Some("same-model"),
            )],
            &context,
        );
        let result = correlate(&observation, &service, &context, &tracker);
        assert_eq!(result.outcome, CorrelationOutcome::OneMatch);
        assert_eq!(result.matches[0].serial, "192.0.2.10:5555");
        assert_eq!(result.matches[0].transport_id, 5);
        assert_eq!(result.matches[0].usability, TransportUsability::Usable);
    }

    #[test]
    fn matches_exact_tls_service_instance_with_both_tracker_suffix_forms() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        for serial in [
            "adb-device-guid._adb-tls-connect._tcp",
            "adb-device-guid._adb-tls-connect._tcp.",
        ] {
            let observation = observation(vec![service.clone()], &context);
            let tracker = tracker(vec![device(serial, Some(9), "device", None)], &context);
            let result = correlate(&observation, &service, &context, &tracker);
            assert_eq!(result.outcome, CorrelationOutcome::OneMatch, "{serial}");
            assert_eq!(result.matches[0].serial, serial);
            assert_eq!(result.matches[0].transport_id, 9);
        }
    }

    #[test]
    fn preserves_direct_and_tls_matches_without_grouping() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let observation = observation(vec![service.clone()], &context);
        let tracker = tracker(
            vec![
                device("192.0.2.10:37001", Some(4), "device", Some("same-model")),
                device(
                    "adb-device-guid._adb-tls-connect._tcp",
                    Some(5),
                    "device",
                    Some("same-model"),
                ),
            ],
            &context,
        );
        let result = correlate(&observation, &service, &context, &tracker);
        assert_eq!(result.outcome, CorrelationOutcome::MultipleMatches);
        assert_eq!(result.matches.len(), 2);
        assert_eq!(result.matches[0].transport_id, 4);
        assert_eq!(result.matches[1].transport_id, 5);
        assert_eq!(result.matches[0].continuity_id.as_deref(), Some("1"));
        assert_eq!(result.matches[1].continuity_id.as_deref(), Some("2"));
        assert_eq!(
            result.matches[0].continuity_id,
            tracker.device_continuity_id(&result.matches[0].serial, 4),
            "correlation must carry the token from the exact tracker snapshot it matched"
        );
    }

    #[test]
    fn no_match_is_distinct_from_unavailable_and_ignores_model_similarity() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let observation = observation(vec![service.clone()], &context);
        let tracker = tracker(
            vec![device(
                "192.0.2.10:5555",
                Some(7),
                "device",
                Some("same-model"),
            )],
            &context,
        );
        let result = correlate(&observation, &service, &context, &tracker);
        assert_eq!(result.outcome, CorrelationOutcome::NoVerifiedMatch);
        assert!(result.matches.is_empty());
    }

    #[test]
    fn same_ip_with_a_different_port_does_not_match() {
        let context = server_context(4);
        let service = fixture_service("legacy", DIRECT_TCP_SERVICE, "192.0.2.10:5555");
        let observation = observation(vec![service.clone()], &context);
        let tracker = tracker(
            vec![device("192.0.2.10:5556", Some(7), "device", None)],
            &context,
        );
        assert_eq!(
            correlate(&observation, &service, &context, &tracker).outcome,
            CorrelationOutcome::NoVerifiedMatch
        );
    }

    #[test]
    fn pairing_service_does_not_match_a_debugging_transport() {
        let context = server_context(4);
        let service = fixture_service(
            "adb-device-guid",
            "_adb-tls-pairing._tcp",
            "192.0.2.10:37002",
        );
        let observation = observation(vec![service.clone()], &context);
        let tracker = tracker(
            vec![device(
                "adb-device-guid._adb-tls-connect._tcp",
                Some(7),
                "device",
                None,
            )],
            &context,
        );
        assert_eq!(
            correlate(&observation, &service, &context, &tracker).outcome,
            CorrelationOutcome::NoVerifiedMatch
        );
    }

    #[test]
    fn ambiguous_discovery_instance_records_are_unavailable() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let duplicate = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37002");
        let observation = observation(vec![service.clone(), duplicate], &context);
        let tracker = tracker(
            vec![device(
                "adb-device-guid._adb-tls-connect._tcp",
                Some(7),
                "device",
                None,
            )],
            &context,
        );
        assert_eq!(
            correlate(&observation, &service, &context, &tracker).unavailable_reason,
            Some(CorrelationUnavailableReason::AmbiguousDiscovery)
        );
    }

    #[test]
    fn duplicate_tracker_serial_or_transport_identity_is_unavailable() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let observation = observation(vec![service.clone()], &context);
        for devices in [
            vec![
                device(
                    "adb-device-guid._adb-tls-connect._tcp",
                    Some(7),
                    "device",
                    None,
                ),
                device(
                    "adb-device-guid._adb-tls-connect._tcp",
                    Some(8),
                    "device",
                    None,
                ),
            ],
            vec![
                device(
                    "adb-device-guid._adb-tls-connect._tcp",
                    Some(7),
                    "device",
                    None,
                ),
                device("other-serial", Some(7), "device", None),
            ],
        ] {
            let tracker = tracker(devices, &context);
            assert_eq!(
                correlate(&observation, &service, &context, &tracker).unavailable_reason,
                Some(CorrelationUnavailableReason::AmbiguousTrackerIdentity)
            );
        }
    }

    #[test]
    fn missing_transport_id_makes_a_candidate_identity_unavailable() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let observation = observation(vec![service.clone()], &context);
        let tracker = tracker(
            vec![device(
                "adb-device-guid._adb-tls-connect._tcp",
                None,
                "device",
                None,
            )],
            &context,
        );
        assert_eq!(
            correlate(&observation, &service, &context, &tracker).unavailable_reason,
            Some(CorrelationUnavailableReason::AmbiguousTrackerIdentity)
        );
    }

    #[test]
    fn offline_and_unauthorized_matches_remain_visible_but_ineligible() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        for (state, expected) in [
            ("offline", TransportUsability::Offline),
            ("unauthorized", TransportUsability::Unauthorized),
            ("recovery", TransportUsability::Ineligible),
        ] {
            let observation = observation(vec![service.clone()], &context);
            let tracker = tracker(
                vec![device(
                    "adb-device-guid._adb-tls-connect._tcp",
                    Some(7),
                    state,
                    None,
                )],
                &context,
            );
            let result = correlate(&observation, &service, &context, &tracker);
            assert_eq!(result.outcome, CorrelationOutcome::OneMatch);
            assert_eq!(result.matches[0].usability, expected);
        }
    }

    #[test]
    fn stale_discovery_or_tracker_evidence_is_unavailable() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let mut observation = observation(vec![service.clone()], &context);
        let tracker = tracker(
            vec![device(
                "adb-device-guid._adb-tls-connect._tcp",
                Some(7),
                "device",
                None,
            )],
            &context,
        );
        observation.observed_at = Instant::now() - MAX_DISCOVERY_AGE - Duration::from_millis(1);
        assert_eq!(
            correlate(&observation, &service, &context, &tracker).unavailable_reason,
            Some(CorrelationUnavailableReason::StaleDiscovery)
        );
        observation.observed_at = Instant::now();
        let mut stale_tracker = tracker.clone();
        stale_tracker.status = TrackerStatus::Retrying;
        assert_eq!(
            correlate(&observation, &service, &context, &stale_tracker).unavailable_reason,
            Some(CorrelationUnavailableReason::TrackerNotCurrent)
        );
    }

    #[test]
    fn server_continuity_change_invalidates_discovery_and_tracker_context() {
        let context = server_context(4);
        let changed = server_context(5);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let observation = observation(vec![service.clone()], &context);
        let tracker = tracker(
            vec![device(
                "adb-device-guid._adb-tls-connect._tcp",
                Some(7),
                "device",
                None,
            )],
            &context,
        );
        assert_eq!(
            correlate(&observation, &service, &changed, &tracker).unavailable_reason,
            Some(CorrelationUnavailableReason::ServerContextChanged)
        );
        assert_eq!(
            correlate(&observation, &service, &context, &tracker).outcome,
            CorrelationOutcome::OneMatch
        );
    }

    #[test]
    fn tracker_from_a_different_server_epoch_is_unavailable() {
        let observed_context = server_context(4);
        let current_context = server_context(5);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let observation = observation(vec![service.clone()], &observed_context);
        let tracker = tracker(
            vec![device(
                "adb-device-guid._adb-tls-connect._tcp",
                Some(7),
                "device",
                None,
            )],
            &current_context,
        );
        assert_eq!(
            correlate(&observation, &service, &observed_context, &tracker).unavailable_reason,
            Some(CorrelationUnavailableReason::TrackerNotCurrent)
        );
    }

    #[test]
    fn changed_or_reused_transport_ids_return_only_current_tracker_identity() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let observation = observation(vec![service.clone()], &context);
        for transport_id in [7, 11] {
            let tracker = tracker(
                vec![device(
                    "adb-device-guid._adb-tls-connect._tcp",
                    Some(transport_id),
                    "device",
                    None,
                )],
                &context,
            );
            let result = correlate(&observation, &service, &context, &tracker);
            assert_eq!(result.matches[0].transport_id, transport_id);
            assert_eq!(
                result.matches[0].serial,
                "adb-device-guid._adb-tls-connect._tcp"
            );
        }
    }

    #[test]
    fn indeterminate_or_partial_discovery_evidence_is_unavailable() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let tracker = tracker(
            vec![device(
                "adb-device-guid._adb-tls-connect._tcp",
                Some(7),
                "device",
                None,
            )],
            &context,
        );
        for (availability, skipped_records) in [
            (MdnsAvailability::Indeterminate, 0),
            (MdnsAvailability::Available, 1),
        ] {
            let mut observation = observation(vec![service.clone()], &context);
            observation.snapshot.availability = availability;
            observation.snapshot.skipped_records = skipped_records;
            assert_eq!(
                correlate(&observation, &service, &context, &tracker).unavailable_reason,
                Some(CorrelationUnavailableReason::DiscoveryNotAuthoritative)
            );
        }
    }

    #[test]
    fn correlation_does_not_mutate_tracker_identity_or_create_operations() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let observation = observation(vec![service.clone()], &context);
        let tracker = tracker(
            vec![device(
                "adb-device-guid._adb-tls-connect._tcp.",
                Some(7),
                "device",
                None,
            )],
            &context,
        );
        let serial_before = tracker.devices[0].serial.clone();
        let id_before = tracker.devices[0].transport_id;
        let result = correlate(&observation, &service, &context, &tracker);
        assert_eq!(result.matches[0].serial, serial_before);
        assert_eq!(result.matches[0].transport_id, id_before.unwrap());
        assert_eq!(tracker.devices[0].serial, serial_before);
        assert_eq!(tracker.devices[0].transport_id, id_before);
    }

    #[test]
    fn discovery_submission_decision_submits_only_for_current_endpoint_without_match() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let original_observation = observation(vec![service.clone()], &context);
        let tracker = tracker(Vec::new(), &context);
        let assessment = assess_discovery_submission(
            &original_observation,
            &service.id,
            "192.0.2.10:37001",
            Some(&context),
            &tracker,
            Instant::now(),
        );
        assert_eq!(assessment.decision, DiscoverySubmissionDecision::Submit);
        assert_eq!(assessment.endpoint.as_deref(), Some("192.0.2.10:37001"));
        assert_eq!(
            assessment.correlation.outcome,
            CorrelationOutcome::NoVerifiedMatch
        );
    }

    #[test]
    fn submission_revalidation_finds_connection_established_after_initial_discovery() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let original_observation = observation(vec![service.clone()], &context);
        let tracker = tracker(
            vec![device(
                "adb-device-guid._adb-tls-connect._tcp",
                Some(13),
                "device",
                None,
            )],
            &context,
        );
        let assessment = assess_discovery_submission(
            &original_observation,
            &service.id,
            "192.0.2.10:37001",
            Some(&context),
            &tracker,
            Instant::now(),
        );
        assert_eq!(assessment.decision, DiscoverySubmissionDecision::Existing);
        assert_eq!(assessment.correlation.matches[0].transport_id, 13);
    }

    #[test]
    fn submission_revalidation_preserves_direct_and_ineligible_existing_transports() {
        let context = server_context(4);
        let direct_service = fixture_service("adb-direct", DIRECT_TCP_SERVICE, "192.0.2.10:5555");
        let direct_observation = observation(vec![direct_service.clone()], &context);
        let direct_tracker = tracker(
            vec![device("192.0.2.10:5555", Some(15), "device", None)],
            &context,
        );
        let direct = assess_discovery_submission(
            &direct_observation,
            &direct_service.id,
            "192.0.2.10:5555",
            Some(&context),
            &direct_tracker,
            Instant::now(),
        );
        assert_eq!(direct.decision, DiscoverySubmissionDecision::Existing);
        assert_eq!(direct.correlation.matches[0].serial, "192.0.2.10:5555");

        let tls_service =
            fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let tls_observation = observation(vec![tls_service.clone()], &context);
        let offline_tracker = tracker(
            vec![device(
                "adb-device-guid._adb-tls-connect._tcp",
                Some(16),
                "offline",
                None,
            )],
            &context,
        );
        let offline = assess_discovery_submission(
            &tls_observation,
            &tls_service.id,
            "192.0.2.10:37001",
            Some(&context),
            &offline_tracker,
            Instant::now(),
        );
        assert_eq!(offline.decision, DiscoverySubmissionDecision::Existing);
        assert_eq!(
            offline.correlation.matches[0].usability,
            TransportUsability::Offline
        );
    }

    #[test]
    fn submission_never_silently_uses_a_changed_or_unavailable_service() {
        let context = server_context(4);
        let service = fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37001");
        let original_observation = observation(vec![service.clone()], &context);
        let tracker = tracker(Vec::new(), &context);
        let changed_endpoint = assess_discovery_submission(
            &original_observation,
            &service.id,
            "192.0.2.10:37002",
            Some(&context),
            &tracker,
            Instant::now(),
        );
        assert_eq!(
            changed_endpoint.decision,
            DiscoverySubmissionDecision::ServiceChanged
        );

        let changed_service =
            fixture_service("adb-device-guid", TLS_CONNECT_SERVICE, "192.0.2.10:37002");
        let changed_observation = observation(vec![changed_service], &context);
        let changed_identity = assess_discovery_submission(
            &changed_observation,
            &service.id,
            "192.0.2.10:37001",
            Some(&context),
            &tracker,
            Instant::now(),
        );
        assert_eq!(
            changed_identity.decision,
            DiscoverySubmissionDecision::ServiceChanged
        );

        let stale = assess_discovery_submission(
            &original_observation,
            &service.id,
            "192.0.2.10:37001",
            Some(&context),
            &tracker,
            original_observation.observed_at + MAX_DISCOVERY_AGE + Duration::from_millis(1),
        );
        assert_eq!(stale.decision, DiscoverySubmissionDecision::Unavailable);
        assert_eq!(
            stale.correlation.unavailable_reason,
            Some(CorrelationUnavailableReason::StaleDiscovery)
        );
    }

    #[test]
    fn every_service_is_correlated_from_the_same_observation() {
        let context = server_context(4);
        let services = vec![
            fixture_service("adb-one", DIRECT_TCP_SERVICE, "192.0.2.10:5555"),
            fixture_service("adb-two", TLS_CONNECT_SERVICE, "192.0.2.11:37001"),
        ];
        let observation = observation(services.clone(), &context);
        let tracker = tracker(Vec::new(), &context);
        let results =
            correlate_observation_services(&observation, Some(&context), &tracker, Instant::now());
        assert_eq!(results.len(), services.len());
        assert_eq!(
            results
                .iter()
                .map(|result| result.service_id.as_str())
                .collect::<Vec<_>>(),
            services
                .iter()
                .map(|service| service.id.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            results
                .iter()
                .all(|result| { result.result.outcome == CorrelationOutcome::NoVerifiedMatch })
        );
    }

    /// Opt-in scaling benchmark for the production service correlation path.
    /// Run with `cargo test --release --locked --offline --manifest-path src-tauri/Cargo.toml adb::correlation::tests::benchmark_service_correlation_scaling -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "opt-in synthetic discovery correlation benchmark"]
    fn benchmark_service_correlation_scaling() {
        use std::time::Instant;

        const WARMUPS: usize = 2;
        const SAMPLES: usize = 31;
        let context = server_context(4);
        let workloads = [(0usize, 0usize), (8, 8), (64, 32), (256, 128), (512, 256)];
        for (service_count, tracker_count) in workloads {
            let services = (0..service_count)
                .map(|index| {
                    fixture_service(
                        &format!("instance-{index}"),
                        DIRECT_TCP_SERVICE,
                        &format!("198.51.100.1:{}", 10_000 + index),
                    )
                })
                .collect::<Vec<_>>();
            let devices = (0..tracker_count)
                .map(|index| {
                    device(
                        &format!("198.51.100.1:{}", 10_000 + index),
                        Some(index as u32 + 1),
                        "device",
                        None,
                    )
                })
                .collect::<Vec<_>>();
            let observation = observation(services, &context);
            let tracker = tracker(devices, &context);
            let mut timings = Vec::with_capacity(SAMPLES);
            for sample in 0..WARMUPS + SAMPLES {
                let started = Instant::now();
                let results = correlate_observation_services(
                    &observation,
                    Some(&context),
                    &tracker,
                    Instant::now(),
                );
                let elapsed = started.elapsed();
                assert_eq!(results.len(), service_count);
                std::hint::black_box(results);
                if sample >= WARMUPS {
                    timings.push(elapsed.as_micros());
                }
            }
            timings.sort_unstable();
            eprintln!(
                "mdns_correlate services={service_count} tracker_rows={tracker_count} warmups={WARMUPS} samples={SAMPLES} median_us={} p95_us={} min_us={} max_us={}",
                timings[SAMPLES / 2],
                timings[((SAMPLES - 1) as f64 * 0.95).round() as usize],
                timings[0],
                timings[SAMPLES - 1]
            );
        }

        let ambiguous_services = (0..128)
            .map(|index| {
                fixture_service(
                    "ambiguous-instance",
                    TLS_CONNECT_SERVICE,
                    &format!("198.51.100.2:{}", 20_000 + index),
                )
            })
            .collect::<Vec<_>>();
        let ambiguous_observation = observation(ambiguous_services, &context);
        let ambiguous_tracker = tracker(
            (0..64)
                .map(|index| {
                    device(
                        "ambiguous-instance._adb-tls-connect._tcp",
                        Some(index + 1),
                        "device",
                        None,
                    )
                })
                .collect(),
            &context,
        );
        let mut timings = Vec::with_capacity(SAMPLES);
        for sample in 0..WARMUPS + SAMPLES {
            let started = Instant::now();
            let results = correlate_observation_services(
                &ambiguous_observation,
                Some(&context),
                &ambiguous_tracker,
                Instant::now(),
            );
            let elapsed = started.elapsed();
            assert_eq!(results.len(), 128);
            assert!(results.iter().all(|result| {
                result.result.outcome == CorrelationOutcome::Unavailable
                    && result.result.unavailable_reason
                        == Some(CorrelationUnavailableReason::AmbiguousDiscovery)
            }));
            std::hint::black_box(results);
            if sample >= WARMUPS {
                timings.push(elapsed.as_micros());
            }
        }
        timings.sort_unstable();
        eprintln!(
            "mdns_correlate ambiguous_services=128 tracker_rows=64 warmups={WARMUPS} samples={SAMPLES} median_us={} p95_us={} min_us={} max_us={}",
            timings[SAMPLES / 2],
            timings[((SAMPLES - 1) as f64 * 0.95).round() as usize],
            timings[0],
            timings[SAMPLES - 1]
        );
    }
}
