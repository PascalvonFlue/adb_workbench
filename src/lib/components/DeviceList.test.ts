// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { emit } from '@tauri-apps/api/event';
import { afterEach, expect, test, vi } from 'vitest';
import DeviceList from './DeviceList.svelte';
import ApplicationStatusSummary from './ApplicationStatusSummary.svelte';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { devicePresentationState } from '#lib/state/devicePresentation.state.svelte.ts';
import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import type {
	AdbDevice,
	AdbServerSnapshot,
	MdnsDiscoveryResponse,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';
import { deferred, mockTauriIpc } from '../../tests/frontend/tauriIpcMock.ts';

let revision = 100;
let latestTrackerRevision = 100;
const serverSnapshot: AdbServerSnapshot = {
	revision: 100,
	continuityId: 'server-A',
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
const direct: AdbDevice = {
	serial: '192.0.2.10:5555',
	state: 'device',
	product: 'samsung',
	model: 'SM_T510',
	device: null,
	transportId: 31,
	usb: null
};
const tls: AdbDevice = {
	serial: 'adb-SYNTHETIC._adb-tls-connect._tcp',
	state: 'device',
	product: 'samsung',
	model: 'SM_T510',
	device: null,
	transportId: 30,
	usb: null
};
const sameModelIndependent: AdbDevice = {
	serial: '192.0.2.20:5555',
	state: 'device',
	product: 'samsung',
	model: 'SM_T510',
	device: null,
	transportId: 32,
	usb: null
};

function tracker(devices: AdbDevice[] = [direct, tls, sameModelIndependent]): TrackerSnapshot {
	const nextRevision = ++revision;
	latestTrackerRevision = nextRevision;
	return {
		revision: nextRevision,
		continuityId: 'tracker-A',
		serverContinuityId: 'server-A',
		serverEndpoint: '127.0.0.1:5037',
		deviceContinuity: devices
			.filter((device) => device.state === 'device' && device.transportId !== null)
			.map((device) => ({
				serial: device.serial,
				transportId: device.transportId!,
				continuityId:
					device.serial === direct.serial
						? 'member-direct'
						: device.serial === tls.serial
							? 'member-tls'
							: device.serial === sameModelIndependent.serial
								? 'member-independent'
								: `member:${device.serial}`
			})),
		status: 'running',
		devices,
		initialized: true,
		error: null,
		retryInMs: null
	};
}

function response(): MdnsDiscoveryResponse {
	return {
		snapshot: {
			availability: 'available',
			services: [
				{
					id: 'service-A',
					instanceName: 'adb-SYNTHETIC',
					serviceType: '_adb-tls-connect._tcp',
					advertisedEndpoint: '192.0.2.10:5555',
					endpoint: '192.0.2.10:5555',
					host: '192.0.2.10',
					port: 5555,
					action: 'connect'
				}
			],
			skippedRecords: 0
		},
		correlations: [
			{
				serviceId: 'service-A',
				result: {
					outcome: 'multipleMatches',
					unavailableReason: null,
					matches: [
						{
							serial: direct.serial,
							transportId: 31,
							continuityId: 'member-direct',
							state: 'device',
							usability: 'usable'
						},
						{
							serial: tls.serial,
							transportId: 30,
							continuityId: 'member-tls',
							state: 'device',
							usability: 'usable'
						}
					]
				}
			}
		],
		evidence: {
			serverContinuityId: 'server-A',
			serverEndpoint: '127.0.0.1:5037',
			trackerContinuityId: 'tracker-A',
			trackerRevision: latestTrackerRevision,
			observedAtUnixMs: Date.now()
		}
	};
}

async function initialize(initialDiscovery: MdnsDiscoveryResponse = response()) {
	let currentTracker = tracker();
	const discovery = vi.fn().mockImplementation(() => initialDiscovery);
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_tracker_snapshot: () => currentTracker,
		adb_mdns_discover: discovery
	});
	await Promise.all([serverState.initialize(), deviceState.initialize()]);
	await mdnsState.refresh();
	return {
		ipc,
		discovery,
		setTracker(next: TrackerSnapshot) {
			currentTracker = next;
		}
	};
}

function rowButton(serial: string) {
	const button = screen
		.getAllByText(serial)
		.map((label) => label.closest('button'))
		.find((candidate) => candidate !== null);
	if (!button) throw new Error(`No selectable row for ${serial}`);
	return button;
}

afterEach(() => {
	cleanup();
	mdnsState.dispose();
	deviceState.dispose();
	serverState.dispose();
	vi.restoreAllMocks();
});

