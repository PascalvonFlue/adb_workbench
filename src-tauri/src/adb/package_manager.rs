//! Internal read-only package inspection service, models and parsers.
//!
//! Commands are fixed and run over the existing ADB smart-socket/shell-v2
//! infrastructure. The service uses existing server and tracker authorities
//! and has no terminal-session or device-registry ownership.

use std::{collections::HashSet, fmt, future::Future, pin::Pin, sync::Arc, time::Duration};

use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::watch,
    time::{Instant, timeout_at},
};

use super::{
    error::AdbError,
    port_mapping::validate_device_identity,
    protocol::{read_status, write_request},
    server::{self, ServerContinuityContext, ServerEndpoint, ServerSupervisor},
    supervisor::TrackerSupervisor,
};

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 4 * 1024;
const MAX_PACKAGES: usize = 50_000;
const MAX_PACKAGE_IDENTIFIER_BYTES: usize = 255;
const MAX_FEATURE_RESPONSE_BYTES: usize = 16 * 1024;
const MAX_SHELL_FRAME_BYTES: u32 = 1024 * 1024;
const MAX_RETAINED_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_DETAIL_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_DETAIL_PATHS: usize = 128;
const SHELL_READ_CHUNK_BYTES: usize = 16 * 1024;
const MAX_EMPTY_SHELL_FRAMES: usize = 1024;
const SETUP_DEADLINE: Duration = Duration::from_secs(8);
const PACKAGE_LISTING_DEADLINE: Duration = Duration::from_secs(60);
const PACKAGE_DETAIL_DEADLINE: Duration = Duration::from_secs(20);

/// The only user scope supported by the first package-list contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct AndroidUserId(u32);

impl AndroidUserId {
    pub(crate) const USER_0: Self = Self(0);
}

/// A validated Android package identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct PackageIdentifier(String);

impl PackageIdentifier {
    pub(crate) fn parse(value: &str) -> Result<Self, PackageManagerParseError> {
        if value == "android" {
            return Ok(Self(value.to_owned()));
        }
        if value.is_empty() || value.len() > MAX_PACKAGE_IDENTIFIER_BYTES {
            return Err(PackageManagerParseError::InvalidPackageIdentifier);
        }

        let mut segments = value.split('.');
        let valid_segment = |segment: &str| {
            !segment.is_empty()
                && segment.bytes().enumerate().all(|(index, byte)| {
                    if index == 0 {
                        byte.is_ascii_alphabetic() || byte == b'_'
                    } else {
                        byte.is_ascii_alphanumeric() || byte == b'_'
                    }
                })
        };

        let mut count = 0;
        if !segments.all(|segment| {
            count += 1;
            valid_segment(segment)
        }) || count < 2
        {
            return Err(PackageManagerParseError::InvalidPackageIdentifier);
        }

        Ok(Self(value.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PackageIdentifier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackageClassification {
    System,
    ThirdParty,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackageEnabledState {
    Enabled,
    Disabled,
    Unknown,
}

/// One row from the bulk package listing. Paths are device paths, not host paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackageListItem {
    pub(crate) package_id: PackageIdentifier,
    pub(crate) user_id: AndroidUserId,
    pub(crate) version_code: Option<u64>,
    pub(crate) source_path: Option<String>,
    pub(crate) classification: PackageClassification,
    pub(crate) enabled_state: PackageEnabledState,
}

/// Whether the selected package was present for user 0 when its paths were read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackageAvailability {
    Available,
    Unavailable,
}

/// On-demand package data. APK paths are device-side text and are never opened
/// or interpreted as host filesystem paths. AOSP path output does not label the
/// base APK separately from split APKs, so order is preserved without a role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackageDetail {
    pub(crate) package_id: PackageIdentifier,
    pub(crate) user_id: AndroidUserId,
    pub(crate) availability: PackageAvailability,
    pub(crate) apk_paths: Vec<String>,
    /// Left unavailable until a narrowly scoped, stable field format is proven.
    pub(crate) version_name: Option<String>,
}

/// Frontend-observed continuity evidence required to start a package request.
/// Serial and transport IDs alone may be reused after tracker/server loss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackageDeviceIdentity {
    pub(crate) serial: String,
    pub(crate) transport_id: u32,
    pub(crate) tracker_continuity_id: String,
    pub(crate) server_continuity_id: String,
    pub(crate) device_continuity_id: String,
}

/// Independently queried classification sets. These are not an atomic snapshot
/// with the base package listing; missing and conflicting membership is unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PackageClassificationListings {
    pub(crate) system: HashSet<PackageIdentifier>,
    pub(crate) third_party: HashSet<PackageIdentifier>,
    pub(crate) enabled: HashSet<PackageIdentifier>,
    pub(crate) disabled: HashSet<PackageIdentifier>,
}

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub(crate) enum PackageManagerParseError {
    #[error("package manager response exceeded its byte limit")]
    ResponseTooLarge,
    #[error("package manager response contained an overlong line")]
    LineTooLong,
    #[error("package manager response exceeded its package-count limit")]
    TooManyPackages,
    #[error("package detail response exceeded its APK-path limit")]
    TooManyPackagePaths,
    #[error("package manager response was not valid UTF-8")]
    InvalidEncoding,
    #[error("package manager response contained an unsupported control character")]
    InvalidControlCharacter,
    #[error("package manager response contained a malformed package row")]
    MalformedRow,
    #[error("package manager response contained an invalid package identifier")]
    InvalidPackageIdentifier,
    #[error("package manager response contained an invalid package path")]
    InvalidPackagePath,
    #[error("package manager response contained an invalid version code")]
    InvalidVersionCode,
    #[error("package manager response repeated a package identifier")]
    DuplicatePackage,
    #[error("package manager response repeated a version-code field")]
    DuplicateVersionCode,
}

/// Parses `pm list packages` rows for an explicit user scope.
///
/// Accepted AOSP row forms are `package:<id>` and
/// `package:<device-path>=<id>`, optionally followed by
/// `versionCode:<unsigned-decimal>`. Other non-empty fields are rejected so an
/// unexpected output format cannot be mistaken for complete package data.
pub(crate) fn parse_package_listing(
    response: &[u8],
    user_id: AndroidUserId,
) -> Result<Vec<PackageListItem>, PackageManagerParseError> {
    let text = checked_text(response)?;
    let mut packages = Vec::new();
    let mut seen = HashSet::new();

    for line in checked_lines(text)? {
        let mut fields = line.split_ascii_whitespace();
        let Some(package_field) = fields.next() else {
            continue;
        };
        let (package_id, source_path) = parse_package_field(package_field)?;
        let mut version_code = None;

        for field in fields {
            let Some(value) = field.strip_prefix("versionCode:") else {
                return Err(PackageManagerParseError::MalformedRow);
            };
            if version_code.is_some() {
                return Err(PackageManagerParseError::DuplicateVersionCode);
            }
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(PackageManagerParseError::InvalidVersionCode);
            }
            version_code = Some(
                value
                    .parse::<u64>()
                    .map_err(|_| PackageManagerParseError::InvalidVersionCode)?,
            );
        }

        if !seen.insert(package_id.clone()) {
            return Err(PackageManagerParseError::DuplicatePackage);
        }
        if packages.len() >= MAX_PACKAGES {
            return Err(PackageManagerParseError::TooManyPackages);
        }
        packages.push(PackageListItem {
            package_id,
            user_id,
            version_code,
            source_path,
            classification: PackageClassification::Unknown,
            enabled_state: PackageEnabledState::Unknown,
        });
    }

    Ok(packages)
}

/// Parses one filtered `pm list packages` response into package membership.
/// Duplicate rows and metadata-bearing rows are rejected rather than merged.
pub(crate) fn parse_classification_listing(
    response: &[u8],
) -> Result<HashSet<PackageIdentifier>, PackageManagerParseError> {
    let text = checked_text(response)?;
    let mut packages = HashSet::new();

    for line in checked_lines(text)? {
        let mut fields = line.split_ascii_whitespace();
        let Some(package_field) = fields.next() else {
            continue;
        };
        if fields.next().is_some() {
            return Err(PackageManagerParseError::MalformedRow);
        }
        let (package_id, source_path) = parse_package_field(package_field)?;
        if source_path.is_some() {
            return Err(PackageManagerParseError::MalformedRow);
        }
        if !packages.insert(package_id) {
            return Err(PackageManagerParseError::DuplicatePackage);
        }
        if packages.len() > MAX_PACKAGES {
            return Err(PackageManagerParseError::TooManyPackages);
        }
    }

    Ok(packages)
}

