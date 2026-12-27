// @vitest-environment jsdom
import { expect, test } from 'vitest';
import { emit } from '@tauri-apps/api/event';
import { terminalState } from './terminal.state.svelte.ts';
import { deferred, mockTauriIpc } from '../../tests/frontend/tauriIpcMock.ts';
import type {
	TerminalMetadataSnapshot,
	TerminalOutputEnvelope,
	TerminalOutputSubscription,
	TerminalSessionSnapshot
} from '#lib/types/terminal.types.ts';

function session(id: string): TerminalSessionSnapshot {
	return {
		id,
		kind: 'globalAdbConsole',
		lifecycle: 'idle',
		latestExecution: null,
		deviceBinding: null
	};
}

function output(
	consumerId: string,
	sessionId: string,
	executionId: string,
	sequence: number,
	bytes: number[]
): TerminalOutputEnvelope {
	return {
		consumerId,
		sessionId,
		executionId,
		sequence: String(sequence),
		message: { kind: 'data', channel: 'stdout', bytes }
	};
}

test('managed streams retain ordered split UTF-8 output across the backend delivery window', async () => {
	const sessions = [session('11'), session('12')];
	let revision = 0;
	let nextExecution = 70;
	const channels = new Map<
		string,
		{ sessionId: string; onmessage: ((message: TerminalOutputEnvelope) => void) | null }
	>();
	const acknowledged: Array<{
		consumerId: string;
		sessionId: string;
		executionId: string;
		sequence: string;
	}> = [];
	const sampleBytes = Array.from(new TextEncoder().encode('snowman ☃ music ♪\n'));
	const count = sampleBytes.length;
	const outputs = new Map<string, number[]>();
	const pressureAck = deferred<void>();
	let cancellationExecution: string | null = null;
	const cancellations: string[] = [];
	const metadata = (): TerminalMetadataSnapshot => ({
		revision: String(++revision),
		sessions: structuredClone(sessions)
	});
	const harness = mockTauriIpc({
		adb_terminal_list_sessions: () => metadata(),
		adb_terminal_open_consumer: () => ({ consumerId: 'consumer-a', leaseMs: 60_000 }),
		adb_terminal_renew_consumer: () => undefined,
		adb_terminal_release_consumer: () => undefined,
		adb_terminal_start_execution: (raw) => {
			const args = raw as {
				request: { sessionId: string };
				output: { onmessage: ((message: TerminalOutputEnvelope) => void) | null };
			};
			const executionId = String(nextExecution++);
			const target = sessions.find((item) => item.id === args.request.sessionId)!;
			target.lifecycle = 'executing';
			target.latestExecution = {
				id: executionId,
				cleanup: 'running',
				outcome: null,
				delivery: { state: 'pending' }
			};
			channels.set(executionId, { sessionId: target.id, onmessage: args.output.onmessage });
			outputs.set(executionId, sampleBytes);
			return {
				consumerId: 'consumer-a',
				sessionId: target.id,
				executionId,
				firstSequence: '0'
			} satisfies TerminalOutputSubscription;
		},
		adb_terminal_activate_output: () => undefined,
		adb_terminal_ack_output: (raw) => {
			const acknowledgement = (raw as { acknowledgement: (typeof acknowledged)[number] })
				.acknowledgement;
			acknowledged.push(acknowledgement);
			if (acknowledgement.executionId === cancellationExecution) return pressureAck.promise;
			const index = Number(acknowledgement.sequence) + 1;
			if (index < count) {
				const target = channels.get(acknowledgement.executionId)!;
				const bytes = outputs.get(acknowledgement.executionId)![
					index % outputs.get(acknowledgement.executionId)!.length
				];
				// Deliver synchronously from the ack route, before the previous invoke continuation resumes.
				target.onmessage?.(
					output('consumer-a', target.sessionId, acknowledgement.executionId, index, [bytes])
				);
			} else if (index === count) {
				const target = channels.get(acknowledgement.executionId)!;
				const current = sessions.find((item) => item.id === target.sessionId)!;
				current.lifecycle = 'idle';
				current.latestExecution = {
					id: acknowledgement.executionId,
					cleanup: 'completed',
					outcome: 'completed',
					delivery: { state: 'completed' }
				};
				target.onmessage?.({
					consumerId: 'consumer-a',
					sessionId: target.sessionId,
					executionId: acknowledgement.executionId,
					sequence: String(count),
					message: {
						kind: 'finished',
						cleanup: 'completed',
						outcome: 'completed',
						delivery: { state: 'completed' }
					}
				});
			}
		},
		adb_terminal_cancel_execution: (raw) => {
			cancellations.push((raw as { executionId: string }).executionId);
			return true;
		}
	});

	try {
		await terminalState.initialize();
		await Promise.all([
			terminalState.startExecution('11', 'echo one'),
			terminalState.startExecution('12', 'echo two')
		]);
		for (const [executionId, target] of channels) {
			target.onmessage?.(
				output('consumer-a', target.sessionId, executionId, 0, [outputs.get(executionId)![0]])
			);
		}
		// A burst longer than the backend's 16-message credit window is queued by production state.
		await viWaitFor(() => expect(acknowledged).toHaveLength(count * 2));
		await viWaitFor(() => expect(terminalState.streams.size).toBe(0));
		await emit('adb://terminal-metadata', {
			revision: String(++revision),
			sessions: structuredClone(sessions)
		});
		for (const [executionId, target] of channels) {
			const expected = new TextDecoder()
				.decode(Uint8Array.from(outputs.get(executionId)!))
				.replace(/\n$/, '');
			const text = terminalState
				.getOutputStore(target.sessionId)!
				.getLines()
				.flatMap((line) => line.segments)
				.filter((segment) => segment.channel === 'stdout')
				.map((segment) => segment.text)
				.join('');
			expect(text).toContain(expected);
		}
		expect(acknowledged.every((ack) => ack.consumerId === 'consumer-a')).toBe(true);
		expect(new Set(acknowledged.map((ack) => `${ack.executionId}:${ack.sequence}`)).size).toBe(
			count * 2
		);

		// Stop remains callable while production is waiting for an output acknowledgement.
		await terminalState.startExecution('11', 'echo cancellation under output pressure');
		cancellationExecution = [...channels.keys()].at(-1)!;
		const pressureChannel = channels.get(cancellationExecution)!;
		pressureChannel.onmessage?.(
			output('consumer-a', pressureChannel.sessionId, cancellationExecution, 0, [65])
		);
		await viWaitFor(() => expect(acknowledged).toHaveLength(count * 2 + 1));
		await terminalState.cancelExecution(terminalState.sessions.find((item) => item.id === '11')!);
		expect(cancellations).toContain(cancellationExecution);
		pressureAck.resolve();
	} finally {
		await terminalState.dispose();
		harness.assertNoUnexpected();
	}
});

async function viWaitFor(assertion: () => void) {
	const { waitFor } = await import('@testing-library/svelte');
	await waitFor(assertion);
}
