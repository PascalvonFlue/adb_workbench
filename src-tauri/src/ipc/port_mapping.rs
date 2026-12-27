use tauri::State;

use crate::adb::{
    connectivity::ConnectivityOperationGate,
    error::AdbError,
    port_mapping::{self, MappingOperationOutcome, MappingOperationResult, PortMappingSnapshot},
    server::ServerSupervisor,
    supervisor::TrackerSupervisor,
};

/// Inspects server-owned forward mappings associated with the selected device.
#[tauri::command]
pub async fn adb_list_forward_mappings(
    serial: String,
    transport_id: u32,
    tracker: State<'_, Arc<TrackerSupervisor>>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> Result<PortMappingSnapshot, AdbError> {
    let _availability = server.admit().await?;
    let before = tracker.snapshot();
    let result = server
        .verify_result(port_mapping::list_forward_for_device(&serial, transport_id, &before).await)
        .await?;
    port_mapping::validate_device_identity(&serial, transport_id, &tracker.snapshot())?;
    Ok(result)
}

fn mark_identity_change(
    result: &mut MappingOperationResult,
    serial: &str,
    transport_id: u32,
    tracker: &TrackerSupervisor,
) {
    if port_mapping::validate_device_identity(serial, transport_id, &tracker.snapshot()).is_err()
        && matches!(
            result.outcome,
            MappingOperationOutcome::Created | MappingOperationOutcome::Removed
        )
    {
        result.outcome = MappingOperationOutcome::Unconfirmed;
        result.message =
            "The device identity changed during the request; refresh mappings before retrying."
                .into();
    }
}

#[tauri::command]
pub async fn adb_create_forward_mapping(
    serial: String,
    transport_id: u32,
    host_port: String,
    device_port: String,
    gate: State<'_, ConnectivityOperationGate>,
    tracker: State<'_, Arc<TrackerSupervisor>>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> Result<MappingOperationResult, AdbError> {
    let _availability = server.admit().await?;
    let _operation = gate.acquire().await?;
    let before = tracker.snapshot();
    let mut result = server
        .verify_result(
            port_mapping::create_forward(&serial, transport_id, &host_port, &device_port, &before)
                .await,
        )
        .await?;
    if result.outcome == MappingOperationOutcome::Unconfirmed {
        server.check().await;
    }
    mark_identity_change(&mut result, &serial, transport_id, &tracker);
    Ok(result)
}

#[tauri::command]
pub async fn adb_remove_forward_mapping(
    serial: String,
    transport_id: u32,
    mapping_id: String,
    gate: State<'_, ConnectivityOperationGate>,
    tracker: State<'_, Arc<TrackerSupervisor>>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> Result<MappingOperationResult, AdbError> {
    let _availability = server.admit().await?;
    let _operation = gate.acquire().await?;
    let before = tracker.snapshot();
    let mut result = server
        .verify_result(
            port_mapping::remove_forward(&serial, transport_id, &mapping_id, &before).await,
        )
        .await?;
    if result.outcome == MappingOperationOutcome::Unconfirmed {
        server.check().await;
    }
    mark_identity_change(&mut result, &serial, transport_id, &tracker);
    Ok(result)
}

#[tauri::command]
pub async fn adb_create_reverse_mapping(
    serial: String,
    transport_id: u32,
    device_port: String,
    host_port: String,
    gate: State<'_, ConnectivityOperationGate>,
    tracker: State<'_, Arc<TrackerSupervisor>>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> Result<MappingOperationResult, AdbError> {
    let _availability = server.admit().await?;
    let _operation = gate.acquire().await?;
    let before = tracker.snapshot();
    let mut result = server
        .verify_result(
            port_mapping::create_reverse(&serial, transport_id, &device_port, &host_port, &before)
                .await,
        )
        .await?;
    if result.outcome == MappingOperationOutcome::Unconfirmed {
        server.check().await;
    }
    mark_identity_change(&mut result, &serial, transport_id, &tracker);
    Ok(result)
}

#[tauri::command]
pub async fn adb_remove_reverse_mapping(
    serial: String,
    transport_id: u32,
    mapping_id: String,
    gate: State<'_, ConnectivityOperationGate>,
    tracker: State<'_, Arc<TrackerSupervisor>>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> Result<MappingOperationResult, AdbError> {
    let _availability = server.admit().await?;
    let _operation = gate.acquire().await?;
    let before = tracker.snapshot();
    let mut result = server
        .verify_result(
            port_mapping::remove_reverse(&serial, transport_id, &mapping_id, &before).await,
        )
        .await?;
    if result.outcome == MappingOperationOutcome::Unconfirmed {
        server.check().await;
    }
    mark_identity_change(&mut result, &serial, transport_id, &tracker);
    Ok(result)
}

/// Inspects reverse mappings using explicit transport-ID selection only.
#[tauri::command]
pub async fn adb_list_reverse_mappings(
    serial: String,
    transport_id: u32,
    tracker: State<'_, Arc<TrackerSupervisor>>,
    server: State<'_, Arc<ServerSupervisor>>,
) -> Result<PortMappingSnapshot, AdbError> {
    let _availability = server.admit().await?;
    let before = tracker.snapshot();
    let result = server
        .verify_result(port_mapping::list_reverse_for_device(&serial, transport_id, &before).await)
        .await?;
    port_mapping::validate_device_identity(&serial, transport_id, &tracker.snapshot())?;
    Ok(result)
}
use std::sync::Arc;
