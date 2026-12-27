// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/svelte';
import { afterEach, expect, test, vi } from 'vitest';
import AddDeviceDialog from './AddDeviceDialog.svelte';
import type {
	AdbServerSnapshot,
	ConnectivityResult,
	MdnsDiscoveryResponse,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { connectivityState } from '#lib/state/connectivity.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
import { workbenchState } from '#lib/state/workbench.state.svelte.ts';
import { appToaster } from '#lib/utils/toastUtil.ts';
import { deferred, mockTauriIpc } from '../../tests/frontend/tauriIpcMock.ts';

let revision = 100;

const serverSnapshot: AdbServerSnapshot = {
	revision: 1,
	continuityId: '1',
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

function trackerSnapshot(devices: TrackerSnapshot['devices'] = []): TrackerSnapshot {
	return {
		revision: ++revision,
		continuityId: '1',
		serverContinuityId: '1',
		serverEndpoint: '127.0.0.1:5037',
		deviceContinuity: devices
			.filter((device) => device.state === 'device' && device.transportId !== null)
			.map((device, index) => ({
				serial: device.serial,
				transportId: device.transportId!,
				continuityId: String(revision + index)
			})),
		status: 'running',
		devices,
		initialized: true,
		error: null,
		retryInMs: null
	};
}

async function makeServerAvailable() {
	await serverState.refresh();
}

async function openDialog() {
	await fireEvent.click(screen.getByRole('button', { name: 'Add device' }));
	return screen.findByRole('dialog', { name: 'Add device' });
}

function formButton(heading: string, name: string) {
	const section = screen.getByRole('heading', { name: heading }).closest('section');
	if (!section) throw new Error(`Missing ${heading} form section`);
	return within(section).getByRole('button', { name });
}

function discoveryButton(instanceName: string, name: string) {
	const instance = screen.getByText(instanceName);
	const row = instance.closest('li');
	if (!row) throw new Error(`Missing discovery row for ${instanceName}`);
	return within(row).getByRole('button', { name });
}

function connectivityBusy() {
	return connectivityState.busy;
}

afterEach(() => {
	deviceState.dispose();
	serverState.dispose();
	mdnsState.dispose();
	workbenchState.navigate('devices');
	vi.restoreAllMocks();
	cleanup();
});

test('pair success waits for the typed result and advances with host but not pairing port', async () => {
	const response = deferred<ConnectivityResult>();
	const pair = vi.fn((args) => {
		expect(args).toEqual({ host: '192.0.2.24', port: '37123', pairingCode: '123456' });
		return response.promise;
	});
	const ipc = mockTauriIpc({ adb_server_snapshot: () => serverSnapshot, adb_pair_device: pair });
	await makeServerAvailable();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Pair wirelessly' }));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.24' } });
	await fireEvent.input(screen.getByLabelText('Temporary pairing port'), {
		target: { value: '37123' }
	});
	const code = screen.getByLabelText<HTMLInputElement>('Six-digit code');
	await fireEvent.input(code, { target: { value: '123456' } });
	await fireEvent.click(formButton('Pair wirelessly', 'Pair'));

	expect(pair).toHaveBeenCalledTimes(1);
	expect(code.value).toBe('');
	expect(screen.getByRole('heading', { name: 'Pair wirelessly' })).toBeTruthy();
	expect(screen.getByRole('button', { name: 'Pairing…' }).getAttribute('aria-busy')).toBe('true');
	expect(screen.queryByRole('heading', { name: 'Connect wirelessly' })).toBeNull();
	response.resolve({ outcome: 'paired', target: '192.0.2.24:37123', message: 'Paired.' });
	await waitFor(() => expect(connectivityBusy()).toBe(false));
	await screen.findByRole('heading', { name: 'Connect wirelessly' });
	expect(screen.getByLabelText<HTMLInputElement>('Device host').value).toBe('192.0.2.24');
	expect(screen.getByLabelText<HTMLInputElement>('Debugging port').value).toBe('5555');
	expect(pair).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('pair failure stays on pairing form, preserves retry and does not connect', async () => {
	let attempts = 0;
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_pair_device: () => {
			attempts++;
			return attempts === 1
				? ({
						outcome: 'pairingFailed',
						target: '192.0.2.24:37123',
						message: 'Synthetic pairing failure.'
					} satisfies ConnectivityResult)
				: ({
						outcome: 'unconfirmed',
						target: '192.0.2.24:37123',
						message: 'Synthetic unconfirmed result.'
					} satisfies ConnectivityResult);
		},
		adb_connect_device: () => {
			throw new Error('A pairing failure must not connect');
		}
	});
	const errorToast = vi.spyOn(appToaster, 'error');
	await makeServerAvailable();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Pair wirelessly' }));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.24' } });
	await fireEvent.input(screen.getByLabelText('Temporary pairing port'), {
		target: { value: '37123' }
	});
	await fireEvent.input(screen.getByLabelText('Six-digit code'), { target: { value: '123456' } });
	await fireEvent.click(formButton('Pair wirelessly', 'Pair'));
	await waitFor(() => expect(attempts).toBe(1));
	await waitFor(() => expect(connectivityBusy()).toBe(false));
	expect(errorToast).toHaveBeenCalledTimes(1);
	expect(screen.getByRole('heading', { name: 'Pair wirelessly' })).toBeTruthy();
	expect(screen.queryByRole('heading', { name: 'Connect wirelessly' })).toBeNull();
	await fireEvent.input(screen.getByLabelText('Six-digit code'), { target: { value: '654321' } });
	await fireEvent.click(formButton('Pair wirelessly', 'Pair'));
	await waitFor(() => expect(attempts).toBe(2));
	await waitFor(() => expect(connectivityBusy()).toBe(false));
	expect(screen.getByRole('heading', { name: 'Pair wirelessly' })).toBeTruthy();
	await screen.findByText(/Pairing outcome is unconfirmed/);
	errorToast.mockRestore();
	ipc.assertNoUnexpected();
});

