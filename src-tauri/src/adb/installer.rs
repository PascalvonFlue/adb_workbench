use std::collections::HashSet;
use std::future::Future;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;

use super::{runtime::RuntimeManager, server::ServerSupervisor};

const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_EXPANDED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ENTRIES: usize = 10_000;
const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
const DOWNLOAD_DEADLINE: Duration = Duration::from_secs(180);
const MAX_REDIRECTS: usize = 5;
const STAGING_DIRECTORY: &str = ".adb-platform-tools-install";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InstallerStage {
    Idle,
    Preparing,
    Downloading,
    Verifying,
    Extracting,
    Validating,
    Committing,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InstallerFailureKind {
    UnsupportedPlatform,
    VerificationUnavailable,
    LicenseNotAccepted,
    DownloadUnavailable,
    NetworkFailure,
    DownloadTimeout,
    DownloadSizeExceeded,
    IntegrityVerificationFailure,
    InvalidArchive,
    UnsafeArchiveEntry,
    ExtractionFailure,
    InsufficientStorage,
    RuntimeValidationFailure,
    InstallationConflict,
    CommitFailure,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallerFailure {
    pub kind: InstallerFailureKind,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallerSnapshot {
    pub revision: u64,
    pub available: bool,
    pub license: Option<LicenseReference>,
    pub availability_failure: Option<InstallerFailure>,
    pub stage: InstallerStage,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub failure: Option<InstallerFailure>,
    pub installed_version: Option<String>,
}

/// Read-only, backend-derived installation offer. It exposes only a manifest
/// entry selected for this host; callers cannot choose a URL or destination.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallerOffer {
    pub available: bool,
    pub failure: Option<InstallerFailure>,
    pub version: Option<String>,
    pub host_os: Option<HostOs>,
    pub host_architecture: Option<HostArchitecture>,
    pub source_url: Option<String>,
    pub expected_download_bytes: Option<u64>,
    pub maximum_download_bytes: Option<u64>,
    pub managed_destination: String,
    pub license: Option<LicenseReference>,
    pub license_text: String,
    pub current_terms_url: String,
    pub current_terms_date: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HostOs {
    Linux,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostArchitecture {
    X86_64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LicenseReference {
    pub id: String,
    pub revision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LicenseAcceptance {
    pub accepted: bool,
    pub id: String,
    pub revision: String,
    pub current_terms_accepted: bool,
    pub current_terms_date: String,
}

#[derive(Debug, Clone)]
pub struct ArtifactSpec {
    pub version: String,
    pub os: HostOs,
    pub architecture: HostArchitecture,
    pub url: String,
    pub sha256: [u8; 32],
    pub expected_size: Option<u64>,
    pub max_size: u64,
    pub archive_root: String,
    pub required_files: Vec<String>,
    pub executable_files: Vec<String>,
    pub license: LicenseReference,
    pub provenance: String,
}

const ANDROID_SDK_LICENSE_REVISION: &str =
    "sha256:1f8729233617b193fd619213792ae16a41b95d2bbbf525dfe66998252ba68b16";
const CURRENT_GOOGLE_TERMS_DATE: &str = "2026-04-28";
const CURRENT_GOOGLE_TERMS_URL: &str = "https://developer.android.com/studio/terms";
const MAX_PRODUCTION_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

// Reviewed locally against maintainer-provided official repository metadata and
// archives on 2026-12-10. See ADB_PLATFORM_TOOLS_ARTIFACT_REVIEW.md.
fn production_artifacts() -> Vec<ArtifactSpec> {
    vec![
        ArtifactSpec {
            version: "37.0.3".into(),
            os: HostOs::Linux,
            architecture: HostArchitecture::X86_64,
            url: "https://dl.google.com/android/repository/platform-tools_r37.0.3-linux.zip"
                .into(),
            sha256: [
                0x21, 0x45, 0x48, 0x14, 0x6c, 0xad, 0xb2, 0xca, 0x35, 0x08, 0x14, 0x3d, 0x8a,
                0x1d, 0x4b, 0xe4, 0xc5, 0x9d, 0xe5, 0xbb, 0x83, 0x72, 0x53, 0xe3, 0xed, 0xe8,
                0x9e, 0xd7, 0x4c, 0xf4, 0x50, 0xd1,
            ],
            expected_size: Some(9_571_024),
            max_size: MAX_PRODUCTION_ARCHIVE_BYTES,
            archive_root: "platform-tools".into(),
            required_files: vec![
                "NOTICE.txt",
                "adb",
                "etc1tool",
                "fastboot",
                "hprof-conv",
                "lib64/libc++.so",
                "make_f2fs",
                "make_f2fs_casefold",
                "mke2fs",
                "mke2fs.conf",
                "source.properties",
                "sqlite3",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            executable_files: vec![
                "adb",
                "etc1tool",
                "fastboot",
                "hprof-conv",
                "lib64/libc++.so",
                "make_f2fs",
                "make_f2fs_casefold",
                "mke2fs",
                "sqlite3",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            license: LicenseReference {
                id: "android-sdk-license".into(),
                revision: ANDROID_SDK_LICENSE_REVISION.into(),
            },
            provenance: "Maintainer-provided Google repository2-1.xml and official 37.0.3 Linux archive; local size/SHA-1/SHA-256 verification and static inventory review on 2026-12-10; no second acquisition.".into(),
        },
        ArtifactSpec {
            version: "37.0.3".into(),
            os: HostOs::Windows,
            architecture: HostArchitecture::X86_64,
            url: "https://dl.google.com/android/repository/platform-tools_r37.0.3-win.zip".into(),
            sha256: [
                0x89, 0xd1, 0x08, 0x36, 0x0a, 0x3b, 0xf2, 0x92, 0x4d, 0x3b, 0xea, 0x83, 0x72,
                0x39, 0xed, 0xac, 0xcc, 0x22, 0xfd, 0x6f, 0xf5, 0xbe, 0xfd, 0x37, 0x87, 0xc4,
                0x34, 0x8a, 0x9f, 0xe4, 0xf0, 0x9d,
            ],
            expected_size: Some(8_188_601),
            max_size: MAX_PRODUCTION_ARCHIVE_BYTES,
            archive_root: "platform-tools".into(),
            required_files: vec![
                "adb.exe",
                "AdbWinApi.dll",
                "AdbWinUsbApi.dll",
                "etc1tool.exe",
                "fastboot.exe",
                "hprof-conv.exe",
                "make_f2fs.exe",
                "make_f2fs_casefold.exe",
                "mke2fs.conf",
                "mke2fs.exe",
                "NOTICE.txt",
                "source.properties",
                "sqlite3.exe",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            executable_files: vec![
                "adb.exe",
                "etc1tool.exe",
                "fastboot.exe",
                "hprof-conv.exe",
                "make_f2fs.exe",
                "make_f2fs_casefold.exe",
                "mke2fs.exe",
                "sqlite3.exe",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            license: LicenseReference {
                id: "android-sdk-license".into(),
                revision: ANDROID_SDK_LICENSE_REVISION.into(),
            },
            provenance: "Maintainer-provided Google repository2-1.xml and official 37.0.3 Windows archive; local size/SHA-1/SHA-256 verification and static inventory review on 2026-12-10; x86 PE binaries run on x64 Windows through WOW64; no second acquisition.".into(),
        },
    ]
}

type DownloadFuture = Pin<Box<dyn Future<Output = Result<(), InstallerFailure>> + Send>>;
type ProgressCallback = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

trait DownloadProvider: Send + Sync {
    fn download(
        &self,
        url: String,
        output: PathBuf,
        max_size: u64,
        cancel: CancellationToken,
        progress: ProgressCallback,
    ) -> DownloadFuture;
}

struct GoogleDownloadProvider;

impl DownloadProvider for GoogleDownloadProvider {
    fn download(
        &self,
        url: String,
        output: PathBuf,
        max_size: u64,
        cancel: CancellationToken,
        progress: ProgressCallback,
    ) -> DownloadFuture {
        Box::pin(async move {
            let deadline = Instant::now() + DOWNLOAD_DEADLINE;
            let client = reqwest::Client::builder()
                .connect_timeout(CONNECT_DEADLINE)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| failure(InstallerFailureKind::DownloadUnavailable))?;
            let mut current = Url::parse(&url)
                .map_err(|_| failure(InstallerFailureKind::VerificationUnavailable))?;
            let mut redirects = 0;
            let mut response = loop {
                check_cancelled(&cancel)?;
                if !approved_google_source(&current) {
                    return Err(failure(InstallerFailureKind::DownloadUnavailable));
                }
                let request = client.get(current.clone()).send();
                let response = tokio::time::timeout_at(
                    tokio::time::Instant::from_std(deadline),
                    async {
                        tokio::select! {
                            _ = cancel.cancelled() => Err(failure(InstallerFailureKind::Cancelled)),
                            response = request => response.map_err(|_| failure(InstallerFailureKind::NetworkFailure)),
                        }
                    },
                )
                .await
                .map_err(|_| failure(InstallerFailureKind::DownloadTimeout))??;
                if response.status().is_redirection() {
                    if redirects >= MAX_REDIRECTS {
                        return Err(failure(InstallerFailureKind::DownloadUnavailable));
                    }
                    redirects += 1;
                    let location = response
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|value| value.to_str().ok())
                        .ok_or_else(|| failure(InstallerFailureKind::DownloadUnavailable))?;
                    current = current
                        .join(location)
                        .map_err(|_| failure(InstallerFailureKind::DownloadUnavailable))?;
                    continue;
                }
                if !response.status().is_success() {
                    return Err(failure(InstallerFailureKind::DownloadUnavailable));
                }
                break response;
            };
            let total = response.content_length();
            if total.is_some_and(|size| size > max_size) {
                return Err(failure(InstallerFailureKind::DownloadSizeExceeded));
            }
            let mut file = tokio::fs::File::create(output)
                .await
                .map_err(map_fs_failure)?;
            let mut downloaded = 0_u64;
            loop {
                let next = tokio::time::timeout_at(
                    tokio::time::Instant::from_std(deadline),
                    async {
                        tokio::select! {
                            _ = cancel.cancelled() => Err(failure(InstallerFailureKind::Cancelled)),
                            item = response.chunk() => item.map_err(|_| failure(InstallerFailureKind::NetworkFailure)),
                        }
                    },
                )
                .await
                .map_err(|_| failure(InstallerFailureKind::DownloadTimeout))??;
                let Some(chunk) = next else { break };
                downloaded = downloaded
                    .checked_add(chunk.len() as u64)
                    .ok_or_else(|| failure(InstallerFailureKind::DownloadSizeExceeded))?;
                if downloaded > max_size {
                    return Err(failure(InstallerFailureKind::DownloadSizeExceeded));
                }
                tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
                    .await
                    .map_err(map_fs_failure)?;
                progress(downloaded, total);
            }
            tokio::io::AsyncWriteExt::flush(&mut file)
                .await
                .map_err(map_fs_failure)?;
            Ok(())
        })
    }
}

pub struct Installer {
    data_dir: PathBuf,
    snapshot: watch::Sender<InstallerSnapshot>,
    revision: Arc<AtomicU64>,
    active: AtomicBool,
    cancel_token: Mutex<Option<CancellationToken>>,
    commit_started: AtomicBool,
    provider: Arc<dyn DownloadProvider>,
    manifest: Vec<ArtifactSpec>,
}

impl Installer {
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_provider(
            data_dir,
            Arc::new(GoogleDownloadProvider),
            production_artifacts(),
        )
    }

    fn with_provider(
        data_dir: PathBuf,
        provider: Arc<dyn DownloadProvider>,
        manifest: Vec<ArtifactSpec>,
    ) -> Self {
        let target = current_target();
        let artifact = target.and_then(|target| select_artifact(&manifest, target));
        let availability_failure = if target.is_none() {
            Some(failure(InstallerFailureKind::UnsupportedPlatform))
        } else if artifact.is_none()
            || artifact.is_some_and(|artifact| validate_artifact(artifact).is_err())
        {
            Some(failure(InstallerFailureKind::VerificationUnavailable))
        } else {
            None
        };
        let (snapshot, _) = watch::channel(InstallerSnapshot {
            revision: 0,
            available: availability_failure.is_none(),
            license: artifact.map(|artifact| artifact.license.clone()),
            availability_failure,
            stage: InstallerStage::Idle,
            downloaded_bytes: 0,
            total_bytes: None,
            failure: None,
            installed_version: None,
        });
        Self {
            data_dir,
            snapshot,
            revision: Arc::new(AtomicU64::new(0)),
            active: AtomicBool::new(false),
            cancel_token: Mutex::new(None),
            commit_started: AtomicBool::new(false),
            provider,
            manifest,
        }
        .tap_cleanup()
    }

    pub fn snapshot(&self) -> InstallerSnapshot {
        self.snapshot.borrow().clone()
    }

    pub fn offer(&self, managed_destination: &Path) -> InstallerOffer {
        let target = current_target();
        let artifact = target.and_then(|target| select_artifact(&self.manifest, target));
        let mut failure_kind = if target.is_none() {
            Some(InstallerFailureKind::UnsupportedPlatform)
        } else if artifact.is_none()
            || artifact.is_some_and(|entry| validate_artifact(entry).is_err())
        {
            Some(InstallerFailureKind::VerificationUnavailable)
        } else {
            None
        };
        if failure_kind.is_none() {
            match std::fs::symlink_metadata(managed_destination) {
                Ok(_) => failure_kind = Some(InstallerFailureKind::InstallationConflict),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => failure_kind = Some(InstallerFailureKind::InstallationConflict),
            }
        }
        let entry = artifact.filter(|_| failure_kind.is_none());
        InstallerOffer {
            available: entry.is_some(),
            failure: failure_kind.map(failure),
            version: entry.map(|item| item.version.clone()),
            host_os: entry.map(|item| item.os),
            host_architecture: entry.map(|item| item.architecture),
            source_url: entry.map(|item| item.url.clone()),
            expected_download_bytes: entry.and_then(|item| item.expected_size),
            maximum_download_bytes: entry.map(|item| item.max_size),
            managed_destination: managed_destination.to_string_lossy().into_owned(),
            license: entry.map(|item| item.license.clone()),
            license_text: include_str!("android-sdk-license.txt").to_owned(),
            current_terms_url: CURRENT_GOOGLE_TERMS_URL.into(),
            current_terms_date: CURRENT_GOOGLE_TERMS_DATE.into(),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<InstallerSnapshot> {
        self.snapshot.subscribe()
    }

    pub async fn cancel(&self) -> bool {
        let token = self.cancel_token.lock().await;
        if !self.active.load(Ordering::Acquire) || self.commit_started.load(Ordering::Acquire) {
            return false;
        }
        if let Some(token) = token.as_ref() {
            token.cancel();
            true
        } else {
            false
        }
    }

    pub async fn install(
        &self,
        acceptance: LicenseAcceptance,
        runtime: &RuntimeManager,
        server: &ServerSupervisor,
    ) -> Result<InstallerSnapshot, InstallerFailure> {
        if self
            .active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(failure(InstallerFailureKind::InstallationConflict));
        }
        let _active = ActiveGuard(&self.active);
        self.commit_started.store(false, Ordering::Release);
        let target =
            current_target().ok_or_else(|| failure(InstallerFailureKind::UnsupportedPlatform));
        let result = match target {
            Ok((os, architecture)) => {
                let artifact = select_artifact(&self.manifest, (os, architecture))
                    .cloned()
                    .ok_or_else(|| failure(InstallerFailureKind::VerificationUnavailable));
                match artifact {
                    Ok(artifact) => {
                        self.install_artifact(artifact, acceptance, runtime, server)
                            .await
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(version) => {
                self.publish(InstallerStage::Completed, 0, None, None, Some(version));
                Ok(self.snapshot())
            }
            Err(error) => {
                let stage = if error.kind == InstallerFailureKind::Cancelled {
                    InstallerStage::Cancelled
                } else {
                    InstallerStage::Failed
                };
                let current = self.snapshot();
                self.publish(
                    stage,
                    current.downloaded_bytes,
                    current.total_bytes,
                    Some(error.clone()),
                    None,
                );
                Err(error)
            }
        }
    }

    async fn install_artifact(
        &self,
        artifact: ArtifactSpec,
        acceptance: LicenseAcceptance,
        runtime: &RuntimeManager,
        server: &ServerSupervisor,
    ) -> Result<String, InstallerFailure> {
        validate_artifact(&artifact)?;
        if !acceptance.accepted
            || acceptance.id != artifact.license.id
            || acceptance.revision != artifact.license.revision
            || !acceptance.current_terms_accepted
            || acceptance.current_terms_date != CURRENT_GOOGLE_TERMS_DATE
        {
            return Err(failure(InstallerFailureKind::LicenseNotAccepted));
        }
        let token = CancellationToken::new();
        *self.cancel_token.lock().await = Some(token.clone());
        self.publish(InstallerStage::Preparing, 0, None, None, None);
        let stage_root = create_owned_staging(&self.data_dir)?;
        let _cleanup = StagingGuard(stage_root.clone());
        let archive = stage_root.join("platform-tools.zip");
        self.publish(InstallerStage::Downloading, 0, None, None, None);
        let progress_snapshot = self.snapshot.clone();
        let revision = self.revision.clone();
        let progress: ProgressCallback = Arc::new(move |downloaded, total| {
            publish_snapshot(
                &progress_snapshot,
                &revision,
                InstallerStage::Downloading,
                downloaded,
                total,
                None,
                None,
            );
        });
        self.provider
            .download(
                artifact.url.clone(),
                archive.clone(),
                artifact.max_size.min(MAX_ARCHIVE_BYTES),
                token.clone(),
                progress,
            )
            .await?;
        check_cancelled(&token)?;
        let archive_metadata = std::fs::metadata(&archive).map_err(map_fs_failure)?;
        if archive_metadata.len() > artifact.max_size.min(MAX_ARCHIVE_BYTES)
            || artifact
                .expected_size
                .is_some_and(|expected| archive_metadata.len() != expected)
        {
            return Err(failure(InstallerFailureKind::DownloadSizeExceeded));
        }
        self.publish(
            InstallerStage::Verifying,
            archive_metadata.len(),
            artifact.expected_size,
            None,
            None,
        );
        let verify_path = archive.clone();
        let verify_digest = artifact.sha256;
        let verify_token = token.clone();
        tokio::task::spawn_blocking(move || {
            verify_sha256(&verify_path, &verify_digest, &verify_token)
        })
        .await
        .map_err(|_| failure(InstallerFailureKind::IntegrityVerificationFailure))??;
        check_cancelled(&token)?;

        self.publish(
            InstallerStage::Extracting,
            archive_metadata.len(),
            artifact.expected_size,
            None,
            None,
        );
        let payload = stage_root.join("payload");
        let spec = artifact.clone();
        let extract_token = token.clone();
        let extracted = tokio::task::spawn_blocking(move || {
            extract_archive(&archive, &payload, &spec, &extract_token)
        })
        .await
        .map_err(|_| failure(InstallerFailureKind::ExtractionFailure))??;
        check_cancelled(&token)?;

        self.publish(
            InstallerStage::Validating,
            archive_metadata.len(),
            artifact.expected_size,
            None,
            None,
        );
        let adb = extracted.join(if artifact.os == HostOs::Windows {
            "adb.exe"
        } else {
            "adb"
        });
        let validation = runtime.validate_managed_executable(&adb);
        let _validated = tokio::select! {
            _ = token.cancelled() => return Err(failure(InstallerFailureKind::Cancelled)),
            result = validation => result.map_err(|_| failure(InstallerFailureKind::RuntimeValidationFailure))?,
        };
        check_cancelled(&token)?;

        self.publish(InstallerStage::Committing, 0, None, None, None);
        // From this point cancellation is rejected. The commit is a single
        // platform no-replace directory rename coordinated by ServerSupervisor.
        let token_guard = self.cancel_token.lock().await;
        self.commit_started.store(true, Ordering::Release);
        if token.is_cancelled() {
            self.commit_started.store(false, Ordering::Release);
            return Err(failure(InstallerFailureKind::Cancelled));
        }
        drop(token_guard);
        server
            .commit_managed_install(extracted, &artifact.version, &artifact.required_files)
            .await
            .map_err(failure)?;
        Ok(artifact.version)
    }

    fn publish(
        &self,
        stage: InstallerStage,
        downloaded: u64,
        total: Option<u64>,
        failure: Option<InstallerFailure>,
        installed_version: Option<String>,
    ) {
        publish_snapshot(
            &self.snapshot,
            &self.revision,
            stage,
            downloaded,
            total,
            failure,
            installed_version,
        );
    }

    fn tap_cleanup(self) -> Self {
        cleanup_abandoned_staging(&self.data_dir);
        self
    }

    pub fn spawn_event_bridge(app: tauri::AppHandle) {
        use tauri::{Emitter, Manager};
        tauri::async_runtime::spawn(async move {
            let mut receiver = app.state::<Installer>().subscribe();
            loop {
                let snapshot = receiver.borrow_and_update().clone();
                if app.emit("adb://installer-snapshot", snapshot).is_err() {
                    break;
                }
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        });
    }
}

struct ActiveGuard<'a>(&'a AtomicBool);
impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct StagingGuard(PathBuf);
impl Drop for StagingGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn current_target() -> Option<(HostOs, HostArchitecture)> {
    supported_target(std::env::consts::OS, std::env::consts::ARCH)
}

fn supported_target(os: &str, architecture: &str) -> Option<(HostOs, HostArchitecture)> {
    if architecture != "x86_64" {
        return None;
    }
    let os = match os {
        "linux" => HostOs::Linux,
        "windows" => HostOs::Windows,
        _ => return None,
    };
    Some((os, HostArchitecture::X86_64))
}

fn select_artifact(
    manifest: &[ArtifactSpec],
    target: (HostOs, HostArchitecture),
) -> Option<&ArtifactSpec> {
    manifest
        .iter()
        .find(|entry| entry.os == target.0 && entry.architecture == target.1)
}

fn validate_artifact(artifact: &ArtifactSpec) -> Result<(), InstallerFailure> {
    let expected_filename = format!(
        "platform-tools_r{}-{}.zip",
        artifact.version,
        match artifact.os {
            HostOs::Linux => "linux",
            HostOs::Windows => "win",
        }
    );
    let source_is_pinned_name = Url::parse(&artifact.url).ok().is_some_and(|url| {
        approved_google_source(&url)
            && url.path() == format!("/android/repository/{expected_filename}")
    });
    if artifact.sha256.iter().all(|byte| *byte == 0)
        || artifact.provenance.trim().is_empty()
        || artifact.max_size == 0
        || artifact.max_size > MAX_ARCHIVE_BYTES
        || artifact.expected_size == Some(0)
        || !valid_version(&artifact.version)
        || artifact.license.id.trim().is_empty()
        || artifact.license.revision.trim().is_empty()
        || artifact
            .expected_size
            .is_some_and(|size| size > artifact.max_size)
        || !source_is_pinned_name
        || !safe_relative_path(&artifact.archive_root).is_some()
        || artifact.required_files.is_empty()
        || artifact.executable_files.is_empty()
        || artifact
            .executable_files
            .iter()
            .any(|path| !artifact.required_files.contains(path))
        || artifact
            .required_files
            .iter()
            .any(|path| safe_relative_path(path).is_none())
    {
        return Err(failure(InstallerFailureKind::VerificationUnavailable));
    }
    Ok(())
}

fn approved_google_source(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("dl.google.com")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none_or(|port| port == 443)
        && url.path().starts_with("/android/repository/")
        && url.query().is_none()
        && url.fragment().is_none()
}

fn valid_version(version: &str) -> bool {
    let parts = version.split('.').collect::<Vec<_>>();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn create_owned_staging(data_dir: &Path) -> Result<PathBuf, InstallerFailure> {
    std::fs::create_dir_all(data_dir).map_err(map_fs_failure)?;
    let owner = data_dir.join(STAGING_DIRECTORY);
    std::fs::create_dir_all(&owner).map_err(map_fs_failure)?;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    for _ in 0..16 {
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = owner.join(format!("stage-{}-{nonce}", std::process::id()));
        match std::fs::create_dir(&path) {
            Ok(()) => {
                if let Err(error) =
                    std::fs::write(path.join(".workbench-installer-stage"), b"adb-workbench\n")
                {
                    let _ = std::fs::remove_dir_all(&path);
                    return Err(map_fs_failure(error));
                }
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(map_io_failure(error)),
        }
    }
    Err(failure(InstallerFailureKind::InstallationConflict))
}

fn cleanup_abandoned_staging(data_dir: &Path) {
    let owner = data_dir.join(STAGING_DIRECTORY);
    let Ok(entries) = std::fs::read_dir(&owner) else {
        return;
    };
    let cutoff = std::time::SystemTime::now().checked_sub(Duration::from_secs(24 * 60 * 60));
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir()
            || !entry.file_name().to_string_lossy().starts_with("stage-")
            || std::fs::read(path.join(".workbench-installer-stage"))
                .ok()
                .as_deref()
                != Some(b"adb-workbench\n")
        {
            continue;
        }
        let stale = cutoff.is_some_and(|cutoff| {
            std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| modified < cutoff)
        });
        if stale {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn verify_sha256(
    archive: &Path,
    expected: &[u8; 32],
    cancel: &CancellationToken,
) -> Result<(), InstallerFailure> {
    let mut file = std::fs::File::open(archive).map_err(map_fs_failure)?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        check_cancelled(cancel)?;
        let count = file.read(&mut buffer).map_err(map_fs_failure)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    let actual = digest.finalize();
    if actual.as_slice() != expected {
        return Err(failure(InstallerFailureKind::IntegrityVerificationFailure));
    }
    Ok(())
}

fn extract_archive(
    archive: &Path,
    output: &Path,
    spec: &ArtifactSpec,
    cancel: &CancellationToken,
) -> Result<PathBuf, InstallerFailure> {
    std::fs::create_dir(output).map_err(map_fs_failure)?;
    let file = std::fs::File::open(archive).map_err(map_fs_failure)?;
    let mut zip =
        zip::ZipArchive::new(file).map_err(|_| failure(InstallerFailureKind::InvalidArchive))?;
    if zip.len() > MAX_ENTRIES {
        return Err(failure(InstallerFailureKind::UnsafeArchiveEntry));
    }
    let root = safe_relative_path(&spec.archive_root)
        .ok_or_else(|| failure(InstallerFailureKind::UnsafeArchiveEntry))?;
    let mut seen = HashSet::new();
    let mut expanded = 0_u64;
    for index in 0..zip.len() {
        check_cancelled(cancel)?;
        let mut entry = zip
            .by_index(index)
            .map_err(|_| failure(InstallerFailureKind::InvalidArchive))?;
        let raw_name = entry
            .name()
            .map_err(|_| failure(InstallerFailureKind::InvalidArchive))?
            .replace('\\', "/");
        if raw_name.len() > 4096 {
            return Err(failure(InstallerFailureKind::UnsafeArchiveEntry));
        }
        let relative = safe_relative_path(&raw_name)
            .ok_or_else(|| failure(InstallerFailureKind::UnsafeArchiveEntry))?;
        if entry.is_symlink() {
            return Err(failure(InstallerFailureKind::UnsafeArchiveEntry));
        }
        if entry.unix_mode().is_some_and(|mode| {
            let kind = mode & 0o170000;
            kind != 0 && kind != 0o100000 && kind != 0o040000
        }) {
            return Err(failure(InstallerFailureKind::UnsafeArchiveEntry));
        }
        let normalized = relative.to_string_lossy().to_lowercase();
        if !seen.insert(normalized) {
            return Err(failure(InstallerFailureKind::UnsafeArchiveEntry));
        }
        let Some(stripped) = relative.strip_prefix(&root).ok() else {
            return Err(failure(InstallerFailureKind::InvalidArchive));
        };
        if stripped.as_os_str().is_empty() {
            continue;
        }
        let size = entry.size();
        expanded = bounded_expanded_size(expanded, size)?;
        let destination = output.join(stripped);
        if !destination.starts_with(output) {
            return Err(failure(InstallerFailureKind::UnsafeArchiveEntry));
        }
        if entry.is_dir() {
            std::fs::create_dir_all(&destination).map_err(map_fs_failure)?;
            continue;
        }
        let parent = destination
            .parent()
            .ok_or_else(|| failure(InstallerFailureKind::UnsafeArchiveEntry))?;
        std::fs::create_dir_all(parent).map_err(map_fs_failure)?;
        let mut output_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
            .map_err(map_fs_failure)?;
        let mut copied = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            check_cancelled(cancel)?;
            let count = entry
                .read(&mut buffer)
                .map_err(|_| failure(InstallerFailureKind::InvalidArchive))?;
            if count == 0 {
                break;
            }
            copied += count as u64;
            if copied > size {
                return Err(failure(InstallerFailureKind::InvalidArchive));
            }
            output_file
                .write_all(&buffer[..count])
                .map_err(map_fs_failure)?;
        }
        if copied != size {
            return Err(failure(InstallerFailureKind::InvalidArchive));
        }
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            let safe_mode = (mode & 0o777) & !0o6000;
            std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(safe_mode))
                .map_err(map_fs_failure)?;
        }
    }
    for required in &spec.required_files {
        let relative = safe_relative_path(required)
            .ok_or_else(|| failure(InstallerFailureKind::VerificationUnavailable))?;
        let path = output.join(relative);
        if !path.is_file() {
            return Err(failure(InstallerFailureKind::RuntimeValidationFailure));
        }
    }
    #[cfg(unix)]
    for executable in &spec.executable_files {
        use std::os::unix::fs::PermissionsExt;
        let relative = safe_relative_path(executable)
            .ok_or_else(|| failure(InstallerFailureKind::VerificationUnavailable))?;
        std::fs::set_permissions(
            output.join(relative),
            std::fs::Permissions::from_mode(0o755),
        )
        .map_err(map_fs_failure)?;
    }
    Ok(output.to_path_buf())
}

fn safe_relative_path(input: &str) -> Option<PathBuf> {
    if input.is_empty() || input.starts_with('/') || input.starts_with('\\') {
        return None;
    }
    let normalized = input.replace('\\', "/");
    let normalized = normalized.trim_end_matches('/');
    if normalized.starts_with("//") || normalized.contains(':') || normalized.contains('\0') {
        return None;
    }
    let mut path = PathBuf::new();
    for part in normalized.split('/') {
        match part {
            "" | "." => return None,
            ".." => return None,
            value => path.push(value),
        }
    }
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(path)
}

fn bounded_expanded_size(current: u64, entry_size: u64) -> Result<u64, InstallerFailure> {
    let total = current
        .checked_add(entry_size)
        .ok_or_else(|| failure(InstallerFailureKind::UnsafeArchiveEntry))?;
    if entry_size > MAX_ENTRY_BYTES || total > MAX_EXPANDED_BYTES {
        return Err(failure(InstallerFailureKind::UnsafeArchiveEntry));
    }
    Ok(total)
}

fn check_cancelled(token: &CancellationToken) -> Result<(), InstallerFailure> {
    if token.is_cancelled() {
        Err(failure(InstallerFailureKind::Cancelled))
    } else {
        Ok(())
    }
}

fn failure(kind: InstallerFailureKind) -> InstallerFailure {
    let message = match kind {
        InstallerFailureKind::UnsupportedPlatform => {
            "Managed Platform Tools installation is not supported on this platform."
        }
        InstallerFailureKind::VerificationUnavailable => {
            "No reviewed Platform Tools artifact is available for this platform."
        }
        InstallerFailureKind::LicenseNotAccepted => {
            "Accept the current Android SDK license before installing Platform Tools."
        }
        InstallerFailureKind::DownloadUnavailable => {
            "The approved Platform Tools download is unavailable."
        }
        InstallerFailureKind::NetworkFailure => {
            "The Platform Tools download failed due to a network error."
        }
        InstallerFailureKind::DownloadTimeout => {
            "The Platform Tools download exceeded its deadline."
        }
        InstallerFailureKind::DownloadSizeExceeded => {
            "The Platform Tools archive exceeded its approved size limit."
        }
        InstallerFailureKind::IntegrityVerificationFailure => {
            "The Platform Tools archive did not match its reviewed SHA-256 pin."
        }
        InstallerFailureKind::InvalidArchive => {
            "The Platform Tools archive is malformed or incomplete."
        }
        InstallerFailureKind::UnsafeArchiveEntry => {
            "The Platform Tools archive contains an unsafe or excessive entry."
        }
        InstallerFailureKind::ExtractionFailure => {
            "The Platform Tools archive could not be extracted safely."
        }
        InstallerFailureKind::InsufficientStorage => {
            "There is not enough storage to install Platform Tools."
        }
        InstallerFailureKind::RuntimeValidationFailure => {
            "The staged Platform Tools runtime failed validation."
        }
        InstallerFailureKind::InstallationConflict => {
            "An installation cannot start because another operation is active or the managed destination is occupied. Existing files are left unchanged."
        }
        InstallerFailureKind::CommitFailure => {
            "The managed Platform Tools installation could not be committed safely."
        }
        InstallerFailureKind::Cancelled => "Platform Tools installation was cancelled.",
    };
    InstallerFailure {
        kind,
        message: message.into(),
    }
}

fn map_fs_failure(error: std::io::Error) -> InstallerFailure {
    map_io_failure(error)
}

fn map_io_failure(error: std::io::Error) -> InstallerFailure {
    if error.kind() == std::io::ErrorKind::StorageFull {
        failure(InstallerFailureKind::InsufficientStorage)
    } else {
        failure(InstallerFailureKind::ExtractionFailure)
    }
}

fn publish_snapshot(
    sender: &watch::Sender<InstallerSnapshot>,
    revision: &AtomicU64,
    stage: InstallerStage,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    failure: Option<InstallerFailure>,
    installed_version: Option<String>,
) {
    let current = sender.borrow().clone();
    sender.send_replace(InstallerSnapshot {
        revision: revision.fetch_add(1, Ordering::AcqRel) + 1,
        available: current.available,
        license: current.license,
        availability_failure: current.availability_failure,
        stage,
        downloaded_bytes,
        total_bytes,
        failure,
        installed_version,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::AtomicUsize;
    use zip::write::SimpleFileOptions;

    struct FixtureProvider {
        archive: Vec<u8>,
        mode: FixtureMode,
        calls: AtomicUsize,
    }

    #[derive(Clone, Copy)]
    enum FixtureMode {
        Normal,
        UnknownLength,
        Cancel,
        Timeout,
    }

    impl DownloadProvider for FixtureProvider {
        fn download(
            &self,
            _url: String,
            output: PathBuf,
            _max_size: u64,
            cancel: CancellationToken,
            progress: ProgressCallback,
        ) -> DownloadFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let archive = self.archive.clone();
            let mode = self.mode;
            Box::pin(async move {
                if matches!(mode, FixtureMode::Cancel) {
                    cancel.cancel();
                    return Err(failure(InstallerFailureKind::Cancelled));
                }
                if matches!(mode, FixtureMode::Timeout) {
                    return Err(failure(InstallerFailureKind::DownloadTimeout));
                }
                std::fs::write(&output, &archive).map_err(map_fs_failure)?;
                progress(
                    archive.len() as u64,
                    match mode {
                        FixtureMode::UnknownLength => None,
                        _ => Some(archive.len() as u64),
                    },
                );
                Ok(())
            })
        }
    }

    struct FixedInspector;

    impl super::super::runtime::RuntimeInspector for FixedInspector {
        fn inspect(&self, executable: PathBuf) -> super::super::runtime::InspectFuture {
            Box::pin(async move {
                Ok(super::super::binary::AdbInfo {
                    available: true,
                    path: Some(executable.to_string_lossy().into_owned()),
                    protocol_version: Some("1.0.41".into()),
                    version: Some("fixture-platform-tools".into()),
                })
            })
        }
    }

    struct PausingInspector(Arc<tokio::sync::Notify>);

    impl super::super::runtime::RuntimeInspector for PausingInspector {
        fn inspect(&self, _executable: PathBuf) -> super::super::runtime::InspectFuture {
            let started = self.0.clone();
            Box::pin(async move {
                started.notify_one();
                std::future::pending().await
            })
        }
    }

    struct InvalidInspector;

    impl super::super::runtime::RuntimeInspector for InvalidInspector {
        fn inspect(&self, _executable: PathBuf) -> super::super::runtime::InspectFuture {
            Box::pin(async {
                Err(super::super::error::AdbError::InvalidResponse(
                    "fixture".into(),
                ))
            })
        }
    }

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);

    fn temp_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "adb-installer-test-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        // Temporary names can survive a prior test process if its PID is reused.
        // This path is generated exclusively by this fixture.
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    fn fixture_archive(extra: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (path, bytes, mode) in extra {
            writer
                .start_file(
                    format!("platform-tools/{path}"),
                    options.unix_permissions(*mode),
                )
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn valid_archive() -> Vec<u8> {
        fixture_archive(&[
            ("adb", b"synthetic-adb", 0o100755),
            ("fastboot", b"synthetic-fastboot", 0o100755),
            ("source.properties", b"Pkg.Revision=37.0.1\n", 0o100644),
            ("AdbWinApi.dll", b"fixture-dll", 0o100644),
            ("AdbWinUsbApi.dll", b"fixture-dll", 0o100644),
            ("NOTICE.txt", b"synthetic license notice", 0o100644),
        ])
    }

    fn artifact(archive: &[u8]) -> ArtifactSpec {
        ArtifactSpec {
            version: "37.0.1".into(),
            os: HostOs::Linux,
            architecture: HostArchitecture::X86_64,
            url: "https://dl.google.com/android/repository/platform-tools_r37.0.1-linux.zip".into(),
            sha256: Sha256::digest(archive).into(),
            expected_size: Some(archive.len() as u64),
            max_size: MAX_ARCHIVE_BYTES,
            archive_root: "platform-tools".into(),
            required_files: vec![
                "adb".into(),
                "fastboot".into(),
                "source.properties".into(),
                "AdbWinApi.dll".into(),
                "AdbWinUsbApi.dll".into(),
            ],
            executable_files: vec!["adb".into(), "fastboot".into()],
            license: LicenseReference {
                id: "android-sdk-license".into(),
                revision: "fixture-license-rev".into(),
            },
            provenance: "synthetic fixture; not a production artifact pin".into(),
        }
    }

    fn acceptance(spec: &ArtifactSpec) -> LicenseAcceptance {
        LicenseAcceptance {
            accepted: true,
            id: spec.license.id.clone(),
            revision: spec.license.revision.clone(),
            current_terms_accepted: true,
            current_terms_date: CURRENT_GOOGLE_TERMS_DATE.into(),
        }
    }

    fn runtime_manager(root: &Path) -> Arc<RuntimeManager> {
        Arc::new(
            RuntimeManager::with_inspector(
                root.join("config"),
                root.join("data"),
                Arc::new(FixedInspector),
            )
            .unwrap(),
        )
    }

    fn make_installer(root: &Path, archive: Vec<u8>, mode: FixtureMode) -> Installer {
        let spec = artifact(&archive);
        Installer::with_provider(
            root.join("data"),
            Arc::new(FixtureProvider {
                archive,
                mode,
                calls: AtomicUsize::new(0),
            }),
            vec![spec],
        )
    }

    #[test]
    fn supported_platform_policy_is_linux_or_windows_x86_64_only() {
        assert_eq!(
            supported_target("linux", "x86_64"),
            Some((HostOs::Linux, HostArchitecture::X86_64))
        );
        assert_eq!(
            supported_target("windows", "x86_64"),
            Some((HostOs::Windows, HostArchitecture::X86_64))
        );
        for target in [
            ("linux", "aarch64"),
            ("windows", "x86"),
            ("macos", "x86_64"),
            ("freebsd", "x86_64"),
        ] {
            assert_eq!(supported_target(target.0, target.1), None);
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert_eq!(
            current_target(),
            Some((HostOs::Linux, HostArchitecture::X86_64))
        );
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        assert_eq!(
            current_target(),
            Some((HostOs::Windows, HostArchitecture::X86_64))
        );
        #[cfg(not(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "windows", target_arch = "x86_64")
        )))]
        assert_eq!(current_target(), None);
    }

    #[test]
    fn embedded_license_text_matches_the_manifest_fingerprint() {
        let digest = Sha256::digest(include_bytes!("android-sdk-license.txt"));
        let actual = format!(
            "sha256:{}",
            digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        assert_eq!(actual, ANDROID_SDK_LICENSE_REVISION);
        assert!(
            include_str!("android-sdk-license.txt")
                .contains("Android Software Development Kit License Agreement")
        );
    }

    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64")
    ))]
    #[test]
    fn production_offer_is_manifest_derived_and_reports_existing_destination() {
        let root = temp_root();
        let installer = Installer::new(root.clone());
        let destination = root.join("platform-tools");
        let offer = installer.offer(&destination);
        assert!(offer.available);
        assert_eq!(offer.version.as_deref(), Some("37.0.3"));
        assert!(
            offer
                .source_url
                .as_deref()
                .unwrap()
                .starts_with("https://dl.google.com/android/repository/platform-tools_r37.0.3-")
        );
        assert_eq!(offer.license.as_ref().unwrap().id, "android-sdk-license");
        assert_eq!(offer.license_text, include_str!("android-sdk-license.txt"));
        std::fs::create_dir_all(&destination).unwrap();
        let conflicting = installer.offer(&destination);
        assert!(!conflicting.available);
        let conflict = conflicting.failure.unwrap();
        assert_eq!(conflict.kind, InstallerFailureKind::InstallationConflict);
        assert!(
            conflict
                .message
                .contains("Existing files are left unchanged")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn synthetic_manifest_selects_only_matching_os_and_architecture() {
        let bytes = valid_archive();
        let linux = artifact(&bytes);
        let mut windows = linux.clone();
        windows.os = HostOs::Windows;
        windows.url =
            "https://dl.google.com/android/repository/platform-tools_r37.0.1-win.zip".into();
        let manifest = vec![linux, windows];
        assert_eq!(
            select_artifact(&manifest, (HostOs::Linux, HostArchitecture::X86_64))
                .unwrap()
                .os,
            HostOs::Linux
        );
        assert_eq!(
            select_artifact(&manifest, (HostOs::Windows, HostArchitecture::X86_64))
                .unwrap()
                .os,
            HostOs::Windows
        );
    }

    #[test]
    fn production_manifest_matches_reviewed_artifact_metadata() {
        let manifest = production_artifacts();
        assert_eq!(manifest.len(), 2);

        let linux = manifest
            .iter()
            .find(|artifact| artifact.os == HostOs::Linux)
            .unwrap();
        assert_eq!(linux.version, "37.0.3");
        assert_eq!(linux.architecture, HostArchitecture::X86_64);
        assert_eq!(
            linux.url,
            "https://dl.google.com/android/repository/platform-tools_r37.0.3-linux.zip"
        );
        assert_eq!(linux.expected_size, Some(9_571_024));
        assert_eq!(linux.max_size, 128 * 1024 * 1024);
        assert_eq!(linux.archive_root, "platform-tools");
        assert_eq!(linux.license.id, "android-sdk-license");
        assert_eq!(linux.license.revision, ANDROID_SDK_LICENSE_REVISION);
        assert_eq!(
            linux
                .sha256
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            "214548146cadb2ca3508143d8a1d4be4c59de5bb837253e3ede89ed74cf450d1"
        );
        assert_eq!(
            linux.required_files,
            [
                "NOTICE.txt",
                "adb",
                "etc1tool",
                "fastboot",
                "hprof-conv",
                "lib64/libc++.so",
                "make_f2fs",
                "make_f2fs_casefold",
                "mke2fs",
                "mke2fs.conf",
                "source.properties",
                "sqlite3",
            ]
            .map(str::to_owned)
        );
        assert!(validate_artifact(linux).is_ok());

        let windows = manifest
            .iter()
            .find(|artifact| artifact.os == HostOs::Windows)
            .unwrap();
        assert_eq!(windows.version, "37.0.3");
        assert_eq!(windows.architecture, HostArchitecture::X86_64);
        assert_eq!(
            windows.url,
            "https://dl.google.com/android/repository/platform-tools_r37.0.3-win.zip"
        );
        assert_eq!(windows.expected_size, Some(8_188_601));
        assert_eq!(windows.max_size, 128 * 1024 * 1024);
        assert_eq!(windows.archive_root, "platform-tools");
        assert_eq!(windows.license.id, "android-sdk-license");
        assert_eq!(windows.license.revision, ANDROID_SDK_LICENSE_REVISION);
        assert_eq!(
            windows
                .sha256
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            "89d108360a3bf2924d3bea837239edaccc22fd6ff5befd3787c4348a9fe4f09d"
        );
        assert!(windows.required_files.contains(&"AdbWinApi.dll".to_owned()));
        assert!(
            windows
                .required_files
                .contains(&"AdbWinUsbApi.dll".to_owned())
        );
        assert!(windows.required_files.contains(&"NOTICE.txt".to_owned()));
        assert_eq!(
            windows.executable_files,
            [
                "adb.exe",
                "etc1tool.exe",
                "fastboot.exe",
                "hprof-conv.exe",
                "make_f2fs.exe",
                "make_f2fs_casefold.exe",
                "mke2fs.exe",
                "sqlite3.exe",
            ]
            .map(str::to_owned)
        );
        assert!(validate_artifact(windows).is_ok());
    }

    #[test]
    fn production_manifest_selects_exact_supported_hosts() {
        let manifest = production_artifacts();
        let linux = select_artifact(&manifest, (HostOs::Linux, HostArchitecture::X86_64)).unwrap();
        let windows =
            select_artifact(&manifest, (HostOs::Windows, HostArchitecture::X86_64)).unwrap();
        assert_eq!(linux.os, HostOs::Linux);
        assert_eq!(windows.os, HostOs::Windows);
    }

    #[test]
    fn artifact_requires_exact_official_versioned_url_and_provenance() {
        let bytes = valid_archive();
        let mut spec = artifact(&bytes);
        assert!(validate_artifact(&spec).is_ok());
        spec.url =
            "https://dl.google.com/android/repository/platform-tools-latest-linux.zip".into();
        assert_eq!(
            validate_artifact(&spec).unwrap_err().kind,
            InstallerFailureKind::VerificationUnavailable
        );
        spec.url = "https://example.invalid/platform-tools.zip".into();
        assert_eq!(
            validate_artifact(&spec).unwrap_err().kind,
            InstallerFailureKind::VerificationUnavailable
        );
    }

    #[test]
    fn redirect_policy_accepts_only_exact_google_https_repository_urls() {
        for allowed in [
            "https://dl.google.com/android/repository/platform-tools_r37.0.1-linux.zip",
            "https://dl.google.com:443/android/repository/platform-tools_r37.0.1-linux.zip",
        ] {
            assert!(approved_google_source(&Url::parse(allowed).unwrap()));
        }
        for rejected in [
            "http://dl.google.com/android/repository/file.zip",
            "https://google.com/android/repository/file.zip",
            "https://dl.google.com.evil.invalid/android/repository/file.zip",
            "https://user@dl.google.com/android/repository/file.zip",
            "https://dl.google.com/elsewhere/file.zip",
            "https://dl.google.com/android/repository/file.zip?redirect=1",
        ] {
            assert!(!approved_google_source(&Url::parse(rejected).unwrap()));
        }
    }

    #[tokio::test]
    async fn successful_synthetic_install_preserves_layout_without_activation_or_server_mutation() {
        let root = temp_root();
        let archive = valid_archive();
        let spec = artifact(&archive);
        let installer = make_installer(&root, archive, FixtureMode::Normal);
        let runtime = runtime_manager(&root);
        let server = ServerSupervisor::new(runtime.clone());
        let snapshot = installer
            .install(acceptance(&spec), &runtime, &server)
            .await
            .unwrap();
        assert_eq!(snapshot.stage, InstallerStage::Completed);
        assert_eq!(snapshot.installed_version.as_deref(), Some("37.0.1"));
        assert_eq!(
            runtime.snapshot().source,
            super::super::runtime::RuntimeSource::System
        );
        let destination = runtime.managed_install_destination();
        for file in [
            "adb",
            "fastboot",
            "source.properties",
            "AdbWinApi.dll",
            "AdbWinUsbApi.dll",
            "NOTICE.txt",
        ] {
            assert!(destination.join(file).is_file(), "missing {file}");
        }
        assert_eq!(
            server.snapshot().lifecycle,
            super::super::server::LifecycleState::Checking
        );
        assert!(
            !root
                .join("data")
                .join(STAGING_DIRECTORY)
                .join("stage")
                .exists()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn production_installer_exposes_a_reviewed_candidate_without_starting_work() {
        let installer = Installer::new(temp_root());
        let snapshot = installer.snapshot();
        assert!(snapshot.available);
        assert!(snapshot.availability_failure.is_none());
        assert_eq!(snapshot.stage, InstallerStage::Idle);
        assert_eq!(snapshot.downloaded_bytes, 0);
    }

    #[tokio::test]
    async fn missing_or_mismatched_license_acceptance_prevents_download() {
        let root = temp_root();
        let archive = valid_archive();
        let spec = artifact(&archive);
        let provider = Arc::new(FixtureProvider {
            archive,
            mode: FixtureMode::Normal,
            calls: AtomicUsize::new(0),
        });
        let installer =
            Installer::with_provider(root.join("data"), provider.clone(), vec![spec.clone()]);
        let runtime = runtime_manager(&root);
        let server = ServerSupervisor::new(runtime.clone());
        let result = installer
            .install(
                LicenseAcceptance {
                    accepted: false,
                    id: spec.license.id.clone(),
                    revision: spec.license.revision.clone(),
                    current_terms_accepted: true,
                    current_terms_date: CURRENT_GOOGLE_TERMS_DATE.into(),
                },
                &runtime,
                &server,
            )
            .await;
        assert_eq!(
            result.unwrap_err().kind,
            InstallerFailureKind::LicenseNotAccepted
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);

        for (current_terms_accepted, current_terms_date) in
            [(false, CURRENT_GOOGLE_TERMS_DATE), (true, "2026-04-27")]
        {
            let rejected_provider = Arc::new(FixtureProvider {
                archive: valid_archive(),
                mode: FixtureMode::Normal,
                calls: AtomicUsize::new(0),
            });
            let rejected_installer = Installer::with_provider(
                root.join(format!("data-rejected-{current_terms_date}")),
                rejected_provider.clone(),
                vec![spec.clone()],
            );
            let rejected = rejected_installer
                .install(
                    LicenseAcceptance {
                        accepted: true,
                        id: spec.license.id.clone(),
                        revision: spec.license.revision.clone(),
                        current_terms_accepted,
                        current_terms_date: current_terms_date.into(),
                    },
                    &runtime,
                    &server,
                )
                .await;
            assert_eq!(
                rejected.unwrap_err().kind,
                InstallerFailureKind::LicenseNotAccepted
            );
            assert_eq!(rejected_provider.calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn digest_mismatch_cannot_commit_or_publish_runtime() {
        let root = temp_root();
        let archive = valid_archive();
        let mut spec = artifact(&archive);
        spec.sha256 = [7; 32];
        let provider = Arc::new(FixtureProvider {
            archive,
            mode: FixtureMode::Normal,
            calls: AtomicUsize::new(0),
        });
        let installer = Installer::with_provider(root.join("data"), provider, vec![spec.clone()]);
        let runtime = runtime_manager(&root);
        let server = ServerSupervisor::new(runtime.clone());
        let result = installer
            .install(acceptance(&spec), &runtime, &server)
            .await;
        assert_eq!(
            result.unwrap_err().kind,
            InstallerFailureKind::IntegrityVerificationFailure
        );
        assert!(!runtime.managed_install_destination().exists());
        assert!(!runtime.snapshot().managed_candidate_available);
    }

    #[tokio::test]
    async fn archive_size_limit_is_enforced_for_unknown_response_size() {
        let root = temp_root();
        let archive = valid_archive();
        let mut spec = artifact(&archive);
        spec.expected_size = None;
        spec.max_size = 1;
        let installer = Installer::with_provider(
            root.join("data"),
            Arc::new(FixtureProvider {
                archive,
                mode: FixtureMode::UnknownLength,
                calls: AtomicUsize::new(0),
            }),
            vec![spec.clone()],
        );
        let runtime = runtime_manager(&root);
        let server = ServerSupervisor::new(runtime.clone());
        let error = installer
            .install(acceptance(&spec), &runtime, &server)
            .await
            .unwrap_err();
        assert_eq!(error.kind, InstallerFailureKind::DownloadSizeExceeded);
        assert!(!runtime.managed_install_destination().exists());
    }

    #[tokio::test]
    async fn download_timeout_is_reported_and_staging_is_removed() {
        let root = temp_root();
        let archive = valid_archive();
        let spec = artifact(&archive);
        let installer = make_installer(&root, archive, FixtureMode::Timeout);
        let runtime = runtime_manager(&root);
        let server = ServerSupervisor::new(runtime.clone());
        let error = installer
            .install(acceptance(&spec), &runtime, &server)
            .await
            .unwrap_err();
        assert_eq!(error.kind, InstallerFailureKind::DownloadTimeout);
        assert_eq!(
            std::fs::read_dir(root.join("data").join(STAGING_DIRECTORY))
                .unwrap()
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn missing_companion_file_and_invalid_runtime_validation_abort_commit() {
        let root = temp_root();
        let archive = fixture_archive(&[("adb", b"adb", 0o100755)]);
        let mut spec = artifact(&archive);
        spec.required_files = vec!["adb".into(), "fastboot".into()];
        let installer = make_installer(&root, archive, FixtureMode::Normal);
        let runtime = runtime_manager(&root);
        let server = ServerSupervisor::new(runtime.clone());
        let error = installer
            .install(acceptance(&spec), &runtime, &server)
            .await
            .unwrap_err();
        assert_eq!(error.kind, InstallerFailureKind::RuntimeValidationFailure);
        assert!(!runtime.managed_install_destination().exists());

        let root = temp_root();
        let archive = valid_archive();
        let spec = artifact(&archive);
        let installer = make_installer(&root, archive, FixtureMode::Normal);
        let runtime = Arc::new(
            RuntimeManager::with_inspector(
                root.join("config"),
                root.join("data"),
                Arc::new(InvalidInspector),
            )
            .unwrap(),
        );
        let server = ServerSupervisor::new(runtime.clone());
        let error = installer
            .install(acceptance(&spec), &runtime, &server)
            .await
            .unwrap_err();
        assert_eq!(error.kind, InstallerFailureKind::RuntimeValidationFailure);
        assert!(!runtime.managed_install_destination().exists());
    }

    #[tokio::test]
    async fn cancellation_remains_effective_during_runtime_validation() {
        let root = temp_root();
        let archive = valid_archive();
        let spec = artifact(&archive);
        let installer = Arc::new(make_installer(&root, archive, FixtureMode::Normal));
        let started = Arc::new(tokio::sync::Notify::new());
        let runtime = Arc::new(
            RuntimeManager::with_inspector(
                root.join("config"),
                root.join("data"),
                Arc::new(PausingInspector(started.clone())),
            )
            .unwrap(),
        );
        let server = Arc::new(ServerSupervisor::new(runtime.clone()));
        let install = {
            let installer = installer.clone();
            let runtime = runtime.clone();
            let server = server.clone();
            let acceptance = acceptance(&spec);
            tokio::spawn(async move { installer.install(acceptance, &runtime, &server).await })
        };
        started.notified().await;
        assert!(installer.cancel().await);
        assert_eq!(
            install.await.unwrap().unwrap_err().kind,
            InstallerFailureKind::Cancelled
        );
        assert!(!runtime.managed_install_destination().exists());
    }

    #[tokio::test]
    async fn cancellation_during_download_cleans_owned_staging() {
        let root = temp_root();
        let archive = valid_archive();
        let spec = artifact(&archive);
        let installer = make_installer(&root, archive, FixtureMode::Cancel);
        let runtime = runtime_manager(&root);
        let server = ServerSupervisor::new(runtime.clone());
        let result = installer
            .install(acceptance(&spec), &runtime, &server)
            .await;
        assert_eq!(result.unwrap_err().kind, InstallerFailureKind::Cancelled);
        let staging = root.join("data").join(STAGING_DIRECTORY);
        assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
    }

    #[test]
    fn archive_paths_reject_traversal_absolute_drive_and_unc_forms() {
        for path in [
            "../outside",
            "platform-tools/../../outside",
            "/absolute",
            "C:/root",
            "\\\\server\\share",
            "a//b",
            "a/./b",
        ] {
            assert!(safe_relative_path(path).is_none(), "accepted {path}");
        }
        assert_eq!(
            safe_relative_path("platform-tools/").unwrap(),
            PathBuf::from("platform-tools")
        );
    }

    #[test]
    fn decompressed_size_limits_reject_entry_and_total_overflow() {
        assert_eq!(
            bounded_expanded_size(0, MAX_ENTRY_BYTES).unwrap(),
            MAX_ENTRY_BYTES
        );
        assert_eq!(
            bounded_expanded_size(MAX_EXPANDED_BYTES - 1, 2)
                .unwrap_err()
                .kind,
            InstallerFailureKind::UnsafeArchiveEntry
        );
        assert_eq!(
            bounded_expanded_size(0, MAX_ENTRY_BYTES + 1)
                .unwrap_err()
                .kind,
            InstallerFailureKind::UnsafeArchiveEntry
        );
    }

    #[test]
    fn extraction_rejects_case_collisions_symlinks_and_truncated_archives() {
        let root = temp_root();
        std::fs::create_dir_all(&root).unwrap();
        let token = CancellationToken::new();
        let spec = artifact(&valid_archive());
        let traversal = fixture_archive(&[("../escape", b"outside", 0o100644)]);
        let zip_path = root.join("traversal.zip");
        std::fs::write(&zip_path, traversal).unwrap();
        assert_eq!(
            extract_archive(&zip_path, &root.join("out0"), &spec, &token)
                .unwrap_err()
                .kind,
            InstallerFailureKind::UnsafeArchiveEntry
        );

        let collision =
            fixture_archive(&[("adb", b"first", 0o100755), ("ADB", b"second", 0o100755)]);
        let zip_path = root.join("collision.zip");
        std::fs::write(&zip_path, collision).unwrap();
        assert_eq!(
            extract_archive(&zip_path, &root.join("out1"), &spec, &token)
                .unwrap_err()
                .kind,
            InstallerFailureKind::UnsafeArchiveEntry
        );

        let mut symlink = fixture_archive(&[("adb", b"target", 0o100777)]);
        if let Some(offset) = symlink
            .windows(4)
            .position(|window| window == b"PK\x01\x02")
        {
            symlink[offset + 5] = 3; // Unix creator, external attributes carry the file type.
            symlink[offset + 40..offset + 42].copy_from_slice(&((0o120777_u16).to_le_bytes()));
        }
        let zip_path = root.join("symlink.zip");
        std::fs::write(&zip_path, symlink).unwrap();
        assert_eq!(
            extract_archive(&zip_path, &root.join("out2"), &spec, &token)
                .unwrap_err()
                .kind,
            InstallerFailureKind::UnsafeArchiveEntry
        );

        std::fs::write(root.join("truncated.zip"), b"PK\x03\x04broken").unwrap();
        assert_eq!(
            extract_archive(
                &root.join("truncated.zip"),
                &root.join("out3"),
                &spec,
                &token
            )
            .unwrap_err()
            .kind,
            InstallerFailureKind::InvalidArchive
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn preexisting_managed_destination_is_never_overwritten() {
        let root = temp_root();
        let archive = valid_archive();
        let spec = artifact(&archive);
        let installer = make_installer(&root, archive, FixtureMode::Normal);
        let runtime = runtime_manager(&root);
        let destination = runtime.managed_install_destination();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(destination.join("user-file"), b"preserve").unwrap();
        let server = ServerSupervisor::new(runtime.clone());
        let result = installer
            .install(acceptance(&spec), &runtime, &server)
            .await;
        assert_eq!(
            result.unwrap_err().kind,
            InstallerFailureKind::InstallationConflict
        );
        assert_eq!(
            std::fs::read(destination.join("user-file")).unwrap(),
            b"preserve"
        );
    }

    #[tokio::test]
    async fn concurrent_installation_is_rejected_and_progress_revisions_increase() {
        let root = temp_root();
        let archive = valid_archive();
        let spec = artifact(&archive);
        let installer = make_installer(&root, archive, FixtureMode::Normal);
        let runtime = runtime_manager(&root);
        let server = ServerSupervisor::new(runtime.clone());
        installer.active.store(true, Ordering::Release);
        let result = installer
            .install(acceptance(&spec), &runtime, &server)
            .await;
        assert_eq!(
            result.unwrap_err().kind,
            InstallerFailureKind::InstallationConflict
        );
        let before = installer.snapshot().revision;
        installer.publish(InstallerStage::Downloading, 12, None, None, None);
        assert!(installer.snapshot().revision > before);
    }

    #[tokio::test]
    async fn unknown_download_length_is_supported_and_success_refreshes_candidate_only() {
        let root = temp_root();
        let archive = valid_archive();
        let spec = artifact(&archive);
        let installer = make_installer(&root, archive, FixtureMode::UnknownLength);
        let runtime = runtime_manager(&root);
        let server = ServerSupervisor::new(runtime.clone());
        let result = installer
            .install(acceptance(&spec), &runtime, &server)
            .await
            .unwrap();
        assert_eq!(result.stage, InstallerStage::Completed);
        assert!(runtime.snapshot().managed_candidate_available);
        assert_eq!(
            runtime.snapshot().source,
            super::super::runtime::RuntimeSource::System
        );
    }
}
