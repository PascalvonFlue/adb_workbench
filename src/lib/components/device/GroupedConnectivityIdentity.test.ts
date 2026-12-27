// @vitest-environment jsdom
import { cleanup, render, waitFor } from '@testing-library/svelte';
import { afterEach, expect, test, vi } from 'vitest';
import DeviceConnectivity from './DeviceConnectivity.svelte';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { devicePresentationState } from '#lib/state/devicePresentation.state.svelte.ts';
import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import type {
	AdbDevice,
	AdbServerSnapshot,
	MdnsDiscoveryResponse,
	PortMappingSnapshot,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';
import { mockTauriIpc } from '../../../tests/frontend/tauriIpcMock.ts';

const server: AdbServerSnapshot = {
	revision: 1,
	continuityId: 'server-connectivity-identity',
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
	serial: '192.0.2.20:39673',
	state: 'device',
	product: 'samsung',
	model: 'SM_A556B',
	device: null,
	transportId: 10,
	usb: null
};
const tls: AdbDevice = {
	serial: 'adb-A556B._adb-tls-connect._tcp',
	state: 'device',
	product: 'samsung',
	model: 'SM_A556B',
	device: null,
	transportId: 9,
	usb: null
};
const tracker: TrackerSnapshot = {
	revision: 5,
	continuityId: 'tracker-connectivity-identity',
	serverContinuityId: server.continuityId,
	serverEndpoint: server.status!.endpoint,
	deviceContinuity: [
		{ serial: direct.serial, transportId: 10, continuityId: 'direct-member' },
		{ serial: tls.serial, transportId: 9, continuityId: 'tls-member' }
	],
	status: 'running',
	devices: [direct, tls],
	initialized: true,
	error: null,
	retryInMs: null
};

function response(): MdnsDiscoveryResponse {
	const service = {
		id: 'identity-service',
		instanceName: 'adb-A556B',
		serviceType: '_adb-tls-connect._tcp',
		advertisedEndpoint: direct.serial,
		endpoint: direct.serial,
		host: '192.0.2.20',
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
							transportId: 10,
							continuityId: 'direct-member',
							state: 'device',
							usability: 'usable'
						},
						{
							serial: tls.serial,
							transportId: 9,
							continuityId: 'tls-member',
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

afterEach(() => {
	cleanup();
	mdnsState.dispose();
	deviceState.dispose();
	serverState.dispose();
	vi.restoreAllMocks();
});

test('a selected member of a verified group keeps mapping inspection scoped to its exact transport', async () => {
	const inspected: Array<{ command: string; serial: string; transportId: number }> = [];
	const mappingSnapshot = (direction: 'forward' | 'reverse'): PortMappingSnapshot => ({
		direction,
		availability: 'available',
		mappings: [],
		skippedRows: 0
	});
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_snapshot: () => tracker,
		adb_tracker_listen: () => () => {},
		adb_mdns_discover: () => response(),
		adb_list_forward_mappings: (raw) => {
			const args = raw as { serial: string; transportId: number };
			inspected.push({ command: 'forward', ...args });
			return mappingSnapshot('forward');
		},
		adb_list_reverse_mappings: (raw) => {
			const args = raw as { serial: string; transportId: number };
			inspected.push({ command: 'reverse', ...args });
			return mappingSnapshot('reverse');
		}
	});

	try {
		await Promise.all([serverState.initialize(), deviceState.initialize()]);
		deviceState.select(tls.serial, tls.transportId);
		await mdnsState.refresh();
		expect(devicePresentationState.entries).toHaveLength(1);
		expect(devicePresentationState.entries[0]?.kind).toBe('group');
		const selected = deviceState.selectedDevice;
		expect(selected?.serial).toBe(tls.serial);
		render(DeviceConnectivity, { props: { device: selected!, active: true } });

		await waitFor(() => expect(inspected).toHaveLength(2));
		expect(inspected).toEqual(
			expect.arrayContaining([
				{ command: 'forward', serial: tls.serial, transportId: 9 },
				{ command: 'reverse', serial: tls.serial, transportId: 9 }
			])
		);
		expect(inspected).not.toContainEqual({
			command: 'forward',
			serial: direct.serial,
			transportId: 10
		});
		ipc.assertNoUnexpected();
	} finally {
		deviceState.dispose();
		serverState.dispose();
		mdnsState.dispose();
	}
});