test('mounted DeviceList groups only verified members and selects each exact transport', async () => {
	const ipc = await initialize();
	render(DeviceList);

	expect(screen.getByRole('article')).toBeTruthy();
	expect(screen.getByText(/Last matched to Nearby Devices/)).toBeTruthy();
	expect(screen.getAllByText('SM T510')).toHaveLength(2);
	expect(screen.getByText(direct.serial)).toBeTruthy();
	expect(screen.getByText(tls.serial)).toBeTruthy();
	expect(screen.getByText(sameModelIndependent.serial)).toBeTruthy();

	const tlsButton = rowButton(tls.serial);
	await fireEvent.click(tlsButton);
	expect(tlsButton.getAttribute('aria-pressed')).toBe('true');
	expect(deviceState.selectedIdentity).toMatchObject({
		serial: tls.serial,
		transportId: 30,
		continuityId: 'member-tls'
	});

	const directButton = rowButton(direct.serial);
	await fireEvent.click(directButton);
	expect(directButton.getAttribute('aria-pressed')).toBe('true');
	expect(deviceState.selectedIdentity).toMatchObject({
		serial: direct.serial,
		transportId: 31,
		continuityId: 'member-direct'
	});
	ipc.ipc.assertNoUnexpected();
});

test('DeviceList and application summary consume the same presentation and transport counts', async () => {
	const fixture = await initialize();
	render(DeviceList);
	render(ApplicationStatusSummary);

	await waitFor(() => {
		expect(screen.getByText('Device entries: 2 online · 2 total')).toBeTruthy();
		expect(screen.getByText('Connections: 3 online · 3 total')).toBeTruthy();
	});
	expect(devicePresentationState.trackerRows).toHaveLength(3);
	const group = devicePresentationState.entries.find((entry) => entry.kind === 'group');
	expect(group).toBeDefined();
	if (!group) throw new Error('Expected shared verified group');
	expect(
		devicePresentationState.containsCurrentTransport(group.key, direct.serial, 31, 'member-direct')
	).toBe(true);
	expect(screen.getAllByText('SM T510')).toHaveLength(2);

	const contradicted = response();
	contradicted.correlations = [
		{
			serviceId: 'service-A',
			result: {
				outcome: 'oneMatch',
				unavailableReason: null,
				matches: [
					{
						serial: direct.serial,
						transportId: 31,
						continuityId: 'member-direct',
						state: 'device',
						usability: 'usable'
					}
				]
			}
		}
	];
	fixture.discovery.mockImplementationOnce(() => contradicted);
	await mdnsState.refresh();

	await waitFor(() => {
		expect(screen.getByText('Device entries: 3 online · 3 total')).toBeTruthy();
		expect(screen.getByText('Connections: 3 online · 3 total')).toBeTruthy();
	});
	expect(devicePresentationState.trackerRows).toHaveLength(3);
	expect(devicePresentationState.entries).toHaveLength(3);
	expect(
		devicePresentationState.containsCurrentTransport(
			'obsolete-group-key',
			direct.serial,
			31,
			'member-direct'
		)
	).toBe(false);
	expect(screen.queryByRole('article')).toBeNull();
	fixture.ipc.assertNoUnexpected();
});

test('summary counts offline and unauthorized rows while reporting only current online status', async () => {
	const offline: AdbDevice = {
		serial: 'offline-device',
		state: 'offline',
		product: null,
		model: null,
		device: null,
		transportId: 41,
		usb: null
	};
	const unauthorized: AdbDevice = {
		serial: 'unauthorized-device',
		state: 'unauthorized',
		product: null,
		model: null,
		device: null,
		transportId: 42,
		usb: null
	};
	const fixture = await initialize();
	fixture.setTracker(tracker([offline, unauthorized]));
	await deviceState.refresh();
	render(ApplicationStatusSummary);

	expect(screen.getByText('Device entries: 0 online · 2 total')).toBeTruthy();
	expect(screen.getByText('Connections: 0 online · 2 total')).toBeTruthy();
	const stale = tracker([offline, unauthorized]);
	stale.status = 'retrying';
	stale.retryInMs = 1_000;
	await emit('adb://tracker-snapshot', stale);
	await waitFor(() => {
		expect(
			screen.getByText('Device entries: last known 2 total · status unavailable')
		).toBeTruthy();
		expect(screen.getByText('Connections: last known 2 total · status unavailable')).toBeTruthy();
	});
	fixture.ipc.assertNoUnexpected();
});

test('Devices refresh uses the shared batched mDNS request and exposes pending state', async () => {
	const fixture = await initialize();
	const pending = deferred<MdnsDiscoveryResponse>();
	fixture.discovery.mockImplementationOnce(() => pending.promise);
	render(DeviceList);

	const refresh = screen.getByRole('button', { name: 'Refresh' });
	await fireEvent.click(refresh);
	await waitFor(() => expect(screen.getByRole('button', { name: 'Refreshing…' })).toBeTruthy());
	const coalesced = mdnsState.refresh();
	expect(fixture.discovery).toHaveBeenCalledTimes(2);
	pending.resolve(response());
	await coalesced;
	await waitFor(() => expect(mdnsState.refreshing).toBe(false));
	expect(fixture.discovery).toHaveBeenCalledTimes(2);
	fixture.ipc.assertNoUnexpected();
});

