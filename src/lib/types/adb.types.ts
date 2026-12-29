export type AdbRuntimeSource = 'system' | 'managed' | 'custom';
export type AdbRuntimeValidationStatus =
	'checking' | 'valid' | 'missing' | 'invalid' | 'notChecked';
export type AdbRuntimeReadiness =
	| 'available'
	| 'noRuntimeFound'
	| 'selectedRuntimeMissing'
	| 'selectedRuntimeInvalid'
	| 'validationInProgress'
	| 'recoveryRequired';

export interface AdbRuntimeFailure {
	kind: string;
	message: string;
}

export interface AdbRuntimeSnapshot {
	revision: number;
	source: AdbRuntimeSource;
	path: string | null;
	available: boolean;
	validation: AdbRuntimeValidationStatus;
	version: string | null;
	protocolVersion: string | null;
	failure: AdbRuntimeFailure | null;
	managedCandidateAvailable: boolean;
	managedInstallationPresent: boolean;
	recoveryRequired: boolean;
	readiness: AdbRuntimeReadiness;
}

export interface AdbRuntimeValidation {
	source: AdbRuntimeSource;
	valid: boolean;
	path: string | null;
	version: string | null;
	protocolVersion: string | null;
	failure: AdbRuntimeFailure | null;
}

export type InstallerStage =
	| 'idle'
	| 'preparing'
	| 'downloading'
	| 'verifying'
	| 'extracting'
	| 'validating'
	| 'committing'
	| 'completed'
	| 'cancelled'
	| 'failed';

export type InstallerFailureKind =
	| 'unsupportedPlatform'
	| 'verificationUnavailable'
	| 'licenseNotAccepted'
	| 'downloadUnavailable'
	| 'networkFailure'
	| 'downloadTimeout'
	| 'downloadSizeExceeded'
	| 'integrityVerificationFailure'
	| 'invalidArchive'
	| 'unsafeArchiveEntry'
	| 'extractionFailure'
	| 'insufficientStorage'
	| 'runtimeValidationFailure'
	| 'installationConflict'
	| 'commitFailure'
	| 'cancelled';

export interface InstallerFailure {
	kind: InstallerFailureKind;
	message: string;
}

export interface InstallerLicenseReference {
	id: string;
	revision: string;
}

export interface InstallerSnapshot {
	revision: number;
	available: boolean;
	license: InstallerLicenseReference | null;
	availabilityFailure: InstallerFailure | null;
	stage: InstallerStage;
	downloadedBytes: number;
	totalBytes: number | null;
	failure: InstallerFailure | null;
	installedVersion: string | null;
}

export interface InstallerOffer {
	available: boolean;
	failure: InstallerFailure | null;
	version: string | null;
	hostOs: 'linux' | 'windows' | null;
	hostArchitecture: 'x86-64' | null;
	sourceUrl: string | null;
	expectedDownloadBytes: number | null;
	maximumDownloadBytes: number | null;
	managedDestination: string;
	license: InstallerLicenseReference | null;
	licenseText: string;
	currentTermsUrl: string;
	currentTermsDate: string;
}

export type AdbError =
	| { code: 'runtimeUnavailable'; message: { kind: string; message: string } }
	| { code: 'notFound' }
	| { code: 'permissionDenied'; message: string }
	| { code: 'timeout' }
	| { code: 'invalidConfiguration'; message: string }
	| { code: 'serverUnavailable' }
	| { code: 'operationInProgress' }
	| { code: 'connectionFailed' }
	| { code: 'serviceRejected' }
	| { code: 'invalidDeviceIdentity' }
	| { code: 'outputLimitExceeded' }
	| { code: 'executionFailed'; message: string }
	| { code: 'invalidResponse'; message: string }
	| { code: 'serverStartupFailed'; message: StartupFailure };

