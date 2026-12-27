import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import type { AdbServerStatusKind, TrackerSnapshot } from '../src/lib/types/adb.types.ts';
import { validateDeviceEndpoint } from '../src/lib/utils/deviceEndpoint.utils.ts';
import {
	canDisconnectNetworkDevice,
	canRequestDeviceDisconnect,
	getDeviceConnectionLabel
} from '../src/lib/utils/device.utils.ts';
import type { ConnectivityResult } from '../src/lib/types/adb.types.ts';
import { transitionAddDeviceWorkflow } from '../src/lib/utils/addDeviceWorkflow.policy.ts';
import { mdnsMessageKind } from '../src/lib/utils/mdnsPresentation.policy.ts';
import {
	discoveryConnectClosesOverlay,
	discoveryConnectPresentation,
	discoveryServicePresentation,
	trackerHasExactTransport
} from '../src/lib/utils/discoveryConnection.policy.ts';
import type { CorrelationResult, DiscoveryConnectResult } from '../src/lib/types/adb.types.ts';
import {
	getMappingPortValidationError,
	isSafeMappingRemovalEndpoint
} from '../src/lib/utils/mappingPort.utils.ts';
import {
	mappingInvalidationMatches,
	mappingRefreshWasSuperseded
} from '../src/lib/utils/mappingInspection.policy.ts';

const endpointCases: Array<[string, string, string, boolean]> = [
	['valid IPv4', '192.0.2.10', '5555', true],
	['valid IPv6', '2001:db8::10', '5555', true],
	['bracketed IPv6 host is unsupported by the Rust host field', '[2001:db8::10]', '5555', false],
	['ASCII hostname', 'device.example', '5555', true],
	['single-label hostname', 'workbench-device', '5555', true],
	['malformed IPv4', '999.999.999.999', '5555', false],
	['invalid dotted numeric hostname', '01.2.3.4', '5555', false],
	['leading hostname hyphen', '-device.example', '5555', false],
	['trailing hostname hyphen', 'device-.example', '5555', false],
	['empty hostname label', 'device..example', '5555', false],
	['oversized hostname label', 'a'.repeat(64), '5555', false],
	['oversized hostname', 'a'.repeat(254), '5555', false],
	['URL', 'https://device.example', '5555', false],
	['embedded endpoint delimiter', 'device.example:5555', '5555', false],
	['path delimiter', 'device.example/path', '5555', false],
	['backslash delimiter', 'device\\example', '5555', false],
	['query delimiter', 'device.example?x', '5555', false],
	['non-ASCII hostname', 'dév.example', '5555', false],
	['whitespace', 'device name', '5555', false],
	['control character', 'device\nname', '5555', false],
	['IPv6 scope identifier', 'fe80::1%eth0', '5555', false],
	['empty host', '', '5555', false],
	['empty port', 'device.example', '', false],
	['port zero', 'device.example', '0', false],
	['port 1', 'device.example', '1', true],
	['port 65535', 'device.example', '65535', true],
	['port 65536', 'device.example', '65536', false],
	['fractional port', 'device.example', '1.5', false],
	['non-numeric port', 'device.example', 'abc', false]
];

for (const [name, host, port, expected] of endpointCases) {
	assert.equal(validateDeviceEndpoint(host, port).valid, expected, name);
}

const mappingPortCases: Array<[string, boolean]> = [
	['1', true],
	['65535', true],
	['0', false],
	['65536', false],
	['', false],
	['1.5', false],
	['+1', false],
	[' 1', false],
	['port', false]
];
for (const [port, expected] of mappingPortCases) {
	assert.equal(getMappingPortValidationError(port) === null, expected, `mapping port ${port}`);
}

const removalEndpointCases: Array<[string, boolean]> = [
	['tcp:80', true],
	['local:/tmp/socket', true],
	['localabstract:workbench', true],
	['localreserved:workbench', true],
	['localfilesystem:/tmp/socket', true],
	['tcp:0', false],
	['jdwp:123', false],
	['localabstract:', false],
	['localabstract:bad;host:killforward', false],
	['localabstract:bad\nendpoint', false]
];
for (const [endpoint, expected] of removalEndpointCases) {
	assert.equal(isSafeMappingRemovalEndpoint(endpoint), expected, `removal endpoint ${endpoint}`);
}