test('confirmed connection closes the actual dialog once after the typed IPC result', async () => {
	const response = deferred<ConnectivityResult>();
	const connect = vi.fn((args) => {
		expect(args).toEqual({ host: '192.0.2.80', port: '62001' });
		return response.promise;
	});
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_connect_device: connect
	});
	await makeServerAvailable();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.80' } });
	await fireEvent.input(screen.getByLabelText('Debugging port'), { target: { value: '62001' } });
	await fireEvent.click(formButton('Connect wirelessly', 'Connect'));
	expect(connect).toHaveBeenCalledTimes(1);
	expect(await screen.findByRole('button', { name: 'Connecting…' })).toBeTruthy();
	expect(screen.getByRole('dialog', { name: 'Add device' })).toBeTruthy();
	response.resolve({ outcome: 'connected', target: '192.0.2.80:62001', message: 'Connected.' });
	await waitFor(() => expect(connectivityBusy()).toBe(false));
	await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Add device' })).toBeNull());
	expect(connect).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('already-connected result is treated as confirmed success and dismisses the overlay', async () => {
	const connect = vi.fn(
		() =>
			({
				outcome: 'alreadyConnected',
				target: '192.0.2.81:5555',
				message: 'Already connected.'
			}) satisfies ConnectivityResult
	);
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_connect_device: connect
	});
	await makeServerAvailable();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.81' } });
	await fireEvent.click(formButton('Connect wirelessly', 'Connect'));
	await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Add device' })).toBeNull());
	expect(connect).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('connection failure and unconfirmed result keep the form available for another attempt', async () => {
	let attempts = 0;
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_connect_device: () => {
			attempts++;
			return attempts === 1
				? ({
						outcome: 'connectionFailed',
						target: '192.0.2.90:5555',
						message: 'Failed.'
					} satisfies ConnectivityResult)
				: attempts === 2
					? ({
							outcome: 'unconfirmed',
							target: '192.0.2.90:5555',
							message: 'Unconfirmed.'
						} satisfies ConnectivityResult)
					: ({
							outcome: 'connected',
							target: '192.0.2.90:5555',
							message: 'Connected.'
						} satisfies ConnectivityResult);
		}
	});
	const errorToast = vi.spyOn(appToaster, 'error');
	await makeServerAvailable();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.90' } });
	await fireEvent.click(formButton('Connect wirelessly', 'Connect'));
	await waitFor(() => expect(attempts).toBe(1));
	await waitFor(() => expect(connectivityBusy()).toBe(false));
	expect(errorToast).toHaveBeenCalledTimes(1);
	expect(screen.getByRole('dialog', { name: 'Add device' })).toBeTruthy();
	expect(screen.getByLabelText('Device host')).toBeTruthy();
	await fireEvent.click(formButton('Connect wirelessly', 'Connect'));
	await screen.findByText(/Connection outcome is unconfirmed/);
	expect(attempts).toBe(2);
	expect(errorToast).toHaveBeenCalledTimes(1);
	expect(screen.getByRole('dialog', { name: 'Add device' })).toBeTruthy();
	await waitFor(() => expect(connectivityBusy()).toBe(false));
	await fireEvent.click(formButton('Connect wirelessly', 'Connect'));
	await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Add device' })).toBeNull());
	expect(attempts).toBe(3);
	expect(errorToast).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('late pair result after closing and reopening cannot advance the new workflow', async () => {
	const response = deferred<ConnectivityResult>();
	const pair = vi.fn(() => response.promise);
	const ipc = mockTauriIpc({ adb_server_snapshot: () => serverSnapshot, adb_pair_device: pair });
	await makeServerAvailable();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Pair wirelessly' }));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.31' } });
	await fireEvent.input(screen.getByLabelText('Temporary pairing port'), {
		target: { value: '40000' }
	});
	await fireEvent.input(screen.getByLabelText('Six-digit code'), { target: { value: '123456' } });
	await fireEvent.click(formButton('Pair wirelessly', 'Pair'));
	await fireEvent.click(screen.getByRole('button', { name: 'Close Add device dialog' }));
	await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Add device' })).toBeNull());
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.200' } });
	response.resolve({ outcome: 'paired', target: '192.0.2.31:40000', message: 'Paired.' });
	await waitFor(() => expect(connectivityBusy()).toBe(false));
	expect(screen.getByRole('dialog', { name: 'Add device' })).toBeTruthy();
	expect(screen.getByText('Connect wirelessly')).toBeTruthy();
	expect(screen.getByLabelText<HTMLInputElement>('Device host').value).toBe('192.0.2.200');
	expect(screen.queryByRole('heading', { name: 'Pair wirelessly' })).toBeNull();
	ipc.assertNoUnexpected();
});

