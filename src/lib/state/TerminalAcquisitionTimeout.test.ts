// @vitest-environment jsdom
import { emit } from '@tauri-apps/api/event';
import { afterEach, expect, test, vi } from 'vitest';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { devicePresentationState } from '#lib/state/devicePresentation.state.svelte.ts';
import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import { terminalState } from '#lib/state/terminal.state.svelte.ts';
import type {
	AdbDevice,
	AdbServerSnapshot,
	MdnsDiscoveryResponse,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';
import type {
	TerminalMetadataSnapshot,
	TerminalSessionSnapshot
} from '#lib/types/terminal.types.ts';
import { deferred, mockTauriIpc } from '../../tests/frontend/tauriIpcMock.ts';
import { presentationCandidateSignature } from '#lib/utils/presentationAcquisition.ts';

const server: AdbServerSnapshot = {
	revision: 1,
	continuityId: 'server-timeout-test',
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
	serial: '192.0.2.21:5555',
	state: 'device',
	product: null,
	model: 'Tablet',
	device: null,
	transportId: 21,
	usb: null
};
const tls: AdbDevice = {
	serial: 'adb-TLS._adb-tls-connect._tcp',
	state: 'device',
	product: null,
	model: 'Tablet',
	device: null,
	transportId: 22,
	usb: null
};
const usb: AdbDevice = {
	serial: 'USB-DEVICE',
	state: 'device',
	product: null,
	model: 'USB Device',
	device: null,
	transportId: 23,
	usb: 'USB'
};

function tracker(revision = 1, devices: AdbDevice[] = [direct, tls, usb]): TrackerSnapshot {
	return {
		revision,
		continuityId: 'tracker-timeout-test',
		serverContinuityId: server.continuityId,
		serverEndpoint: server.status!.endpoint,
		deviceContinuity: devices.map((device, index) => ({
			serial: device.serial,
			transportId: device.transportId!,
			continuityId: `timeout-member-${index}`
		})),
		status: 'running',
		devices,
		initialized: true,
		error: null,
		retryInMs: null
	};
}

function session(
	id: string,
	kind: 'globalAdbConsole' | 'deviceAdbConsole',
	device?: AdbDevice
): TerminalSessionSnapshot {
	return {
		id,
		kind,
		lifecycle: 'idle',
		latestExecution: null,
		deviceBinding:
			kind === 'deviceAdbConsole' && device
				? { serial: device.serial, transportId: device.transportId!, status: { state: 'valid' } }
				: null
	};
}

afterEach(async () => {
	await terminalState.dispose();
	mdnsState.dispose();
	deviceState.dispose();
	serverState.dispose();
	vi.useRealTimers();
	vi.restoreAllMocks();
});

test('keeps Global ADB and noncandidate terminals available and releases correlated candidates at one fixed deadline', async () => {
	vi.useFakeTimers();
	const discovery = deferred<MdnsDiscoveryResponse>();
	const sessions: TerminalSessionSnapshot[] = [];
	let nextId = 50;
	const globalCreates: string[] = [];
	const deviceCreates: Array<{ serial: string; transportId: number }> = [];
	let metadataRevision = 0;
	const list = (): TerminalMetadataSnapshot => ({
		revision: String(++metadataRevision),
		sessions: structuredClone(sessions)
	});
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_snapshot: () => tracker(),
		adb_tracker_listen: () => () => {},
		adb_mdns_discover: () => discovery.promise,
		adb_terminal_list_sessions: () => list(),
		adb_terminal_open_consumer: () => ({ consumerId: 'timeout-consumer', leaseMs: 60_000 }),
		adb_terminal_release_consumer: () => undefined,
		adb_terminal_renew_consumer: () => undefined,
		adb_terminal_create_global_session: () => {
			const id = String(nextId++);
			globalCreates.push(id);
			sessions.push(session(id, 'globalAdbConsole'));
			return id;
		},
		adb_terminal_create_device_session: (raw) => {
			const target = raw as { serial: string; transportId: number };
			deviceCreates.push(target);
			const device = [direct, tls, usb].find(
				(item) => item.serial === target.serial && item.transportId === target.transportId
			)!;
			const id = String(nextId++);
			sessions.push(session(id, 'deviceAdbConsole', device));
			return id;
		},
		adb_terminal_local_shell_availability: () => ({ supported: false })
	});

	try {
		await Promise.all([serverState.initialize(), deviceState.initialize()]);
		const signature = presentationCandidateSignature({
			server: serverState.snapshot,
			serverReady: serverState.initialized,
			serverStale: serverState.stale,
			tracker: deviceState.snapshot,
			trackerReady: deviceState.ready,
			trackerStale: deviceState.stale
		});
		expect(signature).not.toBeNull();
		mdnsState.observeAutomaticCandidate(signature);
		const pendingRefresh = mdnsState.refreshAutomatic(signature);
		expect(deviceState.select(direct.serial, direct.transportId)).toBe(true);
		terminalState.updateAutomaticSessions(
			deviceState.snapshot,
			true,
			devicePresentationState.entries,
			signature,
			mdnsState.acquisitionSettlement,
			deviceState.selectedIdentity,
			'devices'
		);
		await terminalState.initialize();
		terminalState.syncWorkspaceSelection('devices', direct.serial, direct.transportId);
		expect(globalCreates).toHaveLength(1);
		expect(deviceCreates).toEqual(
			expect.arrayContaining([
				{ serial: usb.serial, transportId: 23 },
				{ serial: direct.serial, transportId: 21 }
			])
		);
		expect(deviceCreates).toHaveLength(2);

		await vi.advanceTimersByTimeAsync(1_000);
		const metadataOnly = tracker(2, [{ ...direct, model: 'Updated metadata' }, tls, usb]);
		await emit('adb://tracker-snapshot', metadataOnly);
		terminalState.updateAutomaticSessions(
			deviceState.snapshot,
			true,
			devicePresentationState.entries,
			signature,
			mdnsState.acquisitionSettlement,
			deviceState.selectedIdentity,
			'devices'
		);
		await vi.advanceTimersByTimeAsync(500);
		await vi.waitFor(() => expect(deviceCreates).toHaveLength(3));
		expect(deviceCreates).toEqual(
			expect.arrayContaining([
				{ serial: direct.serial, transportId: 21 },
				{ serial: tls.serial, transportId: 22 },
				{ serial: usb.serial, transportId: 23 }
			])
		);
		expect(terminalState.sessions.filter((item) => item.kind === 'globalAdbConsole')).toHaveLength(
			1
		);
		expect(terminalState.sessions.filter((item) => item.kind === 'deviceAdbConsole')).toHaveLength(
			3
		);
		expect(mdnsState.acquisitionSettlement.state).toBe('pending');

		discovery.resolve({
			snapshot: { availability: 'unsupported', services: [], skippedRecords: 0 },
			correlations: [],
			evidence: null
		});
		await pendingRefresh;
		expect(mdnsState.acquisitionSettlement.state).toBe('failedOrUnavailable');
		ipc.assertNoUnexpected();
	} finally {
		await terminalState.dispose();
		vi.useRealTimers();
	}
});
