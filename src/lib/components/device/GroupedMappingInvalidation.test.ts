// @vitest-environment jsdom
import { emit } from '@tauri-apps/api/event';
import { render, waitFor } from '@testing-library/svelte';
import { afterEach, expect, test } from 'vitest';
import PortMappingInspection from './PortMappingInspection.svelte';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { devicePresentationState } from '#lib/state/devicePresentation.state.svelte.ts';
import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import { mockTauriIpc } from '../../../tests/frontend/tauriIpcMock.ts';
import type {
	AdbDevice,
	AdbServerSnapshot,
	MdnsDiscoveryResponse,
	PortMappingSnapshot,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';

const server: AdbServerSnapshot = {
	revision: 7,
	continuityId: 'group-map-server',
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
	serial: '192.0.2.51:39673',
	state: 'device',
	product: 'samsung',
	model: 'SM_A556B',
	device: null,
	transportId: 51,
	usb: null
};
const tls: AdbDevice = {
	serial: 'adb-A556B._adb-tls-connect._tcp',
	state: 'device',
	product: 'samsung',
	model: 'SM_A556B',
	device: null,
	transportId: 52,
	usb: null
};
const unrelated: AdbDevice = {
	serial: '192.0.2.99:41234',
	state: 'device',
	product: 'samsung',
	model: 'SM_A556B',
	device: null,
	transportId: 99,
	usb: null
};
const tracker: TrackerSnapshot = {
	revision: 17,
	continuityId: 'group-map-tracker',
	serverContinuityId: server.continuityId,
	serverEndpoint: server.status!.endpoint,
	deviceContinuity: [
		{ serial: direct.serial, transportId: 51, continuityId: 'direct-continuity' },
		{ serial: tls.serial, transportId: 52, continuityId: 'tls-continuity' },
		{ serial: unrelated.serial, transportId: 99, continuityId: 'unrelated-continuity' }
	],
	status: 'running',
	devices: [direct, tls, unrelated],
	initialized: true,
	error: null,
	retryInMs: null
};

function discovery(): MdnsDiscoveryResponse {
	const service = {
		id: 'group-map-service',
		instanceName: 'adb-A556B',
		serviceType: '_adb-tls-connect._tcp',
		advertisedEndpoint: direct.serial,
		endpoint: direct.serial,
		host: '192.0.2.51',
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
							transportId: 51,
							continuityId: 'direct-continuity',
							state: 'device',
							usability: 'usable'
						},
						{
							serial: tls.serial,
							transportId: 52,
							continuityId: 'tls-continuity',
							state: 'device',
							usability: 'usable'
						}
					]
				}
			}
		],
		evidence: {
			serverContinuityId: server.continuityId,
			serverEndpoint: server.status!.endpoint!,
			trackerContinuityId: tracker.continuityId,
			trackerRevision: tracker.revision,
			observedAtUnixMs: Date.now()
		}
	};
}

function empty(direction: 'forward' | 'reverse'): PortMappingSnapshot {
	return { direction, availability: 'available', mappings: [], skippedRows: 0 };
}

afterEach(() => {
	deviceState.dispose();
	serverState.dispose();
	mdnsState.dispose();
});

test('group membership never broadens exact mapping invalidation scope', async () => {
	const requests: Array<{ direction: 'forward' | 'reverse'; serial: string; transportId: number }> =
		[];
	const harness = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_listen: () => () => undefined,
		adb_tracker_snapshot: () => tracker,
		adb_mdns_discover: () => discovery(),
		adb_list_forward_mappings: (raw) => {
			requests.push({ direction: 'forward', ...(raw as { serial: string; transportId: number }) });
			return empty('forward');
		},
		adb_list_reverse_mappings: (raw) => {
			requests.push({ direction: 'reverse', ...(raw as { serial: string; transportId: number }) });
			return empty('reverse');
		}
	});

	try {
		await Promise.all([deviceState.initialize(), serverState.initialize()]);
		await mdnsState.refresh();
		expect(devicePresentationState.entries).toHaveLength(2);
		expect(devicePresentationState.entries[0]?.kind).toBe('group');
		const views = [direct, tls, unrelated].map((device) =>
			render(PortMappingInspection, { props: { device, active: true } })
		);
		await waitFor(() => expect(requests).toHaveLength(6));

		await emit('adb://port-mapping-invalidated', {
			serial: direct.serial,
			transportId: 51,
			direction: 'forward'
		});
		await waitFor(() => expect(requests).toHaveLength(7));
		expect(requests[6]).toEqual({ direction: 'forward', serial: direct.serial, transportId: 51 });
		await emit('adb://port-mapping-invalidated', {
			serial: direct.serial,
			transportId: 51,
			direction: 'reverse'
		});
		await waitFor(() => expect(requests).toHaveLength(8));
		expect(requests[7]).toEqual({ direction: 'reverse', serial: direct.serial, transportId: 51 });
		await emit('adb://port-mapping-invalidated', {
			serial: tls.serial,
			transportId: 52,
			direction: 'forward'
		});
		await waitFor(() => expect(requests).toHaveLength(9));
		expect(requests[8]).toEqual({ direction: 'forward', serial: tls.serial, transportId: 52 });
		await emit('adb://port-mapping-invalidated', {
			serial: unrelated.serial,
			transportId: 99,
			direction: 'reverse'
		});
		await waitFor(() => expect(requests).toHaveLength(10));
		expect(requests[9]).toEqual({
			direction: 'reverse',
			serial: unrelated.serial,
			transportId: 99
		});
		expect(requests.slice(6)).toHaveLength(4); // No group-wide refresh was introduced.
		for (const view of views) view.unmount();
		harness.assertNoUnexpected();
	} finally {
		deviceState.dispose();
		serverState.dispose();
		mdnsState.dispose();
	}
});
