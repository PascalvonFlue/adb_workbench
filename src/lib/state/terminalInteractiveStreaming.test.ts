// @vitest-environment jsdom
import { expect, test } from 'vitest';
import { waitFor } from '@testing-library/svelte';
import { terminalState } from './terminal.state.svelte.ts';
import { registerInteractiveRenderer } from './terminalInteractiveRegistry.ts';
import { deferred, mockTauriIpc } from '../../tests/frontend/tauriIpcMock.ts';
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

test('interactive streaming waits for renderer acceptance and continues past the delivery window while hidden', async () => {
	const backendSessions = [globalSession()];
	let revision = 0;
	let channel: { onmessage: ((message: TerminalOutputEnvelope) => void) | null } | null = null;
	const writes: Array<{ bytes: Uint8Array; acceptance: ReturnType<typeof deferred<void>> }> = [];
	const acknowledgements: Array<{
		consumerId: string;
		sessionId: string;
		executionId: string;
		sequence: string;
	}> = [];
	const count = 20;
	const metadata = (): TerminalMetadataSnapshot => ({
		revision: String(++revision),
		sessions: structuredClone(backendSessions)
	});
	const harness = mockTauriIpc({
		adb_terminal_list_sessions: () => metadata(),
		adb_terminal_open_consumer: () => ({ consumerId: 'consumer-interactive', leaseMs: 60_000 }),
		adb_terminal_renew_consumer: () => undefined,
		adb_terminal_release_consumer: () => undefined,
		adb_terminal_create_local_session: (raw) => {
			const args = raw as {
				output: { onmessage: ((message: TerminalOutputEnvelope) => void) | null };
			};
			channel = args.output;
			backendSessions.push({
				id: '42',
				kind: 'localInteractiveShell',
				lifecycle: 'executing',
				latestExecution: {
					id: '84',
					cleanup: 'running',
					outcome: null,
					delivery: { state: 'pending' }
				},
				deviceBinding: null
			});
			return {
				consumerId: 'consumer-interactive',
				sessionId: '42',
				executionId: '84',
				firstSequence: '0'
			};
		},
		adb_terminal_activate_output: () => undefined,
		adb_terminal_ack_output: (raw) => {
			const ack = (raw as { acknowledgement: (typeof acknowledgements)[number] }).acknowledgement;
			acknowledgements.push(ack);
			const next = Number(ack.sequence) + 1;
			if (next < count)
				channel?.onmessage?.({
					consumerId: ack.consumerId,
					sessionId: ack.sessionId,
					executionId: ack.executionId,
					sequence: String(next),
					message: { kind: 'data', channel: 'terminal', bytes: [next, 0xff] }
				});
			else if (next === count)
				channel?.onmessage?.({
					consumerId: ack.consumerId,
					sessionId: ack.sessionId,
					executionId: ack.executionId,
					sequence: String(count),
					message: {
						kind: 'finished',
						cleanup: 'completed',
						outcome: 'completed',
						delivery: { state: 'completed' }
					}
				});
		},
		adb_terminal_cancel_execution: () => true,
		adb_terminal_close_session: () => 'closed'
	});
	const unregister = registerInteractiveRenderer('42', {
		write: (bytes) => {
			const acceptance = deferred<void>();
			writes.push({ bytes: bytes.slice(), acceptance });
			return acceptance.promise;
		},
		focus: () => undefined
	});

	try {
		await terminalState.initialize();
		expect(await terminalState.createLocalShellSession()).toBe('42');
		terminalState.selectSession('1'); // The local renderer remains a consumer while its tab is hidden.
		channel!.onmessage?.({
			consumerId: 'consumer-interactive',
			sessionId: '42',
			executionId: '84',
			sequence: '0',
			message: { kind: 'data', channel: 'terminal', bytes: [0xe2, 0x98, 0x83] }
		});
		for (let index = 0; index < count; index++) {
			await waitFor(() => expect(writes).toHaveLength(index + 1));
			expect(acknowledgements).toHaveLength(index);
			writes[index].acceptance.resolve();
			await waitFor(() => expect(acknowledgements).toHaveLength(index + 1));
		}
		await waitFor(() => expect(terminalState.streams.size).toBe(0));
		expect(writes[0].bytes).toEqual(Uint8Array.from([0xe2, 0x98, 0x83]));
		expect(writes.slice(1).map((entry) => Array.from(entry.bytes))).toEqual(
			Array.from({ length: count - 1 }, (_, index) => [index + 1, 0xff])
		);
		expect(acknowledgements.map((ack) => ack.sequence)).toEqual(
			Array.from({ length: count }, (_, index) => String(index))
		);
	} finally {
		unregister();
		await terminalState.dispose();
		harness.assertNoUnexpected();
	}
});