test('late connection result after reopening cannot close the new dialog', async () => {
	const response = deferred<ConnectivityResult>();
	const connect = vi.fn(() => response.promise);
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_connect_device: connect
	});
	await makeServerAvailable();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.82' } });
	await fireEvent.click(formButton('Connect wirelessly', 'Connect'));
	await waitFor(() => expect(connect).toHaveBeenCalledTimes(1));
	await fireEvent.click(screen.getByRole('button', { name: 'Close Add device dialog' }));
	await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Add device' })).toBeNull());
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.201' } });
	response.resolve({ outcome: 'connected', target: '192.0.2.82:5555', message: 'Connected.' });
	await waitFor(() => expect(connectivityBusy()).toBe(false));
	expect(screen.getByRole('dialog', { name: 'Add device' })).toBeTruthy();
	expect(screen.getByText('Connect wirelessly')).toBeTruthy();
	expect(screen.getByLabelText<HTMLInputElement>('Device host').value).toBe('192.0.2.201');
	expect(connect).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('Nearby Devices navigation refreshes and selects exact serial and transport before dismissing', async () => {
	const serialA = 'tls-a._adb-tls-connect._tcp';
	const serialB = 'tls-b._adb-tls-connect._tcp';
	const devices: TrackerSnapshot['devices'] = [
		{
			serial: serialA,
			state: 'device',
			product: 'model',
			model: 'Same Model',
			device: null,
			transportId: 31,
			usb: null
		},
		{
			serial: serialB,
			state: 'device',
			product: 'model',
			model: 'Same Model',
			device: null,
			transportId: 32,
			usb: null
		}
	];
	const discovery: MdnsDiscoveryResponse = {
		snapshot: {
			availability: 'available',
			services: [
				{
					id: 'service-a',
					instanceName: 'Tablet',
					serviceType: '_adb-tls-connect._tcp',
					advertisedEndpoint: '192.0.2.11:37123',
					endpoint: '192.0.2.11:37123',
					host: '192.0.2.11',
					port: 37123,
					action: 'connect'
				}
			],
			skippedRecords: 0
		},
		correlations: [
			{
				serviceId: 'service-a',
				result: {
					outcome: 'multipleMatches',
					unavailableReason: null,
					matches: [
						{
							serial: serialA,
							transportId: 31,
							continuityId: null,
							state: 'device',
							usability: 'usable'
						},
						{
							serial: serialB,
							transportId: 32,
							continuityId: null,
							state: 'device',
							usability: 'usable'
						}
					]
				}
			}
		],
		evidence: null
	};
	const refreshTracker = vi.fn(() => trackerSnapshot(devices));
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_tracker_listen: () => () => {},
		adb_tracker_snapshot: refreshTracker,
		adb_mdns_discover: () => discovery
	});
	await makeServerAvailable();
	await deviceState.initialize();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.click(screen.getByText('Nearby devices'));
	await screen.findByText('Multiple connections');
	workbenchState.navigate('settings');
	const rows = screen.getAllByText(/Same Model · Connected · Transport/);
	expect(rows).toHaveLength(2);
	const secondIdentity = screen.getByText(/Same Model · Connected · Transport 32/);
	const identityAction = secondIdentity.closest('div');
	if (!identityAction) throw new Error('Missing matching connection action for transport 32');
	const targetButton = within(identityAction).getByRole('button', { name: 'Go to device' });
	await fireEvent.click(targetButton);
	await waitFor(() => expect(deviceState.selectedSerial).toBe(serialB));
	await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Add device' })).toBeNull());
	expect(workbenchState.activeView).toBe('devices');
	expect(refreshTracker).toHaveBeenCalled();
	ipc.assertNoUnexpected();
});