const mappingInvalidation = { serial: 'device-a', transportId: 41, direction: 'forward' as const };
assert.equal(mappingInvalidationMatches(mappingInvalidation, 'device-a', 41, 'forward'), true);
assert.equal(mappingInvalidationMatches(mappingInvalidation, 'device-b', 41, 'forward'), false);
assert.equal(mappingInvalidationMatches(mappingInvalidation, 'device-a', 42, 'forward'), false);
assert.equal(mappingInvalidationMatches(mappingInvalidation, 'device-a', 41, 'reverse'), false);
assert.equal(mappingInvalidationMatches(mappingInvalidation, 'device-a', null, 'forward'), false);
assert.equal(
	mappingRefreshWasSuperseded(3, 4),
	true,
	'new invalidation supersedes in-flight inspection'
);
assert.equal(mappingRefreshWasSuperseded(4, 4), false, 'latest inspection can commit');

const device = {
	serial: '192.0.2.10:5555',
	state: 'device',
	product: null,
	model: null,
	device: null,
	transportId: 7,
	usb: null
};
const currentTracker = { initialized: true, stale: false, status: 'running' } as const;

const transportLabelCases: Array<[string, string | null, string, string, boolean]> = [
	['adb-device._adb-tls-connect._tcp', null, 'Wireless TLS', 'tls-dotless', true],
	['adb-device._adb-tls-connect._tcp.', null, 'Wireless TLS', 'tls-dotted', true],
	['adb-device._adb-tls-connect._tcp..', null, 'Unknown', 'tls-extra-dot', false],
	['._adb-tls-connect._tcp', null, 'Unknown', 'tls-empty-instance', false],
	['adb-device._adb-tls-pairing._tcp.', null, 'Unknown', 'pairing-service', false],
	['192.0.2.10:5555', null, 'TCP/IP', 'tcp-endpoint', true],
	['emulator-5554', null, 'Emulator', 'emulator', false],
	['USB123', '1-2', 'USB', 'usb', false],
	['unrecognized-serial', null, 'Unknown', 'unknown', false]
];
for (const [serial, usb, label, name, disconnectEligible] of transportLabelCases) {
	const candidate = { ...device, serial, usb };
	assert.equal(getDeviceConnectionLabel(candidate), label, `${name} label`);
	assert.equal(canDisconnectNetworkDevice(candidate), disconnectEligible, `${name} eligibility`);
	if (name === 'tls-dotless' || name === 'tls-dotted') {
		assert.equal(
			canRequestDeviceDisconnect(candidate, currentTracker, false, 'reachable', false),
			true,
			`${name} still requires current tracker evidence`
		);
		assert.equal(
			canRequestDeviceDisconnect(
				candidate,
				{ ...currentTracker, stale: true },
				false,
				'reachable',
				false
			),
			false,
			`${name} blocked by stale tracker evidence`
		);
	}
}

// Current tracker evidence wins over stale/unknown status. A fresh negative
// result blocks briefly until a refresh succeeds or the 30-second age guard marks it stale.
for (const serverStatus of [
	'notListening',
	'timedOut',
	'connectionFailed'
] satisfies AdbServerStatusKind[]) {
	assert.equal(
		canRequestDeviceDisconnect(device, currentTracker, false, serverStatus, false),
		false,
		`fresh ${serverStatus}`
	);
}
assert.equal(canRequestDeviceDisconnect(device, currentTracker, false, 'notListening', true), true);
assert.equal(canRequestDeviceDisconnect(device, currentTracker, false, 'reachable', false), true);
assert.equal(
	canRequestDeviceDisconnect(device, currentTracker, false, 'discoveryUnsupported', false),
	true
);
assert.equal(canRequestDeviceDisconnect(device, currentTracker, false, null, false), true);

const blockedTrackerStates: Array<{
	initialized: boolean;
	stale: boolean;
	status: 'stopped' | 'starting' | 'retrying' | 'running';
}> = [
	{ ...currentTracker, stale: true },
	{ ...currentTracker, status: 'stopped' },
	{ ...currentTracker, status: 'retrying' },
	{ ...currentTracker, initialized: false }
];
for (const tracker of blockedTrackerStates) {
	assert.equal(canRequestDeviceDisconnect(device, tracker, false, 'reachable', false), false);
}

const workflow = {
	open: true,
	mode: 'pair' as const,
	submittedOperation: 'pair' as const,
	workflowRevision: 12,
	connectHost: '',
	connectPort: '5555',
	pairingHost: '192.0.2.10'
};
const paired: ConnectivityResult = {
	outcome: 'paired',
	target: '192.0.2.10:37123',
	message: ''
};
const advanced = transitionAddDeviceWorkflow(workflow, 12, 'pair', paired);
assert.deepEqual(advanced, {
	...workflow,
	mode: 'connect',
	submittedOperation: null,
	connectHost: '192.0.2.10'
});
assert.equal(advanced?.connectPort, '5555', 'pairing port must not replace debugging port');

