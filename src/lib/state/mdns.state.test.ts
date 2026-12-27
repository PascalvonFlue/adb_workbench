// @vitest-environment jsdom
import { emit } from '@tauri-apps/api/event';
import { afterEach, expect, test, vi } from 'vitest';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
import type {
	AdbServerSnapshot,
	MdnsDiscoveryResponse,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';
import { deferred, mockTauriIpc } from '../../tests/frontend/tauriIpcMock.ts';

const server: AdbServerSnapshot = {
	revision: 1,
	continuityId: '7',
	lifecycle: 'running',
	status: {
		status: 'reachable',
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
};

const directSerial = '192.0.2.10:5555';
const tlsSerial = 'adb-SYNTHETIC._adb-tls-connect._tcp';
let trackerRevision = 10;
let serverRevision = 1;

function nextServerSnapshot(): AdbServerSnapshot {
	serverRevision++;
	return { ...server, revision: serverRevision };
}

function tracker(revision = trackerRevision + 1, deviceGeneration = '21'): TrackerSnapshot {
	trackerRevision = Math.max(trackerRevision + 1, revision);
	revision = trackerRevision;
	const devices: TrackerSnapshot['devices'] = [
		{
			serial: directSerial,
			state: 'device',
			product: 'synthetic',
			model: 'SYNTHETIC TABLET',
			device: null,
			transportId: 31,
			usb: null
		},
		{
			serial: tlsSerial,
			state: 'device',
			product: 'synthetic',
			model: 'SYNTHETIC TABLET',
			device: null,
			transportId: 30,
			usb: null
		}
	];
	return {
		revision,
		continuityId: '3',
		serverContinuityId: '7',
		serverEndpoint: '127.0.0.1:5037',
		deviceContinuity: devices.map((device, index) => ({
			serial: device.serial,
			transportId: device.transportId!,
			continuityId: index === 0 ? deviceGeneration : '22'
		})),
		status: 'running',
		devices,
		initialized: true,
		error: null,
		retryInMs: null
	};
}

function verifiedResponse(overrides: Partial<MdnsDiscoveryResponse> = {}): MdnsDiscoveryResponse {
	const service = {
		id: 'synthetic-service-id',
		instanceName: 'adb-SYNTHETIC',
		serviceType: '_adb-tls-connect._tcp',
		advertisedEndpoint: '192.0.2.10:5555',
		endpoint: '192.0.2.10:5555',
		host: '192.0.2.10',
		port: 5555,
		action: 'connect' as const
	};
	return {
		snapshot: { availability: 'available', services: [service], skippedRecords: 0 },
		correlations: [
			{
				serviceId: service.id,
				result: {
					outcome: 'multipleMatches',
					unavailableReason: null,
					matches: [
						{
							serial: directSerial,
							transportId: 31,
							continuityId: '21',
							state: 'device',
							usability: 'usable'
						},
						{
							serial: tlsSerial,
							transportId: 30,
							continuityId: '22',
							state: 'device',
							usability: 'usable'
						}
					]
				}
			}
		],
		evidence: {
			serverContinuityId: '7',
			serverEndpoint: '127.0.0.1:5037',
			trackerContinuityId: '3',
			trackerRevision: 10,
			observedAtUnixMs: Date.now()
		},
		...overrides
	};
}

async function initializeAuthorities() {
	await Promise.all([serverState.initialize(), deviceState.initialize()]);
}

afterEach(() => {
	mdnsState.dispose();
	deviceState.dispose();
	serverState.dispose();
	vi.restoreAllMocks();
});

test('establishes verified association and retains it across unrelated revisions and empty discovery', async () => {
	let nextTracker = tracker();
	const verified = verifiedResponse();
	const responses = [
		verified,
		{
			snapshot: { availability: 'available', services: [], skippedRecords: 0 },
			correlations: [],
			evidence: verified.evidence
		} satisfies MdnsDiscoveryResponse
	];
	const discover = vi.fn(() => responses.shift());
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => nextTracker,
		adb_mdns_discover: discover
	});
	await initializeAuthorities();
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	const verifiedAt = mdnsState.presentationAssociations[0].verifiedAtUnixMs;

	nextTracker = tracker(11);
	nextTracker.devices = nextTracker.devices.map((device) => ({
		...device,
		model: 'UPDATED SYNTHETIC MODEL'
	}));
	nextTracker.devices.push({
		serial: '192.0.2.60:5555',
		state: 'device',
		product: 'unrelated',
		model: 'UNRELATED',
		device: null,
		transportId: 60,
		usb: null
	});
	nextTracker.deviceContinuity.push({
		serial: '192.0.2.60:5555',
		transportId: 60,
		continuityId: '60'
	});
	await emit('adb://tracker-snapshot', nextTracker);
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	expect(discover).toHaveBeenCalledTimes(1);
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	expect(discover).toHaveBeenCalledTimes(2);
	expect(mdnsState.presentationAssociations[0].verifiedAtUnixMs).toBe(verifiedAt);
	ipc.assertNoUnexpected();
});

