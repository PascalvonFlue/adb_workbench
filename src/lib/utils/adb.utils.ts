import type {
	AdbRuntimeSnapshot,
	AdbRuntimeSource,
	AdbRuntimeValidation,
	InstallerLicenseReference,
	InstallerSnapshot,
	InstallerOffer,
	AdbServerSnapshot,
	AdbServerStatus,
	ConnectivityResult,
	DiscoveryConnectResult,
	MappingOperationResult,
	MappingInvalidationEvent,
	MdnsDiscoveryResponse,
	PortMappingSnapshot,
	PackageDeviceIdentity,
	PackageDetailResponse,
	PackageListResponse,
	PackageOperationResponse,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';
import type {
	TerminalCloseOutcome,
	TerminalConsumerLease,
	TerminalExecutionSnapshot,
	TerminalId,
	TerminalMetadataSnapshot,
	TerminalOutputAcknowledgement,
	TerminalOutputEnvelope,
	TerminalOutputSubscription,
	TerminalSessionSnapshot,
	TerminalStartExecutionRequest,
	CreateLocalTerminalSessionRequest,
	CreateAndroidShellTerminalSessionRequest,
	LocalShellAvailability,
	TerminalInputAcceptance,
	WriteTerminalInputRequest,
	ResizeTerminalRequest,
	TerminalResizeResult
} from '#lib/types/terminal.types.ts';
import { Channel, invoke } from '@tauri-apps/api/core';
import { type UnlistenFn, listen } from '@tauri-apps/api/event';

export function getInstallerSnapshot(): Promise<InstallerSnapshot> {
	return invoke<InstallerSnapshot>('adb_installer_snapshot');
}

export function getInstallerOffer(): Promise<InstallerOffer> {
	return invoke<InstallerOffer>('adb_installer_offer');
}

export function startManagedInstaller(
	license: InstallerLicenseReference,
	currentTermsDate: string,
	artifactLicenseAccepted: boolean,
	currentTermsAccepted: boolean
): Promise<InstallerSnapshot> {
	return invoke<InstallerSnapshot>('adb_installer_start', {
		acceptance: {
			accepted: artifactLicenseAccepted,
			id: license.id,
			revision: license.revision,
			currentTermsAccepted,
			currentTermsDate
		}
	});
}

export function cancelManagedInstaller(): Promise<boolean> {
	return invoke<boolean>('adb_installer_cancel');
}

export function listenInstallerSnapshot(
	handler: (snapshot: InstallerSnapshot) => void
): Promise<UnlistenFn> {
	return listen<InstallerSnapshot>('adb://installer-snapshot', (event) => handler(event.payload));
}

export function listenPortMappingInvalidation(
	handler: (event: MappingInvalidationEvent) => void
): Promise<UnlistenFn> {
	return listen<MappingInvalidationEvent>('adb://port-mapping-invalidated', (event) =>
		handler(event.payload)
	);
}

export interface PackageIpcRequest<T> {
	requestId: string;
	promise: Promise<PackageOperationResponse<T>>;
	cancel: () => Promise<boolean>;
}

function packageIpcRequest<T>(
	command: 'adb_package_list' | 'adb_package_detail',
	args: Record<string, unknown>
): PackageIpcRequest<T> {
	const requestId = crypto.randomUUID();
	return {
		requestId,
		promise: invoke<PackageOperationResponse<T>>(command, { ...args, requestId }),
		cancel: () => invoke<boolean>('adb_package_cancel', { requestId })
	};
}

export function listDevicePackages(
	device: PackageDeviceIdentity
): PackageIpcRequest<PackageListResponse> {
	return packageIpcRequest('adb_package_list', { device });
}

export function inspectDevicePackage(
	device: PackageDeviceIdentity,
	packageId: string
): PackageIpcRequest<PackageDetailResponse> {
	return packageIpcRequest('adb_package_detail', { device, packageId });
}

export function getAdbRuntimeSnapshot(): Promise<AdbRuntimeSnapshot> {
	return invoke<AdbRuntimeSnapshot>('adb_runtime_snapshot');
}

export function refreshAdbRuntime(): Promise<AdbRuntimeSnapshot> {
	return invoke<AdbRuntimeSnapshot>('adb_runtime_refresh');
}

export function validateCustomAdbRuntime(path: string): Promise<AdbRuntimeValidation> {
	return invoke<AdbRuntimeValidation>('adb_runtime_validate_custom', { path });
}

export function validateSystemAdbRuntime(): Promise<AdbRuntimeValidation> {
	return invoke<AdbRuntimeValidation>('adb_runtime_validate_system');
}

export function validateManagedAdbRuntime(): Promise<AdbRuntimeValidation> {
	return invoke<AdbRuntimeValidation>('adb_runtime_validate_managed');
}

export function selectAdbRuntime(
	source: AdbRuntimeSource,
	customPath?: string,
	expectedPath?: string
): Promise<AdbRuntimeSnapshot> {
	return invoke<AdbRuntimeSnapshot>('adb_runtime_select', {
		source,
		customPath: customPath ?? null,
		expectedPath: expectedPath ?? null
	});
}

export function listenAdbRuntimeSnapshot(
	handler: (snapshot: AdbRuntimeSnapshot) => void
): Promise<UnlistenFn> {
	return listen<AdbRuntimeSnapshot>('adb://runtime-snapshot', (event) => handler(event.payload));
}

export function getAdbServerStatus(): Promise<AdbServerStatus> {
	return invoke<AdbServerStatus>('adb_server_status');
}

export function getAdbServerSnapshot(): Promise<AdbServerSnapshot> {
	return invoke('adb_server_snapshot');
}
export function startAdbServer(): Promise<AdbServerSnapshot> {
	return invoke('adb_server_start');
}
export function stopAdbServer(): Promise<AdbServerSnapshot> {
	return invoke('adb_server_stop');
}
export function restartAdbServer(): Promise<AdbServerSnapshot> {
	return invoke('adb_server_restart');
}

export function listenAdbServerSnapshot(
	handler: (snapshot: AdbServerSnapshot) => void
): Promise<UnlistenFn> {
	return listen<AdbServerSnapshot>('adb://server-snapshot', (event) => handler(event.payload));
}

export function getAdbMdnsSnapshot(): Promise<MdnsDiscoveryResponse> {
	return invoke<MdnsDiscoveryResponse>('adb_mdns_discover');
}

export function getAdbForwardMappings(
	serial: string,
	transportId: number
): Promise<PortMappingSnapshot> {
	return invoke<PortMappingSnapshot>('adb_list_forward_mappings', { serial, transportId });
}

export function getAdbReverseMappings(
	serial: string,
	transportId: number
): Promise<PortMappingSnapshot> {
	return invoke<PortMappingSnapshot>('adb_list_reverse_mappings', { serial, transportId });
}

export function createAdbForwardMapping(
	serial: string,
	transportId: number,
	hostPort: string,
	devicePort: string
): Promise<MappingOperationResult> {
	return invoke<MappingOperationResult>('adb_create_forward_mapping', {
		serial,
		transportId,
		hostPort,
		devicePort
	});
}

export function removeAdbForwardMapping(
	serial: string,
	transportId: number,
	mappingId: string
): Promise<MappingOperationResult> {
	return invoke<MappingOperationResult>('adb_remove_forward_mapping', {
		serial,
		transportId,
		mappingId
	});
}

export function createAdbReverseMapping(
	serial: string,
	transportId: number,
	devicePort: string,
	hostPort: string
): Promise<MappingOperationResult> {
	return invoke<MappingOperationResult>('adb_create_reverse_mapping', {
		serial,
		transportId,
		devicePort,
		hostPort
	});
}

export function removeAdbReverseMapping(
	serial: string,
	transportId: number,
	mappingId: string
): Promise<MappingOperationResult> {
	return invoke<MappingOperationResult>('adb_remove_reverse_mapping', {
		serial,
		transportId,
		mappingId
	});
}

export function connectAdbDevice(host: string, port: string): Promise<ConnectivityResult> {
	return invoke<ConnectivityResult>('adb_connect_device', { host, port });
}

export function connectAdbDiscoveredDevice(
	serviceId: string,
	authorizedEndpoint: string
): Promise<DiscoveryConnectResult> {
	return invoke<DiscoveryConnectResult>('adb_connect_discovered_device', {
		serviceId,
		authorizedEndpoint
	});
}

export function disconnectAdbDevice(
	serial: string,
	transportId: number
): Promise<ConnectivityResult> {
	return invoke<ConnectivityResult>('adb_disconnect_device', { serial, transportId });
}

export function pairAdbDevice(
	host: string,
	port: string,
	pairingCode: string
): Promise<ConnectivityResult> {
	return invoke<ConnectivityResult>('adb_pair_device', { host, port, pairingCode });
}

export function getAdbErrorMessage(error: unknown): string {
	if (typeof error === 'object' && error !== null && 'code' in error) {
		const message =
			'message' in error && typeof error.message === 'string' ? error.message : undefined;

		switch (error.code) {
			case 'runtimeUnavailable':
				if (
					'message' in error &&
					typeof error.message === 'object' &&
					error.message !== null &&
					'message' in error.message &&
					typeof error.message.message === 'string'
				)
					return error.message.message;
				return 'The selected ADB runtime is unavailable.';
			case 'notFound':
				return 'ADB executable not found.';

			case 'permissionDenied':
				return message ?? 'Permission denied.';

			case 'timeout':
				return 'ADB operation timed out.';

			case 'invalidConfiguration':
				return message ?? 'The ADB server endpoint configuration is invalid or unsupported.';

			case 'serverUnavailable':
				return 'The configured local ADB server is unavailable.';

			case 'operationInProgress':
				return 'An ADB operation or server lifecycle change is already in progress. Try again shortly.';

			case 'serverStartupFailed':
				if (
					'message' in error &&
					typeof error.message === 'object' &&
					error.message !== null &&
					'message' in error.message &&
					typeof error.message.message === 'string'
				) {
					return error.message.message;
				}
				return 'ADB server startup could not be verified.';

			case 'connectionFailed':
				return 'The ADB server connection failed.';

			case 'serviceRejected':
				return 'The ADB server rejected device discovery.';

			case 'invalidDeviceIdentity':
				return 'The selected device identity is no longer current.';

			case 'outputLimitExceeded':
				return 'ADB command exceeded its output limit.';

			case 'executionFailed':
				return message ?? 'ADB execution failed.';

			case 'invalidResponse':
				return message ?? 'Unexpected ADB response.';
		}
	}

	if (error instanceof Error) {
		return error.message;
	}

	if (typeof error === 'string') {
		return error;
	}

	return 'An unexpected error occurred.';
}

const TRACKER_EVENT = 'adb://tracker-snapshot';

export function startAdbTracker(): Promise<boolean> {
	return invoke<boolean>('adb_tracker_start');
}

export function stopAdbTracker(): Promise<boolean> {
	return invoke<boolean>('adb_tracker_stop');
}

export function getAdbTrackerSnapshot(): Promise<TrackerSnapshot> {
	return invoke<TrackerSnapshot>('adb_tracker_snapshot');
}

export function listenToAdbTracker(
	onSnapshot: (snapshot: TrackerSnapshot) => void
): Promise<UnlistenFn> {
	return listen<TrackerSnapshot>(TRACKER_EVENT, (event) => onSnapshot(event.payload));
}

export function openTerminalConsumer(): Promise<TerminalConsumerLease> {
	return invoke<TerminalConsumerLease>('adb_terminal_open_consumer');
}

export function renewTerminalConsumer(consumerId: string): Promise<void> {
	return invoke<void>('adb_terminal_renew_consumer', { consumerId });
}

export function releaseTerminalConsumer(consumerId: string): Promise<void> {
	return invoke<void>('adb_terminal_release_consumer', { consumerId });
}

export function getLocalShellAvailability(): Promise<LocalShellAvailability> {
	return invoke<LocalShellAvailability>('adb_terminal_local_shell_availability');
}

export function createLocalTerminalSession(
	request: CreateLocalTerminalSessionRequest,
	output: Channel<TerminalOutputEnvelope>
): Promise<TerminalOutputSubscription> {
	return invoke<TerminalOutputSubscription>('adb_terminal_create_local_session', {
		request,
		output
	});
}

export function createAndroidShellTerminalSession(
	request: CreateAndroidShellTerminalSessionRequest,
	output: Channel<TerminalOutputEnvelope>
): Promise<TerminalOutputSubscription> {
	return invoke<TerminalOutputSubscription>('adb_terminal_create_android_shell_session', {
		request,
		output
	});
}

export function writeTerminalInput(
	request: WriteTerminalInputRequest
): Promise<TerminalInputAcceptance> {
	return invoke<TerminalInputAcceptance>('adb_terminal_write_input', { request });
}

export function resizeTerminal(request: ResizeTerminalRequest): Promise<TerminalResizeResult> {
	return invoke<TerminalResizeResult>('adb_terminal_resize', { request });
}

export function createGlobalTerminalSession(): Promise<TerminalId> {
	return invoke<TerminalId>('adb_terminal_create_global_session');
}

export function createDeviceTerminalSession(
	serial: string,
	transportId: number
): Promise<TerminalId> {
	return invoke<TerminalId>('adb_terminal_create_device_session', { serial, transportId });
}

export function listTerminalSessions(): Promise<TerminalMetadataSnapshot> {
	return invoke<TerminalMetadataSnapshot>('adb_terminal_list_sessions');
}

export function inspectTerminalSession(sessionId: TerminalId): Promise<TerminalSessionSnapshot> {
	return invoke<TerminalSessionSnapshot>('adb_terminal_inspect_session', { sessionId });
}

export function inspectTerminalExecution(
	sessionId: TerminalId,
	executionId: TerminalId
): Promise<TerminalExecutionSnapshot> {
	return invoke<TerminalExecutionSnapshot>('adb_terminal_inspect_execution', {
		sessionId,
		executionId
	});
}

export function createTerminalOutputChannel(
	onmessage: (message: TerminalOutputEnvelope) => void
): Channel<TerminalOutputEnvelope> {
	return new Channel<TerminalOutputEnvelope>(onmessage);
}

export function startTerminalExecution(
	request: TerminalStartExecutionRequest,
	output: Channel<TerminalOutputEnvelope>
): Promise<TerminalOutputSubscription> {
	return invoke<TerminalOutputSubscription>('adb_terminal_start_execution', { request, output });
}

export function activateTerminalOutput(
	consumerId: string,
	sessionId: TerminalId,
	executionId: TerminalId
): Promise<void> {
	return invoke<void>('adb_terminal_activate_output', { consumerId, sessionId, executionId });
}

export function acknowledgeTerminalOutput(
	acknowledgement: TerminalOutputAcknowledgement
): Promise<void> {
	return invoke<void>('adb_terminal_ack_output', { acknowledgement });
}

export function cancelTerminalExecution(
	consumerId: string,
	sessionId: TerminalId,
	executionId: TerminalId
): Promise<boolean> {
	return invoke<boolean>('adb_terminal_cancel_execution', { consumerId, sessionId, executionId });
}

export function closeTerminalSession(
	consumerId: string,
	sessionId: TerminalId
): Promise<TerminalCloseOutcome> {
	return invoke<TerminalCloseOutcome>('adb_terminal_close_session', { consumerId, sessionId });
}

export function listenToTerminalMetadata(
	handler: (snapshot: TerminalMetadataSnapshot) => void
): Promise<UnlistenFn> {
	return listen<TerminalMetadataSnapshot>('adb://terminal-metadata', (event) =>
		handler(event.payload)
	);
}
