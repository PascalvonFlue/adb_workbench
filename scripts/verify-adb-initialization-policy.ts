import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import {
	downloadProgress,
	installationMayStart,
	installerCanCancel,
	installCompletionMayAutoActivate,
	licenseAcceptanceMatches,
	setupMayDismiss,
	shouldAutoOpenRuntimeSetup,
	shouldOfferRuntimeSetup
} from '../src/lib/utils/adbInitialization.policy.ts';
import {
	candidatePathChanged,
	createAdbExecutablePicker,
	executableDialogOptions,
	pickerResultIsCurrent,
	validationResultIsCurrent
} from '../src/lib/utils/adbExecutablePicker.ts';
import {
	automaticRuntimeContext,
	managedRuntimeDescription,
	managedInstallPresentation,
	mayActivateRuntime,
	mayOpenRuntimeWorkflow,
	recommendBuiltInRuntime,
	runtimeSnapshotIsNewer,
	shouldMarkLimitedMode
} from '../src/lib/utils/adbRuntimeManagement.policy.ts';
import {
	deriveAdbDiagnostics,
	trackerErrorExplainedByDiagnostics
} from '../src/lib/utils/adbDiagnostics.policy.ts';

const license = { id: 'android-sdk-license', revision: 'sha256:fixture' };

