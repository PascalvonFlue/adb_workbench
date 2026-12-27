// @vitest-environment jsdom
import { cleanup, render, screen, waitFor } from '@testing-library/svelte';
import { emit } from '@tauri-apps/api/event';
import { afterEach, expect, test, vi } from 'vitest';
import DeviceList from '#lib/components/DeviceList.svelte';
import ApplicationStatusSummary from '#lib/components/ApplicationStatusSummary.svelte';
import PresentationAcquisitionCoordinator from './PresentationAcquisitionCoordinator.svelte';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import type {
	AdbDevice,
	AdbServerSnapshot,
	MdnsDiscoveryResponse,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';
import { mockTauriIpc } from '../../tests/frontend/tauriIpcMock.ts';

let trackerRevision = 20;
const server: AdbServerSnapshot = {
	revision: 4,
	continuityId: 'server-1',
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
	model: 'SM_A556B',
	device: null,
	transportId: 10,
	usb: null
};
const tls: AdbDevice = {
	serial: 'adb-RZCXB0176DE-BuzpyG._adb-tls-connect._tcp',
	state: 'device',
	product: 'samsung',
	model: 'SM_A556B',
	device: null,
	transportId: 9,
	usb: null
};
const independent: AdbDevice = {
	serial: 'adb-R52M30MJ5HL-hD3Ecz._adb-tls-connect._tcp',
	state: 'device',
	product: 'samsung',
	model: 'SM_T510',
	device: null,
	transportId: 7,
	usb: null
};
let currentTracker = makeTracker();

function makeTracker(overrides: Partial<TrackerSnapshot> = {}): TrackerSnapshot {
	trackerRevision++;
	const devices = overrides.devices ?? [direct, independent, tls];
	return {
		revision: trackerRevision,
		continuityId: 'tracker-1',
		serverContinuityId: 'server-1',
		serverEndpoint: '127.0.0.1:5037',
		deviceContinuity: devices.map((device) => ({
			serial: device.serial,
			transportId: device.transportId!,
			continuityId:
				device.serial === direct.serial
					? 'member-direct'
					: device.serial === tls.serial
						? 'member-tls'
						: 'member-independent'
		})),
		status: 'running',
		devices,
		initialized: true,
		error: null,
		retryInMs: null,
		...overrides
	};
}

function discoveryResponse(): MdnsDiscoveryResponse {
	const service = {
		id: 'adb-RZCXB0176DE-BuzpyG\u0000_adb-tls-connect._tcp\u0000192.0.2.10:39673',
		instanceName: 'adb-RZCXB0176DE-BuzpyG',
		serviceType: '_adb-tls-connect._tcp',
		advertisedEndpoint: '192.0.2.10:39673',
		endpoint: '192.0.2.10:39673',
		host: '192.0.2.10',
		port: 39673,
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
							serial: direct.serial,
							transportId: direct.transportId!,
							continuityId: 'member-direct',
							state: 'device',
							usability: 'usable'
						},
						{
							serial: tls.serial,
							transportId: tls.transportId!,
							continuityId: 'member-tls',
							state: 'device',
							usability: 'usable'
						}
					]
				}
			}
		],
		evidence: {
			serverContinuityId: 'server-1',
			serverEndpoint: '127.0.0.1:5037',
			trackerContinuityId: 'tracker-1',
			trackerRevision: currentTracker.revision,
			observedAtUnixMs: Date.now()
		}
	};
}

async function initializeAuthorities() {
	await Promise.all([serverState.initialize(), deviceState.initialize()]);
}

afterEach(() => {
	cleanup();
	mdnsState.dispose();
	deviceState.dispose();
	serverState.dispose();
	vi.restoreAllMocks();
	currentTracker = makeTracker();
});