export type StartupFailureKind =
	| 'missingExecutable'
	| 'processLaunchFailed'
	| 'processExited'
	| 'processTerminated'
	| 'readinessTimeout'
	| 'incompatibleServer'
	| 'serverUnavailable';
export type StartupDiagnostic =
	| 'bindConflict'
	| 'bindFailure'
	| 'resourceLimit'
	| 'fatalAbort'
	| 'unsupportedListenerHostname'
	| 'serverInitializationFailure'
	| 'unclassified';
export interface StartupFailure {
	kind: StartupFailureKind;
	message: string;
	exitCode: number | null;
	signal: number | null;
	diagnostic: StartupDiagnostic | null;
}

export interface AdbDevice {
	serial: string;
	state: string;
	product: string | null;
	model: string | null;
	device: string | null;
	transportId: number | null;
	usb: string | null;
}

export type TrackerStatus = 'stopped' | 'starting' | 'running' | 'retrying';

export interface TrackerSnapshot {
	revision: number;
	continuityId: string;
	serverContinuityId: string | null;
	serverEndpoint: string | null;
	deviceContinuity: DeviceContinuityEvidence[];
	status: TrackerStatus;
	devices: AdbDevice[];
	initialized: boolean;
	error: AdbError | null;
	retryInMs: number | null;
}

export interface DeviceContinuityEvidence {
	serial: string;
	transportId: number;
	continuityId: string;
}

export interface PackageDeviceIdentity {
	serial: string;
	transportId: number;
	trackerContinuityId: string;
	serverContinuityId: string;
	deviceContinuityId: string;
}

export type PackageClassification = 'system' | 'thirdParty' | 'unknown';
export type PackageEnabledState = 'enabled' | 'disabled' | 'unknown';
export type PackageAvailability = 'available' | 'unavailable';

export interface PackageListItem {
	packageId: string;
	userId: 0;
	versionCode: string | null;
	sourcePath: string | null;
	classification: PackageClassification;
	enabledState: PackageEnabledState;
}

export interface PackageListResponse {
	device: PackageDeviceIdentity;
	packages: PackageListItem[];
}

export interface PackageDetail {
	packageId: string;
	userId: 0;
	availability: PackageAvailability;
	apkPaths: string[];
	versionName: null;
}

export interface PackageDetailResponse {
	device: PackageDeviceIdentity;
	detail: PackageDetail;
}

export type PackageOperationError =
	| 'invalidRequestId'
	| 'shuttingDown'
	| 'invalidPackageIdentifier'
	| 'invalidDeviceIdentity'
	| 'deviceInvalidated'
	| 'serverUnavailable'
	| 'serverContinuityChanged'
	| 'trackerContinuityChanged'
	| 'operationInProgress'
	| 'shellV2Unsupported'
	| 'shellServiceRejected'
	| 'transportFailed'
	| 'protocolFailed'
	| 'commandFailed'
	| 'packagePathUnsupported'
	| 'outputLimitExceeded'
	| 'timedOut'
	| 'cancelled'
	| 'malformedResponse';

export type PackageOperationResponse<T> =
	{ status: 'success'; data: T } | { status: 'error'; data: PackageOperationError };

export type AdbServerStatusKind =
	| 'reachable'
	| 'discoveryUnsupported'
	| 'notListening'
	| 'timedOut'
	| 'invalidConfiguration'
	| 'invalidProtocolResponse'
	| 'connectionFailed';

export interface AdbServerStatus {
	status: AdbServerStatusKind;
	endpoint: string | null;
	serverProtocolVersion: number | null;
	discoverySupported: boolean | null;
	error: AdbError | null;
	checkedRuntimeProtocolVersion: string | null;
	compatibilityVerified: boolean;
	compatibilityMismatch: boolean;
}

export type ServerLifecycle =
	| 'checking'
	| 'notListening'
	| 'starting'
	| 'running'
	| 'stopping'
	| 'restarting'
	| 'unresponsive'
	| 'incompatible'
	| 'invalidConfiguration'
	| 'unknown';
