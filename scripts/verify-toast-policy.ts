import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { toastMessages, resolveToast } from '../src/lib/utils/toastMessages.ts';
import {
	connectivityToastSeverity,
	DEFAULT_TOAST_DURATIONS,
	installerToastOutcome,
	mappingToastSeverity,
	operationResultIsCurrent,
	toastDuration
} from '../src/lib/utils/toastPolicy.ts';

const expectedDurations = { success: 3000, info: 4000, warning: 5000, error: 7000 };
assert.deepEqual(DEFAULT_TOAST_DURATIONS, expectedDurations);
for (const [severity, duration] of Object.entries(expectedDurations) as Array<
	[keyof typeof expectedDurations, number]
>) {
	assert.equal(toastDuration(severity), duration);
	assert.equal(toastDuration(severity, 1200), 1200);
	assert.equal(toastDuration(severity, 1200, 800), 800);
}

const failed = resolveToast('ADB_SERVER_OPERATION_FAILED', {
	reason: 'Preference file is read-only.'
});
assert.equal(failed.severity, 'error');
assert.equal(failed.title, 'ADB server operation failed');
assert.equal(failed.description, 'Preference file is read-only.');
assert.equal(resolveToast('MANAGED_INSTALLATION_CANCELLED', undefined).severity, 'info');
assert.equal(resolveToast('WIRELESS_PAIR_UNSUPPORTED', undefined).severity, 'info');
assert.ok(Object.values(toastMessages).flatMap((domain) => Object.keys(domain)).length >= 15);

assert.equal(operationResultIsCurrent(11, 11), true, 'current result may notify');
assert.equal(operationResultIsCurrent(10, 11), false, 'stale result is ignored');
assert.equal(operationResultIsCurrent(12, 12), true, 'a separate repeated user action may notify');

assert.equal(installerToastOutcome(false, 'completed'), null, 'hydration does not notify');
assert.equal(installerToastOutcome(true, 'downloading'), null, 'progress does not notify');
assert.equal(installerToastOutcome(true, 'completed'), 'success');
assert.equal(installerToastOutcome(true, 'failed'), 'failed');
assert.equal(installerToastOutcome(true, 'cancelled'), 'cancelled');
assert.equal(
	installerToastOutcome(false, 'failed'),
	null,
	'unowned failure remains persistent state'
);

for (const outcome of ['connected', 'alreadyConnected', 'unconfirmed']) {
	assert.equal(
		connectivityToastSeverity('connect', outcome),
		null,
		`connect ${outcome} is shown in the updated tracker/workflow UI`
	);
}
assert.equal(connectivityToastSeverity('connect', 'serviceUnsupported'), 'info');
assert.equal(connectivityToastSeverity('connect', 'connectionFailed'), 'error');
assert.equal(connectivityToastSeverity('pair', 'paired'), 'success');
assert.equal(
	connectivityToastSeverity('pair', 'unconfirmed'),
	null,
	'uncertain pairing remains inline'
);
assert.equal(connectivityToastSeverity('pair', 'serviceUnsupported'), 'info');
assert.equal(connectivityToastSeverity('pair', 'pairingFailed'), 'error');
assert.equal(connectivityToastSeverity('disconnect', 'disconnected'), 'success');
assert.equal(connectivityToastSeverity('disconnect', 'notConnected'), 'success');
assert.equal(connectivityToastSeverity('disconnect', 'connectionFailed'), 'error');
assert.equal(resolveToast('WIRELESS_PAIR_SUCCESS', undefined).severity, 'success');
assert.equal(resolveToast('DEVICE_DISCONNECT_SUCCESS', undefined).severity, 'success');

assert.equal(mappingToastSeverity('created'), 'success');
assert.equal(mappingToastSeverity('removed'), 'success');
assert.equal(mappingToastSeverity('conflict'), null, 'mapping conflict remains visible inline');
assert.equal(
	mappingToastSeverity('unconfirmed'),
	null,
	'uncertain mapping outcome remains visible inline'
);
assert.equal(mappingToastSeverity('failed'), 'error');
assert.equal(mappingToastSeverity('unsupported'), 'error');

