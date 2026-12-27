import type {
	AdbRuntimeSnapshot,
	AdbServerSnapshot,
	InstallerSnapshot,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';
import { managedInstallPresentation } from '#lib/utils/adbRuntimeManagement.policy.ts';

export type DiagnosticSeverity = 'information' | 'warning' | 'error';
export type DiagnosticSection = 'runtime' | 'managed' | 'server' | 'discovery';
export interface AdbDiagnostic {
	id: string;
	severity: DiagnosticSeverity;
	origin: DiagnosticSection;
	affectedSections: DiagnosticSection[];
	title: string;
	explanation: string;
	affectedCapabilities: string[];
	recommendedAction: string;
	rootCauseId: string;
}
export interface AdbDiagnosticsInput {
	runtime: AdbRuntimeSnapshot | null;
	server: AdbServerSnapshot | null;
	tracker: TrackerSnapshot | null;
	installer: InstallerSnapshot | null;
	installerOfferFailure: string | null;
	installerOfferConflict: boolean;
	installerOfferAvailable: boolean;
	managedValidation: 'pending' | 'valid' | 'invalid' | null;
	managedValidationFailed: boolean;
	runtimePending: boolean;
	serverPending: boolean;
	trackerPending: boolean;
	trackerError: string | null;
}
export interface AdbDiagnosticsResult {
	state: 'checking' | 'healthy' | 'issues';
	issues: AdbDiagnostic[];
	sectionSeverity: Partial<Record<DiagnosticSection, DiagnosticSeverity>>;
}

export function trackerErrorExplainedByDiagnostics(diagnostics: AdbDiagnosticsResult): boolean {
	return diagnostics.issues.some(
		(issue) =>
			issue.severity === 'error' &&
			['runtime', 'server'].includes(issue.origin) &&
			issue.affectedSections.includes('discovery')
	);
}

const rank: Record<DiagnosticSeverity, number> = { error: 0, warning: 1, information: 2 };
const severityRank: Record<DiagnosticSeverity, number> = { information: 0, warning: 1, error: 2 };

export function deriveAdbDiagnostics(input: AdbDiagnosticsInput): AdbDiagnosticsResult {
	const issues: AdbDiagnostic[] = [];
	const add = (diagnostic: AdbDiagnostic) => issues.push(diagnostic);
	const runtime = input.runtime;
	const server = input.server;
	const tracker = input.tracker;
	const managedValidation =
		input.managedValidation === 'valid' || input.managedValidation === 'invalid'
			? input.managedValidation
			: runtime?.source === 'managed' && runtime
				? runtime.available
					? 'valid'
					: runtime.validation === 'checking'
						? 'unknown'
						: 'invalid'
				: 'unknown';
	const installationInProgress =
		!!input.installer &&
		!['idle', 'completed', 'cancelled', 'failed'].includes(input.installer.stage);
	const managedPresentation = managedInstallPresentation(
		runtime?.managedInstallationPresent ?? false,
		runtime?.managedCandidateAvailable ?? false,
		managedValidation,
		installationInProgress,
		input.installer?.stage === 'failed',
		input.installerOfferAvailable,
		input.installerOfferConflict,
		input.installer?.installedVersion ?? (runtime?.source === 'managed' ? runtime.version : null)
	);
	const selectedManagedInvalid =
		runtime?.source === 'managed' &&
		!runtime.available &&
		managedPresentation.status === 'installed' &&
		managedValidation === 'invalid';
	const selectedManagedConflict =
		runtime?.source === 'managed' &&
		!runtime.available &&
		!!runtime.managedInstallationPresent &&
		managedPresentation.status === 'conflict';
	const lifecycle = server?.lifecycle;
	const transitional = ['checking', 'starting', 'stopping', 'restarting'].includes(
		lifecycle ?? 'checking'
	);
	let compatibilityRoot: string | null = null;

	if (
		runtime &&
		!runtime.available &&
		!input.runtimePending &&
		!selectedManagedInvalid &&
		!selectedManagedConflict
	) {
		const id = runtime.recoveryRequired ? 'runtime.recovery-required' : 'runtime.unavailable';
		add({
			id,
			severity: 'error',
			origin: 'runtime',
			affectedSections:
				runtime.source === 'managed'
					? ['runtime', 'managed', 'discovery']
					: ['runtime', 'discovery'],
			title: runtime.recoveryRequired
				? 'ADB runtime recovery is required'
				: 'ADB runtime is unavailable',
			explanation:
				runtime.failure?.message ?? 'The selected ADB executable could not be validated.',
			affectedCapabilities: ['ADB server control', 'device discovery', 'device operations'],
			recommendedAction: 'Select or validate another ADB runtime.',
			rootCauseId: 'runtime.unavailable'
		});
	}
	const compatibilityCurrent =
		!!runtime?.available &&
		!!server?.status?.compatibilityVerified &&
		server.status.checkedRuntimeProtocolVersion === runtime.protocolVersion;
	if (runtime?.available && server?.status?.compatibilityMismatch && compatibilityCurrent) {
		compatibilityRoot = 'compatibility.runtime-server';
		add({
			id: compatibilityRoot,
			severity: 'error',
			origin: 'server',
			affectedSections: ['server', 'discovery'],
			title: 'ADB runtime and server are incompatible',
			explanation: `The selected runtime reports protocol ${runtime.protocolVersion ?? 'unknown'} while the running server reports protocol ${server.status.serverProtocolVersion ?? 'unknown'}.`,
			affectedCapabilities: ['device discovery', 'device operations'],
			recommendedAction:
				'Review server compatibility and use the existing server lifecycle controls if a change is needed.',
			rootCauseId: compatibilityRoot
		});
	} else if (
		runtime?.available &&
		server?.status &&
		['running', 'incompatible'].includes(server.lifecycle) &&
		!compatibilityCurrent
	) {
		add({
			id: 'compatibility.verification-pending',
			severity: 'information',
			origin: 'server',
			affectedSections: ['server'],
			title: 'Server compatibility has not been checked for this runtime',
			explanation:
				'Runtime selection does not probe or change the ADB server. Compatibility will be established by the next authoritative server health check.',
			affectedCapabilities: ['server compatibility status'],
			recommendedAction:
				'Wait for the next authoritative server health check to verify compatibility.',
			rootCauseId: 'compatibility.verification-pending'
		});
	} else if (
		server &&
		!server.lastFailure &&
		!transitional &&
		server.status &&
		!server.status.compatibilityMismatch
	) {
		const status = server.status;
		const mapping: Record<string, [string, string, string]> = {
			invalidConfiguration: [
				'server.invalid-endpoint',
				'ADB server endpoint is invalid',
				'Review the configured ADB endpoint.'
			],
			timedOut: [
				'server.timeout',
				'ADB server did not respond',
				'Check that the configured endpoint is reachable.'
			],
			connectionFailed: [
				'server.unreachable',
				'ADB server is unreachable',
				'Review the configured endpoint and server availability.'
			],
			invalidProtocolResponse: [
				'server.invalid-protocol',
				'ADB server returned an invalid protocol response',
				'Review server compatibility and endpoint configuration.'
			],
			discoveryUnsupported: [
				'server.discovery-unsupported',
				'ADB extended discovery is unsupported',
				'Some extended discovery features may be unavailable.'
			],
			notListening: [
				'server.not-listening',
				'ADB server is not listening',
				'Use the existing server controls to start it when needed.'
			]
		};
		const item = mapping[status.status];
		if (item) {
			const [id, title, recommendedAction] = item;
			add({
				id,
				severity:
					status.status === 'notListening' || status.status === 'discoveryUnsupported'
						? 'information'
						: 'error',
				origin: 'server',
				affectedSections: ['server', 'discovery'],
				title,
				explanation:
					status.status === 'notListening'
						? 'No server listener was found. This snapshot does not establish whether it was intentionally stopped.'
						: status.status === 'discoveryUnsupported'
							? 'The server is reachable, but it does not support the extended discovery service.'
							: status.error?.code === 'invalidConfiguration'
								? 'The endpoint configuration cannot be used.'
								: status.error?.code === 'timeout'
									? 'The endpoint did not respond before the connection deadline.'
									: status.error?.code === 'connectionFailed' ||
										  status.error?.code === 'serverUnavailable'
										? 'Workbench could not connect to the configured endpoint.'
										: 'The server status check reported a protocol or availability problem.',
				affectedCapabilities:
					status.status === 'discoveryUnsupported'
						? ['extended device discovery']
						: ['device discovery', 'device operations'],
				recommendedAction,
				rootCauseId: id
			});
		}
	}
	if (server?.lastFailure && !transitional && !compatibilityRoot) {
		const terminated = ['processExited', 'processTerminated'].includes(server.lastFailure.kind);
		add({
			id: `server.startup.${server.lastFailure.kind}`,
			severity: 'error',
			origin: 'server',
			affectedSections: ['server', 'discovery'],
			title: terminated ? 'ADB server terminated unexpectedly' : 'ADB server startup failed',
			explanation: server.lastFailure.message,
			affectedCapabilities: ['device discovery', 'device operations'],
			recommendedAction:
				'Review the server process details and use the existing lifecycle controls when ready.',
			rootCauseId: 'server.startup-failure'
		});
	}
	if (
		managedPresentation.status === 'installed' &&
		(managedValidation === 'invalid' || input.managedValidationFailed) &&
		(runtime?.source !== 'managed' || selectedManagedInvalid)
	) {
		add({
			id: 'managed.invalid-installation',
			severity: 'error',
			origin: 'managed',
			affectedSections: selectedManagedInvalid ? ['managed', 'runtime', 'discovery'] : ['managed'],
			title: 'Managed Platform Tools installation is invalid',
			explanation: 'The installed managed executable did not pass validation.',
			affectedCapabilities: ['managed runtime selection'],
			recommendedAction: 'Review the managed installation details.',
			rootCauseId: 'managed.invalid-installation'
		});
	}
	if (input.installer?.stage === 'failed' && input.installer.failure?.kind !== 'cancelled') {
		add({
			id: `managed.installation.${input.installer.failure?.kind ?? 'failed'}`,
			severity: 'error',
			origin: 'managed',
			affectedSections: ['managed'],
			title: 'Managed Platform Tools installation failed',
			explanation: input.installer.failure?.message ?? 'The installation did not complete.',
			affectedCapabilities: ['managed runtime installation'],
			recommendedAction: 'Review the installation details and resolve the reported issue.',
			rootCauseId: 'managed.installation-failure'
		});
	} else if (managedPresentation.status === 'conflict') {
		add({
			id: 'managed.destination-conflict',
			severity: selectedManagedConflict ? 'error' : 'warning',
			origin: 'managed',
			affectedSections: selectedManagedConflict ? ['managed', 'runtime', 'discovery'] : ['managed'],
			title: 'Managed installation destination has a conflict',
			explanation:
				input.installerOfferFailure ??
				'The existing destination does not meet the installer’s no-replacement requirements.',
			affectedCapabilities: ['managed runtime installation'],
			recommendedAction: 'Review the managed installation destination.',
			rootCauseId: 'managed.destination-conflict'
		});
	}
	if (
		input.installer?.availabilityFailure &&
		input.installer.stage !== 'failed' &&
		input.installer.availabilityFailure.kind !== 'installationConflict'
	) {
		const unsupported = input.installer.availabilityFailure.kind === 'unsupportedPlatform';
		add({
			id: `managed.installation-unavailable.${input.installer.availabilityFailure.kind}`,
			severity: unsupported ? 'information' : 'warning',
			origin: 'managed',
			affectedSections: ['managed'],
			title: 'Managed Platform Tools installation is unavailable',
			explanation: unsupported
				? 'The managed installer does not support this platform.'
				: 'The managed installer cannot currently confirm that installation is safe and available.',
			affectedCapabilities: ['managed runtime installation'],
			recommendedAction:
				'Use a detected runtime or choose a custom executable, or review the installer availability details.',
			rootCauseId: `managed.installation-unavailable.${input.installer.availabilityFailure.kind}`
		});
	}
	const discoveryHasRootCause = issues.some(
		(issue) =>
			issue.affectedSections.includes('discovery') &&
			(issue.origin === 'runtime' || issue.origin === 'server')
	);
	if (
		tracker?.status === 'retrying' &&
		tracker.initialized &&
		!compatibilityRoot &&
		!discoveryHasRootCause
	) {
		const rootCause = [
			'runtimeUnavailable',
			'serverUnavailable',
			'invalidConfiguration',
			'connectionFailed'
		].includes(tracker.error?.code ?? '')
			? `tracker.${tracker.error?.code}`
			: 'discovery.degraded';
		add({
			id: 'discovery.degraded',
			severity: 'warning',
			origin: 'discovery',
			affectedSections: ['discovery'],
			title: 'Device discovery is degraded',
			explanation:
				tracker.error?.code === 'runtimeUnavailable'
					? 'The configured ADB runtime is unavailable.'
					: tracker.error?.code === 'serverUnavailable' ||
						  tracker.error?.code === 'connectionFailed'
						? 'Device discovery cannot currently reach the ADB server.'
						: 'The device tracker is retrying after an interruption.',
			affectedCapabilities: ['device discovery'],
			recommendedAction: 'Review the related runtime or server status and refresh discovery.',
			rootCauseId: rootCause
		});
	}
	if (input.trackerError && !issues.some((issue) => issue.affectedSections.includes('discovery'))) {
		add({
			id: 'discovery.tracker-operation-failed',
			severity: 'warning',
			origin: 'discovery',
			affectedSections: ['discovery'],
			title: 'Device discovery could not be updated',
			explanation:
				'A tracker operation failed before an updated authoritative snapshot was available.',
			affectedCapabilities: ['device discovery'],
			recommendedAction: 'Refresh device discovery and review the runtime and server status.',
			rootCauseId: 'discovery.tracker-operation-failed'
		});
	}
	for (const device of tracker?.devices ?? []) {
		if (device.state === 'unauthorized')
			add({
				id: `device.${device.serial}.unauthorized`,
				severity: 'warning',
				origin: 'discovery',
				affectedSections: ['discovery'],
				title: 'A device is not authorized',
				explanation: `${device.model ?? device.serial} has not authorized this computer for ADB.`,
				affectedCapabilities: ['operations on this device'],
				recommendedAction: 'Check the device screen and approve its USB debugging authorization.',
				rootCauseId: `device.${device.serial}`
			});
	}
	issues.sort((a, b) => rank[a.severity] - rank[b.severity] || a.id.localeCompare(b.id));
	const sectionSeverity: AdbDiagnosticsResult['sectionSeverity'] = {};
	for (const issue of issues) {
		for (const section of issue.affectedSections) {
			const sameSeverity =
				section === issue.origin ||
				(issue.origin === 'runtime' && section === 'managed') ||
				(issue.origin === 'managed' && section === 'runtime');
			const severity = sameSeverity
				? issue.severity
				: issue.severity === 'error'
					? 'warning'
					: issue.severity;
			const existing = sectionSeverity[section];
			if (!existing || severityRank[severity] > severityRank[existing])
				sectionSeverity[section] = severity;
		}
	}
	const checking =
		!runtime ||
		!server ||
		!tracker ||
		input.runtimePending ||
		input.serverPending ||
		input.trackerPending ||
		input.managedValidation === 'pending' ||
		transitional;
	return {
		state: issues.length ? 'issues' : checking ? 'checking' : 'healthy',
		issues,
		sectionSeverity
	};
}