const diagnosticBase = {
	runtime: {
		revision: 2,
		source: 'system' as const,
		path: '/fixture/adb',
		available: true,
		validation: 'valid' as const,
		version: '37.0.3',
		protocolVersion: '1.0.41',
		failure: null,
		managedCandidateAvailable: false,
		managedInstallationPresent: false,
		recoveryRequired: false,
		readiness: 'available' as const
	},
	server: {
		revision: 3,
		continuityId: '1',
		lifecycle: 'running' as const,
		status: {
			status: 'reachable' as const,
			endpoint: '127.0.0.1:5037',
			serverProtocolVersion: 41,
			discoverySupported: true,
			error: null,
			checkedRuntimeProtocolVersion: '1.0.41',
			compatibilityVerified: true,
			compatibilityMismatch: false
		},
		reason: null,
		lastFailure: null
	},
	tracker: {
		revision: 4,
		continuityId: '1',
		serverContinuityId: '1',
		serverEndpoint: '127.0.0.1:5037',
		deviceContinuity: [],
		status: 'running' as const,
		devices: [],
		initialized: true,
		error: null,
		retryInMs: null
	},
	installer: {
		revision: 1,
		available: false,
		license: null,
		availabilityFailure: null,
		stage: 'idle' as const,
		downloadedBytes: 0,
		totalBytes: null,
		failure: null,
		installedVersion: null
	},
	installerOfferFailure: null,
	installerOfferConflict: false,
	installerOfferAvailable: false,
	managedValidation: null,
	managedValidationFailed: false,
	runtimePending: false,
	serverPending: false,
	trackerPending: false,
	trackerError: null
};
assert.equal(deriveAdbDiagnostics(diagnosticBase).state, 'healthy');
assert.deepEqual(deriveAdbDiagnostics(diagnosticBase).issues, []);
const unknownCompatibility = deriveAdbDiagnostics({
	...diagnosticBase,
	server: {
		...diagnosticBase.server,
		status: {
			...diagnosticBase.server.status,
			checkedRuntimeProtocolVersion: null,
			compatibilityVerified: false
		}
	}
});
assert.equal(unknownCompatibility.issues[0]?.id, 'compatibility.verification-pending');
const healthCheckInProgress = deriveAdbDiagnostics({
	...diagnosticBase,
	server: { ...diagnosticBase.server, lifecycle: 'checking' }
});
assert.equal(healthCheckInProgress.state, 'checking');
assert.deepEqual(
	healthCheckInProgress.issues.map((issue) => issue.id),
	[],
	'a routine check keeps the still-current compatibility result without a pending warning'
);
const equivalentRuntimeRefresh = deriveAdbDiagnostics({
	...diagnosticBase,
	runtime: { ...diagnosticBase.runtime, revision: 3, path: '/fixture/adb-equivalent' }
});
assert.equal(equivalentRuntimeRefresh.state, 'healthy');
assert.deepEqual(equivalentRuntimeRefresh.issues, []);
const failedHealthCheck = deriveAdbDiagnostics({
	...diagnosticBase,
	server: {
		...diagnosticBase.server,
		lifecycle: 'unresponsive',
		status: {
			...diagnosticBase.server.status,
			status: 'timedOut',
			checkedRuntimeProtocolVersion: null,
			compatibilityVerified: false,
			compatibilityMismatch: false,
			error: { code: 'timeout' }
		}
	}
});
assert.equal(failedHealthCheck.issues[0]?.id, 'server.timeout');
assert.notEqual(
	failedHealthCheck.issues.find((issue) => issue.id === 'compatibility.verification-pending')?.id,
	'compatibility.verification-pending',
	'a failed health check reports reachability failure rather than stale compatibility certainty'
);
assert.deepEqual(
	Array.from({ length: 8 }, () =>
		deriveAdbDiagnostics(diagnosticBase).issues.map((issue) => issue.id)
	),
	Array.from({ length: 8 }, () => []),
	'equivalent authoritative snapshots produce stable Settings diagnostics'
);
assert.equal(deriveAdbDiagnostics({ ...diagnosticBase, runtime: null }).state, 'checking');
assert.equal(deriveAdbDiagnostics({ ...diagnosticBase, serverPending: true }).state, 'checking');
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		runtime: {
			...diagnosticBase.runtime,
			available: false,
			validation: 'missing',
			readiness: 'selectedRuntimeMissing',
			failure: { kind: 'notFound', message: 'missing' }
		}
	}).issues[0]?.id,
	'runtime.unavailable'
);
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		runtime: {
			...diagnosticBase.runtime,
			source: 'managed',
			managedCandidateAvailable: true,
			managedInstallationPresent: true
		}
	}).state,
	'healthy'
);
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		installerOfferConflict: true,
		installerOfferFailure: 'conflict'
	}).issues[0]?.id,
	'managed.destination-conflict'
);
const expectedManagedDestinationState = {
	...diagnosticBase,
	runtime: {
		...diagnosticBase.runtime,
		managedInstallationPresent: true,
		managedCandidateAvailable: true
	},
	installerOfferConflict: true,
	installerOfferFailure: 'Managed destination already exists.'
};
const selectedManagedHealthy = deriveAdbDiagnostics({
	...expectedManagedDestinationState,
	runtime: { ...expectedManagedDestinationState.runtime, source: 'managed' },
	managedValidation: 'valid'
});
assert.deepEqual(selectedManagedHealthy.issues, []);
assert.equal(selectedManagedHealthy.sectionSeverity.managed, undefined);
const unselectedManagedHealthy = deriveAdbDiagnostics({
	...expectedManagedDestinationState,
	managedValidation: 'valid'
});
assert.deepEqual(unselectedManagedHealthy.issues, []);
assert.equal(unselectedManagedHealthy.sectionSeverity.managed, undefined);
const managedAwaitingValidation = deriveAdbDiagnostics(expectedManagedDestinationState);
assert.deepEqual(managedAwaitingValidation.issues, []);
assert.equal(managedAwaitingValidation.sectionSeverity.managed, undefined);
const unexpectedManagedDestination = deriveAdbDiagnostics({
	...diagnosticBase,
	runtime: {
		...diagnosticBase.runtime,
		managedInstallationPresent: true,
		managedCandidateAvailable: false
	},
	installerOfferConflict: true,
	installerOfferFailure: 'Unrecognized files occupy the managed destination.'
});
assert.deepEqual(
	unexpectedManagedDestination.issues.map(({ id }) => id),
	['managed.destination-conflict']
);
assert.equal(unexpectedManagedDestination.sectionSeverity.managed, 'warning');
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		managedValidation: 'invalid',
		runtime: {
			...diagnosticBase.runtime,
			managedInstallationPresent: true,
			managedCandidateAvailable: true
		}
	}).issues[0]?.id,
	'managed.invalid-installation'
);
const invalidManagedInstall = deriveAdbDiagnostics({
	...expectedManagedDestinationState,
	managedValidation: 'invalid'
});
assert.deepEqual(
	invalidManagedInstall.issues.map(({ id }) => id),
	['managed.invalid-installation']
);
assert.equal(invalidManagedInstall.sectionSeverity.managed, 'error');
const selectedInvalidManagedInstall = deriveAdbDiagnostics({
	...expectedManagedDestinationState,
	runtime: {
		...expectedManagedDestinationState.runtime,
		source: 'managed',
		available: false,
		validation: 'invalid',
		readiness: 'selectedRuntimeInvalid',
		failure: { kind: 'invalidVersionOutput', message: 'invalid executable' }
	}
});
assert.deepEqual(
	selectedInvalidManagedInstall.issues.map(({ id }) => id),
	['managed.invalid-installation']
);
assert.equal(selectedInvalidManagedInstall.sectionSeverity.managed, 'error');
assert.equal(selectedInvalidManagedInstall.sectionSeverity.runtime, 'error');
const invalidEndpointWithHealthyManagedInstall = deriveAdbDiagnostics({
	...expectedManagedDestinationState,
	runtime: { ...expectedManagedDestinationState.runtime, source: 'managed' },
	managedValidation: 'valid',
	server: {
		...diagnosticBase.server,
		lifecycle: 'invalidConfiguration',
		status: {
			...diagnosticBase.server.status,
			status: 'invalidConfiguration',
			error: { code: 'invalidConfiguration', message: 'bad endpoint' }
		}
	}
});
assert.deepEqual(
	invalidEndpointWithHealthyManagedInstall.issues.map(({ id }) => id),
	['server.invalid-endpoint']
);
assert.equal(invalidEndpointWithHealthyManagedInstall.sectionSeverity.managed, undefined);
assert.equal(invalidEndpointWithHealthyManagedInstall.sectionSeverity.server, 'error');
const endpointWithTrackerError = deriveAdbDiagnostics({
	...expectedManagedDestinationState,
	runtime: { ...expectedManagedDestinationState.runtime, source: 'managed' },
	managedValidation: 'valid',
	trackerError: 'configured endpoint invalid',
	server: {
		...diagnosticBase.server,
		lifecycle: 'invalidConfiguration',
		status: {
			...diagnosticBase.server.status,
			status: 'invalidConfiguration',
			error: { code: 'invalidConfiguration', message: 'bad endpoint' }
		}
	}
});
assert.deepEqual(
	endpointWithTrackerError.issues.map(({ id }) => id),
	['server.invalid-endpoint']
);
assert.equal(trackerErrorExplainedByDiagnostics(endpointWithTrackerError), true);
assert.equal(
	trackerErrorExplainedByDiagnostics(
		deriveAdbDiagnostics({ ...diagnosticBase, trackerError: 'tracker operation failed' })
	),
	false
);
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		installer: {
			...diagnosticBase.installer,
			stage: 'failed',
			failure: { kind: 'networkFailure', message: 'network' }
		}
	}).issues[0]?.id,
	'managed.installation.networkFailure'
);
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		installer: {
			...diagnosticBase.installer,
			stage: 'cancelled',
			failure: { kind: 'cancelled', message: 'cancelled' }
		}
	}).state,
	'healthy'
);
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		installer: {
			...diagnosticBase.installer,
			availabilityFailure: { kind: 'verificationUnavailable', message: 'verify' }
		}
	}).issues[0]?.id,
	'managed.installation-unavailable.verificationUnavailable'
);
const endpointIssue = deriveAdbDiagnostics({
	...diagnosticBase,
	server: {
		...diagnosticBase.server,
		lifecycle: 'invalidConfiguration',
		status: {
			...diagnosticBase.server.status,
			status: 'invalidConfiguration',
			error: { code: 'invalidConfiguration', message: 'bad endpoint' }
		}
	}
});
assert.equal(endpointIssue.issues[0]?.id, 'server.invalid-endpoint');
assert.equal(endpointIssue.sectionSeverity.server, 'error');
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		server: {
			...diagnosticBase.server,
			status: {
				...diagnosticBase.server.status,
				status: 'discoveryUnsupported',
				discoverySupported: false,
				compatibilityVerified: false
			}
		}
	}).issues[0]?.severity,
	'information'
);
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		server: {
			...diagnosticBase.server,
			lifecycle: 'notListening',
			status: {
				...diagnosticBase.server.status,
				status: 'notListening',
				serverProtocolVersion: null,
				compatibilityVerified: false
			},
			reason: null
		}
	}).issues[0]?.severity,
	'information'
);
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		server: { ...diagnosticBase.server, lifecycle: 'notListening', status: null, reason: null }
	}).state,
	'healthy'
);
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		server: {
			...diagnosticBase.server,
			lifecycle: 'notListening',
			lastFailure: {
				kind: 'processTerminated',
				message: 'terminated',
				exitCode: 1,
				signal: null,
				diagnostic: null
			}
		}
	}).issues[0]?.title,
	'ADB server terminated unexpectedly'
);
const mismatch = deriveAdbDiagnostics({
	...diagnosticBase,
	server: {
		...diagnosticBase.server,
		lifecycle: 'incompatible',
		status: {
			...diagnosticBase.server.status,
			status: 'invalidProtocolResponse',
			compatibilityMismatch: true
		}
	}
});
assert.equal(mismatch.issues[0]?.id, 'compatibility.runtime-server');
assert.equal(mismatch.sectionSeverity.discovery, 'warning');
const staleCompatibility = deriveAdbDiagnostics({
	...diagnosticBase,
	runtime: { ...diagnosticBase.runtime, protocolVersion: '1.0.42' },
	server: {
		...diagnosticBase.server,
		status: {
			...diagnosticBase.server.status,
			compatibilityMismatch: true,
			status: 'invalidProtocolResponse'
		}
	}
});
assert.equal(staleCompatibility.issues[0]?.id, 'compatibility.verification-pending');
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		server: { ...diagnosticBase.server, lifecycle: 'starting' }
	}).state,
	'checking'
);
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		tracker: {
			...diagnosticBase.tracker,
			devices: [
				{
					serial: 'fixture',
					state: 'offline',
					model: null,
					product: null,
					device: null,
					transportId: null,
					usb: null
				}
			]
		}
	}).state,
	'healthy'
);
assert.equal(
	deriveAdbDiagnostics({
		...diagnosticBase,
		tracker: {
			...diagnosticBase.tracker,
			devices: [
				{
					serial: 'fixture',
					state: 'unauthorized',
					model: null,
					product: null,
					device: null,
					transportId: null,
					usb: null
				}
			]
		}
	}).issues[0]?.id,
	'device.fixture.unauthorized'
);
const deduplicated = deriveAdbDiagnostics({
	...diagnosticBase,
	server: {
		...diagnosticBase.server,
		lifecycle: 'incompatible',
		status: {
			...diagnosticBase.server.status,
			status: 'invalidProtocolResponse',
			compatibilityMismatch: true
		}
	},
	tracker: { ...diagnosticBase.tracker, status: 'retrying', error: { code: 'serverUnavailable' } }
});
assert.equal(deduplicated.issues.length, 1);
assert.deepEqual(
	deduplicated.issues.map((issue) => issue.id),
	deriveAdbDiagnostics({
		...diagnosticBase,
		server: {
			...diagnosticBase.server,
			lifecycle: 'incompatible',
			status: {
				...diagnosticBase.server.status,
				status: 'invalidProtocolResponse',
				compatibilityMismatch: true
			}
		},
		tracker: { ...diagnosticBase.tracker, status: 'retrying', error: { code: 'serverUnavailable' } }
	}).issues.map((issue) => issue.id)
);
const independent = deriveAdbDiagnostics({
	...diagnosticBase,
	runtime: {
		...diagnosticBase.runtime,
		available: false,
		failure: { kind: 'missing', message: 'missing' }
	},
	installer: {
		...diagnosticBase.installer,
		stage: 'failed',
		failure: { kind: 'networkFailure', message: 'network' }
	}
});
assert.equal(independent.issues.length, 2);
assert.equal(independent.sectionSeverity.runtime, 'error');
assert.deepEqual(deriveAdbDiagnostics(diagnosticBase).issues, []);
assert.equal(
	deriveAdbDiagnostics({ ...diagnosticBase, trackerError: 'IPC unavailable' }).issues[0]?.id,
	'discovery.tracker-operation-failed'
);
assert.equal(shouldOfferRuntimeSetup('validationInProgress', false), false);
assert.equal(shouldOfferRuntimeSetup('validationInProgress', true), false);
assert.equal(shouldOfferRuntimeSetup('available', true), false);
assert.equal(shouldOfferRuntimeSetup('noRuntimeFound', true), true);
assert.equal(shouldOfferRuntimeSetup('selectedRuntimeMissing', true), true);
assert.equal(shouldOfferRuntimeSetup('selectedRuntimeInvalid', true), true);
assert.equal(shouldOfferRuntimeSetup('recoveryRequired', true), true);
assert.equal(shouldAutoOpenRuntimeSetup('noRuntimeFound', true, true, false), false);
assert.equal(shouldAutoOpenRuntimeSetup('noRuntimeFound', true, false, true), false);
assert.equal(shouldAutoOpenRuntimeSetup('noRuntimeFound', true, false, false), true);
assert.equal(installerCanCancel('downloading'), true);
assert.equal(installerCanCancel('validating'), true);
assert.equal(installerCanCancel('committing'), false);
assert.equal(installerCanCancel('completed'), false);
assert.equal(downloadProgress(25, 100), 25);
assert.equal(downloadProgress(120, 100), 100);
assert.equal(downloadProgress(10, null), null);
assert.equal(downloadProgress(0, 0), null);
assert.equal(
	licenseAcceptanceMatches(
		true,
		true,
		'v37|sha256:fixture|2026',
		'v37|sha256:fixture|2026',
		license
	),
	true
);
assert.equal(
	licenseAcceptanceMatches(true, true, 'v37|old|2026', 'v37|sha256:fixture|2026', license),
	false
);
assert.equal(licenseAcceptanceMatches(true, false, 'key', 'key', license), false);
assert.equal(licenseAcceptanceMatches(true, true, 'key', 'key', null), false);
assert.equal(installationMayStart(true, true, true, false), true);
assert.equal(installationMayStart(true, true, false, false), false);
assert.equal(installationMayStart(true, true, true, true), false);
assert.equal(installCompletionMayAutoActivate(), false);
assert.equal(setupMayDismiss(false, false), true);
assert.equal(setupMayDismiss(true, false), false);
assert.equal(setupMayDismiss(false, true), false);