for (const outcome of ['connected', 'alreadyConnected'] as const) {
	const connected = transitionAddDeviceWorkflow(
		{ ...workflow, mode: 'connect', submittedOperation: 'connect' },
		12,
		'connect',
		{ outcome, target: '192.0.2.10:5555', message: '' }
	);
	assert.equal(connected?.open, false, `${outcome} closes the overlay`);
}
for (const outcome of ['unconfirmed', 'connectionFailed', 'serviceUnsupported'] as const) {
	assert.equal(
		transitionAddDeviceWorkflow(
			{ ...workflow, mode: 'connect', submittedOperation: 'connect' },
			12,
			'connect',
			{ outcome, target: '192.0.2.10:5555', message: '' }
		),
		null,
		`${outcome} must leave the overlay open`
	);
}
assert.equal(transitionAddDeviceWorkflow(workflow, 11, 'pair', paired), null, 'stale revision');
assert.equal(
	transitionAddDeviceWorkflow({ ...workflow, mode: 'choose' }, 12, 'pair', paired),
	null,
	'changed workflow mode'
);
assert.equal(
	transitionAddDeviceWorkflow({ ...workflow, submittedOperation: 'connect' }, 12, 'pair', paired),
	null,
	'mismatched submitted operation'
);
assert.equal(transitionAddDeviceWorkflow({ ...workflow, open: false }, 12, 'pair', paired), null);

const exactMatch: CorrelationResult = {
	outcome: 'oneMatch',
	unavailableReason: null,
	matches: [
		{
			serial: 'adb-device._adb-tls-connect._tcp',
			transportId: 12,
			continuityId: '1',
			state: 'device',
			usability: 'usable'
		}
	]
};
const multipleMatches: CorrelationResult = {
	outcome: 'multipleMatches',
	unavailableReason: null,
	matches: [
		...exactMatch.matches,
		{
			serial: '192.0.2.10:37001',
			transportId: 14,
			continuityId: '2',
			state: 'device',
			usability: 'usable'
		}
	]
};
const noMatch: CorrelationResult = {
	outcome: 'noVerifiedMatch',
	unavailableReason: null,
	matches: []
};
const unavailable: CorrelationResult = {
	outcome: 'unavailable',
	unavailableReason: 'trackerNotCurrent',
	matches: []
};
assert.equal(discoveryServicePresentation('connect', exactMatch, false), 'existing');
assert.equal(discoveryServicePresentation('connect', multipleMatches, false), 'existing');
assert.equal(discoveryServicePresentation('connect', noMatch, false), 'noMatch');
assert.equal(discoveryServicePresentation('connect', unavailable, false), 'uncertain');
assert.equal(discoveryServicePresentation('connect', noMatch, true), 'uncertain');
assert.equal(discoveryServicePresentation('pair', noMatch, false), 'pairing');

const discoveryResults: Array<[DiscoveryConnectResult, string]> = [
	[
		{
			outcome: 'existingConnections',
			correlation: multipleMatches,
			connectivity: null,
			message: 'exists'
		},
		'existing'
	],
	[
		{ outcome: 'serviceChanged', correlation: noMatch, connectivity: null, message: 'changed' },
		'changed'
	],
	[
		{
			outcome: 'correlationUnavailable',
			correlation: unavailable,
			connectivity: null,
			message: 'unknown'
		},
		'unavailable'
	],
	[
		{ outcome: 'submitted', correlation: noMatch, connectivity: paired, message: 'submitted' },
		'submitted'
	]
];
for (const [result, expected] of discoveryResults) {
	assert.equal(discoveryConnectPresentation(result).kind, expected);
}
assert.equal(
	discoveryConnectClosesOverlay({ outcome: 'connected', target: '', message: '' }),
	true
);
assert.equal(
	discoveryConnectClosesOverlay({ outcome: 'alreadyConnected', target: '', message: '' }),
	true
);
assert.equal(
	discoveryConnectClosesOverlay({ outcome: 'unconfirmed', target: '', message: '' }),
	false
);
assert.equal(discoveryConnectClosesOverlay(null), false);

const currentSnapshot: TrackerSnapshot = {
	revision: 5,
	continuityId: '1',
	serverContinuityId: '1',
	serverEndpoint: '127.0.0.1:5037',
	deviceContinuity: [{ serial: device.serial, transportId: 7, continuityId: '1' }],
	status: 'running',
	devices: [device],
	initialized: true,
	error: null,
	retryInMs: null
};
assert.equal(trackerHasExactTransport(currentSnapshot, true, false, device.serial, 7), true);
assert.equal(trackerHasExactTransport(currentSnapshot, true, true, device.serial, 7), false);
assert.equal(trackerHasExactTransport(currentSnapshot, true, false, device.serial, 8), false);
assert.equal(
	trackerHasExactTransport(
		{ ...currentSnapshot, devices: [device, { ...device, transportId: 8 }] },
		true,
		false,
		device.serial,
		7
	),
	false,
	'duplicate tracker serial cannot navigate to an ambiguous row'
);