test('does not establish an association before authoritative server and tracker state is ready', async () => {
	const ipc = mockTauriIpc({ adb_mdns_discover: () => verifiedResponse() });
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	ipc.assertNoUnexpected();
});

test('unavailable discovery retains historical association but tracker loss suppresses it', async () => {
	let nextTracker = tracker();
	const responses = [
		verifiedResponse(),
		{
			snapshot: { availability: 'unsupported', services: [], skippedRecords: 0 },
			correlations: [],
			evidence: verifiedResponse().evidence
		} satisfies MdnsDiscoveryResponse
	];
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => nextTracker,
		adb_mdns_discover: () => responses.shift()
	});
	await initializeAuthorities();
	await mdnsState.refresh();
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(1);

	nextTracker = {
		...tracker(12),
		continuityId: '4',
		serverContinuityId: null,
		status: 'retrying',
		deviceContinuity: []
	};
	await emit('adb://tracker-snapshot', nextTracker);
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	ipc.assertNoUnexpected();
});

test('member replacement with a reused serial and transport does not restore old association', async () => {
	let nextTracker = tracker();
	const response = verifiedResponse();
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => nextTracker,
		adb_mdns_discover: () => response
	});
	await initializeAuthorities();
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(1);

	nextTracker = tracker(11, '99');
	await emit('adb://tracker-snapshot', nextTracker);
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	ipc.assertNoUnexpected();
});

test('fresh contradictory service evidence removes the prior association', async () => {
	const initial = verifiedResponse();
	const contradictory: MdnsDiscoveryResponse = {
		...verifiedResponse(),
		snapshot: {
			...initial.snapshot,
			services: [
				{
					...initial.snapshot.services[0],
					id: 'changed-endpoint-service',
					advertisedEndpoint: '192.0.2.11:5555'
				}
			]
		},
		correlations: [
			{
				serviceId: 'changed-endpoint-service',
				result: { outcome: 'noVerifiedMatch', unavailableReason: null, matches: [] }
			}
		]
	};
	const responses = [initial, contradictory];
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: () => responses.shift()
	});
	await initializeAuthorities();
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	ipc.assertNoUnexpected();
});

test('expired or malformed continuity evidence cannot establish a relation', async () => {
	const stale = verifiedResponse({
		evidence: { ...verifiedResponse().evidence!, observedAtUnixMs: Date.now() - 16_000 }
	});
	const malformed = {
		...verifiedResponse(),
		evidence: { ...verifiedResponse().evidence!, serverContinuityId: '' }
	};
	const responses: unknown[] = [stale, malformed];
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: () => responses.shift()
	});
	await initializeAuthorities();
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	await mdnsState.refresh();
	expect(mdnsState.status).toBe('invalidResponse');
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	ipc.assertNoUnexpected();
});

test('age expiry of operational evidence does not delete a continuous presentation relation', async () => {
	const initial = verifiedResponse();
	const expiredEmpty: MdnsDiscoveryResponse = {
		snapshot: { availability: 'available', services: [], skippedRecords: 0 },
		correlations: [],
		evidence: {
			...initial.evidence!,
			observedAtUnixMs: Date.now() - 16_000
		}
	};
	const responses = [initial, expiredEmpty];
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: () => responses.shift()
	});
	await initializeAuthorities();
	await mdnsState.refresh();
	const verifiedAt = mdnsState.presentationAssociations[0].verifiedAtUnixMs;
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	expect(mdnsState.presentationAssociations[0].verifiedAtUnixMs).toBe(verifiedAt);
	ipc.assertNoUnexpected();
});

test('overlapping service associations fail closed instead of forming transitive groups', async () => {
	const response = verifiedResponse();
	const secondService = {
		...response.snapshot.services[0],
		id: 'another-service',
		instanceName: 'another-instance'
	};
	const ambiguous: MdnsDiscoveryResponse = {
		...response,
		snapshot: { ...response.snapshot, services: [...response.snapshot.services, secondService] },
		correlations: [
			...response.correlations,
			{ ...response.correlations[0], serviceId: secondService.id }
		]
	};
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: () => ambiguous
	});
	await initializeAuthorities();
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	ipc.assertNoUnexpected();
});

test('server continuity replacement invalidates remembered association', async () => {
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: () => verifiedResponse()
	});
	await initializeAuthorities();
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	await emit('adb://server-snapshot', {
		...server,
		revision: serverRevision + 1,
		continuityId: '8'
	});
	serverRevision++;
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	ipc.assertNoUnexpected();
});