test('new Nearby Device selection fills the form without connecting and explicit discovery submit revalidates', async () => {
	const service = {
		id: 'new-service',
		instanceName: 'New tablet',
		serviceType: '_adb-tls-connect._tcp',
		advertisedEndpoint: '192.0.2.51:37123',
		endpoint: '192.0.2.51:37123',
		host: '192.0.2.51',
		port: 37123,
		action: 'connect' as const
	};
	const discovery: MdnsDiscoveryResponse = {
		snapshot: { availability: 'available', services: [service], skippedRecords: 0 },
		correlations: [
			{
				serviceId: service.id,
				result: {
					outcome: 'noVerifiedMatch',
					unavailableReason: null,
					matches: []
				}
			}
		],
		evidence: null
	};
	const discoveredResult = {
		outcome: 'submitted',
		correlation: { outcome: 'noVerifiedMatch', unavailableReason: null, matches: [] },
		connectivity: { outcome: 'connected', target: service.endpoint, message: 'Connected.' },
		message: 'Connected.'
	} satisfies import('#lib/types/adb.types.ts').DiscoveryConnectResult;
	const discovered = vi.fn((args) => {
		expect(args).toEqual({ serviceId: 'new-service', authorizedEndpoint: '192.0.2.51:37123' });
		return discoveredResult;
	});
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_mdns_discover: () => discovery,
		adb_connect_discovered_device: discovered
	});
	await makeServerAvailable();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.click(screen.getByText('Nearby devices'));
	await screen.findByText('New tablet');
	expect(screen.queryByText('No matching connection found')).toBeNull();
	await fireEvent.click(discoveryButton('New tablet', 'Connect'));
	expect(screen.getByLabelText<HTMLInputElement>('Device host').value).toBe('192.0.2.51');
	expect(screen.getByLabelText<HTMLInputElement>('Debugging port').value).toBe('37123');
	expect(discovered).not.toHaveBeenCalled();
	expect(screen.getByRole('dialog', { name: 'Add device' })).toBeTruthy();
	await fireEvent.click(formButton('Connect wirelessly', 'Connect'));
	await waitFor(() => expect(discovered).toHaveBeenCalledTimes(1));
	await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Add device' })).toBeNull());
	expect(discovered).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('manual endpoint edit clears discovery provenance before connection submission', async () => {
	const service = {
		id: 'manual-service',
		instanceName: 'Manual tablet',
		serviceType: '_adb-tls-connect._tcp',
		advertisedEndpoint: '192.0.2.52:37123',
		endpoint: '192.0.2.52:37123',
		host: '192.0.2.52',
		port: 37123,
		action: 'connect' as const
	};
	const discovery: MdnsDiscoveryResponse = {
		snapshot: { availability: 'available', services: [service], skippedRecords: 0 },
		correlations: [
			{
				serviceId: service.id,
				result: {
					outcome: 'noVerifiedMatch',
					unavailableReason: null,
					matches: []
				}
			}
		],
		evidence: null
	};
	const connect = vi.fn((args) => {
		expect(args).toEqual({ host: '192.0.2.99', port: '37123' });
		return {
			outcome: 'connected',
			target: '192.0.2.99:5555',
			message: 'Connected.'
		} satisfies ConnectivityResult;
	});
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_mdns_discover: () => discovery,
		adb_connect_device: connect
	});
	await makeServerAvailable();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.click(screen.getByText('Nearby devices'));
	await screen.findByText('Manual tablet');
	await fireEvent.click(discoveryButton('Manual tablet', 'Connect'));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.99' } });
	await fireEvent.click(formButton('Connect wirelessly', 'Connect'));
	await waitFor(() => expect(connect).toHaveBeenCalledTimes(1));
	await waitFor(() => expect(connectivityBusy()).toBe(false));
	expect(connectivityState.result?.outcome).toBe('connected');
	await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Add device' })).toBeNull());
	ipc.assertNoUnexpected();
});