/// Joins independent filtered listings into the base rows. Membership absent
/// from both sides or present on both sides remains unknown. A package present
/// only in a classification query is ignored; callers must refresh rather than
/// treating the separate queries as one atomic device snapshot.
pub(crate) fn apply_classification_listings(
    packages: &mut [PackageListItem],
    listings: &PackageClassificationListings,
) {
    for package in packages {
        package.classification = match (
            listings.system.contains(&package.package_id),
            listings.third_party.contains(&package.package_id),
        ) {
            (true, false) => PackageClassification::System,
            (false, true) => PackageClassification::ThirdParty,
            (false, false) | (true, true) => PackageClassification::Unknown,
        };
        package.enabled_state = match (
            listings.enabled.contains(&package.package_id),
            listings.disabled.contains(&package.package_id),
        ) {
            (true, false) => PackageEnabledState::Enabled,
            (false, true) => PackageEnabledState::Disabled,
            (false, false) | (true, true) => PackageEnabledState::Unknown,
        };
    }
}

/// Returns true only for AOSP's specific unsupported-option diagnostic. Other
/// failures must not trigger the version-code-free retry.
pub(crate) fn reports_unsupported_version_code_option(response: &[u8]) -> bool {
    std::str::from_utf8(response).is_ok_and(|text| {
        text.lines()
            .any(|line| line.trim() == "Error: Unknown option: --show-versioncode")
    })
}

fn checked_text(response: &[u8]) -> Result<&str, PackageManagerParseError> {
    if response.len() > MAX_RESPONSE_BYTES {
        return Err(PackageManagerParseError::ResponseTooLarge);
    }
    let text =
        std::str::from_utf8(response).map_err(|_| PackageManagerParseError::InvalidEncoding)?;
    if text
        .bytes()
        .any(|byte| byte.is_ascii_control() && !matches!(byte, b'\n' | b'\r'))
    {
        return Err(PackageManagerParseError::InvalidControlCharacter);
    }
    Ok(text)
}

/// Parses the AOSP `pm path` response. Every non-empty row must be one
/// `package:` path. Paths remain opaque device-side strings; whitespace and `=`
/// are valid path characters and are preserved.
fn parse_package_paths(response: &[u8]) -> Result<Vec<String>, PackageManagerParseError> {
    let text = checked_text(response)?;
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        if line.len() > MAX_LINE_BYTES {
            return Err(PackageManagerParseError::LineTooLong);
        }
        let Some(path) = line.strip_prefix("package:") else {
            return Err(PackageManagerParseError::MalformedRow);
        };
        if path.is_empty()
            || path.len() > MAX_LINE_BYTES - "package:".len()
            || !path.starts_with('/')
            || path.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(PackageManagerParseError::InvalidPackagePath);
        }
        if !seen.insert(path) {
            return Err(PackageManagerParseError::InvalidPackagePath);
        }
        if paths.len() >= MAX_DETAIL_PATHS {
            return Err(PackageManagerParseError::TooManyPackagePaths);
        }
        paths.push(path.to_owned());
    }
    Ok(paths)
}

fn reports_unsupported_path_operation(response: &[u8]) -> bool {
    std::str::from_utf8(response).is_ok_and(|text| {
        text.lines()
            .any(|line| line.trim() == "Unknown command: path")
    })
}

fn checked_lines(text: &str) -> Result<impl Iterator<Item = &str>, PackageManagerParseError> {
    if text.lines().any(|line| line.len() > MAX_LINE_BYTES) {
        return Err(PackageManagerParseError::LineTooLong);
    }
    Ok(text.lines().map(str::trim).filter(|line| !line.is_empty()))
}

