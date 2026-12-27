import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import {
	clampTerminalSize,
	activateAfterRendererReady,
	encodeInteractiveBinary,
	encodeInteractiveText,
	InteractiveInputQueue,
	INTERACTIVE_INPUT_MAX_PENDING_BYTES,
	INTERACTIVE_INPUT_MAX_REQUEST,
	INTERACTIVE_INPUT_MAX_PENDING_ITEMS,
	writeThenAcknowledge
} from '../src/lib/state/terminalInteractive.policy.ts';

const tick = () => new Promise<void>((resolveTick) => setTimeout(resolveTick, 0));

async function waitFor(predicate: () => boolean) {
	for (let i = 0; i < 100 && !predicate(); i++) await tick();
	assert.ok(predicate(), 'bounded synthetic operation should settle');
}

assert.deepEqual(clampTerminalSize(0, 500), { rows: 1, columns: 240 });
assert.deepEqual(clampTerminalSize(240, 0), { rows: 200, columns: 1 });
assert.deepEqual(encodeInteractiveText('é😀'), new TextEncoder().encode('é😀'));
assert.equal(encodeInteractiveText('é'.repeat(32_769)), null);
assert.deepEqual(encodeInteractiveBinary(String.fromCharCode(0, 255)), Uint8Array.of(0, 255));
assert.equal(encodeInteractiveBinary('a'.repeat(65_537)), null);

const activationOrder: string[] = [];
let markRendererReady!: () => void;
const rendererReady = new Promise<object>(
	(resolveRenderer) => (markRendererReady = () => resolveRenderer({ ready: true }))
);
const activation = activateAfterRendererReady(
	() => {
		activationOrder.push('waiting-for-renderer');
		return rendererReady;
	},
	() => {
		activationOrder.push('output-activated');
		return Promise.resolve();
	}
);
activationOrder.push('creation-response-owned');
await tick();
assert.deepEqual(activationOrder, ['waiting-for-renderer', 'creation-response-owned']);
markRendererReady();
assert.deepEqual(await activation, { ready: true });
assert.deepEqual(activationOrder, [
	'waiting-for-renderer',
	'creation-response-owned',
	'output-activated'
]);

// Large paste acceptance is all-or-nothing and splits into ordered backend-sized requests.
const sent: number[][] = [];
const pasteErrors: string[] = [];
let releaseFirst!: () => void;
const firstGate = new Promise<void>((resolveGate) => (releaseFirst = resolveGate));
const pasteQueue = new InteractiveInputQueue(
	async (bytes) => {
		sent.push(Array.from(bytes));
		if (sent.length === 1) await firstGate;
	},
	(message) => pasteErrors.push(message)
);
const paste = Uint8Array.from({ length: 32_769 }, (_, i) => i & 0xff);
assert.equal(pasteQueue.enqueue(paste), true);
assert.equal(pasteQueue.pendingBytes, paste.byteLength);
assert.equal(pasteQueue.pendingItems, 3);
assert.equal(pasteQueue.enqueue(Uint8Array.of(1)), true);
assert.equal(pasteQueue.enqueue(new Uint8Array(INTERACTIVE_INPUT_MAX_PENDING_BYTES)), false);
assert.equal(pasteErrors.length, 1);
await waitFor(() => sent.length === 1);
releaseFirst();
await waitFor(() => pasteQueue.pendingBytes === 0);
assert.deepEqual(
	sent.map((chunk) => chunk.length),
	[16_384, 16_384, 1, 1]
);
assert.ok(sent.every((chunk) => chunk.length <= INTERACTIVE_INPUT_MAX_REQUEST));
assert.deepEqual(
	sent.flatMap((chunk) => chunk),
	[...paste, 1]
);
pasteQueue.close();

// Queue capacity includes the in-flight write and independently bounds item metadata.
let unblock!: () => void;
const blockedWrite = new Promise<void>((resolveBlocked) => (unblock = resolveBlocked));
const saturated = new InteractiveInputQueue(
	() => blockedWrite,
	() => {}
);
assert.equal(saturated.enqueue(new Uint8Array(INTERACTIVE_INPUT_MAX_PENDING_BYTES)), true);
assert.equal(saturated.pendingItems, 4);
assert.equal(saturated.pendingBytes, INTERACTIVE_INPUT_MAX_PENDING_BYTES);
assert.equal(saturated.enqueue(Uint8Array.of(7)), false);
saturated.close();
unblock();
assert.ok(INTERACTIVE_INPUT_MAX_PENDING_ITEMS >= saturated.pendingItems);

let releaseItems!: () => void;
const itemGate = new Promise<void>((resolveItems) => (releaseItems = resolveItems));
const itemBounded = new InteractiveInputQueue(
	() => itemGate,
	() => {}
);
for (let i = 0; i < INTERACTIVE_INPUT_MAX_PENDING_ITEMS; i++)
	assert.equal(itemBounded.enqueue(Uint8Array.of(i & 0xff)), true);
assert.equal(itemBounded.pendingItems, INTERACTIVE_INPUT_MAX_PENDING_ITEMS);
assert.equal(itemBounded.enqueue(Uint8Array.of(0)), false);
itemBounded.close();
releaseItems();

