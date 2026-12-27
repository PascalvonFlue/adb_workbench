// @vitest-environment jsdom
import { emit } from '@tauri-apps/api/event';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/svelte';
import { afterEach, expect, test } from 'vitest';
import DeviceWorkspace from './DeviceWorkspace.svelte';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import { deferred, mockTauriIpc } from '../../tests/frontend/tauriIpcMock.ts';
import type {
	AdbDevice,
	AdbServerSnapshot,
	MappingOperationResult,
	PortMappingSnapshot,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';

const first: AdbDevice = {
	serial: '192.0.2.71:41001',
	state: 'device',
	product: null,
	model: 'QA phone',
	device: null,
	transportId: 71,
	usb: null
};
const second: AdbDevice = {
	serial: '192.0.2.72:41002',
	state: 'device',
	product: null,
	model: 'QA phone',
	device: null,
	transportId: 72,
	usb: null
};
const server: AdbServerSnapshot = {
	revision: 1,
	continuityId: 'lifecycle-server',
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

function tracker(
	revision: number,
	devices: AdbDevice[],
	continuityId = 'lifecycle-tracker',
	memberContinuity = new Map([
		[first.serial, 'member-first-v1'],
		[second.serial, 'member-second-v1']
	])
): TrackerSnapshot {
	return {
		revision,
		continuityId,
		serverContinuityId: server.continuityId,
		serverEndpoint: server.status!.endpoint,
		deviceContinuity: devices.map((device) => ({
			serial: device.serial,
			transportId: device.transportId!,
			continuityId: memberContinuity.get(device.serial)!
		})),
		status: 'running',
		devices,
		initialized: true,
		error: null,
		retryInMs: null
	};
}

function mappings(direction: 'forward' | 'reverse', id = 'fresh'): PortMappingSnapshot {
	return {
		direction,
		availability: 'available',
		mappings: [
			{
				id,
				direction,
				deviceSerial: first.serial,
				transportId: first.transportId,
				source: { raw: id, endpointType: 'tcp', tcpPort: 8123 },
				destination: { raw: 'tcp:80', endpointType: 'tcp', tcpPort: 80 }
			}
		],
		skippedRows: 0
	};
}

function routeBase(initial: TrackerSnapshot) {
	return {
		adb_server_snapshot: () => server,
		adb_server_listen: () => () => undefined,
		adb_tracker_listen: () => () => undefined,
		adb_tracker_snapshot: () => initial
	};
}

async function initializeAndSelect(serial: string, transportId: number) {
	await Promise.all([serverState.initialize(), deviceState.initialize()]);
	expect(deviceState.select(serial, transportId)).toBe(true);
}

afterEach(() => {
	deviceState.dispose();
	serverState.dispose();
});

for (const outcome of ['created', 'unconfirmed'] as const) {
	test(`submitted ${outcome} mutation stays bound to its original transport after selection changes`, async () => {
		const initial = tracker(10, [first, second]);
		const mutation = deferred<MappingOperationResult>();
		const listCalls: Array<{
			direction: 'forward' | 'reverse';
			serial: string;
			transportId: number;
		}> = [];
		let mutationArgs: Record<string, unknown> | null = null;
		const ipc = mockTauriIpc({
			...routeBase(initial),
			adb_list_forward_mappings: (raw) => {
				listCalls.push({
					direction: 'forward',
					...(raw as { serial: string; transportId: number })
				});
				return { ...mappings('forward'), mappings: [] };
			},
			adb_list_reverse_mappings: (raw) => {
				listCalls.push({
					direction: 'reverse',
					...(raw as { serial: string; transportId: number })
				});
				return { ...mappings('reverse'), mappings: [] };
			},
			adb_create_forward_mapping: (raw) => {
				mutationArgs = raw as Record<string, unknown>;
				return mutation.promise;
			}
		});

		try {
			await initializeAndSelect(first.serial, first.transportId!);
			const view = render(DeviceWorkspace);
			await fireEvent.click(screen.getByRole('tab', { name: 'Connectivity' }));
			await waitFor(() => expect(listCalls).toHaveLength(2));
			const forwardSection = view.container.querySelector('#forward-heading')!.closest('section')!;
			await fireEvent.click(within(forwardSection).getByRole('button', { name: 'Add' }));
			const dialog = screen.getByRole('dialog');
			await fireEvent.input(within(dialog).getByLabelText('Host port'), {
				target: { value: '8124' }
			});
			await fireEvent.input(within(dialog).getByLabelText('Device port'), {
				target: { value: '81' }
			});
			await fireEvent.click(within(dialog).getByRole('button', { name: 'Create' }));
			await screen.findAllByText('Request in progress; it cannot be cancelled.');

			expect(deviceState.select(second.serial, second.transportId)).toBe(true);
			await waitFor(() => expect(listCalls).toHaveLength(4));
			expect(listCalls.slice(2)).toEqual([
				{ direction: 'forward', serial: second.serial, transportId: second.transportId },
				{ direction: 'reverse', serial: second.serial, transportId: second.transportId }
			]);
			expect(mutationArgs).toEqual({
				serial: first.serial,
				transportId: first.transportId,
				hostPort: '8124',
				devicePort: '81'
			});

			mutation.resolve({ outcome, direction: 'forward', message: 'late original outcome' });
			await Promise.resolve();
			await Promise.resolve();
			expect(listCalls).toHaveLength(4);
			expect(screen.queryByText('late original outcome')).toBeNull();
			expect(screen.queryByText(/Showing the last successful snapshot/)).toBeNull();
			expect(screen.queryByText(/outcome is unconfirmed/i)).toBeNull();

			await emit('adb://port-mapping-invalidated', {
				serial: first.serial,
				transportId: first.transportId,
				direction: 'forward'
			});
			expect(listCalls).toHaveLength(4);
			await emit('adb://port-mapping-invalidated', {
				serial: second.serial,
				transportId: second.transportId,
				direction: 'forward'
			});
			await waitFor(() => expect(listCalls).toHaveLength(5));
			expect(listCalls[4]).toEqual({
				direction: 'forward',
				serial: second.serial,
				transportId: second.transportId
			});
			ipc.assertNoUnexpected();
		} finally {
			deviceState.dispose();
			serverState.dispose();
		}
	});
}

test('disconnect during inspection unmounts the selected view and fences delayed results', async () => {
	const initial = tracker(20, [first, second]);
	const pending: Array<{
		direction: 'forward' | 'reverse';
		serial: string;
		transportId: number;
		result: ReturnType<typeof deferred<PortMappingSnapshot>>;
	}> = [];
	const ipc = mockTauriIpc({
		...routeBase(initial),
		adb_list_forward_mappings: (raw) => {
			const args = raw as { serial: string; transportId: number };
			const result = deferred<PortMappingSnapshot>();
			pending.push({ direction: 'forward', ...args, result });
			return result.promise;
		},
		adb_list_reverse_mappings: (raw) => {
			const args = raw as { serial: string; transportId: number };
			const result = deferred<PortMappingSnapshot>();
			pending.push({ direction: 'reverse', ...args, result });
			return result.promise;
		}
	});

	try {
		await initializeAndSelect(first.serial, first.transportId!);
		const view = render(DeviceWorkspace);
		await fireEvent.click(screen.getByRole('tab', { name: 'Connectivity' }));
		await waitFor(() => expect(pending).toHaveLength(2));
		await emit('adb://tracker-snapshot', tracker(21, [second]));
		await waitFor(() => expect(deviceState.selectionLost).toBe(true));
		expect(deviceState.selectedDevice).toBeNull();
		expect(screen.getByText('Selected connection unavailable')).toBeTruthy();
		pending[0].result.resolve(mappings('forward', 'disconnected-old-data'));
		pending[1].result.reject(new Error('late obsolete inspection failure'));
		await Promise.resolve();
		await Promise.resolve();
		expect(screen.queryByText('disconnected-old-data → tcp:80')).toBeNull();
		expect(screen.queryByText('late obsolete inspection failure')).toBeNull();
		await emit('adb://port-mapping-invalidated', {
			serial: first.serial,
			transportId: first.transportId,
			direction: 'forward'
		});
		expect(pending).toHaveLength(2);
		view.unmount();
		ipc.assertNoUnexpected();
	} finally {
		deviceState.dispose();
		serverState.dispose();
	}
});

test('same serial and transport tuple after continuity loss requires fresh selection and inspection', async () => {
	const initial = tracker(30, [first]);
	const pending: Array<{
		direction: 'forward' | 'reverse';
		serial: string;
		transportId: number;
		result: ReturnType<typeof deferred<PortMappingSnapshot>>;
	}> = [];
	const ipc = mockTauriIpc({
		...routeBase(initial),
		adb_list_forward_mappings: (raw) => {
			const args = raw as { serial: string; transportId: number };
			const result = deferred<PortMappingSnapshot>();
			pending.push({ direction: 'forward', ...args, result });
			return result.promise;
		},
		adb_list_reverse_mappings: (raw) => {
			const args = raw as { serial: string; transportId: number };
			const result = deferred<PortMappingSnapshot>();
			pending.push({ direction: 'reverse', ...args, result });
			return result.promise;
		}
	});

	try {
		await initializeAndSelect(first.serial, first.transportId!);
		const view = render(DeviceWorkspace);
		await fireEvent.click(screen.getByRole('tab', { name: 'Connectivity' }));
		await waitFor(() => expect(pending).toHaveLength(2));
		const replacement = tracker(
			31,
			[first],
			'lifecycle-tracker-replaced',
			new Map([
				[first.serial, 'member-first-v2'],
				[second.serial, 'member-second-v1']
			])
		);
		await emit('adb://tracker-snapshot', replacement);
		await waitFor(() => expect(deviceState.selectionLost).toBe(true));
		expect(screen.getByText('Selected connection unavailable')).toBeTruthy();

		pending[0].result.resolve(mappings('forward', 'obsolete-incarnation-data'));
		pending[1].result.reject(new Error('obsolete incarnation error'));
		await Promise.resolve();
		await Promise.resolve();
		expect(screen.queryByText('obsolete-incarnation-data → tcp:80')).toBeNull();
		expect(screen.queryByText('obsolete incarnation error')).toBeNull();

		expect(deviceState.select(first.serial, first.transportId)).toBe(true);
		await waitFor(() => expect(screen.getByRole('tab', { name: 'Connectivity' })).toBeTruthy());
		await fireEvent.click(screen.getByRole('tab', { name: 'Connectivity' }));
		await waitFor(() => expect(pending).toHaveLength(4));
		await waitFor(() =>
			expect(screen.getByRole('tab', { name: 'Connectivity' }).getAttribute('aria-selected')).toBe(
				'true'
			)
		);
		expect(
			pending.slice(2).map(({ direction, serial, transportId }) => ({
				direction,
				serial,
				transportId
			}))
		).toEqual([
			{ direction: 'forward', serial: first.serial, transportId: first.transportId },
			{ direction: 'reverse', serial: first.serial, transportId: first.transportId }
		]);
		pending[2].result.resolve(mappings('forward', 'new-incarnation-data'));
		pending[3].result.resolve({ ...mappings('reverse'), mappings: [] });
		await waitFor(() => expect(screen.getByText('new-incarnation-data → tcp:80')).toBeTruthy());
		expect(screen.queryByText('obsolete-incarnation-data → tcp:80')).toBeNull();
		ipc.assertNoUnexpected();
		view.unmount();
	} finally {
		deviceState.dispose();
		serverState.dispose();
	}
});
