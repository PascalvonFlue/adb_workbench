// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/svelte';
import { emit } from '@tauri-apps/api/event';
import { afterEach, expect, test } from 'vitest';
import DeviceApplications from './DeviceApplications.svelte';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import type {
	AdbDevice,
	AdbServerSnapshot,
	PackageDeviceIdentity,
	PackageListItem,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';
import { mockTauriIpc } from '../../../tests/frontend/tauriIpcMock.ts';
import { deferred } from '../../../tests/frontend/tauriIpcMock.ts';

const device: AdbDevice = {
	serial: '192.0.2.81:43001',
	state: 'device',
	product: null,
	model: 'QA phone',
	device: null,
	transportId: 81,
	usb: null
};
const server: AdbServerSnapshot = {
	revision: 1,
	continuityId: 'app-server',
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
let trackerRevision = 1;
function makeTracker(): TrackerSnapshot {
	return {
		revision: trackerRevision++,
		continuityId: 'app-tracker',
		serverContinuityId: server.continuityId,
		serverEndpoint: server.status!.endpoint,
		deviceContinuity: [{ serial: device.serial, transportId: 81, continuityId: 'app-device' }],
		status: 'running',
		devices: [device],
		initialized: true,
		error: null,
		retryInMs: null
	};
}
const inventory: PackageListItem[] = [
	{
		packageId: 'android',
		userId: 0,
		versionCode: '18446744073709551610',
		sourcePath: null,
		classification: 'system',
		enabledState: 'enabled'
	},
	{
		packageId: 'org.example.tool',
		userId: 0,
		versionCode: null,
		sourcePath: null,
		classification: 'thirdParty',
		enabledState: 'disabled'
	},
	{
		packageId: 'vendor.opaque',
		userId: 0,
		versionCode: '2',
		sourcePath: null,
		classification: 'unknown',
		enabledState: 'unknown'
	}
];

function baseRoutes() {
	return {
		adb_server_snapshot: () => server,
		adb_server_listen: () => () => undefined,
		adb_tracker_snapshot: () => makeTracker(),
		adb_tracker_listen: () => () => undefined
	};
}

async function setup(routes: Record<string, (args: unknown) => unknown> = {}) {
	const ipc = mockTauriIpc({
		...baseRoutes(),
		...routes,
		adb_tracker_snapshot: () => makeTracker()
	});
	await Promise.all([serverState.initialize(), deviceState.initialize()]);
	expect(deviceState.select(device.serial, device.transportId)).toBe(true);
	return ipc;
}

afterEach(() => {
	cleanup();
	deviceState.dispose();
	serverState.dispose();
});

test('loads user 0 packages, filters locally, and retrieves detail only after selection', async () => {
	let listCalls = 0;
	const details: string[] = [];
	const ipc = await setup({
		adb_package_list: (raw) => {
			listCalls++;
			const args = raw as { device: PackageDeviceIdentity };
			expect(args.device).toMatchObject({
				serial: device.serial,
				transportId: 81,
				trackerContinuityId: 'app-tracker',
				serverContinuityId: server.continuityId,
				deviceContinuityId: 'app-device'
			});
			return { status: 'success', data: { device: args.device, packages: inventory } };
		},
		adb_package_detail: (raw) => {
			const args = raw as { device: PackageDeviceIdentity; packageId: string };
			details.push(args.packageId);
			return {
				status: 'success',
				data: {
					device: args.device,
					detail: {
						packageId: args.packageId,
						userId: 0,
						availability: 'available',
						apkPaths: ['/data/app/~~x/base=split.apk'],
						versionName: null
					}
				}
			};
		},
		adb_package_cancel: () => true
	});
	try {
		render(DeviceApplications, { props: { device, active: true } });
		await screen.findByText(/18446744073709551610/);
		expect(screen.getByText('Unknown classification')).toBeTruthy();
		expect(listCalls).toBe(1);
		const filters = within(screen.getByLabelText('Package classification filter'));
		await fireEvent.click(filters.getByRole('button', { name: /Third-party/ }));
		expect(screen.getByText('org.example.tool')).toBeTruthy();
		expect(screen.queryByText('android')).toBeNull();
		await fireEvent.click(filters.getByRole('button', { name: /All/ }));
		await fireEvent.click(screen.getByRole('button', { name: /android/ }));
		await screen.findByText('/data/app/~~x/base=split.apk');
		expect(details).toEqual(['android']);
		await fireEvent.click(screen.getByRole('button', { name: 'Refresh applications' }));
		await waitFor(() => expect(listCalls).toBe(2));
		expect(listCalls).toBe(2);
		ipc.assertNoUnexpected();
	} finally {
		deviceState.dispose();
		serverState.dispose();
	}
});

test('shows empty inventory and safe unsupported responses', async () => {
	const ipc = await setup({
		adb_package_list: (raw) => ({
			status: 'success',
			data: { device: (raw as { device: PackageDeviceIdentity }).device, packages: [] }
		}),
		adb_package_cancel: () => true
	});
	try {
		render(DeviceApplications, { props: { device, active: true } });
		await screen.findByText('No installed packages were returned for user 0.');
		ipc.assertNoUnexpected();
	} finally {
		deviceState.dispose();
		serverState.dispose();
	}
});

test('renders a safe message for unsupported package listing', async () => {
	const ipc = await setup({
		adb_package_list: () => ({ status: 'error', data: 'shellV2Unsupported' }),
		adb_package_cancel: () => true
	});
	try {
		render(DeviceApplications, { props: { device, active: true } });
		await screen.findByText('Package listing unsupported');
		expect(screen.queryByText('shellV2Unsupported')).toBeNull();
		ipc.assertNoUnexpected();
	} finally {
		deviceState.dispose();
		serverState.dispose();
	}
});

test('settles a superseded detail request before starting the replacement selection', async () => {
	let pending: ReturnType<typeof deferred<unknown>> | null = null;
	const detailCalls: string[] = [];
	let cancelCalls = 0;
	const ipc = await setup({
		adb_package_list: (raw) => ({
			status: 'success',
			data: { device: (raw as { device: PackageDeviceIdentity }).device, packages: inventory }
		}),
		adb_package_detail: (raw) => {
			const args = raw as { device: PackageDeviceIdentity; packageId: string };
			detailCalls.push(args.packageId);
			if (args.packageId === 'android') {
				pending = deferred<unknown>();
				return pending.promise;
			}
			return {
				status: 'success',
				data: {
					device: args.device,
					detail: {
						packageId: args.packageId,
						userId: 0,
						availability: 'unavailable',
						apkPaths: [],
						versionName: null
					}
				}
			};
		},
		adb_package_cancel: () => {
			cancelCalls++;
			pending?.resolve({ status: 'error', data: 'cancelled' });
			return true;
		}
	});
	try {
		render(DeviceApplications, { props: { device, active: true } });
		await screen.findByText('android', { selector: 'span' });
		await fireEvent.click(screen.getByRole('button', { name: /android/ }));
		await fireEvent.click(screen.getByRole('button', { name: /org\.example\.tool/ }));
		await screen.findByText(
			'This package is no longer available on the device. Refresh the inventory to update the list.'
		);
		expect(detailCalls).toEqual(['android', 'org.example.tool']);
		expect(cancelCalls).toBe(1);
		ipc.assertNoUnexpected();
	} finally {
		deviceState.dispose();
		serverState.dispose();
	}
});

test('cancels and rejects a pending response when tracker continuity changes', async () => {
	const pending = deferred<unknown>();
	let listCalls = 0;
	let cancelCalls = 0;
	const ipc = await setup({
		adb_package_list: () => {
			listCalls++;
			return pending.promise;
		},
		adb_package_cancel: () => {
			cancelCalls++;
			pending.resolve({ status: 'error', data: 'cancelled' });
			return true;
		}
	});
	try {
		render(DeviceApplications, { props: { device, active: true } });
		await screen.findByText('Loading packages for user 0…');
		await waitFor(() => expect(listCalls).toBe(1));
		const changed = makeTracker();
		await emit('adb://tracker-snapshot', {
			...changed,
			revision: trackerRevision++,
			continuityId: 'replacement-tracker'
		});
		await waitFor(() => expect(cancelCalls).toBe(1));
		expect(screen.queryByText('android')).toBeNull();
		expect(screen.queryByText(/could not be retrieved/)).toBeNull();
		ipc.assertNoUnexpected();
	} finally {
		deviceState.dispose();
		serverState.dispose();
	}
});