test('unavailable discovery keeps independent rows and standalone ineligible rows selectable', async () => {
	const unauthorized: AdbDevice = {
		serial: '192.0.2.30:5555',
		state: 'unauthorized',
		product: null,
		model: null,
		device: null,
		transportId: 33,
		usb: null
	};
	const noDiscovery = response();
	noDiscovery.snapshot.availability = 'unsupported';
	noDiscovery.snapshot.services = [];
	noDiscovery.correlations = [];
	noDiscovery.evidence = null;
	const fixture = await initialize(noDiscovery);
	render(DeviceList);

	expect(screen.queryByRole('article')).toBeNull();
	expect(screen.getAllByText('SM T510')).toHaveLength(3);
	const unrelated = rowButton(sameModelIndependent.serial);
	await fireEvent.click(unrelated);
	expect(deviceState.selectedIdentity?.serial).toBe(sameModelIndependent.serial);

	const next = tracker([unauthorized]);
	fixture.setTracker(next);
	await deviceState.refresh();
	const unauthorizedButton = rowButton(unauthorized.serial);
	await fireEvent.click(unauthorizedButton);
	expect(deviceState.selectedDevice?.serial).toBe(unauthorized.serial);
	expect(deviceState.selectedIdentity?.continuityId).toBeNull();
	fixture.ipc.assertNoUnexpected();
});

test('selected member removal and identity reuse leave a lost selection without sibling fallback', async () => {
	const fixture = await initialize();
	render(DeviceList);
	await fireEvent.click(rowButton(direct.serial));

	fixture.setTracker(tracker([tls, sameModelIndependent]));
	await deviceState.refresh();
	expect(deviceState.selectionLost).toBe(true);
	expect(deviceState.selectedDevice).toBeNull();
	expect(deviceState.selectedSerial).toBe(direct.serial);
	expect(deviceState.selectedIdentity?.transportId).toBe(31);

	fixture.setTracker(tracker([{ ...direct }, tls, sameModelIndependent]));
	fixture.setTracker({
		...tracker(),
		deviceContinuity: [
			{ serial: direct.serial, transportId: 31, continuityId: 'replacement-token' },
			{ serial: tls.serial, transportId: 30, continuityId: 'member-tls' },
			{ serial: sameModelIndependent.serial, transportId: 32, continuityId: 'member-independent' }
		]
	});
	await deviceState.refresh();
	expect(deviceState.selectionLost).toBe(true);
	expect(deviceState.selectedDevice).toBeNull();
	expect(deviceState.selectedIdentity?.continuityId).toBe('member-direct');
	fixture.ipc.assertNoUnexpected();
});

test('unrelated arrivals and association dissolution preserve a still-current exact selection', async () => {
	const fixture = await initialize();
	render(DeviceList);
	await fireEvent.click(rowButton(direct.serial));

	const newUnrelated = {
		...sameModelIndependent,
		serial: '192.0.2.40:5555',
		transportId: 40
	};
	fixture.setTracker(tracker([direct, tls, sameModelIndependent, newUnrelated]));
	await deviceState.refresh();
	expect(deviceState.selectionLost).toBe(false);
	expect(deviceState.selectedDevice?.serial).toBe(direct.serial);

	const contradicted = response();
	contradicted.correlations = [
		{
			serviceId: 'service-A',
			result: {
				outcome: 'oneMatch',
				unavailableReason: null,
				matches: [
					{
						serial: direct.serial,
						transportId: 31,
						continuityId: 'member-direct',
						state: 'device',
						usability: 'usable'
					}
				]
			}
		}
	];
	fixture.discovery.mockImplementationOnce(() => contradicted);
	await mdnsState.refresh();
	expect(mdnsState.presentationAssociations).toHaveLength(0);
	expect(deviceState.selectionLost).toBe(false);
	expect(deviceState.selectedDevice?.serial).toBe(direct.serial);
	expect(screen.queryByRole('article')).toBeNull();
	fixture.ipc.assertNoUnexpected();
});

test('server continuity replacement marks selection lost instead of choosing a sibling', async () => {
	const fixture = await initialize();
	render(DeviceList);
	await fireEvent.click(rowButton(direct.serial));
	deviceState.reconcileServerContinuity(
		{ ...serverSnapshot, continuityId: 'server-B' },
		true,
		false
	);
	expect(deviceState.selectionLost).toBe(true);
	expect(deviceState.selectedDevice).toBeNull();
	expect(deviceState.selectedSerial).toBe(direct.serial);
	expect(deviceState.selectedIdentity?.transportId).toBe(31);
	fixture.ipc.assertNoUnexpected();
});