const mdnsStateSource = await readFile(
	new URL('../src/lib/state/mdns.state.svelte.ts', import.meta.url),
	'utf8'
);
const pickerSource = await readFile(
	new URL('../src/lib/components/MdnsServicePicker.svelte', import.meta.url),
	'utf8'
);
const dialogSource = await readFile(
	new URL('../src/lib/components/AddDeviceDialog.svelte', import.meta.url),
	'utf8'
);
const appRouteSource = await readFile(
	new URL('../src/routes/+page.svelte', import.meta.url),
	'utf8'
);
assert.ok(
	!pickerSource.includes('No matching connection found'),
	'no-match is not presented as a badge'
);
assert.ok(
	pickerSource.includes('Connect\n') && !pickerSource.includes('Use connection endpoint'),
	'nearby service action is labeled Connect'
);
assert.ok(pickerSource.includes('onclick={() => onUseConnection(service)}'));
assert.ok(
	dialogSource.includes('async function useConnectionEndpoint(service: MdnsService)') &&
		dialogSource.includes("mode = 'connect';") &&
		dialogSource.includes('connectHost = service.host;') &&
		dialogSource.includes('connectPort = String(service.port);'),
	'Connect action still only populates the existing connection form'
);
assert.equal((mdnsStateSource.match(/getAdbMdnsSnapshot\(\)/g) ?? []).length, 1);
assert.ok(
	pickerSource.includes('mdnsState.correlationFor(serviceId)'),
	'rows consume batch correlation state'
);
assert.ok(
	!pickerSource.includes('adb_mdns_correlate_service'),
	'rendered rows do not issue per-service discovery'
);
assert.ok(
	dialogSource.includes('discoveryContext = null;'),
	'manual field changes clear discovery provenance'
);
assert.ok(
	dialogSource.includes('handleOpenChange({ open: false })'),
	'verified navigation dismisses the dialog'
);
assert.ok(
	dialogSource.includes('deviceState.select(serial, transportId)'),
	'verified navigation selects the exact current shared transport'
);
assert.ok(
	appRouteSource.includes(
		'if (selectionLost || (serial !== null && transportId === null)) return;'
	),
	'lost transport selection does not silently select Global ADB'
);
assert.ok(
	dialogSource.includes(
		"workbenchState.activeView !== 'devices' || !workbenchState.sidebarVisible"
	),
	'navigation reveals the selection without toggling an already visible devices view'
);
assert.ok(
	dialogSource.includes('operationRevision !== workflowRevision'),
	'late connection results are ignored'
);

assert.equal(mdnsMessageKind('notChecked', null), null);
assert.equal(mdnsMessageKind('available', 0), 'emptyAvailable');
assert.equal(mdnsMessageKind('available', 2), null);
assert.equal(mdnsMessageKind('indeterminate', 0), 'indeterminateEmpty');
assert.equal(mdnsMessageKind('indeterminate', 2), 'indeterminateWithServices');
assert.equal(mdnsMessageKind('unavailable', 0), 'unavailable');
assert.equal(mdnsMessageKind('unsupported', 0), 'unsupported');
for (const status of ['serverUnavailable', 'timedOut', 'invalidResponse', 'error'] as const) {
	assert.equal(mdnsMessageKind(status, null), null, `${status} remains an operation error state`);
}

assert.equal(canRequestDeviceDisconnect(device, currentTracker, true, 'reachable', false), false);
assert.equal(
	canRequestDeviceDisconnect(
		{ ...device, serial: 'emulator-5554' },
		currentTracker,
		false,
		'reachable',
		false
	),
	false
);
assert.equal(
	canRequestDeviceDisconnect(
		{ ...device, serial: 'SYNTHETIC_UNKNOWN_TRANSPORT' },
		currentTracker,
		false,
		'reachable',
		false
	),
	false
);
assert.equal(
	canRequestDeviceDisconnect({ ...device, usb: '1-2' }, currentTracker, false, 'reachable', false),
	false
);
assert.equal(
	canRequestDeviceDisconnect(
		{ ...device, transportId: null },
		currentTracker,
		false,
		'reachable',
		false
	),
	false
);

console.log(
	`Synthetic UI policy verification passed: ${endpointCases.length} endpoint cases, ${mappingPortCases.length} mapping-port cases, ${removalEndpointCases.length} removal-endpoint cases, mapping invalidation identity/direction and refresh supersession, 16 disconnect cases, Add Device result transitions, exact transport navigation, batch mDNS correlation and stale-result guards.`
);
