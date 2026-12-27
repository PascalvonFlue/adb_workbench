// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { afterEach, expect, test, vi } from 'vitest';
import TerminalWorkspace from './TerminalWorkspace.svelte';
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
import { presentationCandidateSignature } from '#lib/utils/presentationAcquisition.ts';
import { mockTauriIpc } from '../../../tests/frontend/tauriIpcMock.ts';

const server: AdbServerSnapshot = {
	revision: 1,
	continuityId: 'server-group-test',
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
	serial: '192.0.2.10:39673',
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
const independent: AdbDevice = {
	serial: 'adb-T510._adb-tls-connect._tcp',
	state: 'device',
	product: 'samsung',
	model: 'SM_T510',
	device: null,
	transportId: 7,
	usb: null
};

function tracker(): TrackerSnapshot {
	return {
		revision: 5,
		continuityId: 'tracker-group-test',
		serverContinuityId: server.continuityId,
		serverEndpoint: server.status!.endpoint,
		deviceContinuity: [direct, tls, independent].map((device, index) => ({
			serial: device.serial,
			transportId: device.transportId!,
			continuityId: `member-${index}`
		})),
		status: 'running',
		devices: [direct, independent, tls],
		initialized: true,
		error: null,
		retryInMs: null
	};
}

const currentTracker = tracker();

function groupResponse(): MdnsDiscoveryResponse {
	const service = {
		id: 'grouped-service',
		instanceName: 'adb-A556B',
		serviceType: '_adb-tls-connect._tcp',
		advertisedEndpoint: direct.serial,
		endpoint: direct.serial,
		host: '192.0.2.10',
		port: 39673,
		action: 'connect' as const
	};
	return {
		snapshot: {
			availability: 'available',
			services: [service],
			skippedRecords: 0
		},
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
							continuityId: 'member-0',
							state: 'device',
							usability: 'usable'
						},
						{
							serial: tls.serial,
							transportId: 9,
							continuityId: 'member-1',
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
			trackerContinuityId: currentTracker.continuityId,
			trackerRevision: currentTracker.revision,
			observedAtUnixMs: Date.now()
		}
	};
}

function contradictionResponse(): MdnsDiscoveryResponse {
	const response = groupResponse();
	response.correlations[0].result = {
		outcome: 'oneMatch',
		unavailableReason: null,
		matches: [
			{
				serial: tls.serial,
				transportId: 9,
				continuityId: 'member-1',
				state: 'device',
				usability: 'usable'
			}
		]
	};
	return response;
}

function globalSession(): TerminalSessionSnapshot {
	return {
		id: '1',
		kind: 'globalAdbConsole',
		lifecycle: 'idle',
		latestExecution: null,
		deviceBinding: null
	};
}

function deviceSession(id: string, serial: string, transportId: number): TerminalSessionSnapshot {
	return {
		id,
		kind: 'deviceAdbConsole',
		lifecycle: 'idle',
		latestExecution: null,
		deviceBinding: { serial, transportId, status: { state: 'valid' } }
	};
}

afterEach(() => {
	cleanup();
	mdnsState.dispose();
	deviceState.dispose();
	serverState.dispose();
	vi.restoreAllMocks();
});