test('stale discovery tracker identity cannot navigate to a replacement transport', async () => {
	const oldDevice: TrackerSnapshot['devices'][number] = {
		serial: 'tls-device._adb-tls-connect._tcp',
		state: 'device',
		product: 'model',
		model: 'Tablet',
		device: null,
		transportId: 41,
		usb: null
	};
	const replacement = { ...oldDevice, transportId: 42 };
	const service = {
		id: 'stale-service',
		instanceName: 'Tablet',
		serviceType: '_adb-tls-connect._tcp',
		advertisedEndpoint: '192.0.2.61:37123',
		endpoint: '192.0.2.61:37123',
		host: '192.0.2.61',
		port: 37123,
		action: 'connect' as const
	};
	const discovery: MdnsDiscoveryResponse = {
		snapshot: { availability: 'available', services: [service], skippedRecords: 0 },
		correlations: [
			{
				serviceId: service.id,
				result: {
					outcome: 'oneMatch',
					unavailableReason: null,
					matches: [
						{
							serial: oldDevice.serial,
							transportId: 41,
							continuityId: null,
							state: 'device',
							usability: 'usable'
						}
					]
				}
			}
		],
		evidence: null
	};
	let trackerCalls = 0;
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_tracker_listen: () => () => {},
		adb_tracker_snapshot: () => trackerSnapshot(++trackerCalls === 1 ? [oldDevice] : [replacement]),
		adb_mdns_discover: () => discovery
	});
	await makeServerAvailable();
	await deviceState.initialize();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.click(screen.getByText('Nearby devices'));
	await screen.findByRole('button', { name: 'Go to device' });
	await fireEvent.click(screen.getByRole('button', { name: 'Go to device' }));
	await screen.findByText(/transport changed or disappeared/i);
	expect(screen.getByRole('dialog', { name: 'Add device' })).toBeTruthy();
	expect(deviceState.selectedSerial).toBeNull();
	expect(trackerCalls).toBe(2);
	ipc.assertNoUnexpected();
});