export interface AdbServerSnapshot {
	revision: number;
	continuityId: string;
	lifecycle: ServerLifecycle;
	status: AdbServerStatus | null;
	reason: string | null;
	lastFailure: StartupFailure | null;
}

export type ConnectivityOutcome =
	| 'connected'
	| 'alreadyConnected'
	| 'connectionFailed'
	| 'disconnected'
	| 'notConnected'
	| 'serviceUnsupported'
	| 'paired'
	| 'pairingFailed'
	| 'unconfirmed';

export interface ConnectivityResult {
	outcome: ConnectivityOutcome;
	target: string;
	message: string;
}

export type MdnsAvailability = 'available' | 'indeterminate' | 'unsupported' | 'unavailable';
export type MdnsAction = 'connect' | 'pair';

export interface MdnsService {
	id: string;
	instanceName: string;
	serviceType: string;
	advertisedEndpoint: string;
	endpoint: string | null;
	host: string | null;
	port: number | null;
	action: MdnsAction | null;
}

export interface MdnsSnapshot {
	availability: MdnsAvailability;
	services: MdnsService[];
	skippedRecords: number;
}

export type CorrelationOutcome = 'noVerifiedMatch' | 'oneMatch' | 'multipleMatches' | 'unavailable';
export type CorrelationUnavailableReason =
	| 'staleDiscovery'
	| 'discoveryNotAuthoritative'
	| 'invalidDiscoveryRecord'
	| 'ambiguousDiscovery'
	| 'trackerNotCurrent'
	| 'serverNotCurrent'
	| 'serverContextChanged'
	| 'ambiguousTrackerIdentity';
export type TransportUsability = 'usable' | 'offline' | 'unauthorized' | 'ineligible';

export interface CorrelatedTransport {
	serial: string;
	transportId: number;
	continuityId: string | null;
	state: string;
	usability: TransportUsability;
}

export interface CorrelationResult {
	outcome: CorrelationOutcome;
	unavailableReason: CorrelationUnavailableReason | null;
	matches: CorrelatedTransport[];
}

export interface MdnsServiceCorrelation {
	serviceId: string;
	result: CorrelationResult;
}

export interface MdnsDiscoveryResponse {
	snapshot: MdnsSnapshot;
	correlations: MdnsServiceCorrelation[];
	evidence: MdnsCorrelationEvidence | null;
}

export interface MdnsCorrelationEvidence {
	serverContinuityId: string;
	serverEndpoint: string;
	trackerContinuityId: string;
	trackerRevision: number;
	observedAtUnixMs: number;
}

export type DiscoveryConnectOutcome =
	'submitted' | 'existingConnections' | 'serviceChanged' | 'correlationUnavailable';

export interface DiscoveryConnectResult {
	outcome: DiscoveryConnectOutcome;
	correlation: CorrelationResult;
	connectivity: ConnectivityResult | null;
	message: string;
}

export type PortMappingDirection = 'forward' | 'reverse';
export type PortMappingAvailability = 'available' | 'unsupported';

export interface MappingEndpoint {
	raw: string;
	endpointType: string;
	tcpPort: number | null;
}

export interface PortMapping {
	id: string;
	direction: PortMappingDirection;
	deviceSerial: string | null;
	transportId: number | null;
	source: MappingEndpoint;
	destination: MappingEndpoint;
}

export interface PortMappingSnapshot {
	direction: PortMappingDirection;
	availability: PortMappingAvailability;
	mappings: PortMapping[];
	skippedRows: number;
}

export type MappingOperationOutcome =
	'created' | 'removed' | 'conflict' | 'unsupported' | 'failed' | 'unconfirmed';

export interface MappingInvalidationEvent {
	serial: string;
	transportId: number;
	direction: PortMappingDirection;
}

export interface MappingOperationResult {
	outcome: MappingOperationOutcome;
	direction: PortMappingDirection;
	message: string;
}
