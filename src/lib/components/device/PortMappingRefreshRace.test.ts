// @vitest-environment jsdom
import { emit } from '@tauri-apps/api/event';
import { render, waitFor } from '@testing-library/svelte';
import { afterEach, expect, test } from 'vitest';
import PortMappingInspection from './PortMappingInspection.svelte';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import { deferred, mockTauriIpc } from '../../../tests/frontend/tauriIpcMock.ts';
import type {
	AdbDevice,
	AdbServerSnapshot,
	PortMappingSnapshot,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';

const first: AdbDevice = {
	serial: '192.0.2.41:40001',
	state: 'device',
	product: null,
	model: 'QA A',
	device: null,
	transportId: 41,
	usb: null
};
const second: AdbDevice = {
	serial: '192.0.2.42:40002',
	state: 'device',
	product: null,
	model: 'QA B',
	device: null,
	transportId: 42,
	usb: null
};
const server: AdbServerSnapshot = {
	revision: 3,
	continuityId: 'race-server',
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
const tracker: TrackerSnapshot = {
	revision: 12,
	continuityId: 'race-tracker',
	serverContinuityId: server.continuityId,
	serverEndpoint: server.status!.endpoint,
	deviceContinuity: [
		{ serial: first.serial, transportId: 41, continuityId: 'race-a' },
		{ serial: second.serial, transportId: 42, continuityId: 'race-b' }
	],
	status: 'running',
	devices: [first, second],
	initialized: true,
	error: null,
	retryInMs: null
};

function snapshot(direction: 'forward' | 'reverse', text: string): PortMappingSnapshot {
	return {
		direction,
		availability: 'available',
		mappings: [
			{
				id: text,
				direction,
				deviceSerial: first.serial,
				transportId: first.transportId,
				source: { raw: text, endpointType: 'tcp', tcpPort: 8100 },
				destination: { raw: 'tcp:80', endpointType: 'tcp', tcpPort: 80 }
			}
		],
		skippedRows: 0
	};
}

afterEach(() => {
	deviceState.dispose();
	serverState.dispose();
});

test('invalidation coalesces behind current per-direction inspection and stale results cannot win', async () => {
	const requests: Array<{
		direction: 'forward' | 'reverse';
		serial: string;
		transportId: number;
		result: ReturnType<typeof deferred<PortMappingSnapshot>>;
	}> = [];
	const harness = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_listen: () => () => undefined,
		adb_tracker_snapshot: () => tracker,
		adb_list_forward_mappings: (raw) => {
			const args = raw as { serial: string; transportId: number };
			const result = deferred<PortMappingSnapshot>();
			requests.push({ direction: 'forward', ...args, result });
			return result.promise;
		},
		adb_list_reverse_mappings: (raw) => {
			const args = raw as { serial: string; transportId: number };
			const result = deferred<PortMappingSnapshot>();
			requests.push({ direction: 'reverse', ...args, result });
			return result.promise;
		}
	});

	try {
		await Promise.all([deviceState.initialize(), serverState.initialize()]);
		const view = render(PortMappingInspection, { props: { device: first, active: true } });
		await waitFor(() => expect(requests).toHaveLength(2));
		await emit('adb://port-mapping-invalidated', {
			serial: first.serial,
			transportId: 41,
			direction: 'forward'
		});
		await emit('adb://port-mapping-invalidated', {
			serial: first.serial,
			transportId: 41,
			direction: 'forward'
		});
		await emit('adb://port-mapping-invalidated', {
			serial: first.serial,
			transportId: 41,
			direction: 'reverse'
		});
		expect(requests).toHaveLength(2); // Same-direction work remains single-flight while revisions mark follow-up work.

		requests[0].result.resolve(snapshot('forward', 'stale-forward'));
		requests[1].result.resolve(snapshot('reverse', 'stale-reverse'));
		await waitFor(() => expect(requests).toHaveLength(4));
		expect(
			requests
				.slice(2)
				.map(({ direction, serial, transportId }) => ({ direction, serial, transportId }))
		).toEqual([
			{ direction: 'forward', serial: first.serial, transportId: 41 },
			{ direction: 'reverse', serial: first.serial, transportId: 41 }
		]);

		await emit('adb://port-mapping-invalidated', {
			serial: first.serial,
			transportId: 41,
			direction: 'forward'
		});
		requests[2].result.resolve(snapshot('forward', 'intermediate-forward'));
		requests[3].result.resolve(snapshot('reverse', 'current-reverse'));
		await waitFor(() => expect(requests).toHaveLength(5));
		expect(requests[4]).toMatchObject({
			direction: 'forward',
			serial: first.serial,
			transportId: 41
		});
		requests[4].result.resolve(snapshot('forward', 'latest-forward'));
		await waitFor(() => expect(view.getByText('latest-forward → tcp:80')).toBeTruthy());
		expect(view.queryByText('stale-forward → tcp:80')).toBeNull();
		expect(view.queryByText('intermediate-forward → tcp:80')).toBeNull();
		expect(view.getByText('current-reverse → tcp:80')).toBeTruthy();
		expect(requests.filter((item) => item.direction === 'reverse')).toHaveLength(2);

		view.unmount();
		await emit('adb://port-mapping-invalidated', {
			serial: first.serial,
			transportId: 41,
			direction: 'forward'
		});
		expect(requests).toHaveLength(5);
		harness.assertNoUnexpected();
	} finally {
		deviceState.dispose();
		serverState.dispose();
	}
});