// Settings deliberately enters the same workflow without presenting it as recovery.
assert.equal(automaticRuntimeContext('noRuntimeFound'), 'initial');
assert.equal(automaticRuntimeContext('selectedRuntimeInvalid'), 'recovery');
assert.equal(shouldMarkLimitedMode('change', false), false);
assert.equal(shouldMarkLimitedMode('recovery', false), true);
assert.equal(mayOpenRuntimeWorkflow(false), true);
assert.equal(mayOpenRuntimeWorkflow(true), false);
assert.equal(mayActivateRuntime(true, false), false);
assert.equal(mayActivateRuntime(true, true), true);
assert.equal(mayActivateRuntime(false, true), false);
assert.equal(
	managedRuntimeDescription(true, 'system', null),
	'Available; not selected or validated'
);
assert.equal(managedRuntimeDescription(false, 'managed', null), 'Not available');
assert.deepEqual(managedInstallPresentation(true, true, 'valid', false, false, false, true, null), {
	label: 'Installed · valid',
	status: 'installed'
});
assert.deepEqual(
	managedInstallPresentation(true, true, 'invalid', false, false, false, false, null),
	{
		label: 'Installed · invalid',
		status: 'installed'
	}
);
assert.equal(
	managedInstallPresentation(false, false, 'unknown', true, false, false, false, null).label,
	'Installation in progress'
);
assert.equal(
	managedInstallPresentation(false, false, 'unknown', false, false, true, false, '37.0.3').label,
	'Available · 37.0.3'
);
assert.equal(
	managedInstallPresentation(false, false, 'unknown', false, false, false, true, null).status,
	'conflict'
);
assert.equal(
	managedInstallPresentation(true, false, 'unknown', false, false, false, true, null).status,
	'conflict'
);