test('waits for association settlement, creates one designated session per entry and keeps group alternatives exact', async () => {
	const sessions: TerminalSessionSnapshot[] = [
		globalSession(),
		deviceSession('19', independent.serial, independent.transportId!)
	];
	let revision = 0;
	let nextId = 20;
	const deviceCreates: Array<{ serial: string; transportId: number }> = [];
	let globalCreates = 0;
	let executionCreates = 0;
	const list = (): TerminalMetadataSnapshot => ({
		revision: String(++revision),
		sessions: structuredClone(sessions)
	});
	const discoveries = vi
		.fn()
		.mockResolvedValueOnce(groupResponse())
		.mockResolvedValueOnce(contradictionResponse())
		.mockResolvedValueOnce(groupResponse());
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_snapshot: () => currentTracker,
		adb_tracker_listen: () => () => {},
		adb_mdns_discover: discoveries,
		adb_terminal_list_sessions: () => list(),
		adb_terminal_open_consumer: () => ({ consumerId: 'terminal-group-consumer', leaseMs: 60_000 }),
		adb_terminal_release_consumer: () => undefined,
		adb_terminal_renew_consumer: () => undefined,
		adb_terminal_create_global_session: () => {
			globalCreates++;
			const id = String(nextId++);
			sessions.push({ ...globalSession(), id });
			return id;
		},
		adb_terminal_create_device_session: (raw) => {
			const target = raw as { serial: string; transportId: number };
			deviceCreates.push(target);
			const id = String(nextId++);
			sessions.push(deviceSession(id, target.serial, target.transportId));
			return id;
		},
		adb_terminal_local_shell_availability: () => ({ supported: false }),
		adb_terminal_start_execution: () => {
			executionCreates++;
			throw new Error('No execution is expected in this test.');
		}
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
		const pendingSettlement = mdnsState.observeAutomaticCandidate(signature);
		terminalState.updateAutomaticSessions(
			deviceState.snapshot,
			true,
			devicePresentationState.entries,
			signature,
			pendingSettlement,
			null,
			'devices'
		);
		const view = render(TerminalWorkspace, { props: { visible: true } });
		await terminalState.initialize();
		terminalState.syncWorkspaceSelection('global', null, null);
		expect(terminalState.sessions.some((session) => session.kind === 'globalAdbConsole')).toBe(
			true
		);
		expect(globalCreates).toBe(0);
		expect(deviceCreates).toHaveLength(0);
		expect(executionCreates).toBe(0);

		await mdnsState.refreshAutomatic(signature);
		expect(mdnsState.error).toBeNull();
		expect(mdnsState.presentationAssociations).toHaveLength(1);
		terminalState.updateAutomaticSessions(
			deviceState.snapshot,
			true,
			devicePresentationState.entries,
			signature,
			mdnsState.acquisitionSettlement,
			null,
			'devices'
		);
		await waitFor(() => expect(deviceCreates).toHaveLength(1));
		expect(deviceCreates).toEqual([{ serial: tls.serial, transportId: 9 }]);
		await waitFor(() =>
			expect(
				terminalState.sessions.filter((session) => session.kind === 'deviceAdbConsole')
			).toHaveLength(2)
		);
		expect(screen.getByRole('heading', { name: 'SM A556B' })).toBeTruthy();
		expect(screen.getByRole('button', { name: /SM A556B.*Wireless TLS.*adb-A556B/ })).toBeTruthy();
		expect(
			screen.getByRole('button', { name: /Create SM A556B terminal via TCP\/IP/ })
		).toBeTruthy();
		expect(screen.getByRole('button', { name: /SM T510.*Wireless TLS.*adb-T510/ })).toBeTruthy();
		expect(
			terminalState.sessions.filter((session) => session.kind === 'deviceAdbConsole')
		).toHaveLength(2);

		const createAlternative = screen.getByRole('button', {
			name: /Create SM A556B terminal via TCP\/IP/
		});
		await fireEvent.click(createAlternative);
		await waitFor(() => expect(deviceCreates).toHaveLength(2));
		expect(deviceCreates[1]).toEqual({ serial: direct.serial, transportId: 10 });
		const directSession = terminalState.sessions.find(
			(session) => session.deviceBinding?.serial === direct.serial
		)!;
		const retainedStore = terminalState.getOutputStore(directSession.id)!;
		terminalState.appendStatus(directSession.id, 'retained direct output');
		await fireEvent.click(
			screen.getByRole('button', { name: new RegExp(`SM A556B.*${direct.serial}`) })
		);
		await waitFor(() => expect(terminalState.selectedSessionId).toBe(directSession.id));
		expect(deviceCreates).toHaveLength(2);

		await mdnsState.refresh();
		terminalState.updateAutomaticSessions(
			deviceState.snapshot,
			true,
			devicePresentationState.entries,
			signature,
			mdnsState.acquisitionSettlement,
			null,
			'devices'
		);
		await waitFor(() => expect(screen.queryByRole('heading', { name: 'SM A556B' })).toBeNull());
		expect(
			terminalState.sessions.filter((session) => session.kind === 'deviceAdbConsole')
		).toHaveLength(3);
		expect(terminalState.selectedSessionId).toBe(directSession.id);
		expect(terminalState.getOutputStore(directSession.id)).toBe(retainedStore);
		expect(screen.getByRole('log', { name: 'Terminal output' }).textContent).toContain(
			'retained direct output'
		);

		await mdnsState.refresh();
		terminalState.updateAutomaticSessions(
			deviceState.snapshot,
			true,
			devicePresentationState.entries,
			signature,
			mdnsState.acquisitionSettlement,
			null,
			'devices'
		);
		await waitFor(() => expect(screen.getByRole('heading', { name: 'SM A556B' })).toBeTruthy());
		expect(deviceCreates).toHaveLength(2);
		expect(
			terminalState.sessions.filter((session) => session.kind === 'deviceAdbConsole')
		).toHaveLength(3);
		expect(terminalState.selectedSessionId).toBe(directSession.id);
		expect(terminalState.getOutputStore(directSession.id)).toBe(retainedStore);
		expect(executionCreates).toBe(0);
		ipc.assertNoUnexpected();
		view.unmount();
	} finally {
		await terminalState.dispose();
	}
});