test('discovery service change is shown inline and does not silently connect', async () => {
	const service = {
		id: 'changed-service',
		instanceName: 'Changed endpoint',
		serviceType: '_adb-tls-connect._tcp',
		advertisedEndpoint: '192.0.2.70:37123',
		endpoint: '192.0.2.70:37123',
		host: '192.0.2.70',
		port: 37123,
		action: 'connect' as const
	};
	const discovery: MdnsDiscoveryResponse = {
		snapshot: { availability: 'available', services: [service], skippedRecords: 0 },
		correlations: [
			{
				serviceId: service.id,
				result: {
					outcome: 'noVerifiedMatch',
					unavailableReason: null,
					matches: []
				}
			}
		],
		evidence: null
	};
	const response = {
		outcome: 'serviceChanged',
		correlation: {
			outcome: 'unavailable',
			unavailableReason: 'invalidDiscoveryRecord',
			matches: []
		},
		connectivity: null,
		message: 'The advertised endpoint changed.'
	} satisfies import('#lib/types/adb.types.ts').DiscoveryConnectResult;
	const discoverConnect = vi.fn(() => response);
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_mdns_discover: () => discovery,
		adb_connect_discovered_device: discoverConnect
	});
	await makeServerAvailable();
	render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.click(screen.getByText('Nearby devices'));
	await screen.findByText('Changed endpoint');
	await fireEvent.click(discoveryButton('Changed endpoint', 'Connect'));
	await fireEvent.click(formButton('Connect wirelessly', 'Connect'));
	await screen.findByText('The advertised endpoint changed.');
	expect(screen.getByRole('dialog', { name: 'Add device' })).toBeTruthy();
	expect(discoverConnect).toHaveBeenCalledTimes(1);
	expect(screen.queryByRole('button', { name: 'Connecting…' })).toBeNull();
	ipc.assertNoUnexpected();
});

test('destroyed dialog ignores a late discovery response and stops its refresh lifecycle', async () => {
	const response = deferred<MdnsDiscoveryResponse>();
	const discover = vi.fn(() => response.promise);
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_mdns_discover: discover
	});
	await makeServerAvailable();
	const view = render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.click(screen.getByText('Nearby devices'));
	await waitFor(() => expect(discover).toHaveBeenCalledTimes(1));
	const previousSnapshot = mdnsState.snapshot;
	view.unmount();
	mdnsState.stop();
	response.resolve({
		snapshot: {
			availability: 'available',
			services: [
				{
					id: 'late',
					instanceName: 'Late service',
					serviceType: '_adb-tls-connect._tcp',
					advertisedEndpoint: '192.0.2.100:37123',
					endpoint: '192.0.2.100:37123',
					host: '192.0.2.100',
					port: 37123,
					action: 'connect'
				}
			],
			skippedRecords: 0
		},
		correlations: [],
		evidence: null
	});
	await waitFor(() => expect(mdnsState.refreshing).toBe(false));
	expect(mdnsState.snapshot).toBe(previousSnapshot);
	expect(discover).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('destroyed dialog ignores a late connection result and does not launch another request', async () => {
	const response = deferred<ConnectivityResult>();
	const connect = vi.fn(() => response.promise);
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => serverSnapshot,
		adb_connect_device: connect
	});
	await makeServerAvailable();
	const view = render(AddDeviceDialog);
	await openDialog();
	await fireEvent.click(screen.getByRole('button', { name: 'Connect wirelessly' }));
	await fireEvent.input(screen.getByLabelText('Device host'), { target: { value: '192.0.2.99' } });
	await fireEvent.click(formButton('Connect wirelessly', 'Connect'));
	expect(connect).toHaveBeenCalledTimes(1);
	view.unmount();
	response.resolve({ outcome: 'connected', target: '192.0.2.99:5555', message: 'Connected.' });
	await waitFor(() => expect(connectivityBusy()).toBe(false));
	expect(connect).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});