assert.equal(
	managedInstallPresentation(false, false, 'unknown', false, true, true, false, null).status,
	'failed'
);
assert.equal(recommendBuiltInRuntime(true, true), 'system');
assert.equal(recommendBuiltInRuntime(true, true, 'managed'), 'managed');
assert.equal(recommendBuiltInRuntime(false, true), 'managed');
assert.equal(recommendBuiltInRuntime(false, false), null);
assert.equal(recommendBuiltInRuntime(true, false, 'managed'), 'system');
assert.equal(recommendBuiltInRuntime(false, true, 'custom', true), 'custom');
assert.equal(recommendBuiltInRuntime(true, true, 'custom', false), 'system');
assert.equal(recommendBuiltInRuntime(false, false, 'managed'), null);
assert.equal(
	managedInstallPresentation(true, true, 'valid', false, false, false, false, '37.0.3').label,
	'Installed · valid (37.0.3)'
);
assert.equal(runtimeSnapshotIsNewer(8, 9), true);
assert.equal(runtimeSnapshotIsNewer(9, 8), false);

let candidateRevision = 8;
let selectedCandidate: string;
let resolveValidation!: (value: string) => void;
const pendingValidation = new Promise<string>((resolve) => (resolveValidation = resolve));
const pendingRevision = candidateRevision;
const validationApply = pendingValidation.then((source) => {
	if (validationResultIsCurrent(pendingRevision, candidateRevision)) selectedCandidate = source;
});
candidateRevision++;
selectedCandidate = 'managed';
resolveValidation('system');
await validationApply;
assert.equal(
	selectedCandidate,
	'managed',
	'late validation must not overwrite a switched candidate'
);

