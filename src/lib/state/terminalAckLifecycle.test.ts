// @vitest-environment jsdom
import { expect, test } from 'vitest';
import { waitFor } from '@testing-library/svelte';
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

test('replacement stream remains isolated from multiple late writes and disposal', async () => {
	const { terminalState } = await import('./terminal.state.svelte.ts');
	const sessions = [globalSession()];
	const channels = new Map<
		string,
		{
			consumerId: string;
			sessionId: string;
			channel: { onmessage: ((message: TerminalOutputEnvelope) => void) | null };
		}
	>();
	const writes: Array<{ sessionId: string; acceptance: ReturnType<typeof deferred<void>> }> = [];
	const acknowledgements: Array<{
		consumerId: string;
		sessionId: string;
		executionId: string;
		sequence: string;
	}> = [];
	const cancellations: Array<{ consumerId: string; sessionId: string; executionId: string }> = [];
	let revision = 0;
	let consumerNumber = 0;
	let sessionNumber = 42;
	let executionNumber = 84;
	const metadata = (): TerminalMetadataSnapshot => ({
		revision: String(++revision),
		sessions: structuredClone(sessions)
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
			const args = raw as {
				request: { consumerId: string };
				output: { onmessage: ((message: TerminalOutputEnvelope) => void) | null };
			};
			const sessionId = String(sessionNumber++);
			const executionId = String(executionNumber++);
			sessions.push({
				id: sessionId,
				kind: 'localInteractiveShell',
				lifecycle: 'executing',
				latestExecution: {
					id: executionId,
					cleanup: 'running',
					outcome: null,
					delivery: { state: 'pending' }
				},
				deviceBinding: null
			});
			channels.set(executionId, {
				consumerId: args.request.consumerId,
				sessionId,
				channel: args.output
			});
			return { consumerId: args.request.consumerId, sessionId, executionId, firstSequence: '0' };
		},
		adb_terminal_activate_output: () => undefined,
		adb_terminal_ack_output: (raw) => {
			acknowledgements.push(
				(raw as { acknowledgement: (typeof acknowledgements)[number] }).acknowledgement
			);
		},
		adb_terminal_cancel_execution: (raw) => {
			cancellations.push(raw as (typeof cancellations)[number]);
			return true;
		},
		adb_terminal_close_session: (raw) => {
			const sessionId = (raw as { sessionId: string }).sessionId;
			const index = sessions.findIndex((session) => session.id === sessionId);
			if (index >= 0) sessions.splice(index, 1);
			return 'closed';
		}
	});
	const unregister = ['42', '43', '44'].map((sessionId) =>
		registerInteractiveRenderer(sessionId, {
			write: () => {
				const acceptance = deferred<void>();
				writes.push({ sessionId, acceptance });
				return acceptance.promise;
			},
			focus: () => undefined
		})
	);

	try {
		await terminalState.initialize();
		await terminalState.createLocalShellSession();
		await terminalState.createLocalShellSession();
		for (const [executionId, stream] of channels) {
			stream.channel.onmessage?.({
				consumerId: stream.consumerId,
				sessionId: stream.sessionId,
				executionId,
				sequence: '0',
				message: { kind: 'data', channel: 'terminal', bytes: [65] }
			});
		}
		await waitFor(() => expect(writes).toHaveLength(2));
		const oldProcessing = ['84', '85'].map(
			(executionId) => terminalState.streams.get(executionId)!.processing
		);
		await terminalState.closeSession(
			terminalState.sessions.find((session) => session.id === '42')!
		);
		expect(terminalState.streams.has('84')).toBe(false);

		await terminalState.recoverConsumer();
		expect(terminalState.consumerId).toBe('consumer-2');
		await terminalState.createLocalShellSession();
		const replacement = channels.get('86')!;
		replacement.channel.onmessage?.({
			consumerId: replacement.consumerId,
			sessionId: replacement.sessionId,
			executionId: '86',
			sequence: '0',
			message: { kind: 'data', channel: 'terminal', bytes: [66] }
		});
		await waitFor(() => expect(writes).toHaveLength(3));
		expect(acknowledgements).toHaveLength(0);

		writes[0].acceptance.resolve();
		writes[1].acceptance.resolve();
		await Promise.all(oldProcessing);
		expect(acknowledgements).toHaveLength(0);
		expect(cancellations).toHaveLength(0);

		writes[2].acceptance.resolve();
		await waitFor(() => expect(acknowledgements).toHaveLength(1));
		expect(acknowledgements[0]).toEqual({
			consumerId: 'consumer-2',
			sessionId: '44',
			executionId: '86',
			sequence: '0'
		});
		const replacementProcessing = terminalState.streams.get('86')!.processing;
		replacement.channel.onmessage?.({
			consumerId: 'consumer-2',
			sessionId: '44',
			executionId: '86',
			sequence: '1',
			message: { kind: 'data', channel: 'terminal', bytes: [67] }
		});
		await waitFor(() => expect(writes).toHaveLength(4));
		const pendingAtDisposal = terminalState.streams.get('86')!.processing;
		await terminalState.dispose();
		writes[3].acceptance.resolve();
		await pendingAtDisposal;
		expect(acknowledgements).toHaveLength(1);
		expect(cancellations.some((item) => item.executionId === '86')).toBe(true);
		expect(
			cancellations.some((item) => item.executionId === '84' || item.executionId === '85')
		).toBe(false);
		await replacementProcessing;
	} finally {
		for (const unregisterRenderer of unregister) unregisterRenderer();
		await terminalState.dispose();
		harness.assertNoUnexpected();
	}
});