// Explicit backend backpressure retries the head before later input; ambiguous failure does not retry.
const pressureOrder: number[] = [];
let firstAttempt = true;
const pressured = new InteractiveInputQueue(
	(bytes) => {
		pressureOrder.push(bytes[0]);
		if (firstAttempt) {
			firstAttempt = false;
			return Promise.reject(new Error('manager inputBackpressure'));
		}
		return Promise.resolve();
	},
	(message) => assert.fail(message),
	[0]
);
pressured.enqueue(Uint8Array.of(11));
pressured.enqueue(Uint8Array.of(12));
await waitFor(() => pressured.pendingBytes === 0);
assert.deepEqual(pressureOrder, [11, 11, 12]);
pressured.close();

const failures: string[] = [];
const ambiguousCalls: number[] = [];
const ambiguous = new InteractiveInputQueue(
	(bytes) => {
		ambiguousCalls.push(bytes[0]);
		return Promise.reject(new Error('transport response lost'));
	},
	(message) => failures.push(message),
	[0, 0]
);
assert.equal(ambiguous.enqueue(Uint8Array.of(21, 22)), true);
await waitFor(() => failures.length === 1);
assert.deepEqual(ambiguousCalls, [21]);
assert.equal(ambiguous.enqueue(Uint8Array.of(23)), false);
ambiguous.close();

// IPC credit remains held until xterm's write callback has completed processing.
let finishWrite!: () => void;
const writeGate = new Promise<void>((resolveWrite) => (finishWrite = resolveWrite));
const order: string[] = [];
const acknowledgement = writeThenAcknowledge(
	Uint8Array.of(0, 0xff, 0x1b),
	async (bytes) => {
		order.push(`write:${bytes.join(',')}`);
		await writeGate;
		order.push('write-complete');
	},
	() => {
		order.push('ack');
		return Promise.resolve();
	}
);
await tick();
assert.deepEqual(order, ['write:0,255,27']);
finishWrite();
await acknowledgement;
assert.deepEqual(order, ['write:0,255,27', 'write-complete', 'ack']);
await assert.rejects(
	writeThenAcknowledge(
		Uint8Array.of(1),
		() => {
			return Promise.reject(new Error('renderer failed'));
		},
		() => {
			assert.fail('failed renderer write must not be acknowledged');
			return Promise.resolve();
		}
	)
);

// Exercise the actual Vite production-bundled xterm module, including the reported DCS requestMode path.
const chunksDir = resolve('.svelte-kit/output/client/_app/immutable/chunks');
const bundleName = readdirSync(chunksDir).find((name) => {
	if (!name.endsWith('.js')) return false;
	const source = readFileSync(resolve(chunksDir, name), 'utf8');
	return source.includes('requestMode(') && /export\{[^}]*Terminal\};?$/.test(source.slice(-180));
});
assert.ok(
	bundleName,
	'production build must contain the bundled xterm Terminal class; run npm run build first'
);
const bundled = (await import(pathToFileURL(resolve(chunksDir, bundleName)).href)) as {
	Terminal: typeof import('@xterm/xterm').Terminal;
};
assert.equal(typeof bundled.Terminal, 'function');
const terminal = new bundled.Terminal({
	cols: 80,
	rows: 24,
	allowProposedApi: true,
	windowOptions: {}
});
const handledOsc: number[] = [];
let titleChanges = 0;
terminal.onTitleChange(() => titleChanges++);
for (const id of [0, 1, 2, 8, 52]) {
	terminal.parser.registerOscHandler(id, () => {
		handledOsc.push(id);
		return true;
	});
}
async function writeTerminal(bytes: string) {
	await new Promise<void>((resolveWrite, reject) => {
		const timeout = setTimeout(
			() => reject(new Error('production xterm parser callback timed out')),
			2_000
		);
		terminal.write(bytes, () => {
			clearTimeout(timeout);
			resolveWrite();
		});
	});
}
await writeTerminal('\x1b[31mANSI red\x1b[0m\x1b[?1049h');
await writeTerminal('\x1bP$q');
await writeTerminal('m\x1b\\');
await writeTerminal('\x1b]5');
await writeTerminal('2;c;SGVsbG8=\x07');
await writeTerminal('\x1b]0;untrusted title\x07');
await writeTerminal('\x1b]8;;https://example.invalid\x07link\x1b]8;;\x07');
await writeTerminal('\x1b[8;999;999t<img src=x onerror=alert(1)>');
assert.equal(terminal.buffer.active.type, 'alternate');
assert.deepEqual(handledOsc, [52, 0, 8, 8]);
assert.equal(titleChanges, 0, 'OSC title changes are intercepted');
assert.deepEqual(terminal.options.windowOptions, {}, 'window manipulation remains disabled');
const renderedText = Array.from({ length: terminal.buffer.active.length }, (_, i) =>
	terminal.buffer.active.getLine(i)?.translateToString(true)
).join('\n');
assert.ok(
	renderedText.includes('<img src=x onerror=alert(1)>'),
	'HTML-looking output stays inert terminal text'
);
terminal.dispose();

console.log(
	'Interactive terminal queue, callback flow-control and production xterm checks passed.'
);