fn parse_package_field(
    field: &str,
) -> Result<(PackageIdentifier, Option<String>), PackageManagerParseError> {
    let package_field = field
        .strip_prefix("package:")
        .ok_or(PackageManagerParseError::MalformedRow)?;
    // Package IDs cannot contain '='; paths can, so the final separator is the
    // only safe boundary between the source path and identifier.
    if let Some((path, package_id)) = package_field.rsplit_once('=') {
        if path.is_empty()
            || !path.starts_with('/')
            || path
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        {
            return Err(PackageManagerParseError::InvalidPackagePath);
        }
        Ok((PackageIdentifier::parse(package_id)?, Some(path.to_owned())))
    } else {
        Ok((PackageIdentifier::parse(package_field)?, None))
    }
}

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub(crate) enum PackageManagerError {
    #[error("ADB operation admission is unavailable")]
    OperationInProgress,
    #[error("ADB server is unavailable")]
    ServerUnavailable,
    #[error("The selected device identity is not current")]
    InvalidDeviceIdentity,
    #[error("The selected device or server continuity changed")]
    DeviceInvalidated,
    #[error("The ADB server continuity changed")]
    ServerContinuityChanged,
    #[error("The device tracker continuity changed")]
    TrackerContinuityChanged,
    #[error("The shell-v2 stream ended before an exit status")]
    MissingExitStatus,
    #[error("This device does not support shell v2")]
    ShellV2Unsupported,
    #[error("The device shell service was rejected")]
    ShellServiceRejected,
    #[error("The device transport failed")]
    TransportFailed,
    #[error("The shell-v2 response was incomplete or invalid")]
    ProtocolFailed,
    #[error("The device reported an unsuccessful package query")]
    CommandFailed,
    #[error("The device does not support package path inspection")]
    PackagePathUnsupported,
    #[error("The package response exceeded its output bound")]
    OutputLimitExceeded,
    #[error("The package query exceeded its deadline")]
    TimedOut,
    #[error("The package query was cancelled")]
    Cancelled,
    #[error(transparent)]
    Parse(#[from] PackageManagerParseError),
}

fn map_adb_error(error: AdbError) -> PackageManagerError {
    match error {
        AdbError::OperationInProgress => PackageManagerError::OperationInProgress,
        AdbError::ServerUnavailable
        | AdbError::RuntimeUnavailable { .. }
        | AdbError::NotFound
        | AdbError::InvalidConfiguration(_)
        | AdbError::ServerStartupFailed { .. } => PackageManagerError::ServerUnavailable,
        AdbError::InvalidDeviceIdentity => PackageManagerError::InvalidDeviceIdentity,
        AdbError::Timeout => PackageManagerError::TimedOut,
        AdbError::ServiceRejected => PackageManagerError::ShellServiceRejected,
        AdbError::ConnectionFailed
        | AdbError::ExecutionFailed(_)
        | AdbError::PermissionDenied(_) => PackageManagerError::TransportFailed,
        AdbError::OutputLimitExceeded => PackageManagerError::OutputLimitExceeded,
        AdbError::InvalidResponse(_) => PackageManagerError::ProtocolFailed,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PackageDeviceBinding {
    serial: String,
    transport_id: u32,
    tracker_continuity: String,
    tracker_generation: u64,
    server_context: ServerContinuityContext,
}

impl PackageDeviceBinding {
    fn capture(
        server: &ServerSupervisor,
        tracker: &TrackerSupervisor,
        identity: &PackageDeviceIdentity,
    ) -> Result<Self, PackageManagerError> {
        let tracker_snapshot = tracker.snapshot();
        validate_device_identity(&identity.serial, identity.transport_id, &tracker_snapshot)
            .map_err(map_adb_error)?;
        let server_context = server
            .correlation_context()
            .ok_or(PackageManagerError::ServerUnavailable)?;
        let tracker_context_matches =
            tracker_snapshot.server_context.as_deref() == Some(&server_context);
        let tracker_continuity = tracker_snapshot
            .device_continuity_id(&identity.serial, identity.transport_id)
            .ok_or(PackageManagerError::InvalidDeviceIdentity)?;
        if !tracker_context_matches {
            return Err(PackageManagerError::InvalidDeviceIdentity);
        }
        if tracker_snapshot.continuity_id != identity.tracker_continuity_id {
            return Err(PackageManagerError::TrackerContinuityChanged);
        }
        if server_context.continuity_generation.to_string() != identity.server_continuity_id
            || tracker_snapshot.server_continuity_id.as_deref()
                != Some(identity.server_continuity_id.as_str())
        {
            return Err(PackageManagerError::ServerContinuityChanged);
        }
        if tracker_continuity != identity.device_continuity_id {
            return Err(PackageManagerError::DeviceInvalidated);
        }

        Ok(Self {
            serial: identity.serial.clone(),
            transport_id: identity.transport_id,
            tracker_continuity,
            tracker_generation: tracker_snapshot.continuity_generation,
            server_context,
        })
    }

    fn validate(
        &self,
        server: &ServerSupervisor,
        tracker: &TrackerSupervisor,
    ) -> Result<(), PackageManagerError> {
        let current_server_context = server
            .correlation_context()
            .ok_or(PackageManagerError::ServerUnavailable)?;
        if current_server_context != self.server_context {
            return Err(PackageManagerError::ServerContinuityChanged);
        }

        let tracker_snapshot = tracker.snapshot();
        if tracker_snapshot.continuity_generation != self.tracker_generation
            || tracker_snapshot.server_context.as_deref() != Some(&self.server_context)
        {
            return Err(PackageManagerError::TrackerContinuityChanged);
        }
        if tracker_snapshot
            .device_continuity_id(&self.serial, self.transport_id)
            .as_deref()
            != Some(self.tracker_continuity.as_str())
        {
            return Err(PackageManagerError::DeviceInvalidated);
        }
        validate_device_identity(&self.serial, self.transport_id, &tracker_snapshot)
            .map_err(|_| PackageManagerError::DeviceInvalidated)?;
        Ok(())
    }
}

/// Dedicated internal package listing owner. It uses existing server and tracker
/// authorities and does not create terminal sessions or own another registry.
pub(crate) struct PackageManagerService {
    server: Arc<ServerSupervisor>,
    tracker: Arc<TrackerSupervisor>,
}

impl PackageManagerService {
    pub(crate) fn new(server: Arc<ServerSupervisor>, tracker: Arc<TrackerSupervisor>) -> Self {
        Self { server, tracker }
    }

    /// Lists package rows for exactly one current transport and Android user 0.
    pub(crate) async fn list_packages(
        &self,
        identity: &PackageDeviceIdentity,
        cancellation: watch::Receiver<bool>,
    ) -> Result<Vec<PackageListItem>, PackageManagerError> {
        let binding = PackageDeviceBinding::capture(&self.server, &self.tracker, identity)?;
        let _admission = self.server.admit().await.map_err(map_adb_error)?;
        binding.validate(&self.server, &self.tracker)?;
        let endpoint = server::resolve_endpoint().map_err(map_adb_error)?;
        let mut runner = AdbPackageCommandRunner {
            endpoint,
            binding,
            server: self.server.clone(),
            tracker: self.tracker.clone(),
        };
        run_package_listing_with_runner(&mut runner, cancellation).await
    }

    /// Reads paths for one previously selected row on the same exact device.
    /// This is intentionally a single lazy query; classification and version
    /// code remain sourced from the existing list row.
    pub(crate) async fn inspect_package(
        &self,
        identity: &PackageDeviceIdentity,
        package_id: PackageIdentifier,
        cancellation: watch::Receiver<bool>,
    ) -> Result<PackageDetail, PackageManagerError> {
        let binding = PackageDeviceBinding::capture(&self.server, &self.tracker, identity)?;
        let _admission = self.server.admit().await.map_err(map_adb_error)?;
        binding.validate(&self.server, &self.tracker)?;
        let endpoint = server::resolve_endpoint().map_err(map_adb_error)?;
        let mut runner = AdbPackageCommandRunner {
            endpoint,
            binding,
            server: self.server.clone(),
            tracker: self.tracker.clone(),
        };
        run_package_detail_with_runner(&mut runner, package_id, cancellation).await
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PackageCommand {
    ListWithVersionCode,
    ListWithoutVersionCode,
    System,
    ThirdParty,
    Enabled,
    Disabled,
    Path(PackageIdentifier),
}

impl PackageCommand {
    fn command(&self) -> String {
        match self {
            Self::ListWithVersionCode => "pm list packages --user 0 -f --show-versioncode".into(),
            Self::ListWithoutVersionCode => "pm list packages --user 0 -f".into(),
            Self::System => "pm list packages --user 0 -s".into(),
            Self::ThirdParty => "pm list packages --user 0 -3".into(),
            Self::Enabled => "pm list packages --user 0 -e".into(),
            Self::Disabled => "pm list packages --user 0 -d".into(),
            Self::Path(package_id) => format!("pm path --user 0 {package_id}"),
        }
    }

    fn output_limit(&self) -> usize {
        if matches!(self, Self::Path(_)) {
            MAX_DETAIL_OUTPUT_BYTES
        } else {
            MAX_RETAINED_OUTPUT_BYTES
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShellCommandOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: u8,
}

type RunnerFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

trait PackageCommandRunner {
    fn validate_binding(&self) -> Result<(), PackageManagerError>;

    fn supports_shell_v2<'a>(
        &'a mut self,
        deadline: Instant,
    ) -> RunnerFuture<'a, Result<bool, PackageManagerError>>;

    fn execute<'a>(
        &'a mut self,
        operation: PackageCommand,
        deadline: Instant,
    ) -> RunnerFuture<'a, Result<ShellCommandOutput, PackageManagerError>>;
}

struct AdbPackageCommandRunner {
    endpoint: ServerEndpoint,
    binding: PackageDeviceBinding,
    server: Arc<ServerSupervisor>,
    tracker: Arc<TrackerSupervisor>,
}

impl PackageCommandRunner for AdbPackageCommandRunner {
    fn validate_binding(&self) -> Result<(), PackageManagerError> {
        self.binding.validate(&self.server, &self.tracker)
    }

    fn supports_shell_v2<'a>(
        &'a mut self,
        deadline: Instant,
    ) -> RunnerFuture<'a, Result<bool, PackageManagerError>> {
        Box::pin(async move {
            self.validate_binding()?;
            let setup_deadline = setup_deadline(deadline);
            let features = timeout_at(setup_deadline, async {
                let mut stream = connect_before(&self.endpoint, setup_deadline).await?;
                request_service(
                    &mut stream,
                    &format!("host-transport-id:{}:features", self.binding.transport_id),
                )
                .await?;
                read_bounded_smart_frame(&mut stream, setup_deadline).await
            })
            .await
            .map_err(|_| PackageManagerError::TimedOut)??;
            let supported = features
                .split(|byte| *byte == b',')
                .any(|feature| feature == b"shell_v2");
            self.validate_binding()?;
            Ok(supported)
        })
    }

    fn execute<'a>(
        &'a mut self,
        operation: PackageCommand,
        deadline: Instant,
    ) -> RunnerFuture<'a, Result<ShellCommandOutput, PackageManagerError>> {
        Box::pin(async move {
            self.validate_binding()?;
            let setup_deadline = setup_deadline(deadline);
            let stream = connect_before(&self.endpoint, setup_deadline).await?;
            let output = execute_shell_v2_on_stream(
                stream,
                self.binding.transport_id,
                &operation.command(),
                operation.output_limit(),
                setup_deadline,
                deadline,
                || self.validate_binding(),
            )
            .await?;
            self.validate_binding()?;
            Ok(output)
        })
    }
}

fn setup_deadline(overall: Instant) -> Instant {
    overall.min(Instant::now() + SETUP_DEADLINE)
}

async fn connect_before(
    endpoint: &ServerEndpoint,
    deadline: Instant,
) -> Result<tokio::net::TcpStream, PackageManagerError> {
    timeout_at(deadline, server::connect(endpoint))
        .await
        .map_err(|_| PackageManagerError::TimedOut)?
        .map_err(map_adb_error)
}

async fn request_service<S>(stream: &mut S, service: &str) -> Result<(), PackageManagerError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_request(stream, service)
        .await
        .map_err(map_adb_error)?;
    read_status(stream).await.map_err(map_adb_error)
}

async fn read_bounded_smart_frame<S>(
    stream: &mut S,
    deadline: Instant,
) -> Result<Vec<u8>, PackageManagerError>
where
    S: AsyncRead + Unpin,
{
    let mut header = [0; 4];
    timeout_at(deadline, stream.read_exact(&mut header))
        .await
        .map_err(|_| PackageManagerError::TimedOut)?
        .map_err(|_| PackageManagerError::ProtocolFailed)?;
    if !header.iter().all(u8::is_ascii_hexdigit) {
        return Err(PackageManagerError::ProtocolFailed);
    }
    let length = usize::from_str_radix(
        std::str::from_utf8(&header).map_err(|_| PackageManagerError::ProtocolFailed)?,
        16,
    )
    .map_err(|_| PackageManagerError::ProtocolFailed)?;
    if length > MAX_FEATURE_RESPONSE_BYTES {
        return Err(PackageManagerError::OutputLimitExceeded);
    }
    let mut response = vec![0; length];
    timeout_at(deadline, stream.read_exact(&mut response))
        .await
        .map_err(|_| PackageManagerError::TimedOut)?
        .map_err(|_| PackageManagerError::ProtocolFailed)?;
    Ok(response)
}

