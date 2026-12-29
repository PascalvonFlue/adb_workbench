use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use serde::{Deserialize, Serialize};
use tauri::State;
use tokio::sync::watch;

use crate::adb::package_manager::{
    PackageAvailability, PackageClassification, PackageDetail, PackageDeviceIdentity,
    PackageEnabledState, PackageIdentifier, PackageListItem, PackageManagerError,
    PackageManagerParseError, PackageManagerService,
};

const MAX_REQUEST_ID_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PackageOperationError {
    InvalidRequestId,
    ShuttingDown,
    InvalidPackageIdentifier,
    InvalidDeviceIdentity,
    DeviceInvalidated,
    ServerUnavailable,
    ServerContinuityChanged,
    TrackerContinuityChanged,
    OperationInProgress,
    ShellV2Unsupported,
    ShellServiceRejected,
    TransportFailed,
    ProtocolFailed,
    CommandFailed,
    PackagePathUnsupported,
    OutputLimitExceeded,
    TimedOut,
    Cancelled,
    MalformedResponse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "data", rename_all = "camelCase")]
pub enum PackageOperationResponse<T> {
    Success(T),
    Error(PackageOperationError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageDeviceIdentityContract {
    pub serial: String,
    pub transport_id: u32,
    pub tracker_continuity_id: String,
    pub server_continuity_id: String,
    pub device_continuity_id: String,
}

impl PackageDeviceIdentityContract {
    fn into_internal(self) -> Result<PackageDeviceIdentity, PackageOperationError> {
        if self.serial.is_empty() || self.serial.len() > 1024 {
            return Err(PackageOperationError::InvalidDeviceIdentity);
        }
        for value in [
            &self.tracker_continuity_id,
            &self.server_continuity_id,
            &self.device_continuity_id,
        ] {
            if !is_decimal_continuity_id(value) {
                return Err(PackageOperationError::InvalidDeviceIdentity);
            }
        }
        Ok(PackageDeviceIdentity {
            serial: self.serial,
            transport_id: self.transport_id,
            tracker_continuity_id: self.tracker_continuity_id,
            server_continuity_id: self.server_continuity_id,
            device_continuity_id: self.device_continuity_id,
        })
    }
}

fn is_decimal_continuity_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 20
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PackageClassificationContract {
    System,
    ThirdParty,
    Unknown,
}

impl From<PackageClassification> for PackageClassificationContract {
    fn from(value: PackageClassification) -> Self {
        match value {
            PackageClassification::System => Self::System,
            PackageClassification::ThirdParty => Self::ThirdParty,
            PackageClassification::Unknown => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PackageEnabledStateContract {
    Enabled,
    Disabled,
    Unknown,
}

impl From<PackageEnabledState> for PackageEnabledStateContract {
    fn from(value: PackageEnabledState) -> Self {
        match value {
            PackageEnabledState::Enabled => Self::Enabled,
            PackageEnabledState::Disabled => Self::Disabled,
            PackageEnabledState::Unknown => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageListItemContract {
    pub package_id: String,
    pub user_id: u32,
    pub version_code: Option<String>,
    pub source_path: Option<String>,
    pub classification: PackageClassificationContract,
    pub enabled_state: PackageEnabledStateContract,
}

impl From<PackageListItem> for PackageListItemContract {
    fn from(value: PackageListItem) -> Self {
        Self {
            package_id: value.package_id.to_string(),
            user_id: 0,
            version_code: value.version_code.map(|version| version.to_string()),
            source_path: value.source_path,
            classification: value.classification.into(),
            enabled_state: value.enabled_state.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageListResponseContract {
    pub device: PackageDeviceIdentityContract,
    pub packages: Vec<PackageListItemContract>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PackageAvailabilityContract {
    Available,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageDetailContract {
    pub package_id: String,
    pub user_id: u32,
    pub availability: PackageAvailabilityContract,
    pub apk_paths: Vec<String>,
    pub version_name: Option<String>,
}

impl From<PackageDetail> for PackageDetailContract {
    fn from(value: PackageDetail) -> Self {
        Self {
            package_id: value.package_id.to_string(),
            user_id: 0,
            availability: match value.availability {
                PackageAvailability::Available => PackageAvailabilityContract::Available,
                PackageAvailability::Unavailable => PackageAvailabilityContract::Unavailable,
            },
            apk_paths: value.apk_paths,
            version_name: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageDetailResponseContract {
    pub device: PackageDeviceIdentityContract,
    pub detail: PackageDetailContract,
}

struct ActiveRequest {
    request_id: String,
    cancellation: watch::Sender<bool>,
}

/// A one-slot, package-specific cancellation owner. Server admission remains
/// authoritative; the slot bounds this IPC operation family and enables exact
/// request cancellation on supersession or workspace teardown.
#[derive(Default)]
pub struct PackageRequestControl {
    active: std::sync::Arc<Mutex<Option<ActiveRequest>>>,
    shutting_down: AtomicBool,
}

pub struct PackageRequestGuard {
    active: std::sync::Arc<Mutex<Option<ActiveRequest>>>,
    request_id: String,
    cancellation: watch::Receiver<bool>,
}

impl PackageRequestGuard {
    fn cancellation(&self) -> watch::Receiver<bool> {
        self.cancellation.clone()
    }
}

impl Drop for PackageRequestGuard {
    fn drop(&mut self) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active
            .as_ref()
            .is_some_and(|request| request.request_id == self.request_id)
        {
            *active = None;
        }
    }
}

impl PackageRequestControl {
    fn begin(&self, request_id: &str) -> Result<PackageRequestGuard, PackageOperationError> {
        if !valid_request_id(request_id) {
            return Err(PackageOperationError::InvalidRequestId);
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(PackageOperationError::ShuttingDown);
        }
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(PackageOperationError::ShuttingDown);
        }
        if active.is_some() {
            return Err(PackageOperationError::OperationInProgress);
        }
        let (sender, receiver) = watch::channel(false);
        let request_id = request_id.to_owned();
        *active = Some(ActiveRequest {
            request_id: request_id.clone(),
            cancellation: sender,
        });
        Ok(PackageRequestGuard {
            active: self.active.clone(),
            request_id,
            cancellation: receiver,
        })
    }

    pub fn cancel(&self, request_id: &str) -> bool {
        let active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.as_ref().is_some_and(|request| {
            request.request_id == request_id && request.cancellation.send(true).is_ok()
        })
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(request) = active.as_ref() {
            let _ = request.cancellation.send(true);
        }
    }
}

fn valid_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_REQUEST_ID_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn map_error(error: PackageManagerError) -> PackageOperationError {
    match error {
        PackageManagerError::OperationInProgress => PackageOperationError::OperationInProgress,
        PackageManagerError::ServerUnavailable => PackageOperationError::ServerUnavailable,
        PackageManagerError::InvalidDeviceIdentity => PackageOperationError::InvalidDeviceIdentity,
        PackageManagerError::DeviceInvalidated => PackageOperationError::DeviceInvalidated,
        PackageManagerError::ServerContinuityChanged => {
            PackageOperationError::ServerContinuityChanged
        }
        PackageManagerError::TrackerContinuityChanged => {
            PackageOperationError::TrackerContinuityChanged
        }
        PackageManagerError::ShellV2Unsupported => PackageOperationError::ShellV2Unsupported,
        PackageManagerError::ShellServiceRejected => PackageOperationError::ShellServiceRejected,
        PackageManagerError::TransportFailed => PackageOperationError::TransportFailed,
        PackageManagerError::ProtocolFailed | PackageManagerError::MissingExitStatus => {
            PackageOperationError::ProtocolFailed
        }
        PackageManagerError::CommandFailed => PackageOperationError::CommandFailed,
        PackageManagerError::PackagePathUnsupported => {
            PackageOperationError::PackagePathUnsupported
        }
        PackageManagerError::OutputLimitExceeded => PackageOperationError::OutputLimitExceeded,
        PackageManagerError::TimedOut => PackageOperationError::TimedOut,
        PackageManagerError::Cancelled => PackageOperationError::Cancelled,
        PackageManagerError::Parse(PackageManagerParseError::InvalidPackageIdentifier) => {
            PackageOperationError::InvalidPackageIdentifier
        }
        PackageManagerError::Parse(_) => PackageOperationError::MalformedResponse,
    }
}

fn error<T>(failure: PackageOperationError) -> PackageOperationResponse<T> {
    PackageOperationResponse::Error(failure)
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_package_list(
    request_id: String,
    device: PackageDeviceIdentityContract,
    service: State<'_, std::sync::Arc<PackageManagerService>>,
    control: State<'_, PackageRequestControl>,
) -> Result<PackageOperationResponse<PackageListResponseContract>, PackageOperationError> {
    let guard = match control.begin(&request_id) {
        Ok(guard) => guard,
        Err(failure) => return Ok(error(failure)),
    };
    let identity = match device.clone().into_internal() {
        Ok(identity) => identity,
        Err(failure) => return Ok(error(failure)),
    };
    let service = service.inner().clone();
    Ok(
        match service.list_packages(&identity, guard.cancellation()).await {
            Ok(packages) => PackageOperationResponse::Success(PackageListResponseContract {
                device,
                packages: packages.into_iter().map(Into::into).collect(),
            }),
            Err(failure) => error(map_error(failure)),
        },
    )
}

#[tauri::command(rename_all = "camelCase")]
pub async fn adb_package_detail(
    request_id: String,
    device: PackageDeviceIdentityContract,
    package_id: String,
    service: State<'_, std::sync::Arc<PackageManagerService>>,
    control: State<'_, PackageRequestControl>,
) -> Result<PackageOperationResponse<PackageDetailResponseContract>, PackageOperationError> {
    let guard = match control.begin(&request_id) {
        Ok(guard) => guard,
        Err(failure) => return Ok(error(failure)),
    };
    let identity = match device.clone().into_internal() {
        Ok(identity) => identity,
        Err(failure) => return Ok(error(failure)),
    };
    let package_id = match PackageIdentifier::parse(&package_id) {
        Ok(package_id) => package_id,
        Err(_) => return Ok(error(PackageOperationError::InvalidPackageIdentifier)),
    };
    let service = service.inner().clone();
    Ok(
        match service
            .inspect_package(&identity, package_id, guard.cancellation())
            .await
        {
            Ok(detail) => PackageOperationResponse::Success(PackageDetailResponseContract {
                device,
                detail: detail.into(),
            }),
            Err(failure) => error(map_error(failure)),
        },
    )
}

#[tauri::command(rename_all = "camelCase")]
pub fn adb_package_cancel(request_id: String, control: State<'_, PackageRequestControl>) -> bool {
    control.cancel(&request_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::package_manager::{AndroidUserId, PackageClassification, PackageEnabledState};

    fn device() -> PackageDeviceIdentityContract {
        PackageDeviceIdentityContract {
            serial: "SYNTHETIC_PACKAGE_DEVICE".into(),
            transport_id: 37,
            tracker_continuity_id: "9".into(),
            server_continuity_id: "4".into(),
            device_continuity_id: "12".into(),
        }
    }

    #[test]
    fn serializes_large_version_code_as_decimal_and_preserves_unknowns() {
        let item = PackageListItem {
            package_id: PackageIdentifier::parse("android").unwrap(),
            user_id: AndroidUserId::USER_0,
            version_code: Some(u64::MAX),
            source_path: None,
            classification: PackageClassification::Unknown,
            enabled_state: PackageEnabledState::Unknown,
        };
        let response = PackageListResponseContract {
            device: device(),
            packages: vec![item.into()],
        };
        let json = serde_json::to_value(PackageOperationResponse::Success(response)).unwrap();
        let item = &json["data"]["packages"][0];
        assert_eq!(item["versionCode"], u64::MAX.to_string());
        assert_eq!(item["userId"], 0);
        assert_eq!(item["classification"], "unknown");
        assert_eq!(item["enabledState"], "unknown");
        assert_eq!(item["sourcePath"], serde_json::Value::Null);
    }

    #[test]
    fn serializes_detail_availability_and_unavailable_version_name() {
        let detail = PackageDetailContract::from(PackageDetail {
            package_id: PackageIdentifier::parse("android").unwrap(),
            user_id: AndroidUserId::USER_0,
            availability: PackageAvailability::Unavailable,
            apk_paths: Vec::new(),
            version_name: None,
        });
        let json = serde_json::to_value(PackageOperationResponse::Success(
            PackageDetailResponseContract {
                device: device(),
                detail,
            },
        ))
        .unwrap();
        assert_eq!(json["data"]["detail"]["availability"], "unavailable");
        assert_eq!(json["data"]["detail"]["apkPaths"], serde_json::json!([]));
        assert_eq!(
            json["data"]["detail"]["versionName"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn rejects_invalid_package_ids_and_malformed_continuity_contracts() {
        assert_eq!(
            PackageIdentifier::parse("com.example;id"),
            Err(PackageManagerParseError::InvalidPackageIdentifier)
        );
        let mut identity = device();
        identity.server_continuity_id = "4;id".into();
        assert_eq!(
            identity.into_internal(),
            Err(PackageOperationError::InvalidDeviceIdentity)
        );
    }

    #[test]
    fn errors_are_safe_fixed_codes_without_device_diagnostics() {
        let response: PackageOperationResponse<()> =
            error(map_error(PackageManagerError::TransportFailed));
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::json!({"status":"error","data":"transportFailed"})
        );
    }

    #[test]
    fn request_control_bounds_concurrency_and_cancels_only_the_matching_id() {
        let control = PackageRequestControl::default();
        let first = control.begin("package-list-1").unwrap();
        assert_eq!(
            control.begin("package-list-2").err(),
            Some(PackageOperationError::OperationInProgress)
        );
        assert!(!control.cancel("package-list-old"));
        assert!(control.cancel("package-list-1"));
        assert!(*first.cancellation.borrow());
        drop(first);
        assert!(control.begin("package-detail-3").is_ok());
        assert_eq!(
            control.begin("bad;id").err(),
            Some(PackageOperationError::InvalidRequestId)
        );
        let active = control.begin("shutdown-check").unwrap();
        control.begin_shutdown();
        assert!(*active.cancellation.borrow());
        assert_eq!(
            control.begin("after-shutdown").err(),
            Some(PackageOperationError::ShuttingDown)
        );
    }
}