test('overlapping refresh requests share one bounded discovery invocation', async () => {
	const response = deferred<MdnsDiscoveryResponse>();
	const discover = vi.fn(() => response.promise);
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: discover
	});
	await initializeAuthorities();
	const first = mdnsState.refresh();
	const second = mdnsState.refresh(true);
	expect(second).toBe(first);
	expect(discover).toHaveBeenCalledTimes(1);
	response.resolve(verifiedResponse());
	await Promise.all([first, second]);
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	ipc.assertNoUnexpected();
});

test('picker stop marks operational results stale without deleting presentation evidence', async () => {
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: () => verifiedResponse()
	});
	await initializeAuthorities();
	mdnsState.start();
	await vi.waitFor(() => expect(mdnsState.refreshing).toBe(false));
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	mdnsState.stop();
	expect(mdnsState.stale).toBe(true);
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	ipc.assertNoUnexpected();
});

test('picker closure preserves only the latest automatic follow-up for an in-flight discovery request', async () => {
	const first = deferred<MdnsDiscoveryResponse>();
	const discovery = vi
		.fn()
		.mockImplementationOnce(() => first.promise)
		.mockResolvedValue(verifiedResponse());
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: discovery
	});
	await initializeAuthorities();
	mdnsState.start();
	await vi.waitFor(() => expect(discovery).toHaveBeenCalledTimes(1));
	const automatic = mdnsState.refreshAutomatic('older-candidate-signature');
	const latestAutomatic = mdnsState.refreshAutomatic('current-candidate-signature');
	mdnsState.stop();
	first.resolve({
		snapshot: { availability: 'available', services: [], skippedRecords: 0 },
		correlations: [],
		evidence: verifiedResponse().evidence
	});
	await Promise.all([automatic, latestAutomatic]);
	expect(discovery).toHaveBeenCalledTimes(2);
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	ipc.assertNoUnexpected();
});

test('late discovery response after disposal cannot restore retained association', async () => {
	const response = deferred<MdnsDiscoveryResponse>();
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: () => response.promise
	});
	await initializeAuthorities();
	const pending = mdnsState.refresh();
	mdnsState.dispose();
	response.resolve(verifiedResponse());
	await pending;
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	ipc.assertNoUnexpected();
});

test('late result after server continuity changes cannot restore association', async () => {
	const response = deferred<MdnsDiscoveryResponse>();
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: () => response.promise
	});
	await initializeAuthorities();
	const pending = mdnsState.refresh();
	await emit('adb://server-snapshot', {
		...server,
		revision: serverRevision + 1,
		continuityId: '9'
	});
	serverRevision++;
	response.resolve(verifiedResponse());
	await pending;
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	ipc.assertNoUnexpected();
});

test('automatic acquisition settlement is signature-scoped and superseded requests cannot settle replacements', async () => {
	const oldResponse = deferred<MdnsDiscoveryResponse>();
	const discovery = vi
		.fn()
		.mockImplementationOnce(() => oldResponse.promise)
		.mockResolvedValue(verifiedResponse());
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: discovery
	});
	await initializeAuthorities();
	const oldRequest = mdnsState.refreshAutomatic('candidate-old');
	expect(mdnsState.acquisitionSettlement).toMatchObject({
		signature: 'candidate-old',
		state: 'pending'
	});
	const replacement = mdnsState.refreshAutomatic('candidate-new');
	expect(mdnsState.acquisitionSettlement).toMatchObject({
		signature: 'candidate-new',
		state: 'pending',
		supersededSignature: 'candidate-old'
	});
	oldResponse.resolve({
		snapshot: { availability: 'available', services: [], skippedRecords: 0 },
		correlations: [],
		evidence: verifiedResponse().evidence
	});
	await Promise.all([oldRequest, replacement]);
	expect(discovery).toHaveBeenCalledTimes(2);
	expect(mdnsState.acquisitionSettlement).toMatchObject({
		signature: 'candidate-new',
		state: 'settled'
	});
	expect(mdnsState.presentationAssociations).toHaveLength(1);
	ipc.assertNoUnexpected();
});

test('unsupported automatic discovery settles as unavailable instead of leaving terminal startup pending', async () => {
	const ipc = mockTauriIpc({
		adb_server_snapshot: nextServerSnapshot,
		adb_tracker_snapshot: () => tracker(),
		adb_mdns_discover: () => ({
			snapshot: { availability: 'unsupported', services: [], skippedRecords: 0 },
			correlations: [],
			evidence: null
		})
	});
	await initializeAuthorities();
	mdnsState.observeAutomaticCandidate('unsupported-candidate');
	await mdnsState.refreshAutomatic('unsupported-candidate');
	expect(mdnsState.acquisitionSettlement).toMatchObject({
		signature: 'unsupported-candidate',
		state: 'failedOrUnavailable'
	});
	ipc.assertNoUnexpected();
});