const renderer = readFileSync(
	new URL('../src/lib/components/Toast.svelte', import.meta.url),
	'utf8'
);
const shell = readFileSync(new URL('../src/routes/+page.svelte', import.meta.url), 'utf8');
const runtime = readFileSync(
	new URL('../src/lib/utils/adbDiagnostics.policy.ts', import.meta.url),
	'utf8'
);
const createDialog = readFileSync(
	new URL('../src/lib/components/device/PortMappingCreateDialog.svelte', import.meta.url),
	'utf8'
);
const settings = readFileSync(
	new URL('../src/lib/components/settings/AdbDiagnostics.svelte', import.meta.url),
	'utf8'
);
assert.match(renderer, /Toast\.CloseTrigger/, 'manual dismissal uses Skeleton lifecycle');
assert.match(renderer, /Toast\.Group/, 'renderer is backed by Skeleton toaster');
assert.match(renderer, /<Portal>[\s\S]*<Toast\.Group/, 'toast group uses Skeleton portal');
assert.match(
	renderer,
	/pointer-events-none/,
	'empty viewport toast region does not intercept pointer input'
);
assert.match(renderer, /pointer-events-auto/, 'toast cards remain interactive');
assert.doesNotMatch(
	renderer,
	/left-1\/2|-translate-x-1\/2/,
	'do not conflict with Zag viewport positioning'
);
const toastUtil = readFileSync(new URL('../src/lib/utils/toastUtil.ts', import.meta.url), 'utf8');
assert.match(
	toastUtil,
	/placement: 'top', offsets: '16px'/,
	'Zag owns fixed top-center positioning and top offset'
);
assert.match(shell, /<ToastRenderer\s*\/>/, 'renderer is mounted at the application shell');
assert.match(runtime, /deriveAdbDiagnostics/, 'persistent diagnostics policy remains separate');
assert.match(
	settings,
	/Compatibility &amp; Diagnostics|Compatibility & Diagnostics/,
	'central persistent diagnostics remain present'
);
assert.match(createDialog, /getMappingPortValidationError/, 'field validation remains inline');

