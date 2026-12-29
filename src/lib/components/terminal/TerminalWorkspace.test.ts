// @vitest-environment jsdom
import { emit } from '@tauri-apps/api/event';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/svelte';
import { expect, test } from 'vitest';
import TerminalWorkspace from './TerminalWorkspace.svelte';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { devicePresentationState } from '#lib/state/devicePresentation.state.svelte.ts';
import { terminalState } from '#lib/state/terminal.state.svelte.ts';
import { deferred, mockTauriIpc } from '../../../tests/frontend/tauriIpcMock.ts';
import type {
	TerminalMetadataSnapshot,
	TerminalOutputEnvelope,
	TerminalOutputSubscription,
	TerminalSessionSnapshot
} from '#lib/types/terminal.types.ts';
import type { TrackerSnapshot } from '#lib/types/adb.types.ts';

function globalSession(id: string): TerminalSessionSnapshot {
	return {
		id,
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

function expectManagedOutputAboveBottomEntry() {
	const output = screen.getByRole('log', { name: 'Terminal output' });
	const sessionLayout = output.parentElement!;
	const form = sessionLayout.querySelector('form');
	expect(form).not.toBeNull();
	expect(output.compareDocumentPosition(form!) & Node.DOCUMENT_POSITION_FOLLOWING).not.toBe(0);
	expect(form!.parentElement).toBe(sessionLayout.lastElementChild);
	expect(sessionLayout.classList.contains('flex-1')).toBe(true);
	expect(sessionLayout.classList.contains('min-h-0')).toBe(true);
}

function tracker(revision: number, devices: TrackerSnapshot['devices']): TrackerSnapshot {
	return {
		revision,
		continuityId: '1',
		serverContinuityId: null,
		serverEndpoint: null,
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

test('production terminal initialization, designated sessions, rendering, binding safety and cleanup', async () => {
	const backendSessions: TerminalSessionSnapshot[] = [];
	const deferredDeviceCreations = new Map<string, ReturnType<typeof deferred<string>>>();
	const failedDeviceCreations = new Set<string>();
	const channelByExecution = new Map<
		string,
		{
			channel: { onmessage: ((message: TerminalOutputEnvelope) => void) | null };
			sessionId: string;
		}
	>();
	const startRequests: Array<{
		request: { consumerId: string; sessionId: string; command: string };
		executionId: string;
	}> = [];
	const acknowledgements: Array<{
		acknowledgement: { sequence: string; sessionId: string; executionId: string };
	}> = [];
	const createDeviceRequests: Array<{ serial: string; transportId: number }> = [];
	const errors: string[] = [];
	backendSessions.push(globalSession('5'));
	let metadataRevision = 0;
	let nextSessionId = 100;
	let nextExecutionId = 500;
	let globalCreateRequests = 0;
	let trackerSnapshot = tracker(1, []);
	let released = 0;

	const copySessions = () => backendSessions.map((session) => structuredClone(session));
	const listSessions = (): TerminalMetadataSnapshot => ({
		revision: String(++metadataRevision),
		sessions: copySessions()
	});
	const createDevice = (serial: string, transportId: number): Promise<string> => {
		createDeviceRequests.push({ serial, transportId });
		const key = `${serial}:${transportId}`;
		const delayed = deferredDeviceCreations.get(key);
		if (delayed) return delayed.promise;
		if (failedDeviceCreations.has(key))
			return Promise.reject(new Error('synthetic create failure'));
		const id = String(nextSessionId++);
		backendSessions.push(deviceSession(id, serial, transportId));
		return Promise.resolve(id);
	};
	const ipc = mockTauriIpc({
		adb_terminal_list_sessions: () => listSessions(),
		adb_terminal_create_global_session: () => {
			globalCreateRequests++;
			const id = String(nextSessionId++);
			backendSessions.push(globalSession(id));
			return id;
		},
		adb_terminal_create_device_session: (raw) => {
			const args = raw as { serial: string; transportId: number };
			return createDevice(args.serial, args.transportId);
		},
		adb_terminal_open_consumer: () => ({ consumerId: 'qa-consumer', leaseMs: 60_000 }),
		adb_terminal_release_consumer: () => {
			released++;
		},
		adb_terminal_renew_consumer: () => undefined,
		adb_terminal_local_shell_availability: () => ({ supported: false }),
		adb_terminal_start_execution: (raw) => {
			const args = raw as {
				request: { consumerId: string; sessionId: string; command: string };
				output: { onmessage: ((message: TerminalOutputEnvelope) => void) | null };
			};
			if (args.request.command === 'adb unsupported') {
				return Promise.reject(
					new Error(
						JSON.stringify({
							kind: 'manager',
							details: { kind: 'invalidCommand', details: { kind: 'unsupported' } }
						})
					)
				);
			}
			const executionId = String(nextExecutionId++);
			startRequests.push({ request: args.request, executionId });
			channelByExecution.set(executionId, {
				channel: args.output,
				sessionId: args.request.sessionId
			});
			const target = backendSessions.find((session) => session.id === args.request.sessionId);
			if (target) {
				target.lifecycle = 'executing';
				target.latestExecution = {
					id: executionId,
					cleanup: 'running',
					outcome: null,
					delivery: { state: 'pending' }
				};
			}
			return {
				consumerId: 'qa-consumer',
				sessionId: args.request.sessionId,
				executionId,
				firstSequence: '0'
			} satisfies TerminalOutputSubscription;
		},
		adb_terminal_activate_output: () => undefined,
		adb_terminal_ack_output: (raw) => {
			acknowledgements.push(raw as (typeof acknowledgements)[number]);
		},
		adb_terminal_cancel_execution: () => true,
		adb_tracker_listen: () => () => {},
		adb_tracker_snapshot: () => trackerSnapshot
	});

	const onWindowError = (event: ErrorEvent) => errors.push(event.message);
	window.addEventListener('error', onWindowError);
	const view = render(TerminalWorkspace, { props: { visible: true } });
	const sendMetadata = async (sessions = copySessions()) => {
		const payload = { revision: String(++metadataRevision), sessions };
		await emit('adb://terminal-metadata', payload);
		return payload;
	};
	const sendTracker = async (next: TrackerSnapshot) => {
		trackerSnapshot = next;
		await emit('adb://tracker-snapshot', next);
		terminalState.updateAutomaticSessions(next, true, devicePresentationState.entries);
	};
	const executeWithOutput = async (sessionId: string, command: string, output: string) => {
		const session = terminalState.sessions.find((item) => item.id === sessionId)!;
		if (session.deviceBinding) {
			await fireEvent.click(
				screen.getByRole('button', { name: new RegExp(session.deviceBinding.serial, 'i') })
			);
		} else terminalState.selectSession(sessionId);
		await fireEvent.input(screen.getByRole('textbox', { name: 'Command after adb' }), {
			target: { value: command }
		});
		await fireEvent.click(screen.getByRole('button', { name: 'Run' }));
		await waitFor(() => expect(startRequests.at(-1)?.request.sessionId).toBe(sessionId));
		const execution = startRequests.at(-1)!;
		const target = channelByExecution.get(execution.executionId)!;
		target.channel.onmessage?.({
			consumerId: 'qa-consumer',
			sessionId,
			executionId: execution.executionId,
			sequence: '0',
			message: {
				kind: 'data',
				channel: 'stdout',
				bytes: Array.from(new TextEncoder().encode(output))
			}
		});
		await waitFor(() =>
			expect(screen.getByRole('log', { name: 'Terminal output' }).textContent).toContain(
				output.trim()
			)
		);
		const store = terminalState.getOutputStore(sessionId)!;
		expect(acknowledgements.at(-1)?.acknowledgement).toMatchObject({
			sessionId,
			executionId: execution.executionId,
			sequence: '0'
		});
		target.channel.onmessage?.({
			consumerId: 'qa-consumer',
			sessionId,
			executionId: execution.executionId,
			sequence: '1',
			message: {
				kind: 'finished',
				cleanup: 'completed',
				outcome: 'completed',
				delivery: { state: 'completed' }
			}
		});
		await waitFor(() =>
			expect(screen.getByRole('log', { name: 'Terminal output' }).textContent).toContain(
				'Execution completed.'
			)
		);
		const backend = backendSessions.find((session) => session.id === sessionId)!;
		backend.lifecycle = 'idle';
		backend.latestExecution = {
			id: execution.executionId,
			cleanup: 'completed',
			outcome: 'completed',
			delivery: { state: 'completed' }
		};
		await sendMetadata();
		return store;
	};

	try {
		// Startup reuses an existing designated global session. Concurrent initialization shares one promise.
		await Promise.all([terminalState.initialize(), terminalState.initialize()]);
		// The application route owns this workspace synchronization effect.
		terminalState.syncWorkspaceSelection('global', null, null);
		expect(
			terminalState.sessions.filter((session) => session.kind === 'globalAdbConsole')
		).toHaveLength(1);
		expect(terminalState.selectedSession?.kind).toBe('globalAdbConsole');
		expect(terminalState.getOutputStore(terminalState.selectedSession!.id)).toBeTruthy();
		expect(globalCreateRequests).toBe(0);
		expect(startRequests).toHaveLength(0);
		const originalDesignatedId = terminalState.selectedSession!.id;
		terminalState.updateAutomaticSessions(tracker(1, []), true);
		expect(
			terminalState.sessions.filter((session) => session.kind === 'globalAdbConsole')
		).toHaveLength(1);
		// Removing it leaves no designated console, so the coordinator creates one while the workspace is mounted.
		backendSessions.splice(0, 1);
		await sendMetadata();
		await waitFor(() => expect(globalCreateRequests).toBe(1));
		await waitFor(() =>
			expect(
				terminalState.sessions.filter((session) => session.kind === 'globalAdbConsole')
			).toHaveLength(1)
		);
		const defaultId = terminalState.selectedSession!.id;
		expect(defaultId).not.toBe(originalDesignatedId);
		terminalState.updateAutomaticSessions(tracker(1, []), true);
		expect(globalCreateRequests).toBe(1);

		// Creating a session while the real workspace is mounted provisions its store before rendering.
		await fireEvent.click(screen.getByRole('button', { name: 'New Terminal' }));
		await screen.findByRole('button', { name: 'Create Console' });
		await fireEvent.click(screen.getByRole('button', { name: 'Create Console' }));
		await waitFor(() =>
			expect(
				terminalState.sessions.filter((session) => session.kind === 'globalAdbConsole')
			).toHaveLength(2)
		);
		const secondGlobalId = terminalState.selectedSession!.id;
		expect(secondGlobalId).not.toBe(defaultId);
		const secondStore = terminalState.getOutputStore(secondGlobalId);
		expect(secondStore).toBeTruthy();
		expect(screen.getByRole('log', { name: 'Terminal output' })).toBeTruthy();
		expectManagedOutputAboveBottomEntry();
		expect(errors).toEqual([]);
		expect(startRequests).toHaveLength(0);

		// Two same-model tracker devices retain separate serial/transport bindings and each get one designated session.
		const devices = [
			{
				serial: 'SERIAL-A',
				state: 'device',
				model: 'Pixel_8',
				transportId: 11,
				product: null,
				device: null,
				usb: null
			},
			{
				serial: 'SERIAL-B',
				state: 'device',
				model: 'Pixel_8',
				transportId: 12,
				product: null,
				device: null,
				usb: null
			},
			{
				serial: 'SERIAL-OFFLINE',
				state: 'offline',
				model: 'Pixel_8',
				transportId: 13,
				product: null,
				device: null,
				usb: null
			}
		];
		await deviceState.initialize();
		await sendTracker(tracker(2, devices));
		await waitFor(() =>
			expect(
				terminalState.sessions.filter((session) => session.kind === 'deviceAdbConsole')
			).toHaveLength(2)
		);
		expect(createDeviceRequests).toEqual([
			{ serial: 'SERIAL-A', transportId: 11 },
			{ serial: 'SERIAL-B', transportId: 12 }
		]);
		const sessionA = terminalState.sessions.find(
			(session) => session.deviceBinding?.serial === 'SERIAL-A'
		)!;
		const sessionB = terminalState.sessions.find(
			(session) => session.deviceBinding?.serial === 'SERIAL-B'
		)!;
		expect(sessionA.deviceBinding).toMatchObject({ serial: 'SERIAL-A', transportId: 11 });
		expect(sessionB.deviceBinding).toMatchObject({ serial: 'SERIAL-B', transportId: 12 });
		// Android shell creation is explicit and offers one exact transport for grouped peers.
		await fireEvent.click(screen.getByRole('button', { name: 'New Terminal' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Android Shell' }));
		const shellTransportSelect = screen.getByRole('combobox', { name: 'Available device' });
		const shellTransportOptions = Array.from(shellTransportSelect.querySelectorAll('option')).map(
			(option) => option.value
		);
		expect(shellTransportOptions).toContain(JSON.stringify(['SERIAL-A', 11]));
		expect(shellTransportOptions).toContain(JSON.stringify(['SERIAL-B', 12]));
		expect((shellTransportSelect as HTMLSelectElement).value).toBe('');
		await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
		expect(screen.getByRole('button', { name: /Pixel 8.*SERIAL-A/i })).toBeTruthy();
		expect(screen.getByRole('button', { name: /Pixel 8.*SERIAL-B/i })).toBeTruthy();
		terminalState.syncWorkspaceSelection('devices', 'SERIAL-A', 11);
		await waitFor(() => expect(terminalState.selectedSessionId).toBe(sessionA.id));
		expectManagedOutputAboveBottomEntry();
		terminalState.syncWorkspaceSelection('devices', 'SERIAL-B', 12);
		await waitFor(() => expect(terminalState.selectedSessionId).toBe(sessionB.id));
		terminalState.selectSession(defaultId);
		await sendTracker(
			tracker(
				3,
				devices.map((device) => ({ ...device, product: 'updated-product' }))
			)
		);
		expect(terminalState.selectedSessionId).toBe(defaultId);
		terminalState.syncWorkspaceSelection('devices', 'SERIAL-A', 11);
		await waitFor(() => expect(terminalState.selectedSessionId).toBe(sessionA.id));

		// Accepted output updates the mounted renderer while the backing store stays the same object.
		const stableStore = terminalState.getOutputStore(defaultId)!;
		const promptStore = await executeWithOutput(defaultId, 'devices', 'GLOBAL OUTPUT\n');
		expect(promptStore).toBe(stableStore);
		expect(screen.getByRole('log', { name: 'Terminal output' }).textContent).toContain(
			'$adb devices'
		);
		await executeWithOutput(sessionA.id, 'get-state', 'DEVICE A OUTPUT\n');
		await fireEvent.click(screen.getByRole('button', { name: /SERIAL-B/i }));
		await executeWithOutput(sessionB.id, 'get-state', 'DEVICE B OUTPUT\n');
		await fireEvent.click(screen.getByRole('button', { name: /SERIAL-A/i }));
		expect(screen.getByRole('log', { name: 'Terminal output' }).textContent).toContain(
			'DEVICE A OUTPUT'
		);
		await fireEvent.click(screen.getByRole('button', { name: /SERIAL-B/i }));
		expect(screen.getByRole('log', { name: 'Terminal output' }).textContent).toContain(
			'DEVICE B OUTPUT'
		);
		await fireEvent.click(screen.getByRole('button', { name: 'Clear output' }));
		await waitFor(() =>
			expect(screen.getByRole('log', { name: 'Terminal output' }).textContent).not.toContain(
				'DEVICE B OUTPUT'
			)
		);
		expect(
			terminalState
				.getOutputStore(defaultId)
				?.getRenderSnapshot()
				.map((line) => line.segments.map((segment) => segment.text).join(''))
				.join('\n')
		).toContain('GLOBAL OUTPUT');

		// A typed rejected command is echoed once in bounded output history, with no persistent alert duplication.
		terminalState.selectSession(defaultId);
		await fireEvent.input(screen.getByRole('textbox', { name: 'Command after adb' }), {
			target: { value: 'unsupported' }
		});
		await fireEvent.click(screen.getByRole('button', { name: 'Run' }));
		await screen.findByText('This ADB command is not supported by Workbench yet.');
		expect(
			within(screen.getByRole('log', { name: 'Terminal output' })).getAllByText(
				'This ADB command is not supported by Workbench yet.'
			)
		).toHaveLength(1);
		expect(screen.queryByRole('alert')).toBeNull();
		expect(terminalState.getHistory(defaultId)).toContain('adb unsupported');

		// A failing creation warning only persists for its current binding. A late success cannot retarget selection.
		failedDeviceCreations.add('FAILED-DEVICE:31');
		await sendTracker(
			tracker(4, [...devices, { ...devices[0], serial: 'FAILED-DEVICE', transportId: 31 }])
		);
		await screen.findByText(/A device terminal could not be created/);
		await sendTracker(tracker(5, devices));
		expect(screen.queryByText(/A device terminal could not be created/)).toBeNull();
		const lateFailure = deferred<string>();
		deferredDeviceCreations.set('LATE-FAILURE:32', lateFailure);
		await sendTracker(
			tracker(6, [...devices, { ...devices[0], serial: 'LATE-FAILURE', transportId: 32 }])
		);
		await waitFor(() =>
			expect(createDeviceRequests).toContainEqual({ serial: 'LATE-FAILURE', transportId: 32 })
		);
		await sendTracker(tracker(7, devices));
		lateFailure.reject(new Error('late synthetic failure'));
		await waitFor(() => expect(terminalState.autoDeviceCreationNotice).toBe(false));
		expect(screen.queryByText(/A device terminal could not be created/)).toBeNull();
		const late = deferred<string>();
		deferredDeviceCreations.set('LATE-DEVICE:33', late);
		await sendTracker(
			tracker(8, [...devices, { ...devices[0], serial: 'LATE-DEVICE', transportId: 33 }])
		);
		await waitFor(() =>
			expect(createDeviceRequests).toContainEqual({ serial: 'LATE-DEVICE', transportId: 33 })
		);
		await sendTracker(tracker(9, devices));
		terminalState.selectSession(sessionB.id);
		const lateId = String(nextSessionId++);
		backendSessions.push({
			...deviceSession(lateId, 'LATE-DEVICE', 33),
			deviceBinding: {
				serial: 'LATE-DEVICE',
				transportId: 33,
				status: { state: 'invalidated', reason: 'deviceRemoved' }
			}
		});
		late.resolve(lateId);
		await waitFor(() =>
			expect(terminalState.sessions.some((session) => session.id === lateId)).toBe(true)
		);
		expect(terminalState.selectedSessionId).toBe(sessionB.id);
		expect(terminalState.autoDeviceCreationNotice).toBe(false);
		await sendTracker(
			tracker(10, [...devices, { ...devices[0], serial: 'LATE-DEVICE', transportId: 34 }])
		);
		await waitFor(() =>
			expect(
				terminalState.sessions.some(
					(session) =>
						session.deviceBinding?.serial === 'LATE-DEVICE' &&
						session.deviceBinding.transportId === 34
				)
			).toBe(true)
		);
		expect(
			terminalState.sessions.find((session) => session.id === lateId)?.deviceBinding?.transportId
		).toBe(33);

		// Invalidation preserves retained bytes and disables execution without affecting the other device session.
		terminalState.selectSession(sessionA.id);
		await executeWithOutput(sessionA.id, 'get-state', 'RETAINED BEFORE INVALIDATION\n');
		const binding = sessionA.deviceBinding!;
		const invalidated = terminalState.sessions.map((session) =>
			session.id === sessionA.id
				? {
						...session,
						deviceBinding: {
							...binding,
							status: { state: 'invalidated' as const, reason: 'deviceRemoved' as const }
						}
					}
				: session
		);
		await sendMetadata(invalidated);
		await screen.findByText('Original device connection lost. Open a new terminal.');
		expect(screen.getByRole('log', { name: 'Terminal output' }).textContent).toContain(
			'RETAINED BEFORE INVALIDATION'
		);
		expect(
			screen.getByRole('textbox', { name: 'Command after adb' }).hasAttribute('disabled')
		).toBe(true);
		const startsBeforeInvalidRun = startRequests.length;
		expect(screen.getByRole('button', { name: 'Run' }).hasAttribute('disabled')).toBe(true);
		expect(startRequests).toHaveLength(startsBeforeInvalidRun);
		terminalState.syncWorkspaceSelection('devices', 'SERIAL-B', 12);
		await waitFor(() => expect(terminalState.selectedSessionId).toBe(sessionB.id));
		await executeWithOutput(sessionB.id, 'get-state', 'REPLACEMENT STILL WORKS\n');
		expect(screen.getByRole('log', { name: 'Terminal output' }).textContent).toContain(
			'REPLACEMENT STILL WORKS'
		);
	} finally {
		view.unmount();
		window.removeEventListener('error', onWindowError);
		await terminalState.dispose();
		deviceState.dispose();
	}

	const revisionAtDispose = terminalState.revision;
	const deviceRevisionAtDispose = deviceState.revision;
	await emit('adb://terminal-metadata', { revision: '999999', sessions: [] });
	await emit('adb://tracker-snapshot', tracker(999, []));
	expect(terminalState.revision).toBe(revisionAtDispose);
	expect(deviceState.revision).toBe(deviceRevisionAtDispose);
	expect(released).toBe(1);
	expect(errors).toEqual([]);
	expect(ipc.unexpectedCommands).toEqual([]);
});
