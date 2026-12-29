import { expect, test, vi } from 'vitest';
import {
	encodeInteractiveLine,
	INTERACTIVE_INPUT_MAX_PENDING_BYTES,
	InteractiveInputQueue
} from './terminalInteractive.policy.ts';

test('interactive line encoding preserves UTF-8 and appends one Enter carriage return', () => {
	expect(Array.from(encodeInteractiveLine('printf café') ?? [])).toEqual([
		...new TextEncoder().encode('printf café'),
		0x0d
	]);
});

test('interactive line encoding rejects control and multiline input and counts Enter in its byte limit', () => {
	for (const value of [
		'line\nnext',
		'line\rnext',
		'tab\there',
		'nul\u0000byte',
		'c1\u0085',
		'line\u2028next'
	])
		expect(encodeInteractiveLine(value)).toBeNull();
	expect(encodeInteractiveLine('a'.repeat(INTERACTIVE_INPUT_MAX_PENDING_BYTES - 1))).toHaveLength(
		INTERACTIVE_INPUT_MAX_PENDING_BYTES
	);
	expect(encodeInteractiveLine('a'.repeat(INTERACTIVE_INPUT_MAX_PENDING_BYTES))).toBeNull();
});

test('queue acceptance is local, serialized, and never retries an ambiguous send', async () => {
	let acceptFirst!: () => void;
	let calls = 0;
	const failures: string[] = [];
	const queue = new InteractiveInputQueue(
		() => {
			calls++;
			return new Promise<void>((resolve) => {
				if (calls === 1) acceptFirst = resolve;
				else throw new Error('uncertain transport failure');
			});
		},
		(message) => failures.push(message)
	);
	expect(queue.enqueue(encodeInteractiveLine('first')!)).toBe(true);
	expect(queue.enqueue(encodeInteractiveLine('second')!)).toBe(true);
	expect(calls).toBe(1);
	acceptFirst();
	await vi.waitFor(() => expect(calls).toBe(2));
	await vi.waitFor(() => expect(failures).toHaveLength(1));
	expect(calls).toBe(2);
	expect(queue.enqueue(encodeInteractiveLine('third')!)).toBe(false);
	queue.close();
});
