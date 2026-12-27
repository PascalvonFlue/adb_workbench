use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};

use super::{binary, error::AdbError};

const PREFERENCE_FILE: &str = "adb-runtime.json";
const MANAGED_DIRECTORY: &str = "platform-tools";
const MANAGED_INSTALL_RECEIPT: &str = ".adb-workbench-managed.json";

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManagedInstallReceipt {
    version: String,
    required_files: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManagedCommitError {
    Conflict,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RuntimeSource {
    System,
    Managed,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RuntimeValidationStatus {
    Checking,
    Valid,
    Missing,
    Invalid,
    NotChecked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RuntimeReadiness {
    Available,
    NoRuntimeFound,
    SelectedRuntimeMissing,
    SelectedRuntimeInvalid,
    ValidationInProgress,
    RecoveryRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RuntimeFailureKind {
    Missing,
    InvalidPath,
    NotExecutable,
    IncompleteInstallation,
    ValidationTimeout,
    InvalidVersionOutput,
    ExecutionFailed,
    PreferenceUnavailable,
    CandidateChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeFailure {
    pub kind: RuntimeFailureKind,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshot {
    pub revision: u64,
    pub source: RuntimeSource,
    pub path: Option<String>,
    pub available: bool,
    pub validation: RuntimeValidationStatus,
    pub version: Option<String>,
    pub protocol_version: Option<String>,
    pub failure: Option<RuntimeFailure>,
    pub managed_candidate_available: bool,
    pub managed_installation_present: bool,
    pub recovery_required: bool,
    pub readiness: RuntimeReadiness,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeValidation {
    pub source: RuntimeSource,
    pub valid: bool,
    pub path: Option<String>,
    pub version: Option<String>,
    pub protocol_version: Option<String>,
    pub failure: Option<RuntimeFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimePreference {
    source: RuntimeSource,
    #[serde(default)]
    custom_path: Option<PathBuf>,
}

struct Selection {
    preference: RuntimePreference,
    has_saved_preference: bool,
    load_failure: Option<RuntimeFailure>,
}

#[derive(Debug, Clone)]
pub struct ValidatedRuntime {
    pub source: RuntimeSource,
    pub path: PathBuf,
    pub version: String,
    pub protocol_version: String,
}

pub struct RuntimeManager {
    config_dir: PathBuf,
    data_dir: PathBuf,
    selection: Mutex<Selection>,
    snapshot: watch::Sender<RuntimeSnapshot>,
    revision: AtomicU64,
    inspector: std::sync::Arc<dyn RuntimeInspector>,
}

pub(crate) type InspectFuture =
    Pin<Box<dyn Future<Output = Result<binary::AdbInfo, AdbError>> + Send>>;

pub(crate) trait RuntimeInspector: Send + Sync {
    fn inspect(&self, executable: PathBuf) -> InspectFuture;
}

struct ProcessRuntimeInspector;

impl RuntimeInspector for ProcessRuntimeInspector {
    fn inspect(&self, executable: PathBuf) -> InspectFuture {
        Box::pin(async move { binary::inspect(&executable).await })
    }
}

impl RuntimeManager {
    pub fn new(config_dir: PathBuf, data_dir: PathBuf) -> io::Result<Self> {
        Self::with_inspector(
            config_dir,
            data_dir,
            std::sync::Arc::new(ProcessRuntimeInspector),
        )
    }

    pub(crate) fn with_inspector(
        config_dir: PathBuf,
        data_dir: PathBuf,
        inspector: std::sync::Arc<dyn RuntimeInspector>,
    ) -> io::Result<Self> {
        let preference_path = config_dir.join(PREFERENCE_FILE);
        let (loaded, load_failure) = match fs::read(&preference_path) {
            Ok(bytes) => match serde_json::from_slice::<RuntimePreference>(&bytes) {
                Ok(preference) => (Some(preference), None),
                Err(_) => (
                    None,
                    Some(RuntimeFailure {
                        kind: RuntimeFailureKind::PreferenceUnavailable,
                        message: "The saved ADB runtime preference is invalid. Select a runtime again to recover.".into(),
                    }),
                ),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => (None, None),
            Err(_) => (
                None,
                Some(RuntimeFailure {
                    kind: RuntimeFailureKind::PreferenceUnavailable,
                    message: "The saved ADB runtime preference could not be read.".into(),
                }),
            ),
        };
        let has_saved_preference = loaded.is_some() || load_failure.is_some();
        let preference = loaded.unwrap_or(RuntimePreference {
            source: RuntimeSource::System,
            custom_path: None,
        });
        let (snapshot, _) = watch::channel(RuntimeSnapshot {
            revision: 0,
            source: preference.source,
            path: None,
            available: false,
            validation: RuntimeValidationStatus::NotChecked,
            version: None,
            protocol_version: None,
            failure: None,
            managed_candidate_available: managed_candidate(&data_dir).is_ok(),
            managed_installation_present: managed_installation_present(&data_dir),
            recovery_required: has_saved_preference,
            readiness: RuntimeReadiness::ValidationInProgress,
        });
        Ok(Self {
            config_dir,
            data_dir,
            selection: Mutex::new(Selection {
                preference,
                has_saved_preference,
                load_failure,
            }),
            snapshot,
            revision: AtomicU64::new(0),
            inspector,
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<RuntimeSnapshot> {
        self.snapshot.subscribe()
    }

    pub fn snapshot(&self) -> RuntimeSnapshot {
        self.snapshot.borrow().clone()
    }

    pub(crate) fn managed_install_destination(&self) -> PathBuf {
        self.data_dir.join(MANAGED_DIRECTORY)
    }

    pub(crate) fn validate_managed_executable(
        &self,
        path: &Path,
    ) -> impl Future<Output = Result<ValidatedRuntime, RuntimeFailure>> + Send + '_ {
        let path = path.to_path_buf();
        async move {
            let mut runtime = validate_absolute_path(path, self.inspector.as_ref()).await?;
            runtime.source = RuntimeSource::Managed;
            Ok(runtime)
        }
    }

    pub(crate) fn commit_managed_install(
        &self,
        staging_directory: &Path,
        version: &str,
        required_files: &[String],
    ) -> Result<(), ManagedCommitError> {
        let staging_root = self.data_dir.join(".adb-platform-tools-install");
        let canonical_root = staging_root
            .canonicalize()
            .map_err(|_| ManagedCommitError::Failed)?;
        let canonical_stage = staging_directory
            .canonicalize()
            .map_err(|_| ManagedCommitError::Failed)?;
        if !canonical_stage.starts_with(&canonical_root) || !canonical_stage.is_dir() {
            return Err(ManagedCommitError::Failed);
        }
        if version.is_empty()
            || required_files.is_empty()
            || required_files.iter().any(|relative| {
                let path = PathBuf::from(relative);
                path.is_absolute()
                    || path
                        .components()
                        .any(|component| !matches!(component, std::path::Component::Normal(_)))
                    || fs::symlink_metadata(canonical_stage.join(path))
                        .map(|metadata| !metadata.file_type().is_file())
                        .unwrap_or(true)
            })
        {
            return Err(ManagedCommitError::Failed);
        }
        let receipt = ManagedInstallReceipt {
            version: version.to_owned(),
            required_files: required_files.iter().map(PathBuf::from).collect(),
        };
        let receipt_path = canonical_stage.join(MANAGED_INSTALL_RECEIPT);
        let bytes = serde_json::to_vec(&receipt).map_err(|_| ManagedCommitError::Failed)?;
        let mut receipt_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(receipt_path)
            .map_err(|_| ManagedCommitError::Failed)?;
        use std::io::Write;
        receipt_file
            .write_all(&bytes)
            .and_then(|()| receipt_file.sync_all())
            .map_err(|_| ManagedCommitError::Failed)?;
        let destination = self.managed_install_destination();
        rename_directory_no_replace(&canonical_stage, &destination)
    }

    pub async fn refresh(&self) -> RuntimeSnapshot {
        let selection = self.selection.lock().await;
        let preference = selection.preference.clone();
        self.publish(RuntimeSnapshot {
            revision: 0,
            source: preference.source,
            path: None,
            available: false,
            validation: RuntimeValidationStatus::Checking,
            version: None,
            protocol_version: None,
            failure: None,
            managed_candidate_available: managed_candidate(&self.data_dir).is_ok(),
            managed_installation_present: managed_installation_present(&self.data_dir),
            recovery_required: selection.has_saved_preference,
            readiness: RuntimeReadiness::ValidationInProgress,
        });

        let result = if let Some(failure) = selection.load_failure.clone() {
            Err(failure)
        } else {
            self.validate_selection(&preference).await
        };
        let snapshot = match result {
            Ok(validated) => self.success_snapshot(&selection, &validated),
            Err(failure) => self.failure_snapshot(&selection, failure),
        };
        self.publish(snapshot);
        self.snapshot()
    }

    pub async fn selected_runtime(&self) -> Result<ValidatedRuntime, RuntimeFailure> {
        let selection = self.selection.lock().await;
        if let Some(failure) = selection.load_failure.clone() {
            self.publish(self.failure_snapshot(&selection, failure.clone()));
            return Err(failure);
        }
        match self.validate_selection(&selection.preference).await {
            Ok(runtime) => {
                let current = self.snapshot();
                if !current.available
                    || current.path.as_deref() != Some(runtime.path.to_string_lossy().as_ref())
                    || current.protocol_version.as_deref()
                        != Some(runtime.protocol_version.as_str())
                {
                    self.publish(self.success_snapshot(&selection, &runtime));
                }
                Ok(runtime)
            }
            Err(failure) => {
                self.publish(self.failure_snapshot(&selection, failure.clone()));
                Err(failure)
            }
        }
    }

    pub async fn validate_custom_candidate(&self, path: PathBuf) -> RuntimeValidation {
        match validate_absolute_path(path, self.inspector.as_ref()).await {
            Ok(runtime) => validation_from(&runtime),
            Err(failure) => RuntimeValidation {
                source: RuntimeSource::Custom,
                valid: false,
                path: None,
                version: None,
                protocol_version: None,
                failure: Some(failure),
            },
        }
    }

    /// Validate the currently resolved PATH runtime without selecting it.
    pub async fn validate_system_candidate(&self) -> RuntimeValidation {
        match super::resolver::resolve() {
            Ok(path) => match validate_absolute_path(path, self.inspector.as_ref()).await {
                Ok(mut runtime) => {
                    runtime.source = RuntimeSource::System;
                    validation_from(&runtime)
                }
                Err(failure) => invalid_validation(RuntimeSource::System, failure),
            },
            Err(_) => invalid_validation(RuntimeSource::System, failure_missing()),
        }
    }

    /// Validate an already-installed managed candidate without selecting it.
    pub async fn validate_managed_candidate(&self) -> RuntimeValidation {
        match managed_candidate(&self.data_dir) {
            Ok(path) => match self.validate_managed_executable(&path).await {
                Ok(runtime) => validation_from(&runtime),
                Err(failure) => invalid_validation(RuntimeSource::Managed, failure),
            },
            Err(failure) => invalid_validation(RuntimeSource::Managed, failure),
        }
    }

    #[cfg(test)]
    pub async fn select(
        &self,
        source: RuntimeSource,
        custom_path: Option<PathBuf>,
    ) -> Result<RuntimeSnapshot, RuntimeFailure> {
        self.select_candidate(source, custom_path, None).await
    }

    pub async fn select_candidate(
        &self,
        source: RuntimeSource,
        custom_path: Option<PathBuf>,
        expected_path: Option<PathBuf>,
    ) -> Result<RuntimeSnapshot, RuntimeFailure> {
        let mut selection = self.selection.lock().await;
        let mut preference = RuntimePreference {
            source,
            custom_path: if source == RuntimeSource::Custom {
                custom_path
            } else {
                None
            },
        };
        let validated = self.validate_selection(&preference).await?;
        if let Some(expected_path) = expected_path {
            let expected_path = canonical_executable(expected_path)?;
            if expected_path != validated.path {
                return Err(RuntimeFailure {
                    kind: RuntimeFailureKind::CandidateChanged,
                    message: "The selected ADB executable changed since validation. Validate it again before activation.".into(),
                });
            }
        }
        if source == RuntimeSource::Custom {
            preference.custom_path = Some(validated.path.clone());
        }
        let bytes = serde_json::to_vec(&preference).map_err(|_| RuntimeFailure {
            kind: RuntimeFailureKind::PreferenceUnavailable,
            message: "The ADB runtime preference could not be saved.".into(),
        })?;
        fs::create_dir_all(&self.config_dir).map_err(|_| RuntimeFailure {
            kind: RuntimeFailureKind::PreferenceUnavailable,
            message: "The application configuration directory is unavailable.".into(),
        })?;
        let preference_path = self.config_dir.join(PREFERENCE_FILE);
        fs::write(preference_path, bytes).map_err(|_| RuntimeFailure {
            kind: RuntimeFailureKind::PreferenceUnavailable,
            message: "The ADB runtime preference could not be saved.".into(),
        })?;

        selection.preference = preference;
        selection.has_saved_preference = true;
        selection.load_failure = None;
        let snapshot = self.success_snapshot(&selection, &validated);
        self.publish(snapshot);
        Ok(self.snapshot())
    }

    async fn validate_selection(
        &self,
        preference: &RuntimePreference,
    ) -> Result<ValidatedRuntime, RuntimeFailure> {
        let path = match preference.source {
            RuntimeSource::System => super::resolver::resolve().map_err(|_| failure_missing())?,
            RuntimeSource::Managed => managed_candidate(&self.data_dir)?,
            RuntimeSource::Custom => {
                let path = preference
                    .custom_path
                    .clone()
                    .ok_or_else(|| RuntimeFailure {
                        kind: RuntimeFailureKind::InvalidPath,
                        message: "Choose an absolute ADB executable path for the custom runtime."
                            .into(),
                    })?;
                canonical_executable(path)?
            }
        };
        let mut runtime = validate_absolute_path(path, self.inspector.as_ref()).await?;
        runtime.source = preference.source;
        Ok(runtime)
    }

    fn success_snapshot(
        &self,
        _selection: &Selection,
        runtime: &ValidatedRuntime,
    ) -> RuntimeSnapshot {
        RuntimeSnapshot {
            revision: 0,
            source: runtime.source,
            path: Some(runtime.path.to_string_lossy().into_owned()),
            available: true,
            validation: RuntimeValidationStatus::Valid,
            version: Some(runtime.version.clone()),
            protocol_version: Some(runtime.protocol_version.clone()),
            failure: None,
            managed_candidate_available: managed_candidate(&self.data_dir).is_ok(),
            managed_installation_present: managed_installation_present(&self.data_dir),
            recovery_required: false,
            readiness: RuntimeReadiness::Available,
        }
    }

    fn failure_snapshot(&self, selection: &Selection, failure: RuntimeFailure) -> RuntimeSnapshot {
        let missing = failure.kind == RuntimeFailureKind::Missing;
        let readiness = match (
            failure.kind == RuntimeFailureKind::PreferenceUnavailable,
            selection.has_saved_preference,
            selection.preference.source,
            missing,
        ) {
            (true, _, _, _) => RuntimeReadiness::RecoveryRequired,
            (false, false, RuntimeSource::System, true) => RuntimeReadiness::NoRuntimeFound,
            (false, _, _, true) => RuntimeReadiness::SelectedRuntimeMissing,
            _ => RuntimeReadiness::SelectedRuntimeInvalid,
        };
        RuntimeSnapshot {
            revision: 0,
            source: selection.preference.source,
            path: selection
                .preference
                .custom_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            available: false,
            validation: if missing {
                RuntimeValidationStatus::Missing
            } else {
                RuntimeValidationStatus::Invalid
            },
            version: None,
            protocol_version: None,
            failure: Some(failure),
            managed_candidate_available: managed_candidate(&self.data_dir).is_ok(),
            managed_installation_present: managed_installation_present(&self.data_dir),
            recovery_required: selection.has_saved_preference,
            readiness,
        }
    }

    fn publish(&self, mut snapshot: RuntimeSnapshot) {
        snapshot.revision = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        self.snapshot.send_replace(snapshot);
    }
}

impl Default for RuntimeManager {
    fn default() -> Self {
        let test_root = std::env::temp_dir().join("adb-workbench-unconfigured-runtime");
        Self::new(test_root.join("config"), test_root.join("data"))
            .expect("temporary runtime paths are valid")
    }
}

fn validation_from(runtime: &ValidatedRuntime) -> RuntimeValidation {
    RuntimeValidation {
        source: runtime.source,
        valid: true,
        path: Some(runtime.path.to_string_lossy().into_owned()),
        version: Some(runtime.version.clone()),
        protocol_version: Some(runtime.protocol_version.clone()),
        failure: None,
    }
}

fn invalid_validation(source: RuntimeSource, failure: RuntimeFailure) -> RuntimeValidation {
    RuntimeValidation {
        source,
        valid: false,
        path: None,
        version: None,
        protocol_version: None,
        failure: Some(failure),
    }
}

async fn validate_absolute_path(
    path: PathBuf,
    inspector: &dyn RuntimeInspector,
) -> Result<ValidatedRuntime, RuntimeFailure> {
    if !path.is_absolute() {
        return Err(RuntimeFailure {
            kind: RuntimeFailureKind::InvalidPath,
            message: "ADB executable path must be absolute.".into(),
        });
    }
    let path = canonical_executable(path)?;
    let info = inspector
        .inspect(path.clone())
        .await
        .map_err(|error| match error {
            AdbError::Timeout => RuntimeFailure {
                kind: RuntimeFailureKind::ValidationTimeout,
                message: "ADB executable validation timed out.".into(),
            },
            AdbError::NotFound => failure_missing(),
            AdbError::InvalidResponse(_) => RuntimeFailure {
                kind: RuntimeFailureKind::InvalidVersionOutput,
                message: "The selected file did not return a valid ADB version response.".into(),
            },
            _ => RuntimeFailure {
                kind: RuntimeFailureKind::ExecutionFailed,
                message: "ADB executable validation failed.".into(),
            },
        })?;
    Ok(ValidatedRuntime {
        source: RuntimeSource::Custom,
        path,
        version: info
            .version
            .unwrap_or_else(|| "Unknown package version".into()),
        protocol_version: info.protocol_version.ok_or(RuntimeFailure {
            kind: RuntimeFailureKind::InvalidVersionOutput,
            message: "The selected executable did not report an ADB protocol version.".into(),
        })?,
    })
}

fn managed_candidate(data_dir: &Path) -> Result<PathBuf, RuntimeFailure> {
    let directory = data_dir.join(MANAGED_DIRECTORY);
    let executable = directory.join(if cfg!(windows) { "adb.exe" } else { "adb" });
    let fastboot = directory.join(if cfg!(windows) {
        "fastboot.exe"
    } else {
        "fastboot"
    });
    let properties = directory.join("source.properties");
    if !executable.is_file() || !fastboot.is_file() || !properties.is_file() {
        return Err(RuntimeFailure {
            kind: RuntimeFailureKind::IncompleteInstallation,
            message: "The managed Platform Tools installation is missing required files.".into(),
        });
    }
    let receipt_path = directory.join(MANAGED_INSTALL_RECEIPT);
    if receipt_path.exists() {
        let receipt: ManagedInstallReceipt = fs::read(&receipt_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| RuntimeFailure {
                kind: RuntimeFailureKind::IncompleteInstallation,
                message: "The managed Platform Tools installation record is invalid.".into(),
            })?;
        if receipt.version.is_empty()
            || receipt.required_files.is_empty()
            || receipt.required_files.iter().any(|relative| {
                relative.as_os_str().is_empty()
                    || relative.is_absolute()
                    || relative
                        .components()
                        .any(|component| !matches!(component, std::path::Component::Normal(_)))
                    || !directory.join(relative).is_file()
            })
        {
            return Err(RuntimeFailure {
                kind: RuntimeFailureKind::IncompleteInstallation,
                message: "The managed Platform Tools installation is missing required files."
                    .into(),
            });
        }
    }
    canonical_executable(executable).map_err(|mut failure| {
        if failure.kind == RuntimeFailureKind::Missing {
            failure.kind = RuntimeFailureKind::IncompleteInstallation;
        }
        failure
    })
}

fn managed_installation_present(data_dir: &Path) -> bool {
    fs::symlink_metadata(data_dir.join(MANAGED_DIRECTORY)).is_ok()
}

#[cfg(target_os = "linux")]
fn rename_directory_no_replace(
    source: &Path,
    destination: &Path,
) -> Result<(), ManagedCommitError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let source =
        CString::new(source.as_os_str().as_bytes()).map_err(|_| ManagedCommitError::Failed)?;
    let destination =
        CString::new(destination.as_os_str().as_bytes()).map_err(|_| ManagedCommitError::Failed)?;
    // renameat2 with RENAME_NOREPLACE is required: plain rename can replace an
    // empty destination directory after an external filesystem race.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::AlreadyExists {
        Err(ManagedCommitError::Conflict)
    } else {
        Err(ManagedCommitError::Failed)
    }
}

#[cfg(target_os = "windows")]
fn rename_directory_no_replace(
    source: &Path,
    destination: &Path,
) -> Result<(), ManagedCommitError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    // MoveFileW fails when the destination exists (unlike replace-capable APIs).
    let result = unsafe { MoveFileW(source.as_ptr(), destination.as_ptr()) };
    if result != 0 {
        Ok(())
    } else {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::AlreadyExists {
            Err(ManagedCommitError::Conflict)
        } else {
            Err(ManagedCommitError::Failed)
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn rename_directory_no_replace(
    _source: &Path,
    _destination: &Path,
) -> Result<(), ManagedCommitError> {
    Err(ManagedCommitError::Failed)
}

fn canonical_executable(path: PathBuf) -> Result<PathBuf, RuntimeFailure> {
    if !path.is_absolute() {
        return Err(RuntimeFailure {
            kind: RuntimeFailureKind::InvalidPath,
            message: "ADB executable path must be absolute.".into(),
        });
    }
    let metadata = fs::metadata(&path).map_err(|_| failure_missing())?;
    if !metadata.is_file() {
        return Err(RuntimeFailure {
            kind: RuntimeFailureKind::InvalidPath,
            message: "The selected ADB path is not a file.".into(),
        });
    }
    super::resolver::canonical_executable(&path).map_err(|error| {
        if error.kind() == io::ErrorKind::PermissionDenied {
            RuntimeFailure {
                kind: RuntimeFailureKind::NotExecutable,
                message: "The selected ADB file is not executable.".into(),
            }
        } else {
            failure_missing()
        }
    })
}

fn failure_missing() -> RuntimeFailure {
    RuntimeFailure {
        kind: RuntimeFailureKind::Missing,
        message: "The selected ADB runtime could not be found.".into(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    struct FixedInspector {
        result: std::sync::Mutex<Result<binary::AdbInfo, AdbError>>,
    }

    impl RuntimeInspector for FixedInspector {
        fn inspect(&self, executable: PathBuf) -> InspectFuture {
            let mut result = self.result.lock().unwrap().clone();
            if let Ok(info) = &mut result {
                info.path = Some(executable.to_string_lossy().into_owned());
            }
            Box::pin(async move { result })
        }
    }

    fn fixture_inspector() -> std::sync::Arc<FixedInspector> {
        std::sync::Arc::new(FixedInspector {
            result: std::sync::Mutex::new(Ok(binary::AdbInfo {
                available: true,
                path: None,
                protocol_version: Some("1.0.41".into()),
                version: Some("35.0.2-12147458".into()),
            })),
        })
    }

    fn executable_fixture(root: &Path) -> PathBuf {
        fs::create_dir_all(root).unwrap();
        let path = root.join(if cfg!(windows) { "adb.exe" } else { "adb" });
        fs::write(&path, b"synthetic executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn test_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("adb-runtime-{name}-{}", std::process::id()))
    }

    pub(crate) async fn manager_with_selected_custom_runtime(name: &str) -> RuntimeManager {
        let root = test_root(name);
        let _ = fs::remove_dir_all(&root);
        let executable = executable_fixture(&root);
        let manager = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            fixture_inspector(),
        )
        .unwrap();
        manager
            .select(RuntimeSource::Custom, Some(executable))
            .await
            .unwrap();
        manager
    }

    pub(crate) fn manager_with_missing_custom_runtime(name: &str) -> RuntimeManager {
        static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(1);
        let root = test_root(&format!(
            "{name}-{}",
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        let config_dir = root.join("config");
        fs::create_dir_all(&config_dir).unwrap();
        let preference = RuntimePreference {
            source: RuntimeSource::Custom,
            custom_path: Some(root.join("missing-adb")),
        };
        fs::write(
            config_dir.join(PREFERENCE_FILE),
            serde_json::to_vec(&preference).unwrap(),
        )
        .unwrap();
        RuntimeManager::with_inspector(config_dir, root.join("data"), fixture_inspector()).unwrap()
    }

    pub(crate) fn manager_with_unavailable_custom_runtime(name: &str) -> RuntimeManager {
        manager_with_missing_custom_runtime(name)
    }

    #[test]
    fn system_path_resolution_ignores_relative_and_non_executable_candidates() {
        let root = std::env::temp_dir().join(format!("adb-runtime-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let first = root.join("relative");
        let second = root.join("absolute");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let executable_name = if cfg!(windows) { "adb.exe" } else { "adb" };
        #[cfg(unix)]
        fs::write(first.join(executable_name), b"not executable").unwrap();
        fs::write(second.join(executable_name), b"fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                first.join(executable_name),
                fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            fs::set_permissions(
                second.join(executable_name),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let path = std::env::join_paths([PathBuf::from("relative"), first.clone(), second.clone()])
            .unwrap();
        assert_eq!(
            crate::adb::resolver::resolve_from(Some(&path), cfg!(windows)).unwrap(),
            second.join(executable_name).canonicalize().unwrap()
        );
        assert!(crate::adb::resolver::resolve_from(None, cfg!(windows)).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn managed_runtime_requires_complete_layout_and_can_be_selected() {
        let root = std::env::temp_dir().join(format!("adb-managed-test-{}", std::process::id()));
        let directory = root.join(MANAGED_DIRECTORY);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&directory).unwrap();
        assert_eq!(
            managed_candidate(&root).unwrap_err().kind,
            RuntimeFailureKind::IncompleteInstallation
        );
        let adb = directory.join(if cfg!(windows) { "adb.exe" } else { "adb" });
        let fastboot = directory.join(if cfg!(windows) {
            "fastboot.exe"
        } else {
            "fastboot"
        });
        fs::write(&adb, b"fixture").unwrap();
        fs::write(&fastboot, b"fixture").unwrap();
        fs::write(directory.join("source.properties"), b"Pkg.Revision=35.0.2").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&adb, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(managed_candidate(&root).is_ok());
        let runtime =
            RuntimeManager::with_inspector(root.join("config"), root.clone(), fixture_inspector())
                .unwrap();
        let validated = runtime.validate_managed_candidate().await;
        assert!(validated.valid);
        assert_eq!(validated.source, RuntimeSource::Managed);
        assert_eq!(
            validated.path.as_deref(),
            Some(adb.to_string_lossy().as_ref())
        );
        let selected = runtime.select(RuntimeSource::Managed, None).await.unwrap();
        assert_eq!(selected.source, RuntimeSource::Managed);
        assert!(selected.available);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn managed_commit_rejects_destination_created_by_external_race() {
        let root = test_root("managed-commit-race");
        let _ = fs::remove_dir_all(&root);
        let data = root.join("data");
        let staging = data.join(".adb-platform-tools-install/stage-fixture");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("adb"), b"synthetic staged runtime").unwrap();
        let runtime =
            RuntimeManager::with_inspector(root.join("config"), data.clone(), fixture_inspector())
                .unwrap();

        // Simulate another process creating the destination after installation
        // preparation. The no-replace rename must preserve the external content.
        let destination = data.join(MANAGED_DIRECTORY);
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("keep"), b"user data").unwrap();
        assert_eq!(
            runtime.commit_managed_install(&staging, "37.0.1", &["adb".into()]),
            Err(ManagedCommitError::Conflict)
        );
        assert_eq!(fs::read(destination.join("keep")).unwrap(), b"user data");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn relative_custom_executable_is_rejected() {
        assert_eq!(
            canonical_executable(PathBuf::from("adb")).unwrap_err().kind,
            RuntimeFailureKind::InvalidPath
        );
    }

    #[test]
    fn managed_installation_presence_is_distinct_from_candidate_validity() {
        let root = test_root("managed-presence");
        let _ = fs::remove_dir_all(&root);
        assert!(!managed_installation_present(&root));
        fs::create_dir_all(root.join(MANAGED_DIRECTORY)).unwrap();
        assert!(managed_installation_present(&root));
        assert_eq!(
            managed_candidate(&root).unwrap_err().kind,
            RuntimeFailureKind::IncompleteInstallation
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn custom_directory_and_non_executable_candidates_are_rejected() {
        let root = test_root("invalid-path");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        assert_eq!(
            canonical_executable(root.clone()).unwrap_err().kind,
            RuntimeFailureKind::InvalidPath
        );
        #[cfg(unix)]
        {
            let file = root.join("adb");
            fs::write(&file, b"not executable").unwrap();
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                canonical_executable(file).unwrap_err().kind,
                RuntimeFailureKind::NotExecutable
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn custom_absolute_path_is_inspected_and_selection_persists() {
        let root = test_root("custom-selection");
        let _ = fs::remove_dir_all(&root);
        let executable = executable_fixture(&root.join("bin"));
        let runtime = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            fixture_inspector(),
        )
        .unwrap();
        let candidate = runtime.validate_custom_candidate(executable.clone()).await;
        assert!(candidate.valid);
        assert_eq!(candidate.protocol_version.as_deref(), Some("1.0.41"));

        let selected = runtime
            .select(RuntimeSource::Custom, Some(executable.clone()))
            .await
            .unwrap();
        assert!(selected.available);
        assert_eq!(selected.source, RuntimeSource::Custom);
        assert_eq!(
            selected.path.as_deref(),
            Some(executable.to_string_lossy().as_ref())
        );

        let reloaded = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            fixture_inspector(),
        )
        .unwrap();
        let refreshed = reloaded.refresh().await;
        assert_eq!(refreshed.source, RuntimeSource::Custom);
        assert!(refreshed.available);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn failed_candidate_validation_preserves_previous_runtime_selection() {
        let root = test_root("preserve-selection");
        let _ = fs::remove_dir_all(&root);
        let executable = executable_fixture(&root.join("bin"));
        let inspector = fixture_inspector();
        let runtime = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            inspector.clone(),
        )
        .unwrap();
        runtime
            .select(RuntimeSource::Custom, Some(executable.clone()))
            .await
            .unwrap();
        *inspector.result.lock().unwrap() = Err(AdbError::Timeout);
        assert!(
            runtime
                .select(RuntimeSource::Custom, Some(executable))
                .await
                .is_err()
        );
        assert_eq!(runtime.snapshot().source, RuntimeSource::Custom);
        assert!(runtime.snapshot().available);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn changed_candidate_is_rejected_without_replacing_saved_selection() {
        let root = test_root("candidate-changed");
        let _ = fs::remove_dir_all(&root);
        let first = executable_fixture(&root.join("first"));
        let second = executable_fixture(&root.join("second"));
        let runtime = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            fixture_inspector(),
        )
        .unwrap();
        runtime
            .select(RuntimeSource::Custom, Some(first.clone()))
            .await
            .unwrap();
        let saved = fs::read(root.join("config").join(PREFERENCE_FILE)).unwrap();
        let failure = runtime
            .select_candidate(RuntimeSource::Custom, Some(second), Some(first.clone()))
            .await
            .unwrap_err();
        assert_eq!(failure.kind, RuntimeFailureKind::CandidateChanged);
        assert_eq!(
            runtime.snapshot().path.as_deref(),
            Some(first.to_string_lossy().as_ref())
        );
        assert_eq!(
            fs::read(root.join("config").join(PREFERENCE_FILE)).unwrap(),
            saved
        );
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn preference_persistence_failure_preserves_previous_preference_and_snapshot() {
        let root = test_root("preference-persist-failure");
        let _ = fs::remove_dir_all(&root);
        let first = executable_fixture(&root.join("first"));
        let second = executable_fixture(&root.join("second"));
        let config = root.join("config");
        let backup = root.join("saved-config");
        let runtime =
            RuntimeManager::with_inspector(config.clone(), root.join("data"), fixture_inspector())
                .unwrap();
        runtime
            .select(RuntimeSource::Custom, Some(first.clone()))
            .await
            .unwrap();
        let previous = fs::read(config.join(PREFERENCE_FILE)).unwrap();
        fs::rename(&config, &backup).unwrap();
        fs::write(&config, b"occupy config path").unwrap();
        let failure = runtime
            .select(RuntimeSource::Custom, Some(second))
            .await
            .unwrap_err();
        assert_eq!(failure.kind, RuntimeFailureKind::PreferenceUnavailable);
        assert_eq!(
            runtime.snapshot().path.as_deref(),
            Some(first.to_string_lossy().as_ref())
        );
        assert!(runtime.snapshot().available);
        assert_eq!(fs::read(backup.join(PREFERENCE_FILE)).unwrap(), previous);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn selected_runtime_disappearance_publishes_recovery_required_state() {
        let root = test_root("disappeared-runtime");
        let _ = fs::remove_dir_all(&root);
        let executable = executable_fixture(&root.join("bin"));
        let runtime = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            fixture_inspector(),
        )
        .unwrap();
        runtime
            .select(RuntimeSource::Custom, Some(executable.clone()))
            .await
            .unwrap();
        fs::remove_file(executable).unwrap();
        assert!(runtime.selected_runtime().await.is_err());
        let snapshot = runtime.snapshot();
        assert!(!snapshot.available);
        assert!(snapshot.recovery_required);
        assert_eq!(snapshot.readiness, RuntimeReadiness::SelectedRuntimeMissing);
        executable_fixture(&root.join("bin"));
        assert!(runtime.selected_runtime().await.is_ok());
        assert!(runtime.snapshot().available);
        assert!(!runtime.snapshot().recovery_required);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn selected_custom_runtime_missing_does_not_fall_back_to_system() {
        let root = test_root("no-fallback");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("config")).unwrap();
        let preference = RuntimePreference {
            source: RuntimeSource::Custom,
            custom_path: Some(root.join("gone-adb")),
        };
        fs::write(
            root.join("config").join(PREFERENCE_FILE),
            serde_json::to_vec(&preference).unwrap(),
        )
        .unwrap();
        let runtime = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            fixture_inspector(),
        )
        .unwrap();
        let snapshot = runtime.refresh().await;
        assert_eq!(snapshot.source, RuntimeSource::Custom);
        assert_eq!(snapshot.readiness, RuntimeReadiness::SelectedRuntimeMissing);
        assert!(snapshot.recovery_required);
        assert!(!snapshot.available);
        assert!(runtime.selected_runtime().await.is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn timeout_and_malformed_inspection_are_typed_and_sanitized() {
        let root = test_root("typed-validation");
        let _ = fs::remove_dir_all(&root);
        let executable = executable_fixture(&root.join("bin"));
        let inspector = fixture_inspector();
        let runtime = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            inspector.clone(),
        )
        .unwrap();
        *inspector.result.lock().unwrap() = Err(AdbError::Timeout);
        let timed_out = runtime.validate_custom_candidate(executable.clone()).await;
        assert_eq!(
            timed_out.failure.unwrap().kind,
            RuntimeFailureKind::ValidationTimeout
        );
        *inspector.result.lock().unwrap() = Err(AdbError::InvalidResponse("raw output".into()));
        let malformed = runtime.validate_custom_candidate(executable).await;
        let failure = malformed.failure.unwrap();
        assert_eq!(failure.kind, RuntimeFailureKind::InvalidVersionOutput);
        assert!(!failure.message.contains("raw output"));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn concurrent_selection_requests_serialize_and_publish_ordered_snapshots() {
        let root = test_root("concurrent-selection");
        let _ = fs::remove_dir_all(&root);
        let executable = executable_fixture(&root.join("bin"));
        let runtime = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            fixture_inspector(),
        )
        .unwrap();
        let (first, second) = tokio::join!(
            runtime.select(RuntimeSource::Custom, Some(executable.clone())),
            runtime.select(RuntimeSource::Custom, Some(executable))
        );
        let first = first.unwrap();
        let second = second.unwrap();
        assert_ne!(first.revision, second.revision);
        assert_eq!(
            runtime.snapshot().revision,
            first.revision.max(second.revision)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn readiness_reports_first_launch_absence_and_corrupt_preference_recovery() {
        let runtime = RuntimeManager::default();
        let first_launch = Selection {
            preference: RuntimePreference {
                source: RuntimeSource::System,
                custom_path: None,
            },
            has_saved_preference: false,
            load_failure: None,
        };
        assert_eq!(
            runtime
                .failure_snapshot(&first_launch, failure_missing())
                .readiness,
            RuntimeReadiness::NoRuntimeFound
        );
        let corrupt_preference = Selection {
            preference: first_launch.preference,
            has_saved_preference: true,
            load_failure: Some(RuntimeFailure {
                kind: RuntimeFailureKind::PreferenceUnavailable,
                message: "invalid preference".into(),
            }),
        };
        assert_eq!(
            runtime
                .failure_snapshot(
                    &corrupt_preference,
                    corrupt_preference.load_failure.clone().unwrap(),
                )
                .readiness,
            RuntimeReadiness::RecoveryRequired
        );
    }

    #[tokio::test]
    async fn corrupt_saved_preference_is_not_treated_as_first_launch() {
        let root = test_root("corrupt-preference");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("config")).unwrap();
        fs::write(root.join("config").join(PREFERENCE_FILE), b"not json").unwrap();
        let runtime = RuntimeManager::with_inspector(
            root.join("config"),
            root.join("data"),
            fixture_inspector(),
        )
        .unwrap();
        let snapshot = runtime.refresh().await;
        assert_eq!(snapshot.readiness, RuntimeReadiness::RecoveryRequired);
        assert!(snapshot.recovery_required);
        assert_eq!(
            snapshot.failure.unwrap().kind,
            RuntimeFailureKind::PreferenceUnavailable
        );
        let _ = fs::remove_dir_all(root);
    }
}