async fn execute_shell_v2_on_stream<S, F>(
    mut stream: S,
    transport_id: u32,
    command: &str,
    output_limit: usize,
    setup_deadline: Instant,
    overall_deadline: Instant,
    revalidate_binding: F,
) -> Result<ShellCommandOutput, PackageManagerError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Fn() -> Result<(), PackageManagerError>,
{
    timeout_at(setup_deadline, async {
        request_service(&mut stream, &format!("host:transport-id:{transport_id}")).await?;
        revalidate_binding()?;
        request_service(&mut stream, &format!("shell,v2,raw:{command}")).await?;
        Result::<(), PackageManagerError>::Ok(())
    })
    .await
    .map_err(|_| PackageManagerError::TimedOut)??;

    // Shell v2 client packet CLOSE_STDIN (ID 4, zero-length payload).
    timeout_at(setup_deadline, async {
        stream.write_all(&[4, 0, 0, 0, 0]).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| PackageManagerError::TimedOut)?
    .map_err(|_| PackageManagerError::TransportFailed)?;

    read_shell_v2_output_with_limit(stream, overall_deadline, output_limit).await
}

#[cfg(test)]
async fn read_shell_v2_output<S>(
    stream: S,
    deadline: Instant,
) -> Result<ShellCommandOutput, PackageManagerError>
where
    S: AsyncRead + Unpin,
{
    read_shell_v2_output_with_limit(stream, deadline, MAX_RETAINED_OUTPUT_BYTES).await
}

async fn read_shell_v2_output_with_limit<S>(
    mut stream: S,
    deadline: Instant,
    output_limit: usize,
) -> Result<ShellCommandOutput, PackageManagerError>
where
    S: AsyncRead + Unpin,
{
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut empty_frames = 0usize;
    loop {
        let mut packet_id = [0; 1];
        let first_read = timeout_at(deadline, stream.read(&mut packet_id))
            .await
            .map_err(|_| PackageManagerError::TimedOut)?
            .map_err(|_| PackageManagerError::TransportFailed)?;
        if first_read == 0 {
            return Err(PackageManagerError::MissingExitStatus);
        }
        let mut length_bytes = [0; 4];
        timeout_at(deadline, stream.read_exact(&mut length_bytes))
            .await
            .map_err(|_| PackageManagerError::TimedOut)?
            .map_err(|_| PackageManagerError::ProtocolFailed)?;
        let length = u32::from_le_bytes(length_bytes);
        if length > MAX_SHELL_FRAME_BYTES {
            return Err(PackageManagerError::ProtocolFailed);
        }

        match packet_id[0] {
            1 | 2 => {
                let retained = stdout.len().saturating_add(stderr.len());
                let length = length as usize;
                if length == 0 {
                    empty_frames += 1;
                    if empty_frames > MAX_EMPTY_SHELL_FRAMES {
                        return Err(PackageManagerError::ProtocolFailed);
                    }
                    continue;
                }
                empty_frames = 0;
                if retained.saturating_add(length) > output_limit {
                    return Err(PackageManagerError::OutputLimitExceeded);
                }
                let destination = if packet_id[0] == 1 {
                    &mut stdout
                } else {
                    &mut stderr
                };
                let mut remaining = length;
                while remaining > 0 {
                    let count = remaining.min(SHELL_READ_CHUNK_BYTES);
                    let start = destination.len();
                    destination.resize(start + count, 0);
                    timeout_at(deadline, stream.read_exact(&mut destination[start..]))
                        .await
                        .map_err(|_| PackageManagerError::TimedOut)?
                        .map_err(|_| PackageManagerError::ProtocolFailed)?;
                    remaining -= count;
                }
            }
            3 if length == 1 => {
                let mut exit_code = [0; 1];
                timeout_at(deadline, stream.read_exact(&mut exit_code))
                    .await
                    .map_err(|_| PackageManagerError::TimedOut)?
                    .map_err(|_| PackageManagerError::ProtocolFailed)?;
                return Ok(ShellCommandOutput {
                    stdout,
                    stderr,
                    exit_code: exit_code[0],
                });
            }
            _ => return Err(PackageManagerError::ProtocolFailed),
        }
    }
}

async fn run_package_listing_with_runner<R: PackageCommandRunner>(
    runner: &mut R,
    cancellation: watch::Receiver<bool>,
) -> Result<Vec<PackageListItem>, PackageManagerError> {
    run_package_listing_until(
        runner,
        cancellation,
        Instant::now() + PACKAGE_LISTING_DEADLINE,
    )
    .await
}

async fn run_package_detail_with_runner<R: PackageCommandRunner>(
    runner: &mut R,
    package_id: PackageIdentifier,
    cancellation: watch::Receiver<bool>,
) -> Result<PackageDetail, PackageManagerError> {
    run_package_detail_until(
        runner,
        package_id,
        cancellation,
        Instant::now() + PACKAGE_DETAIL_DEADLINE,
    )
    .await
}

async fn run_package_detail_until<R: PackageCommandRunner>(
    runner: &mut R,
    package_id: PackageIdentifier,
    mut cancellation: watch::Receiver<bool>,
    deadline: Instant,
) -> Result<PackageDetail, PackageManagerError> {
    let operation = async {
        runner.validate_binding()?;
        if !runner.supports_shell_v2(deadline).await? {
            return Err(PackageManagerError::ShellV2Unsupported);
        }
        runner.validate_binding()?;
        let output = runner
            .execute(PackageCommand::Path(package_id.clone()), deadline)
            .await?;
        runner.validate_binding()?;
        if output.exit_code != 0 {
            if reports_unsupported_path_operation(&output.stdout)
                || reports_unsupported_path_operation(&output.stderr)
            {
                return Err(PackageManagerError::PackagePathUnsupported);
            }
            if output.exit_code == 1 && output.stdout.is_empty() && output.stderr.is_empty() {
                return Ok(PackageDetail {
                    package_id,
                    user_id: AndroidUserId::USER_0,
                    availability: PackageAvailability::Unavailable,
                    apk_paths: Vec::new(),
                    version_name: None,
                });
            }
            return Err(PackageManagerError::CommandFailed);
        }
        let apk_paths = parse_package_paths(&output.stdout)?;
        if apk_paths.is_empty() {
            return Err(PackageManagerError::Parse(
                PackageManagerParseError::MalformedRow,
            ));
        }
        runner.validate_binding()?;
        Ok(PackageDetail {
            package_id,
            user_id: AndroidUserId::USER_0,
            availability: PackageAvailability::Available,
            apk_paths,
            version_name: None,
        })
    };
    tokio::select! {
        biased;
        _ = wait_for_cancellation(&mut cancellation) => Err(PackageManagerError::Cancelled),
        result = timeout_at(deadline, operation) => {
            result.map_err(|_| PackageManagerError::TimedOut)?
        }
    }
}

async fn run_package_listing_until<R: PackageCommandRunner>(
    runner: &mut R,
    mut cancellation: watch::Receiver<bool>,
    deadline: Instant,
) -> Result<Vec<PackageListItem>, PackageManagerError> {
    let operation = collect_package_listing(runner, deadline);
    tokio::select! {
        biased;
        _ = wait_for_cancellation(&mut cancellation) => Err(PackageManagerError::Cancelled),
        result = timeout_at(deadline, operation) => {
            result.map_err(|_| PackageManagerError::TimedOut)?
        }
    }
}

async fn wait_for_cancellation(cancellation: &mut watch::Receiver<bool>) {
    if *cancellation.borrow() {
        return;
    }
    loop {
        if cancellation.changed().await.is_err() || *cancellation.borrow() {
            return;
        }
    }
}

async fn collect_package_listing<R: PackageCommandRunner>(
    runner: &mut R,
    deadline: Instant,
) -> Result<Vec<PackageListItem>, PackageManagerError> {
    runner.validate_binding()?;
    if !runner.supports_shell_v2(deadline).await? {
        return Err(PackageManagerError::ShellV2Unsupported);
    }
    runner.validate_binding()?;

    let base_output = runner
        .execute(PackageCommand::ListWithVersionCode, deadline)
        .await?;
    runner.validate_binding()?;
    let base_output = if base_output.exit_code == 0 {
        base_output
    } else if reports_unsupported_version_code_option(&base_output.stdout)
        || reports_unsupported_version_code_option(&base_output.stderr)
    {
        // The exact same runner and binding are retained for the single fallback.
        runner.validate_binding()?;
        let fallback = runner
            .execute(PackageCommand::ListWithoutVersionCode, deadline)
            .await?;
        runner.validate_binding()?;
        if fallback.exit_code != 0 {
            return Err(PackageManagerError::CommandFailed);
        }
        fallback
    } else {
        return Err(PackageManagerError::CommandFailed);
    };

    let mut packages = parse_package_listing(&base_output.stdout, AndroidUserId::USER_0)?;
    drop(base_output);
    let mut listings = PackageClassificationListings::default();
    for (operation, destination) in [
        (PackageCommand::System, &mut listings.system),
        (PackageCommand::ThirdParty, &mut listings.third_party),
        (PackageCommand::Enabled, &mut listings.enabled),
        (PackageCommand::Disabled, &mut listings.disabled),
    ] {
        runner.validate_binding()?;
        let output = runner.execute(operation, deadline).await?;
        runner.validate_binding()?;
        if output.exit_code != 0 {
            return Err(PackageManagerError::CommandFailed);
        }
        *destination = parse_classification_listing(&output.stdout)?;
    }
    runner.validate_binding()?;
    apply_classification_listings(&mut packages, &listings);
    Ok(packages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::supervisor::{TrackerSnapshot, TrackerStatus};
    use std::collections::VecDeque;
    use tokio::io::duplex;

    struct TestRunner {
        supported: bool,
        outputs: VecDeque<Result<ShellCommandOutput, PackageManagerError>>,
        commands: Vec<PackageCommand>,
        hang_on_execute: bool,
    }

    impl TestRunner {
        fn with_outputs(outputs: impl IntoIterator<Item = ShellCommandOutput>) -> Self {
            Self {
                supported: true,
                outputs: outputs.into_iter().map(Ok).collect(),
                commands: Vec::new(),
                hang_on_execute: false,
            }
        }
    }

    impl PackageCommandRunner for TestRunner {
        fn validate_binding(&self) -> Result<(), PackageManagerError> {
            // The normal path is mutable so the test records each checkpoint below.
            Ok(())
        }

        fn supports_shell_v2<'a>(
            &'a mut self,
            _deadline: Instant,
        ) -> RunnerFuture<'a, Result<bool, PackageManagerError>> {
            Box::pin(async move { Ok(self.supported) })
        }

        fn execute<'a>(
            &'a mut self,
            operation: PackageCommand,
            _deadline: Instant,
        ) -> RunnerFuture<'a, Result<ShellCommandOutput, PackageManagerError>> {
            self.commands.push(operation);
            let result = self.outputs.pop_front();
            let hang = self.hang_on_execute;
            Box::pin(async move {
                if hang {
                    std::future::pending::<()>().await;
                }
                result.unwrap_or(Err(PackageManagerError::TransportFailed))
            })
        }
    }

    struct BindingTestRunner {
        inner: TestRunner,
        validations: std::cell::Cell<usize>,
        invalidation: Option<(usize, PackageManagerError)>,
    }

    impl PackageCommandRunner for BindingTestRunner {
        fn validate_binding(&self) -> Result<(), PackageManagerError> {
            let count = self.validations.get() + 1;
            self.validations.set(count);
            if let Some((at, error)) = self.invalidation
                && count == at
            {
                return Err(error);
            }
            Ok(())
        }

        fn supports_shell_v2<'a>(
            &'a mut self,
            deadline: Instant,
        ) -> RunnerFuture<'a, Result<bool, PackageManagerError>> {
            self.inner.supports_shell_v2(deadline)
        }

        fn execute<'a>(
            &'a mut self,
            operation: PackageCommand,
            deadline: Instant,
        ) -> RunnerFuture<'a, Result<ShellCommandOutput, PackageManagerError>> {
            self.inner.execute(operation, deadline)
        }
    }

    fn command_output(stdout: &[u8], stderr: &[u8], exit_code: u8) -> ShellCommandOutput {
        ShellCommandOutput {
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
            exit_code,
        }
    }

    fn successful_listing_outputs() -> Vec<ShellCommandOutput> {
        vec![
            command_output(
                b"package:android versionCode:35\npackage:com.example.app versionCode:8\n",
                b"",
                0,
            ),
            command_output(b"package:android\n", b"", 0),
            command_output(b"package:com.example.app\n", b"", 0),
            command_output(b"package:android\npackage:com.example.app\n", b"", 0),
            command_output(b"", b"", 0),
        ]
    }

    fn package(value: &str) -> PackageIdentifier {
        PackageIdentifier::parse(value).unwrap()
    }

    #[test]
    fn parses_package_ids_paths_and_optional_version_codes() {
        let packages = parse_package_listing(
            b"package:com.example.alpha versionCode:42\npackage:/system/app/Beta/base.apk=com.example.beta versionCode:7\npackage:com.example.legacy\n",
            AndroidUserId::USER_0,
        )
        .unwrap();

        assert_eq!(packages.len(), 3);
        assert_eq!(packages[0].package_id.as_str(), "com.example.alpha");
        assert_eq!(packages[0].version_code, Some(42));
        assert_eq!(packages[0].user_id, AndroidUserId::USER_0);
        assert_eq!(
            packages[1].source_path.as_deref(),
            Some("/system/app/Beta/base.apk")
        );
        assert_eq!(packages[1].version_code, Some(7));
        assert_eq!(packages[2].version_code, None);
        assert_eq!(packages[2].classification, PackageClassification::Unknown);
        assert_eq!(packages[2].enabled_state, PackageEnabledState::Unknown);
    }

    #[test]
    fn accepts_android_in_identifier_listing_and_classification_join() {
        assert_eq!(
            PackageIdentifier::parse("android").unwrap().as_str(),
            "android"
        );
        let duplicate = parse_package_listing(
            b"package:android versionCode:35\npackage:/system/framework/framework-res.apk=android\n",
            AndroidUserId::USER_0,
        )
        .unwrap_err();
        assert_eq!(duplicate, PackageManagerParseError::DuplicatePackage);

        let mut packages = parse_package_listing(
            b"package:android versionCode:35\npackage:com.example.app\n",
            AndroidUserId::USER_0,
        )
        .unwrap();
        let listings = PackageClassificationListings {
            system: parse_classification_listing(b"package:android\n").unwrap(),
            enabled: parse_classification_listing(b"package:android\n").unwrap(),
            ..PackageClassificationListings::default()
        };
        apply_classification_listings(&mut packages, &listings);
        assert_eq!(packages[0].classification, PackageClassification::System);
        assert_eq!(packages[0].enabled_state, PackageEnabledState::Enabled);
        assert_eq!(packages[1].classification, PackageClassification::Unknown);
    }

    #[test]
    fn distinguishes_path_equals_from_identifier_separator() {
        let packages = parse_package_listing(
            b"package:/data/app/com.example.app/base=split.apk=com.example.app versionCode:4\n",
            AndroidUserId::USER_0,
        )
        .unwrap();
        assert_eq!(packages[0].package_id.as_str(), "com.example.app");
        assert_eq!(
            packages[0].source_path.as_deref(),
            Some("/data/app/com.example.app/base=split.apk")
        );
    }

    #[test]
    fn parses_large_version_codes_without_narrowing() {
        let packages = parse_package_listing(
            b"package:com.example.large versionCode:9223372036854775807\n",
            AndroidUserId::USER_0,
        )
        .unwrap();

        assert_eq!(packages[0].version_code, Some(i64::MAX as u64));
    }

    #[test]
    fn parses_filtered_classification_rows_and_joins_them() {
        let mut packages = parse_package_listing(
            b"package:com.example.system\npackage:com.example.user\npackage:com.example.missing\n",
            AndroidUserId::USER_0,
        )
        .unwrap();
        let listings = PackageClassificationListings {
            system: parse_classification_listing(b"package:com.example.system\n").unwrap(),
            third_party: parse_classification_listing(b"package:com.example.user\n").unwrap(),
            enabled: parse_classification_listing(
                b"package:com.example.system\npackage:com.example.user\n",
            )
            .unwrap(),
            disabled: HashSet::new(),
        };

        apply_classification_listings(&mut packages, &listings);
        assert_eq!(packages[0].classification, PackageClassification::System);
        assert_eq!(packages[0].enabled_state, PackageEnabledState::Enabled);
        assert_eq!(
            packages[1].classification,
            PackageClassification::ThirdParty
        );
        assert_eq!(packages[1].enabled_state, PackageEnabledState::Enabled);
        assert_eq!(packages[2].classification, PackageClassification::Unknown);
        assert_eq!(packages[2].enabled_state, PackageEnabledState::Unknown);
    }

    #[test]
    fn missing_and_conflicting_classification_membership_is_unknown() {
        let mut packages = parse_package_listing(
            b"package:com.example.missing\npackage:com.example.conflict\n",
            AndroidUserId::USER_0,
        )
        .unwrap();
        let conflict = package("com.example.conflict");
        let listings = PackageClassificationListings {
            system: HashSet::from([conflict.clone()]),
            third_party: HashSet::from([conflict.clone()]),
            enabled: HashSet::from([conflict.clone()]),
            disabled: HashSet::from([conflict]),
        };

        apply_classification_listings(&mut packages, &listings);
        for row in packages {
            assert_eq!(row.classification, PackageClassification::Unknown);
            assert_eq!(row.enabled_state, PackageEnabledState::Unknown);
        }
    }

    #[test]
    fn reports_disabled_state_from_filtered_membership() {
        let mut packages =
            parse_package_listing(b"package:com.example.disabled\n", AndroidUserId::USER_0)
                .unwrap();
        let listings = PackageClassificationListings {
            disabled: parse_classification_listing(b"package:com.example.disabled\n").unwrap(),
            ..PackageClassificationListings::default()
        };

        apply_classification_listings(&mut packages, &listings);
        assert_eq!(packages[0].enabled_state, PackageEnabledState::Disabled);
    }

    #[test]
    fn rejects_duplicate_base_and_classification_records() {
        assert_eq!(
            parse_package_listing(
                b"package:com.example.app\npackage:com.example.app versionCode:1\n",
                AndroidUserId::USER_0,
            ),
            Err(PackageManagerParseError::DuplicatePackage)
        );
        assert_eq!(
            parse_classification_listing(b"package:com.example.app\npackage:com.example.app\n",),
            Err(PackageManagerParseError::DuplicatePackage)
        );
    }

    #[test]
    fn validates_package_identifiers_conservatively() {
        for valid in ["com.example.app", "org.example_2.App", "a._private"] {
            assert!(PackageIdentifier::parse(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "",
            "example",
            ".example.app",
            "com..example",
            "com.example.",
            "com.example;id",
            "com.example/../../data",
            "com.example$(id)",
            "com.example`id`",
            "com.example=other",
            "com.example name",
            "android;id",
            "android/../../data",
            "android$(id)",
            "android`id`",
            "android=other",
        ] {
            assert_eq!(
                PackageIdentifier::parse(invalid),
                Err(PackageManagerParseError::InvalidPackageIdentifier),
                "{invalid}"
            );
        }
    }

    #[test]
    fn empty_listing_is_a_valid_empty_result() {
        assert!(
            parse_package_listing(b"\r\n  \n", AndroidUserId::USER_0)
                .unwrap()
                .is_empty()
        );
        assert!(parse_classification_listing(b"\n").unwrap().is_empty());
    }

    #[test]
    fn malformed_rows_and_optional_metadata_are_not_fabricated() {
        for output in [
            &b"Success\n"[..],
            &b"package:com.example.app versionName:1.0\n"[..],
            &b"package:com.example.app versionCode:\n"[..],
            &b"package:com.example.app versionCode:-1\n"[..],
            &b"package:com.example.app versionCode:18446744073709551616\n"[..],
            &b"package:relative/path=com.example.app\n"[..],
        ] {
            assert!(parse_package_listing(output, AndroidUserId::USER_0).is_err());
        }
        assert_eq!(
            parse_package_listing(
                b"package:com.example.app versionCode:1 versionCode:2\n",
                AndroidUserId::USER_0
            ),
            Err(PackageManagerParseError::DuplicateVersionCode)
        );
    }

    #[test]
    fn rejects_bad_encoding_and_control_characters() {
        assert_eq!(
            parse_package_listing(&[0xff], AndroidUserId::USER_0),
            Err(PackageManagerParseError::InvalidEncoding)
        );
        assert_eq!(
            parse_package_listing(b"package:com.example.app\0\n", AndroidUserId::USER_0),
            Err(PackageManagerParseError::InvalidControlCharacter)
        );
    }

    #[test]
    fn rejects_response_line_and_package_count_over_limits() {
        assert_eq!(
            parse_package_listing(&vec![b' '; MAX_RESPONSE_BYTES + 1], AndroidUserId::USER_0),
            Err(PackageManagerParseError::ResponseTooLarge)
        );
        let long_line = format!("package:{}\n", "a".repeat(MAX_LINE_BYTES));
        assert_eq!(
            parse_package_listing(long_line.as_bytes(), AndroidUserId::USER_0),
            Err(PackageManagerParseError::LineTooLong)
        );
        let many_packages = (0..=MAX_PACKAGES)
            .map(|index| format!("package:com.limit.p{index}\n"))
            .collect::<String>();
        assert_eq!(
            parse_package_listing(many_packages.as_bytes(), AndroidUserId::USER_0),
            Err(PackageManagerParseError::TooManyPackages)
        );
    }

    #[test]
    fn only_exact_aosp_unknown_version_option_diagnostic_allows_fallback() {
        assert!(reports_unsupported_version_code_option(
            b"Error: Unknown option: --show-versioncode\n"
        ));
        assert!(!reports_unsupported_version_code_option(
            b"Error: Unknown option: --other-option\n"
        ));
        assert!(!reports_unsupported_version_code_option(
            b"Failure [device offline]\n"
        ));
        assert!(!reports_unsupported_version_code_option(b"\xff"));
    }

    #[test]
    fn parses_single_multiple_android_and_unusual_apk_paths() {
        assert_eq!(
            parse_package_paths(b"package:/system/framework/framework-res.apk\n").unwrap(),
            ["/system/framework/framework-res.apk"]
        );
        assert_eq!(
            parse_package_paths(
                b"package:/data/app/com.example/base.apk\npackage:/data/app/com.example/split_config.en=US.apk\npackage:/data/app/com.example/split feature.apk\n"
            )
            .unwrap(),
            [
                "/data/app/com.example/base.apk",
                "/data/app/com.example/split_config.en=US.apk",
                "/data/app/com.example/split feature.apk"
            ]
        );
    }

    #[test]
    fn rejects_malformed_duplicate_oversized_and_over_count_path_rows() {
        for malformed in [
            &b"path:/data/app/base.apk\n"[..],
            &b"package:relative.apk\n"[..],
            &b"package:\n"[..],
            &b"package:/data/app/base.apk\nnot a path\n"[..],
            &b"package:/data/app/base.apk\npackage:/data/app/base.apk\n"[..],
        ] {
            assert!(parse_package_paths(malformed).is_err());
        }
        let long_path = format!("package:/{}\n", "x".repeat(MAX_LINE_BYTES));
        assert_eq!(
            parse_package_paths(long_path.as_bytes()),
            Err(PackageManagerParseError::LineTooLong)
        );
        let too_many = (0..=MAX_DETAIL_PATHS)
            .map(|i| format!("package:/data/app/split-{i}.apk\n"))
            .collect::<String>();
        assert_eq!(
            parse_package_paths(too_many.as_bytes()),
            Err(PackageManagerParseError::TooManyPackagePaths)
        );
    }

    #[test]
    fn recognizes_only_aosp_unknown_path_command_diagnostic() {
        assert!(reports_unsupported_path_operation(
            b"Unknown command: path\n"
        ));
        assert!(!reports_unsupported_path_operation(
            b"Unknown command: dump\n"
        ));
        assert!(!reports_unsupported_path_operation(b"package not found\n"));
    }

    #[tokio::test]
    async fn detail_queries_only_the_validated_package_with_explicit_user_zero() {
        let mut runner = TestRunner::with_outputs([command_output(
            b"package:/data/app/android/base.apk\npackage:/data/app/android/split_config.en.apk\n",
            b"",
            0,
        )]);
        let (_cancel_tx, cancellation) = watch::channel(false);
        let detail = run_package_detail_with_runner(&mut runner, package("android"), cancellation)
            .await
            .unwrap();
        assert_eq!(detail.package_id.as_str(), "android");
        assert_eq!(detail.user_id, AndroidUserId::USER_0);
        assert_eq!(detail.availability, PackageAvailability::Available);
        assert_eq!(detail.apk_paths.len(), 2);
        assert_eq!(detail.version_name, None);
        assert_eq!(runner.commands, [PackageCommand::Path(package("android"))]);
        assert_eq!(runner.commands[0].command(), "pm path --user 0 android");
    }

    #[tokio::test]
    async fn stale_package_is_unavailable_and_unsupported_path_is_distinct() {
        let mut runner = TestRunner::with_outputs([command_output(b"", b"", 1)]);
        let (_cancel_tx, cancellation) = watch::channel(false);
        let detail = run_package_detail_with_runner(
            &mut runner,
            package("com.example.removed"),
            cancellation,
        )
        .await
        .unwrap();
        assert_eq!(detail.availability, PackageAvailability::Unavailable);
        assert!(detail.apk_paths.is_empty());

        let mut runner =
            TestRunner::with_outputs([command_output(b"Unknown command: path\n", b"", 255)]);
        let (_cancel_tx, cancellation) = watch::channel(false);
        assert_eq!(
            run_package_detail_with_runner(&mut runner, package("android"), cancellation).await,
            Err(PackageManagerError::PackagePathUnsupported)
        );

        for exit_code in [0, 2, 255] {
            let mut runner = TestRunner::with_outputs([command_output(b"", b"", exit_code)]);
            let (_cancel_tx, cancellation) = watch::channel(false);
            if exit_code == 0 {
                assert!(matches!(
                    run_package_detail_with_runner(&mut runner, package("android"), cancellation)
                        .await,
                    Err(PackageManagerError::Parse(_))
                ));
            } else {
                let result =
                    run_package_detail_with_runner(&mut runner, package("android"), cancellation)
                        .await;
                assert_eq!(result, Err(PackageManagerError::CommandFailed));
            }
        }
    }

    #[tokio::test]
    async fn detail_rejects_malformed_paths_without_returning_partial_data() {
        let mut runner = TestRunner::with_outputs([command_output(
            b"package:/data/app/base.apk\nnoise\n",
            b"",
            0,
        )]);
        let (_cancel_tx, cancellation) = watch::channel(false);
        assert!(matches!(
            run_package_detail_with_runner(&mut runner, package("com.example.app"), cancellation)
                .await,
            Err(PackageManagerError::Parse(_))
        ));
    }

    #[tokio::test]
    async fn detail_timeout_and_cancellation_drop_the_operation() {
        let mut runner = TestRunner::with_outputs([]);
        runner.hang_on_execute = true;
        let (_cancel_tx, cancellation) = watch::channel(false);
        assert_eq!(
            run_package_detail_until(
                &mut runner,
                package("com.example.app"),
                cancellation,
                Instant::now() + Duration::from_millis(10),
            )
            .await,
            Err(PackageManagerError::TimedOut)
        );

        let mut runner = TestRunner::with_outputs([]);
        runner.hang_on_execute = true;
        let (cancel_tx, cancellation) = watch::channel(false);
        let task = tokio::spawn(async move {
            run_package_detail_with_runner(&mut runner, package("com.example.app"), cancellation)
                .await
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
        cancel_tx.send(true).unwrap();
        assert_eq!(task.await.unwrap(), Err(PackageManagerError::Cancelled));
    }

    #[tokio::test]
    async fn detail_revalidates_continuity_after_the_path_request() {
        let runner =
            TestRunner::with_outputs([command_output(b"package:/data/app/base.apk\n", b"", 0)]);
        let mut runner = BindingTestRunner {
            inner: runner,
            validations: std::cell::Cell::new(0),
            invalidation: Some((4, PackageManagerError::DeviceInvalidated)),
        };
        let (_cancel_tx, cancellation) = watch::channel(false);
        assert_eq!(
            run_package_detail_with_runner(&mut runner, package("com.example.app"), cancellation)
                .await,
            Err(PackageManagerError::DeviceInvalidated)
        );
        assert_eq!(
            runner.inner.commands,
            [PackageCommand::Path(package("com.example.app"))]
        );
    }

    #[tokio::test]
    async fn detail_stops_when_server_continuity_changes() {
        let runner =
            TestRunner::with_outputs([command_output(b"package:/data/app/base.apk\n", b"", 0)]);
        let mut runner = BindingTestRunner {
            inner: runner,
            validations: std::cell::Cell::new(0),
            invalidation: Some((4, PackageManagerError::ServerContinuityChanged)),
        };
        let (_cancel_tx, cancellation) = watch::channel(false);
        assert_eq!(
            run_package_detail_with_runner(&mut runner, package("com.example.app"), cancellation)
                .await,
            Err(PackageManagerError::ServerContinuityChanged)
        );
        assert_eq!(runner.inner.commands.len(), 1);
    }

    #[tokio::test]
    async fn complete_listing_uses_only_fixed_user_zero_bulk_commands() {
        let mut runner = TestRunner::with_outputs(successful_listing_outputs());
        let (_cancel_tx, cancellation) = watch::channel(false);
        let packages = run_package_listing_with_runner(&mut runner, cancellation)
            .await
            .unwrap();

        assert_eq!(packages.len(), 2);
        assert_eq!(packages[0].package_id.as_str(), "android");
        assert_eq!(packages[0].classification, PackageClassification::System);
        assert_eq!(
            packages[1].classification,
            PackageClassification::ThirdParty
        );
        assert_eq!(packages[1].enabled_state, PackageEnabledState::Enabled);
        assert_eq!(
            runner.commands,
            [
                PackageCommand::ListWithVersionCode,
                PackageCommand::System,
                PackageCommand::ThirdParty,
                PackageCommand::Enabled,
                PackageCommand::Disabled,
            ]
        );
        assert!(
            runner
                .commands
                .iter()
                .all(|command| command.command().contains("--user 0"))
        );
        assert_eq!(
            PackageCommand::ListWithVersionCode.command(),
            "pm list packages --user 0 -f --show-versioncode"
        );
    }

    #[tokio::test]
    async fn exact_unsupported_version_option_gets_one_fallback() {
        let outputs = [
            command_output(b"Error: Unknown option: --show-versioncode\n", b"", 1),
            command_output(b"package:android\n", b"", 0),
            command_output(b"package:android\n", b"", 0),
            command_output(b"", b"", 0),
            command_output(b"package:android\n", b"", 0),
            command_output(b"", b"", 0),
        ];
        let mut runner = TestRunner::with_outputs(outputs);
        let (_cancel_tx, cancellation) = watch::channel(false);
        let packages = run_package_listing_with_runner(&mut runner, cancellation)
            .await
            .unwrap();

        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].version_code, None);
        assert_eq!(
            runner.commands,
            [
                PackageCommand::ListWithVersionCode,
                PackageCommand::ListWithoutVersionCode,
                PackageCommand::System,
                PackageCommand::ThirdParty,
                PackageCommand::Enabled,
                PackageCommand::Disabled,
            ]
        );
    }

    #[tokio::test]
    async fn unrelated_unsuccessful_command_does_not_retry() {
        let mut runner =
            TestRunner::with_outputs([command_output(b"Failure [device offline]\n", b"", 1)]);
        let (_cancel_tx, cancellation) = watch::channel(false);

        assert_eq!(
            run_package_listing_with_runner(&mut runner, cancellation).await,
            Err(PackageManagerError::CommandFailed)
        );
        assert_eq!(runner.commands, [PackageCommand::ListWithVersionCode]);
    }

    #[tokio::test]
    async fn unsupported_shell_v2_fails_before_package_commands() {
        let mut runner = TestRunner::with_outputs([]);
        runner.supported = false;
        let (_cancel_tx, cancellation) = watch::channel(false);

        assert_eq!(
            run_package_listing_with_runner(&mut runner, cancellation).await,
            Err(PackageManagerError::ShellV2Unsupported)
        );
        assert!(runner.commands.is_empty());
    }

    #[tokio::test]
    async fn classification_command_failure_fails_complete_listing() {
        let mut outputs = successful_listing_outputs();
        outputs[2] = command_output(b"Failure [denied]\n", b"", 1);
        let mut runner = TestRunner::with_outputs(outputs);
        let (_cancel_tx, cancellation) = watch::channel(false);

        assert_eq!(
            run_package_listing_with_runner(&mut runner, cancellation).await,
            Err(PackageManagerError::CommandFailed)
        );
        assert_eq!(runner.commands.len(), 3);
    }

    #[tokio::test]
    async fn identity_is_revalidated_between_classification_requests() {
        let runner = TestRunner::with_outputs(successful_listing_outputs());
        let mut runner = BindingTestRunner {
            inner: runner,
            validations: std::cell::Cell::new(0),
            // Initial, after capability, after base, before system, after system.
            invalidation: Some((5, PackageManagerError::DeviceInvalidated)),
        };
        let (_cancel_tx, cancellation) = watch::channel(false);

        assert_eq!(
            run_package_listing_with_runner(&mut runner, cancellation).await,
            Err(PackageManagerError::DeviceInvalidated)
        );
        assert_eq!(
            runner.inner.commands,
            [PackageCommand::ListWithVersionCode, PackageCommand::System]
        );
    }

    #[tokio::test]
    async fn device_invalidation_after_unsupported_option_prevents_fallback() {
        let mut runner = BindingTestRunner {
            inner: TestRunner::with_outputs([
                command_output(b"Error: Unknown option: --show-versioncode\n", b"", 1),
                command_output(b"package:android\n", b"", 0),
            ]),
            validations: std::cell::Cell::new(0),
            // Initial, after capability, after completed first command, then
            // the continuity check immediately before the fallback.
            invalidation: Some((4, PackageManagerError::DeviceInvalidated)),
        };
        let (_cancel_tx, cancellation) = watch::channel(false);

        assert_eq!(
            run_package_listing_with_runner(&mut runner, cancellation).await,
            Err(PackageManagerError::DeviceInvalidated)
        );
        assert_eq!(runner.inner.commands, [PackageCommand::ListWithVersionCode]);
    }

    #[tokio::test]
    async fn server_continuity_change_stops_before_retargeting_or_more_queries() {
        let mut runner = BindingTestRunner {
            inner: TestRunner::with_outputs(successful_listing_outputs()),
            validations: std::cell::Cell::new(0),
            // Synthetic server epoch change after the system listing.
            invalidation: Some((5, PackageManagerError::ServerContinuityChanged)),
        };
        let (_cancel_tx, cancellation) = watch::channel(false);

        let result = run_package_listing_with_runner(&mut runner, cancellation).await;
        assert_eq!(result, Err(PackageManagerError::ServerContinuityChanged));
        assert_eq!(runner.inner.commands.len(), 2);
        assert_eq!(runner.inner.commands[1], PackageCommand::System);
    }

    #[tokio::test]
    async fn cancellation_drops_pending_shell_operation() {
        let mut runner = TestRunner::with_outputs([]);
        runner.hang_on_execute = true;
        let (cancel_tx, cancellation) = watch::channel(false);
        let task = tokio::spawn(async move {
            run_package_listing_with_runner(&mut runner, cancellation).await
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
        cancel_tx.send(true).unwrap();

        assert_eq!(task.await.unwrap(), Err(PackageManagerError::Cancelled));
    }

    #[tokio::test]
    async fn overall_deadline_is_shared_by_queries_and_retry() {
        let mut runner = TestRunner::with_outputs([]);
        runner.hang_on_execute = true;
        let (_cancel_tx, cancellation) = watch::channel(false);

        assert_eq!(
            run_package_listing_until(
                &mut runner,
                cancellation,
                Instant::now() + Duration::from_millis(10),
            )
            .await,
            Err(PackageManagerError::TimedOut)
        );
    }

    fn shell_frame(packet_id: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![packet_id];
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    #[tokio::test]
    async fn shell_v2_accepts_fragmented_frames_and_requires_exit_status() {
        let (client, mut peer) = duplex(128);
        let writer = tokio::spawn(async move {
            let bytes = [
                shell_frame(1, b"package:android\n"),
                shell_frame(2, b"warning\n"),
                shell_frame(3, &[0]),
            ]
            .concat();
            for chunk in bytes.chunks(2) {
                peer.write_all(chunk).await.unwrap();
            }
        });
        let output = read_shell_v2_output(client, Instant::now() + Duration::from_secs(1))
            .await
            .unwrap();
        writer.await.unwrap();
        assert_eq!(output.stdout, b"package:android\n");
        assert_eq!(output.stderr, b"warning\n");
        assert_eq!(output.exit_code, 0);
    }

    #[tokio::test]
    async fn shell_v2_rejects_malformed_frames_and_premature_eof() {
        for bytes in [shell_frame(9, b"x"), shell_frame(3, &[0, 1]), vec![1, 1]] {
            let (client, mut peer) = duplex(128);
            peer.write_all(&bytes).await.unwrap();
            drop(peer);
            assert!(matches!(
                read_shell_v2_output(client, Instant::now() + Duration::from_secs(1)).await,
                Err(PackageManagerError::ProtocolFailed)
            ));
        }
        let (client, peer) = duplex(128);
        drop(peer);
        assert_eq!(
            read_shell_v2_output(client, Instant::now() + Duration::from_secs(1)).await,
            Err(PackageManagerError::MissingExitStatus)
        );
    }

    #[tokio::test]
    async fn shell_v2_output_limit_aggregates_stdout_and_stderr_and_closes_stream() {
        let (client, mut peer) = duplex(8 * 1024);
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let writer = tokio::spawn(async move {
            let payload = vec![b'x'; MAX_SHELL_FRAME_BYTES as usize];
            for packet_id in [1, 1, 1, 1, 2] {
                if peer
                    .write_all(&shell_frame(packet_id, &payload))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let mut byte = [0];
            let closed = peer.read(&mut byte).await.unwrap_or(1) == 0;
            let _ = closed_tx.send(closed);
        });
        assert_eq!(
            read_shell_v2_output(client, Instant::now() + Duration::from_secs(2)).await,
            Err(PackageManagerError::OutputLimitExceeded)
        );
        writer.await.unwrap();
        assert!(closed_rx.await.unwrap());
    }

    #[tokio::test]
    async fn package_detail_output_limit_is_enforced_before_full_reception() {
        for packet_id in [1, 2] {
            let (client, mut peer) = duplex(8 * 1024);
            let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
            let writer = tokio::spawn(async move {
                let payload = vec![b'x'; MAX_DETAIL_OUTPUT_BYTES];
                let frame = shell_frame(packet_id, &payload);
                for chunk in frame.chunks(SHELL_READ_CHUNK_BYTES) {
                    if peer.write_all(chunk).await.is_err() {
                        break;
                    }
                }
                let mut byte = [0];
                let closed = peer.read(&mut byte).await.unwrap_or(1) == 0;
                let _ = closed_tx.send(closed);
            });
            assert_eq!(
                read_shell_v2_output_with_limit(
                    client,
                    Instant::now() + Duration::from_secs(2),
                    MAX_DETAIL_OUTPUT_BYTES - 1,
                )
                .await,
                Err(PackageManagerError::OutputLimitExceeded)
            );
            writer.await.unwrap();
            assert!(closed_rx.await.unwrap());
        }
    }

    #[tokio::test]
    async fn shell_v2_read_times_out_without_a_completion_frame() {
        let (client, _peer) = duplex(128);
        assert_eq!(
            read_shell_v2_output(client, Instant::now() + Duration::from_millis(10)).await,
            Err(PackageManagerError::TimedOut)
        );
    }

    #[tokio::test]
    async fn shell_v2_service_selects_the_exact_transport_and_fixed_command() {
        let (client, mut peer) = duplex(512);
        let serve = tokio::spawn(async move {
            assert_eq!(
                crate::adb::protocol::read_frame(&mut peer).await.unwrap(),
                b"host:transport-id:37"
            );
            peer.write_all(b"OKAY").await.unwrap();
            assert_eq!(
                crate::adb::protocol::read_frame(&mut peer).await.unwrap(),
                b"shell,v2,raw:pm list packages --user 0 -f --show-versioncode"
            );
            peer.write_all(b"OKAY").await.unwrap();
            let mut close_stdin = [0; 5];
            peer.read_exact(&mut close_stdin).await.unwrap();
            assert_eq!(close_stdin, [4, 0, 0, 0, 0]);
            peer.write_all(&shell_frame(3, &[0])).await.unwrap();
        });
        let result = execute_shell_v2_on_stream(
            client,
            37,
            &PackageCommand::ListWithVersionCode.command(),
            MAX_RETAINED_OUTPUT_BYTES,
            Instant::now() + Duration::from_secs(1),
            Instant::now() + Duration::from_secs(1),
            || Ok(()),
        )
        .await
        .unwrap();
        serve.await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.is_empty());
    }

    #[test]
    fn binding_capture_rejects_sibling_transport_and_detects_transport_replacement() {
        use crate::adb::{devices::AdbDevice, runtime::RuntimeManager};

        let server = Arc::new(ServerSupervisor::new(Arc::new(RuntimeManager::default())));
        server.mark_test_running();
        let tracker = Arc::new(TrackerSupervisor::new());
        let server_context = server.correlation_context().unwrap();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            server_context: Some(Box::new(server_context)),
            devices: vec![AdbDevice {
                serial: "SYNTHETIC_PACKAGE_DEVICE".into(),
                state: "device".into(),
                product: None,
                model: None,
                device: None,
                transport_id: Some(53),
                usb: None,
            }],
            ..Default::default()
        });
        let identity = || {
            let snapshot = tracker.snapshot();
            PackageDeviceIdentity {
                serial: "SYNTHETIC_PACKAGE_DEVICE".into(),
                transport_id: 53,
                tracker_continuity_id: snapshot.continuity_id,
                server_continuity_id: snapshot.server_continuity_id.unwrap(),
                device_continuity_id: snapshot.device_continuity[0].continuity_id.clone(),
            }
        };

        let mut sibling = identity();
        sibling.transport_id = 54;
        assert!(matches!(
            PackageDeviceBinding::capture(&server, &tracker, &sibling),
            Err(PackageManagerError::InvalidDeviceIdentity)
        ));
        let binding = PackageDeviceBinding::capture(&server, &tracker, &identity()).unwrap();
        binding.validate(&server, &tracker).unwrap();

        let mut stale = identity();
        stale.server_continuity_id = "999".into();
        assert_eq!(
            PackageDeviceBinding::capture(&server, &tracker, &stale),
            Err(PackageManagerError::ServerContinuityChanged)
        );
        let mut stale_tracker = identity();
        stale_tracker.tracker_continuity_id = "999".into();
        assert_eq!(
            PackageDeviceBinding::capture(&server, &tracker, &stale_tracker),
            Err(PackageManagerError::TrackerContinuityChanged)
        );
        let mut stale_device = identity();
        stale_device.device_continuity_id = "999".into();
        assert_eq!(
            PackageDeviceBinding::capture(&server, &tracker, &stale_device),
            Err(PackageManagerError::DeviceInvalidated)
        );

        let current_identity = identity();
        let server_context = server.correlation_context().unwrap();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            server_context: Some(Box::new(server_context)),
            devices: vec![AdbDevice {
                serial: "SYNTHETIC_PACKAGE_DEVICE".into(),
                state: "offline".into(),
                product: None,
                model: None,
                device: None,
                transport_id: Some(53),
                usb: None,
            }],
            ..Default::default()
        });
        assert_eq!(
            PackageDeviceBinding::capture(&server, &tracker, &current_identity),
            Err(PackageManagerError::InvalidDeviceIdentity)
        );

        let server_context = server.correlation_context().unwrap();
        tracker.set_test_snapshot(TrackerSnapshot {
            status: TrackerStatus::Running,
            initialized: true,
            server_context: Some(Box::new(server_context)),
            devices: vec![AdbDevice {
                serial: "SYNTHETIC_PACKAGE_DEVICE".into(),
                state: "device".into(),
                product: None,
                model: None,
                device: None,
                transport_id: Some(54),
                usb: None,
            }],
            ..Default::default()
        });
        assert_eq!(
            binding.validate(&server, &tracker),
            Err(PackageManagerError::DeviceInvalidated)
        );
    }
}
