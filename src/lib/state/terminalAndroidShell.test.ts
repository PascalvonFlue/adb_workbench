// @vitest-environment jsdom
import { expect, test } from 'vitest';
import { emit } from '@tauri-apps/api/event';
import { waitFor } from '@testing-library/svelte';
import { terminalState } from './terminal.state.svelte.ts';
import { registerInteractiveRenderer } from './terminalInteractiveRegistry.ts';
import { mockTauriIpc } from '../../tests/frontend/tauriIpcMock.ts';
import type {
	TerminalMetadataSnapshot,
	TerminalOutputEnvelope,
	TerminalSessionSnapshot
} from '#lib/types/terminal.types.ts';
function globalSession(): TerminalSessionSnapshot {
	return {
		id: '1',
		kind: 'globalAdbConsole',
		lifecycle: 'idle',
		latestExecution: null,
		deviceBinding: null
	};
}

test('Android shell binds the exact transport, activates after renderer readiness, routes bytes, input, resize and exit', async () => {
	const backendSessions: TerminalSessionSnapshot[] = [globalSession()];
	let channel: { onmessage: ((message: TerminalOutputEnvelope) => void) | null } | null = null;
	let activated = false;
	const writes: Uint8Array[] = [];
	const acks: string[] = [];
	const inputRequests: unknown[] = [];
	const resizeRequests: unknown[] = [];
	let revision = 0;
	const metadata = (): TerminalMetadataSnapshot => ({
		revision: String(++revision),
		sessions: structuredClone(backendSessions)
	});
	const harness = mockTauriIpc({
		adb_terminal_list_sessions: () => metadata(),
		adb_terminal_open_consumer: () => ({ consumerId: 'android-consumer', leaseMs: 60_000 }),
		adb_terminal_renew_consumer: () => undefined,
		adb_terminal_release_consumer: () => undefined,
		adb_terminal_create_android_shell_session: (raw) => {
			const args = raw as {
				request: { serial: string; transportId: number; rows: number; columns: number };
				output: typeof channel;
			};
			expect(args.request).toMatchObject({
				serial: 'SERIAL-X',
				transportId: 77,
				rows: 24,
				columns: 80
			});
			channel = args.output;
			backendSessions.push({
				id: '42',
				kind: 'interactiveAndroidShell',
				lifecycle: 'executing',
				latestExecution: {
					id: '84',
					cleanup: 'running',
					outcome: null,
					delivery: { state: 'pending' }
				},
				deviceBinding: { serial: 'SERIAL-X', transportId: 77, status: { state: 'valid' } }
			});
			return {
				consumerId: 'android-consumer',
				sessionId: '42',
				executionId: '84',
				firstSequence: '0'
			};
		},
		adb_terminal_activate_output: () => {
			activated = true;
		},
		adb_terminal_ack_output: (raw) => {
			acks.push((raw as { acknowledgement: { sequence: string } }).acknowledgement.sequence);
		},
		adb_terminal_write_input: (raw) => {
			inputRequests.push((raw as { request: unknown }).request);
			return { sequence: '1', acceptedBytes: 2 };
		},
		adb_terminal_resize: (raw) => {
			resizeRequests.push((raw as { request: unknown }).request);
			return 'queued';
		},
		adb_terminal_cancel_execution: () => true,
		adb_terminal_close_session: () => 'closed'
	});
	const unregister = registerInteractiveRenderer('42', {
		write: (bytes) => {
			writes.push(bytes.slice());
			return Promise.resolve();
		},
		focus: () => undefined
	});
	try {
		await terminalState.initialize();
		await waitFor(() => expect(terminalState.available).toBe(true));
		expect(await terminalState.createAndroidShellSession('SERIAL-X', 77)).toBe('42');
		expect(activated).toBe(true);
		await expect(terminalState.createAndroidShellSession('SERIAL-X', 77)).rejects.toThrow(
			'already open'
		);
		channel!.onmessage?.({
			consumerId: 'android-consumer',
			sessionId: '42',
			executionId: '84',
			sequence: '0',
			message: { kind: 'data', channel: 'terminal', bytes: [0xff, 0x1b, 0x00] }
		});
		await waitFor(() => expect(acks).toEqual(['0']));
		expect(Array.from(writes[0])).toEqual([0xff, 0x1b, 0x00]);
		await terminalState.sendInteractiveInput('42', '84', Uint8Array.from([0x61, 0xff]));
		await terminalState.resizeInteractive('42', '84', 31, 101);
		expect(inputRequests[0]).toMatchObject({
			sessionId: '42',
			executionId: '84',
			bytes: [0x61, 0xff]
		});
		expect(resizeRequests[0]).toMatchObject({
			sessionId: '42',
			executionId: '84',
			rows: 31,
			columns: 101
		});
		backendSessions[1].latestExecution = {
			id: '84',
			cleanup: 'completed',
			outcome: { remoteExitCode: 9 },
			delivery: { state: 'completed' }
		};
		await emit('adb://terminal-metadata', {
			revision: String(++revision),
			sessions: structuredClone(backendSessions)
		});
		channel!.onmessage?.({
			consumerId: 'android-consumer',
			sessionId: '42',
			executionId: '84',
			sequence: '1',
			message: {
				kind: 'finished',
				cleanup: 'completed',
				outcome: { remoteExitCode: 9 },
				delivery: { state: 'completed' }
			}
		});
		await waitFor(() => expect(terminalState.streams.size).toBe(0));
		expect(
			terminalState.sessions.find((session) => session.id === '42')?.latestExecution?.outcome
		).toEqual({ remoteExitCode: 9 });
	} finally {
		unregister();
		await terminalState.dispose();
		harness.assertNoUnexpected();
	}
});