const connectivity = readFileSync(
	new URL('../src/lib/state/connectivity.state.svelte.ts', import.meta.url),
	'utf8'
);
const coordinator = readFileSync(
	new URL('../src/lib/components/AdbInitializationCoordinator.svelte', import.meta.url),
	'utf8'
);
const runtimeState = readFileSync(
	new URL('../src/lib/state/adbRuntime.state.svelte.ts', import.meta.url),
	'utf8'
);
const serverState = readFileSync(
	new URL('../src/lib/state/adbServer.state.svelte.ts', import.meta.url),
	'utf8'
);
const mdnsState = readFileSync(
	new URL('../src/lib/state/mdns.state.svelte.ts', import.meta.url),
	'utf8'
);
const status = readFileSync(
	new URL('../src/lib/components/AdbStatus.svelte', import.meta.url),
	'utf8'
);
const mappingView = readFileSync(
	new URL('../src/lib/components/device/PortMappingInspection.svelte', import.meta.url),
	'utf8'
);
const addDeviceDialog = readFileSync(
	new URL('../src/lib/components/AddDeviceDialog.svelte', import.meta.url),
	'utf8'
);
const disconnectAction = readFileSync(
	new URL('../src/lib/components/DisconnectDeviceAction.svelte', import.meta.url),
	'utf8'
);
const installer = readFileSync(
	new URL('../src/lib/state/adbInstaller.state.svelte.ts', import.meta.url),
	'utf8'
);
assert.match(connectivity, /operationResultIsCurrent/, 'operation owner filters stale responses');
assert.match(
	connectivity,
	/reportResult\(kind, next\)/,
	'one final connectivity outcome is reported per current IPC result'
);
assert.doesNotMatch(
	coordinator,
	/ADB_RUNTIME_VALIDATION_(SUCCESS|FAILED)/,
	'validation remains in the workflow without a redundant toast'
);
assert.doesNotMatch(
	coordinator,
	/ADB_RUNTIME_SELECTION_FAILED/,
	'activation failure remains in the workflow'
);
assert.doesNotMatch(
	coordinator,
	/adbRuntimeState\.refresh\(true\)/,
	'runtime workflow does not toast an intermediate refresh before its final validation result'
);
const pickerFlow = coordinator.slice(
	coordinator.indexOf('async function browseForExecutable'),
	coordinator.indexOf('async function validateSystem')
);
assert.match(pickerFlow, /result\.kind === 'failed'[\s\S]*showAppToast/);
assert.doesNotMatch(
	pickerFlow,
	/result\.kind === 'cancelled'|showAppToast[\s\S]*cancelled/,
	'ordinary file picker cancellation remains silent'
);
assert.doesNotMatch(
	status,
	/showAppToast/,
	'routine managed validation uses its inline validation state'
);
assert.match(
	runtimeState,
	/if \(notifyUser\) showAppToast\('ADB_RUNTIME_REFRESH_FAILED'/,
	'runtime refresh reports only an explicit failed refresh'
);
assert.doesNotMatch(
	runtimeState,
	/ADB_RUNTIME_REFRESH_SUCCESS/,
	'successful runtime refresh remains silent'
);
assert.match(
	serverState,
	/if \(notifyUser\) showAppToast\('ADB_SERVER_REFRESH_FAILED'/,
	'server status refresh reports only an explicit failure'
);
assert.doesNotMatch(
	serverState,
	/ADB_SERVER_REFRESH_SUCCESS/,
	'successful server status refresh remains silent'
);
assert.match(
	mdnsState,
	/if \(notifyUser\) showAppToast\('MDNS_REFRESH_FAILED'/,
	'background mDNS refresh is silent'
);
assert.doesNotMatch(
	mdnsState,
	/MDNS_REFRESH_SUCCESS/,
	'successful device discovery refresh remains silent'
);
assert.match(
	mappingView,
	/mappingToastSeverity\(result\.outcome\)/,
	'mapping outcomes follow the inline-aware policy'
);
const inspectFlow = mappingView.slice(
	mappingView.indexOf('async function inspect('),
	mappingView.indexOf('function mutationState')
);
assert.doesNotMatch(inspectFlow, /showAppToast/, 'mapping reads and their refreshes remain silent');
assert.doesNotMatch(
	addDeviceDialog,
	/showAppToast/,
	'ordinary dialog dismissal and field validation remain silent'
);
assert.doesNotMatch(
	disconnectAction,
	/showAppToast/,
	'cancelling a disconnect confirmation remains silent'
);
const skipFlow = coordinator.slice(
	coordinator.indexOf('function skip()'),
	coordinator.indexOf('function returnToChoices')
);
assert.doesNotMatch(skipFlow, /showAppToast/, 'first-run skip remains silent');
assert.doesNotMatch(
	installer,
	/showAppToast\('MANAGED_INSTALLATION_FAILED'/,
	'installation failure remains in the installer workflow'
);
assert.doesNotMatch(
	installer,
	/showAppToast\('MANAGED_INSTALLATION_CANCEL_FAILED'/,
	'cancel failure remains in the installer workflow'
);
assert.match(
	installer,
	/showAppToast\('MANAGED_INSTALLATION_SUCCESS'/,
	'completed install retains one meaningful success toast'
);
assert.match(
	installer,
	/showAppToast\('MANAGED_INSTALLATION_CANCELLED'/,
	'explicit active-install cancellation may be confirmed'
);
assert.match(
	connectivity,
	/if \(operation\) return/,
	'existing connectivity admission prevents concurrent operations'
);
assert.doesNotMatch(
	toastUtil,
	/cooldown|lastShown|lastNotified/i,
	'independent repeated actions are not globally throttled'
);
assert.equal(
	(serverState.match(/'ADB_SERVER_(?:START|STOP|RESTART)_SUCCESS'/g) ?? []).length,
	3,
	'one explicit lifecycle success notification per action'
);
assert.match(
	installer,
	/next\.revision <= snapshot\.revision/,
	'installer snapshot revision fence deduplicates event and IPC responses'
);

const callsiteFiles = [
	connectivity,
	coordinator,
	runtimeState,
	serverState,
	mdnsState,
	status,
	mappingView,
	installer
];
const usedCatalogKeys = new Set(
	callsiteFiles.flatMap((source) =>
		[...source.matchAll(/'([A-Z][A-Z0-9_]+)'/g)].map((match) => match[1])
	)
);
const definedCatalogKeys = new Set(
	Object.values(toastMessages).flatMap((domain) => Object.keys(domain))
);
assert.deepEqual(
	[...definedCatalogKeys].sort(),
	[...usedCatalogKeys].sort(),
	'catalog contains only messages used by audited call sites'
);

console.log(
	'Synthetic toast verification passed: catalog resolution, outcome policy, routine/background silence, stale ownership, installer completion, cancellation policy, and persistent UI boundaries.'
);