test('waits for authoritative startup, automatically groups verified rows, and suppresses equivalent updates', async () => {
	const discovery = vi.fn(() => Promise.resolve(discoveryResponse()));
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_snapshot: () => currentTracker,
		adb_mdns_discover: discovery
	});
	render(DeviceList);
	render(ApplicationStatusSummary);
	render(PresentationAcquisitionCoordinator);
	expect(discovery).not.toHaveBeenCalled();

	await initializeAuthorities();
	await waitFor(() => expect(discovery).toHaveBeenCalledTimes(1));
	await waitFor(() => expect(screen.getByRole('article')).toBeTruthy());
	expect(screen.getByText('Device entries: 2 online · 2 total')).toBeTruthy();
	expect(screen.getByText('Connections: 3 online · 3 total')).toBeTruthy();
	expect(screen.getByText(direct.serial)).toBeTruthy();
	expect(screen.getByText(tls.serial)).toBeTruthy();
	expect(screen.getByText(independent.serial)).toBeTruthy();

	currentTracker = makeTracker({
		devices: [{ ...direct, model: 'UPDATED_LABEL_ONLY' }, independent, tls]
	});
	await deviceState.refresh();
	await new Promise((resolve) => setTimeout(resolve, 120));
	expect(discovery).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('manual shared refresh satisfies a candidate set before the auto debounce expires', async () => {
	const discovery = vi.fn(() => Promise.resolve(discoveryResponse()));
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_snapshot: () => currentTracker,
		adb_mdns_discover: discovery
	});
	render(PresentationAcquisitionCoordinator);
	await initializeAuthorities();
	await mdnsState.refresh();
	await new Promise((resolve) => setTimeout(resolve, 120));
	expect(discovery).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('no relevant TCP and TLS candidate pair causes no automatic discovery request', async () => {
	currentTracker = makeTracker({
		devices: [independent],
		deviceContinuity: [
			{ serial: independent.serial, transportId: 7, continuityId: 'member-independent' }
		]
	});
	const discovery = vi.fn(() => Promise.resolve(discoveryResponse()));
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_snapshot: () => currentTracker,
		adb_mdns_discover: discovery
	});
	render(PresentationAcquisitionCoordinator);
	await initializeAuthorities();
	await new Promise((resolve) => setTimeout(resolve, 120));
	expect(discovery).not.toHaveBeenCalled();
	ipc.assertNoUnexpected();
});

test('automatic acquisition is best-effort and the existing manual refresh remains available', async () => {
	const discovery = vi
		.fn<() => Promise<MdnsDiscoveryResponse>>()
		.mockRejectedValueOnce(new Error('synthetic discovery failure'))
		.mockResolvedValue(discoveryResponse());
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_snapshot: () => currentTracker,
		adb_mdns_discover: discovery
	});
	render(PresentationAcquisitionCoordinator);
	await initializeAuthorities();
	await waitFor(() => expect(discovery).toHaveBeenCalledTimes(1));
	await new Promise((resolve) => setTimeout(resolve, 120));
	expect(discovery).toHaveBeenCalledTimes(1);
	expect(mdnsState.errorIsTransient).toBe(false);
	await mdnsState.refresh();
	expect(discovery).toHaveBeenCalledTimes(2);
	ipc.assertNoUnexpected();
});

test('server continuity replacement invalidates acquisition candidates', async () => {
	const discovery = vi.fn(() => Promise.resolve(discoveryResponse()));
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_snapshot: () => currentTracker,
		adb_mdns_discover: discovery
	});
	render(PresentationAcquisitionCoordinator);
	await initializeAuthorities();
	await waitFor(() => expect(discovery).toHaveBeenCalledTimes(1));
	await emit('adb://server-snapshot', { ...server, revision: 5, continuityId: 'server-2' });
	await new Promise((resolve) => setTimeout(resolve, 120));
	expect(discovery).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('application component disposal cancels a scheduled startup acquisition', async () => {
	const discovery = vi.fn(() => Promise.resolve(discoveryResponse()));
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_snapshot: () => currentTracker,
		adb_mdns_discover: discovery
	});
	const view = render(PresentationAcquisitionCoordinator);
	await initializeAuthorities();
	view.unmount();
	await new Promise((resolve) => setTimeout(resolve, 120));
	expect(discovery).not.toHaveBeenCalled();
	ipc.assertNoUnexpected();
});