async function verifyExecutablePicker(): Promise<void> {
	let seenOptions: unknown;
	const successfulPicker = createAdbExecutablePicker((options) => {
		seenOptions = options;
		return Promise.resolve('/custom/tools/adb-wrapper');
	}, 'linux');
	assert.deepEqual(await successfulPicker.pick(), {
		kind: 'selected',
		path: '/custom/tools/adb-wrapper'
	});
	assert.deepEqual(seenOptions, {
		title: 'Select an ADB executable',
		directory: false,
		multiple: false
	});
	assert.equal(successfulPicker.busy, false);

	const windowsOptions = executableDialogOptions('windows');
	assert.equal(windowsOptions.multiple, false);
	assert.equal(windowsOptions.directory, false);
	assert.deepEqual(windowsOptions.filters, [{ name: 'Windows executable', extensions: ['exe'] }]);
	assert.equal('filters' in executableDialogOptions('linux'), false);

	const cancelledPicker = createAdbExecutablePicker(() => Promise.resolve(null), 'linux');
	assert.deepEqual(await cancelledPicker.pick(), { kind: 'cancelled' });
	const failedPicker = createAdbExecutablePicker(
		() => Promise.reject(new Error('synthetic dialog failure')),
		'linux'
	);
	assert.deepEqual(await failedPicker.pick(), {
		kind: 'failed',
		message: 'The native file picker failed. Enter the executable path manually.'
	});

	let resolveDialog!: (path: string | null) => void;
	const duplicatePicker = createAdbExecutablePicker(
		() => new Promise((resolve) => (resolveDialog = resolve)),
		'linux'
	);
	const pending = duplicatePicker.pick();
	assert.equal(duplicatePicker.busy, true);
	assert.deepEqual(await duplicatePicker.pick(), { kind: 'busy' });
	resolveDialog('/new/candidate');
	assert.deepEqual(await pending, { kind: 'selected', path: '/new/candidate' });

	let resolveLateDialog!: (path: string | null) => void;
	const latePicker = createAdbExecutablePicker(
		() => new Promise((resolve) => (resolveLateDialog = resolve)),
		'linux'
	);
	const lateResult = latePicker.pick();
	latePicker.invalidate(); // wizard closure or selection-context change
	resolveLateDialog('/late/adb');
	assert.deepEqual(await lateResult, { kind: 'stale' });
	assert.equal(pickerResultIsCurrent(4, 5, true, true), false);
	assert.equal(pickerResultIsCurrent(4, 4, false, true), false);
	assert.equal(pickerResultIsCurrent(4, 4, true, false), false);
	assert.equal(validationResultIsCurrent(8, 9), false);
	assert.equal(candidatePathChanged('/old/adb', '/new/adb'), true);
	assert.equal(candidatePathChanged('/same/adb', '/same/adb'), false);
	const diagnosticPolicySource = readFileSync(
		new URL('../src/lib/utils/adbDiagnostics.policy.ts', import.meta.url),
		'utf8'
	);
	assert.doesNotMatch(
		diagnosticPolicySource,
		/showAppToast|emit\(/,
		'routine diagnostic derivation remains pure and emits no toast notifications'
	);
	// Picker success returns only a path; validation and activation remain explicit actions.
	assert.equal('valid' in (await successfulPicker.pick()), false);
}

await verifyExecutablePicker();

console.log('ADB initialization and executable-picker synthetic policy verification passed.');
