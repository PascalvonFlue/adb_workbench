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

test('late renderer acceptance after consumer replacement cannot acknowledge obsolete output', async () => {
	const backendSessions = [globalSession()];
	let revision = 0;
	let channel: { onmessage: ((message: TerminalOutputEnvelope) => void) | null } | null = null;
	let consumerNumber = 0;
	const acknowledged: unknown[] = [];
	const acceptance = deferred<void>();
	const metadata = (): TerminalMetadataSnapshot => ({
		revision: String(++revision),
		sessions: structuredClone(backendSessions)
	});
	const harness = mockTauriIpc({
		adb_terminal_list_sessions: () => metadata(),
		adb_terminal_open_consumer: () => ({
			consumerId: `consumer-${++consumerNumber}`,
			leaseMs: 60_000
		}),
		adb_terminal_renew_consumer: () => undefined,
		adb_terminal_release_consumer: () => undefined,
		adb_terminal_create_local_session: (raw) => {
			channel = (
				raw as { output: { onmessage: ((message: TerminalOutputEnvelope) => void) | null } }
			).output;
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
			return { consumerId: 'consumer-1', sessionId: '42', executionId: '84', firstSequence: '0' };
		},
		adb_terminal_activate_output: () => undefined,
		adb_terminal_ack_output: (raw) => {
			acknowledged.push(raw);
		},
		adb_terminal_cancel_execution: () => true,
		adb_terminal_close_session: () => 'closed'
	});
	const unregister = registerInteractiveRenderer('42', {
		write: () => acceptance.promise,
		focus: () => undefined
	});

	try {
		await terminalState.initialize();
		await terminalState.createLocalShellSession();
		channel!.onmessage?.({
			consumerId: 'consumer-1',
			sessionId: '42',
			executionId: '84',
			sequence: '0',
			message: { kind: 'data', channel: 'terminal', bytes: [65] }
		});
		await waitFor(() => expect(terminalState.streams.size).toBe(1));
		const pendingProcessing = terminalState.streams.get('84')!.processing;
		await terminalState.recoverConsumer();
		expect(terminalState.consumerId).toBe('consumer-2');
		acceptance.resolve();
		await pendingProcessing;
		// Recovery detached this stream and explicitly promises that its output will not be replayed.
		// A late renderer callback must therefore not send an acknowledgement for the old lease.
		expect(acknowledged).toHaveLength(0);
	} finally {
		unregister();
		await terminalState.dispose();
		harness.assertNoUnexpected();
	}
});
