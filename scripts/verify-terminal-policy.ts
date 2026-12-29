import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import {
	TERMINAL_MAX_RETAINED_LINES,
	TERMINAL_MAX_RETAINED_SEGMENTS,
	TERMINAL_MAX_RETAINED_TEXT_BYTES,
	TERMINAL_MAX_LINE_CHARS,
	TerminalOutputStore
} from '../src/lib/state/terminalOutputStore.ts';
import {
	buildManagedAdbCommand,
	appendTerminalHistory,
	canCloseWithoutConfirmation,
	compareDecimalStrings,
	incrementDecimalString,
	editableManagedCommand,
	formatManagedCommandPrompt,
	formatTerminalCompletion,
	formatTerminalError,
	terminalDeviceLabel,
	terminalSessionDeviceLabel,
	isExecutionSettled,
	isNewerTerminalRevision,
	isTerminalMetadataSnapshot,
	isTerminalOutputEnvelope,
	terminalPresentationStatus
} from '../src/lib/utils/terminal.utils.ts';
import type { TerminalSessionSnapshot } from '../src/lib/types/terminal.types.ts';

assert.equal(compareDecimalStrings('9007199254740993', '9007199254740992'), 1);
assert.equal(compareDecimalStrings('999', '1000'), -1);
assert.equal(incrementDecimalString('9007199254740993'), '9007199254740994');
assert.equal(incrementDecimalString('999'), '1000');
assert.equal(isNewerTerminalRevision('9007199254740994', '9007199254740995'), true);
assert.equal(isNewerTerminalRevision('9007199254740995', '9007199254740994'), false);
assert.throws(() => compareDecimalStrings('01', '1'));
assert.equal(isExecutionSettled('completed', { state: 'pending' }), false);
assert.equal(isExecutionSettled('completed', { state: 'completed' }), true);
let history: string[] = [];
for (let index = 0; index < 105; index++) history = appendTerminalHistory(history, `cmd-${index}`);
assert.equal(history.length, 100);
assert.equal(history[0], 'cmd-5');
assert.equal(history.at(-1), 'cmd-104');

assert.equal(buildManagedAdbCommand('version'), 'adb version');
assert.equal(buildManagedAdbCommand('devices -l'), 'adb devices -l');
assert.equal(buildManagedAdbCommand('shell getprop'), 'adb shell getprop');
assert.equal(buildManagedAdbCommand('adb devices'), 'adb devices');
const explicitTargetCommand = buildManagedAdbCommand(
	editableManagedCommand('$adb -s exact-serial shell wm size')
);
assert.equal(explicitTargetCommand, 'adb -s exact-serial shell wm size');
assert.equal(
	appendTerminalHistory([], explicitTargetCommand)[0],
	'adb -s exact-serial shell wm size',
	'global history preserves the exact explicit serial selector'
);
assert.equal(editableManagedCommand('adb devices -l'), 'devices -l');
assert.equal(editableManagedCommand('  adb\tdevices'), 'devices');
assert.equal(editableManagedCommand('adb@serial-123 shell getprop', 'serial-123'), 'shell getprop');
assert.equal(editableManagedCommand('$ adb@serial-123 get-state', 'serial-123'), 'get-state');
assert.equal(editableManagedCommand('adb devices', 'serial-123'), 'devices');
assert.equal(formatManagedCommandPrompt('adb shell getprop'), '$adb shell getprop');
assert.equal(
	formatManagedCommandPrompt('adb shell getprop', 'serial-123'),
	'$adb@serial-123 shell getprop'
);
const readablePromptIdentity = 'SM-T510 · -long-1234';
const readablePrompt = formatManagedCommandPrompt('adb devices -l', readablePromptIdentity);
assert.equal(readablePrompt, '$adb@SM-T510·-long-1234 devices -l');
assert.equal(
	editableManagedCommand(readablePrompt, '10.0.0.5:5555', readablePromptIdentity),
	'devices -l'
);
assert.equal(
	editableManagedCommand(
		`$ adb@${readablePromptIdentity} get-state`,
		'10.0.0.5:5555',
		readablePromptIdentity
	),
	'get-state',
	'previous whitespace prompt format remains paste-compatible'
);
assert.equal(
	buildManagedAdbCommand(
		editableManagedCommand(readablePrompt, '10.0.0.5:5555', readablePromptIdentity)
	),
	'adb devices -l',
	'display alias never changes the immutable execution target'
);
assert.notEqual(
	editableManagedCommand('$ adb@Other-device devices', '10.0.0.5:5555', readablePromptIdentity),
	'devices',
	'prompt normalization accepts only this session identity'
);
assert.equal(terminalDeviceLabel('serial-12345678901234567890', 18).length <= 18, true);
assert.equal(terminalDeviceLabel('short-serial', 18), 'short-serial');
const boundDevice = {
	serial: '10.0.0.5:5555',
	state: 'device',
	product: null,
	model: 'SM_T510',
	device: null,
	transportId: 7,
	usb: null
};
const duplicateBoundDevice = { ...boundDevice, serial: '[2001:db8::8]:5555', transportId: 8 };
const validBinding = {
	serial: boundDevice.serial,
	transportId: boundDevice.transportId,
	status: { state: 'valid' as const }
};
const namedDeviceLabel = terminalSessionDeviceLabel(
	validBinding,
	[boundDevice, duplicateBoundDevice],
	false
);
const duplicateNamedDeviceLabel = terminalSessionDeviceLabel(
	{
		...validBinding,
		serial: duplicateBoundDevice.serial,
		transportId: duplicateBoundDevice.transportId
	},
	[boundDevice, duplicateBoundDevice],
	false
);
assert.match(namedDeviceLabel, /SM T510/);
assert.notEqual(
	namedDeviceLabel,
	duplicateNamedDeviceLabel,
	'duplicate models gain distinct identifiers'
);
assert.ok(namedDeviceLabel.length <= 22, 'sidebar identity remains compact');
assert.equal(terminalSessionDeviceLabel(validBinding, [], false), '10.0.0.5:5555');
assert.equal(
	terminalSessionDeviceLabel(
		validBinding,
		[{ ...boundDevice, transportId: 99, model: 'Other_Model' }],
		false
	),
	'10.0.0.5:5555',
	'mismatched current metadata cannot relabel the bound session'
);
assert.equal(
	terminalSessionDeviceLabel(
		{ ...validBinding, status: { state: 'invalidated', reason: 'deviceRemoved' } },
		[boundDevice],
		false
	),
	'10.0.0.5:5555',
	'invalidated sessions retain their original identifier'
);
assert.ok(
	terminalSessionDeviceLabel(
		{ ...validBinding, serial: `long-device-endpoint-${'x'.repeat(80)}` },
		[],
		false
	).length <= 22,
	'long serial fallback is compact'
);

const ipcError = (inner: unknown) => JSON.stringify({ kind: 'manager', details: inner });
assert.equal(
	formatTerminalError(ipcError({ kind: 'invalidCommand', details: { kind: 'unsupported' } })),
	'This ADB command is not supported by Workbench yet.'
);
assert.equal(
	formatTerminalError(
		new Error(ipcError({ kind: 'invalidCommand', details: { kind: 'unsupported' } }))
	),
	'This ADB command is not supported by Workbench yet.'
);
assert.equal(
	formatTerminalError(ipcError({ kind: 'invalidCommand', details: { kind: 'invalidArguments' } })),
	'Invalid arguments for this ADB command.'
);
assert.equal(
	formatTerminalError(ipcError({ kind: 'invalidCommand', details: { kind: 'tooLong' } })),
	'Commands are limited to 128 UTF-8 bytes, including the adb prefix.'
);
assert.equal(
	formatTerminalError(ipcError({ kind: 'deviceBinding', details: { kind: 'targetNotFound' } })),
	'Device not found. Check devices -l and use a current serial.'
);
assert.match(
	formatTerminalError(ipcError({ kind: 'deviceBinding', details: { kind: 'targetUnauthorized' } })),
	/unauthorized/
);
assert.match(
	formatTerminalError(ipcError({ kind: 'deviceBinding', details: { kind: 'targetAmbiguous' } })),
	/multiple device entries/
);
assert.match(
	formatTerminalError(ipcError({ kind: 'deviceBinding', details: { kind: 'invalidTarget' } })),
	/Refresh devices -l and choose a current serial/
);
assert.match(
	formatTerminalError(
		ipcError({ kind: 'deviceBinding', details: { kind: 'invalidTarget' } }),
		true
	),
	/open a new terminal/
);
assert.match(
	formatTerminalCompletion('targetInvalidated', 'completed', { state: 'completed' }),
	/selected device connection changed or was lost/
);
assert.equal(
	formatTerminalError(
		ipcError({ kind: 'invalidCommand', details: { kind: 'explicitDeviceSelection' } }),
		true
	),
	'This terminal is already bound to a device.'
);
assert.equal(
	formatTerminalError(ipcError({ kind: 'wrongSessionScope' }), false),
	'That ADB operation is not supported in this console.'
);
assert.equal(
	formatTerminalError(
		ipcError({ kind: 'deviceBinding', details: { kind: 'invalidated', details: 'deviceRemoved' } })
	),
	'Original device connection lost. Open a new terminal.'
);
assert.equal(
	formatTerminalCompletion('invalidated', 'completed', { state: 'completed' }),
	'Original device connection lost. Open a new terminal.'
);
assert.match(
	formatTerminalCompletion('temporarilyUnavailable', 'completed', { state: 'completed' }),
	/temporarily unavailable/
);
assert.match(
	formatTerminalError(ipcError({ kind: 'deviceBinding', details: { kind: 'serverUnavailable' } })),
	/ADB server is unavailable/
);
assert.match(
	formatTerminalError(
		ipcError({
			kind: 'deviceBinding',
			details: { kind: 'temporarilyUnavailable', details: 'serverIncompatible' }
		})
	),
	/incompatible with the selected runtime/
);
assert.match(
	formatTerminalError(ipcError({ kind: 'deviceBinding', details: { kind: 'trackerUnavailable' } })),
	/Device tracking is unavailable/
);
assert.doesNotMatch(
	formatTerminalError({
		kind: 'manager',
		details: { kind: 'failed', message: 'secret device text' }
	}),
	/secret device text/,
	'raw backend errors never appear in user-visible command feedback'
);
assert.match(
	formatTerminalCompletion('runtimeUnavailable', 'completed', { state: 'completed' }),
	/Select or repair a runtime in Settings/
);
assert.match(
	formatTerminalCompletion('serverIncompatible', 'completed', { state: 'completed' }),
	/incompatible with the selected runtime/
);
assert.match(
	formatTerminalCompletion('operationInProgress', 'completed', { state: 'completed' }),
	/Another ADB operation/
);
assert.match(
	formatTerminalCompletion(
		'temporarilyUnavailable',
		'completed',
		{ state: 'completed' },
		{
			state: 'temporarilyUnavailable',
			reason: 'serverUnavailable'
		}
	),
	/ADB server is unavailable/
);
assert.equal(buildManagedAdbCommand('   '), '');
const savedManagedHistory = appendTerminalHistory([], 'adb devices -l');
assert.equal(editableManagedCommand(savedManagedHistory[0]), 'devices -l');
assert.equal(new TextEncoder().encode(buildManagedAdbCommand('x'.repeat(124))).byteLength, 128);
assert.equal(new TextEncoder().encode(buildManagedAdbCommand('x'.repeat(125))).byteLength, 129);

const session: TerminalSessionSnapshot = {
	id: '9007199254740993',
	kind: 'deviceAdbConsole',
	lifecycle: 'idle',
	latestExecution: {
		id: '9007199254740994',
		cleanup: 'completed',
		outcome: { remoteExitCode: 7 },
		delivery: { state: 'completed' }
	},
	deviceBinding: { serial: 'synthetic-1', transportId: 7, status: { state: 'valid' } }
};
const localSession: TerminalSessionSnapshot = {
	id: '9007199254740996',
	kind: 'localInteractiveShell',
	lifecycle: 'executing',
	latestExecution: {
		id: '9007199254740997',
		cleanup: 'running',
		outcome: null,
		delivery: { state: 'pending' }
	},
	deviceBinding: null
};
assert.equal(
	isTerminalMetadataSnapshot({ revision: '9007199254740998', sessions: [session, localSession] }),
	true
);
assert.equal(
	isTerminalMetadataSnapshot({ revision: Number.MAX_SAFE_INTEGER + 1, sessions: [session] }),
	false
);
assert.equal(canCloseWithoutConfirmation(session), true);
assert.equal(terminalPresentationStatus({ ...session, lifecycle: 'executing' }), 'ready');
assert.equal(
	isTerminalOutputEnvelope({
		consumerId: 'consumer-test',
		sessionId: '1',
		executionId: '2',
		sequence: '0',
		message: { kind: 'data', channel: 'stdout', bytes: [0, 255] }
	}),
	true
);
assert.equal(
	isTerminalOutputEnvelope({
		consumerId: 'consumer-test',
		sessionId: '9007199254740996',
		executionId: '9007199254740997',
		sequence: '0',
		message: { kind: 'data', channel: 'terminal', bytes: [0, 255, 13, 10] }
	}),
	true,
	'raw local PTY bytes have a distinct channel classification'
);
assert.equal(
	isTerminalOutputEnvelope({
		consumerId: 'consumer-test',
		sessionId: '1',
		executionId: '2',
		sequence: '0',
		message: { kind: 'data', channel: 'stdout', bytes: [256] }
	}),
	false
);
assert.equal(
	isTerminalOutputEnvelope({
		consumerId: 'consumer-test',
		sessionId: '1',
		executionId: '2',
		sequence: 0,
		message: {
			kind: 'finished',
			cleanup: 'completed',
			outcome: 'completed',
			delivery: { state: 'completed' }
		}
	}),
	false
);

const renderStore = new TerminalOutputStore();
const backingStoreIdentity = renderStore;
const initialRenderSnapshot = renderStore.getRenderSnapshot();
assert.equal(
	renderStore.appendBytes('render', 'stdout', new TextEncoder().encode('accepted output')),
	true
);
const updatedRenderSnapshot = renderStore.getRenderSnapshot();
assert.notEqual(updatedRenderSnapshot, initialRenderSnapshot);
assert.notEqual(updatedRenderSnapshot[0], initialRenderSnapshot[0]);
assert.equal(
	renderStore,
	backingStoreIdentity,
	'the renderer refresh does not replace the output store'
);
assert.equal(
	updatedRenderSnapshot
		.flatMap((line) => line.segments)
		.map((segment) => segment.text)
		.join(''),
	'accepted output'
);
assert.equal(
	renderStore.getLines().length > 0,
	true,
	'accepted output remains in the same backing store'
);
assert.equal(
	renderStore.getRenderSnapshot(),
	updatedRenderSnapshot,
	'unchanged stores reuse the exact render snapshot'
);

const structuralStore = new TerminalOutputStore();
structuralStore.appendBytes('structural', 'stdout', new TextEncoder().encode('first\npartial'));
const publishedBeforeAppend = structuralStore.getRenderSnapshot();
const firstLineBeforeAppend = publishedBeforeAppend[0];
const firstSegmentBeforeAppend = firstLineBeforeAppend?.segments[0];
structuralStore.appendBytes('structural', 'stderr', new TextEncoder().encode('-tail'));
const publishedAfterAppend = structuralStore.getRenderSnapshot();
assert.notEqual(publishedAfterAppend, publishedBeforeAppend);
assert.equal(publishedAfterAppend[0], firstLineBeforeAppend, 'unchanged lines retain identity');
assert.equal(
	publishedAfterAppend[0]?.segments[0],
	firstSegmentBeforeAppend,
	'unchanged segment objects retain identity'
);
assert.notEqual(publishedAfterAppend[1], publishedBeforeAppend[1]);
assert.equal(
	publishedBeforeAppend[1]?.segments[0]?.text,
	'partial',
	'previously published snapshots remain unchanged after partial-line append'
);
assert.deepEqual(
	publishedAfterAppend[1]?.segments.map(({ channel, text }) => ({ channel, text })),
	[
		{ channel: 'stdout', text: 'partial' },
		{ channel: 'stderr', text: '-tail' }
	],
	'mixed channel segments preserve their order on the updated partial line'
);

const hiddenSessionStore = new TerminalOutputStore();
const hiddenSessionSnapshot = hiddenSessionStore.getRenderSnapshot();
hiddenSessionStore.appendStatus('hidden session output');
assert.equal(
	renderStore.getRenderSnapshot(),
	updatedRenderSnapshot,
	'activity in another session does not invalidate this store snapshot'
);
assert.notEqual(hiddenSessionStore.getRenderSnapshot(), hiddenSessionSnapshot);

const evictionStore = new TerminalOutputStore();
for (let index = 0; index < TERMINAL_MAX_RETAINED_LINES; index++) {
	evictionStore.appendBytes('eviction', 'stdout', new TextEncoder().encode(`row-${index}\n`));
}
const beforeEviction = evictionStore.getRenderSnapshot();
evictionStore.appendBytes('eviction', 'stdout', new TextEncoder().encode('last row\n'));
const afterEviction = evictionStore.getRenderSnapshot();
assert.notEqual(afterEviction, beforeEviction, 'eviction invalidates the outer snapshot');
assert.ok(afterEviction.length <= TERMINAL_MAX_RETAINED_LINES);
assert.ok(!afterEviction.some((line) => line.id === beforeEviction[0]?.id));
assert.ok(beforeEviction[0]?.segments[0]?.text.startsWith('row-'));

const clearStore = new TerminalOutputStore();
clearStore.appendBytes('clear', 'stdout', new TextEncoder().encode('before clear'));
const beforeClear = clearStore.getRenderSnapshot();
clearStore.clear();
const afterClear = clearStore.getRenderSnapshot();
assert.notEqual(afterClear, beforeClear);
assert.equal(clearStore.getStats().lines, 0);
clearStore.appendBytes('clear', 'stdout', new TextEncoder().encode('after clear'));
assert.equal(
	clearStore
		.getRenderSnapshot()
		.flatMap((line) => line.segments.map((segment) => segment.text))
		.join(''),
	'after clear'
);

const store = new TerminalOutputStore();
const first = new TextEncoder().encode('A😀Z');
store.appendBytes('1', 'stdout', first.slice(0, 3));
store.appendBytes('1', 'stderr', new TextEncoder().encode('<b>safe</b>\u001b[2J\u2028\u2029'));
store.appendBytes('1', 'stdout', first.slice(3));
store.appendBytes('2', 'stdout', Uint8Array.from([0xf0, 0x9f]));
store.appendBytes('3', 'stdout', Uint8Array.from([0xf0, 0x9f]));
store.appendBytes('2', 'stdout', Uint8Array.from([0x98, 0x80]));
store.appendBytes('3', 'stderr', new TextEncoder().encode('other execution'));
store.appendBytes('3', 'stdout', Uint8Array.from([0x98, 0x80]));
store.finishExecution('1');
const splitText = store
	.getLines()
	.flatMap((line) => line.segments.map((segment) => segment.text))
	.join('');
assert.equal(
	store
		.getLines()
		.flatMap((line) =>
			line.segments.filter((segment) => segment.channel === 'stdout').map((segment) => segment.text)
		)
		.join(''),
	'A😀Z😀😀'
);
assert.match(splitText, /<b>safe<\/b>␛\[2J⟦U\+2028⟧⟦U\+2029⟧/);
assert.ok(!splitText.includes('\u001b'));
store.appendBytes('invalid-utf8', 'stdout', Uint8Array.of(0xff));
store.finishExecution('invalid-utf8');
assert.ok(
	store
		.getLines()
		.flatMap((line) => line.segments.map((segment) => segment.text))
		.join('')
		.includes('\ufffd')
);
assert.equal(
	store
		.getLines()
		.flatMap((line) =>
			line.segments.filter((segment) => segment.channel === 'stdout').map((segment) => segment.text)
		)
		.join('')
		.includes('😀😀'),
	true,
	'fragmented UTF-8 decoders remain isolated by execution'
);

store.clear();
store.appendBytes('2', 'stdout', Uint8Array.from([0xf0, 0x9f]));
store.clear();
store.appendBytes('2', 'stdout', Uint8Array.from([0x98, 0x80]));
store.finishExecution('2');
assert.equal(
	store
		.getLines()
		.flatMap((line) => line.segments.map((segment) => segment.text))
		.join(''),
	'😀'
);

const lineBounded = new TerminalOutputStore();
for (let index = 0; index < 5_020; index++) lineBounded.appendStatus(`line-${index}`);
assert.ok(lineBounded.getStats().lines <= TERMINAL_MAX_RETAINED_LINES);

const repeatedEviction = new TerminalOutputStore();
for (let index = 0; index < 20_000; index++) {
	repeatedEviction.appendBytes(
		'repeat-eviction',
		'stdout',
		new TextEncoder().encode(`row-${index}\n`)
	);
}
const repeatedSnapshot = repeatedEviction.getRenderSnapshot();
assert.ok(repeatedSnapshot.length <= TERMINAL_MAX_RETAINED_LINES);
assert.equal(new Set(repeatedSnapshot.map((line) => line.id)).size, repeatedSnapshot.length);
assert.ok(repeatedEviction.getStats().textBytes <= TERMINAL_MAX_RETAINED_TEXT_BYTES);
assert.ok(repeatedEviction.getStats().segments <= TERMINAL_MAX_RETAINED_SEGMENTS);
assert.ok(
	repeatedSnapshot
		.flatMap((line) => line.segments.map((segment) => segment.text))
		.join('')
		.includes('row-19999'),
	'latest lines remain after repeated head-index eviction and compaction'
);

const longLine = new TerminalOutputStore();
longLine.appendBytes(
	'long-line',
	'stdout',
	new Uint8Array(TERMINAL_MAX_LINE_CHARS + 1_000).fill(0x78)
);
const longLineSnapshot = longLine.getRenderSnapshot();
assert.equal(
	longLineSnapshot[0]?.segments.reduce((length, segment) => length + segment.text.length, 0),
	4_096
);
assert.equal(longLineSnapshot[0]?.continuation, true);
assert.ok(longLineSnapshot.every((line) => line.segments.length <= 64));
assert.equal(
	longLineSnapshot.at(-1)?.segments.reduce((length, segment) => length + segment.text.length, 0),
	1_000
);
assert.equal(longLineSnapshot.at(-1)?.continuation, false);
assert.equal(
	longLineSnapshot.flatMap((line) => line.segments.map((segment) => segment.text)).join(''),
	'x'.repeat(TERMINAL_MAX_LINE_CHARS + 1_000),
	'long partial input remains complete across continuation lines'
);

const byteBounded = new TerminalOutputStore();
const chunk = new Uint8Array(16 * 1024).fill(0x61);
for (let index = 0; index < 1_024; index++) {
	assert.equal(byteBounded.appendBytes('sustained', 'stdout', chunk), true);
	const stats = byteBounded.getStats();
	assert.ok(stats.textBytes <= TERMINAL_MAX_RETAINED_TEXT_BYTES);
	assert.ok(stats.lines <= TERMINAL_MAX_RETAINED_LINES);
	assert.ok(stats.segments <= TERMINAL_MAX_RETAINED_SEGMENTS);
}
assert.equal(byteBounded.getStats().textBytes, TERMINAL_MAX_RETAINED_TEXT_BYTES);
assert.equal(byteBounded.appendBytes('sustained', 'stdout', new Uint8Array([0x61])), true);
assert.ok(byteBounded.getStats().textBytes <= TERMINAL_MAX_RETAINED_TEXT_BYTES);
assert.ok(
	byteBounded
		.getLines()
		.every((line) => line.segments.reduce((sum, segment) => sum + segment.text.length, 0) <= 16_384)
);

const segmentBounded = new TerminalOutputStore();
for (let index = 0; index < 10_000; index++) {
	segmentBounded.appendBytes(
		'segments',
		index % 2 === 0 ? 'stdout' : 'stderr',
		Uint8Array.of(0x61)
	);
}
assert.ok(segmentBounded.getStats().segments <= TERMINAL_MAX_RETAINED_SEGMENTS);
assert.ok(segmentBounded.getLines().every((line) => line.segments.length <= 64));

const independent = new TerminalOutputStore();
independent.appendStatus('only session two');
assert.ok(
	!byteBounded
		.getLines()
		.flatMap((line) => line.segments.map((segment) => segment.text))
		.join('')
		.includes('only session two')
);
independent.dispose();
assert.equal(independent.getStats().lines, 0);

const shell = readFileSync(
	new URL('../src/lib/components/terminal/TerminalWorkspace.svelte', import.meta.url),
	'utf8'
);
const commandEntry = readFileSync(
	new URL('../src/lib/components/terminal/CommandEntry.svelte', import.meta.url),
	'utf8'
);
const terminalPanel = readFileSync(
	new URL('../src/lib/components/layout/TerminalPanel.svelte', import.meta.url),
	'utf8'
);
const app = readFileSync(new URL('../src/routes/+page.svelte', import.meta.url), 'utf8');
const state = readFileSync(
	new URL('../src/lib/state/terminal.state.svelte.ts', import.meta.url),
	'utf8'
);
const ipc = readFileSync(new URL('../src/lib/utils/adb.utils.ts', import.meta.url), 'utf8');
const backendParser = readFileSync(
	new URL('../src-tauri/src/terminal.rs', import.meta.url),
	'utf8'
);
const deviceParser = readFileSync(
	new URL('../src-tauri/src/terminal/device.rs', import.meta.url),
	'utf8'
);
assert.match(app, /terminalState\.initialize\(\)/, 'consumer is initialized at app shell');
assert.match(app, /terminalState\.dispose\(\)/, 'consumer is disposed at app shell');
assert.doesNotMatch(app, /createGlobalSession\(/, 'shell mount creates no session');
assert.match(
	state,
	/listenToTerminalMetadata[\s\S]*?listTerminalSessions/,
	'metadata listener precedes initial snapshot'
);
assert.match(
	state,
	/function sessionStore\(id: TerminalId\): TerminalOutputStore \| null \{\s*return stores\.get\(id\) \?\? null;/,
	'output-store lookup during rendering cannot mutate reactive state'
);
assert.match(
	state,
	/function isInteractiveSession\(kind: TerminalSessionSnapshot\['kind'\]\): boolean \{\s*return kind === 'localInteractiveShell' \|\| kind === 'interactiveAndroidShell';\s*\}/,
	'interactive session classification includes both local and Android shells'
);
assert.match(
	state,
	/for \(const session of next\.sessions\) \{\s*if \(!isInteractiveSession\(session\.kind\)\) provisionSessionStore\(session\.id\);\s*\}/,
	'managed plain-text scrollback stores are provisioned only for non-interactive sessions'
);
assert.match(
	state,
	/reconcile\(initial\);\s*metadataReady = true;\s*await autoSessions\.reconcile\(\s*snapshot\.sessions,\s*latestCandidates/,
	'designated sessions are reconciled only after the initial authoritative session snapshot'
);
assert.match(
	state,
	/store\.appendBytes[\s\S]*?if \(!accepted\)[\s\S]*?acknowledgeTerminalOutput/,
	'managed bytes are accepted by bounded storage before acknowledgement'
);
assert.match(
	state,
	/writeThenAcknowledge\([\s\S]*?renderer\.write\(bytes\)[\s\S]*?acknowledgeTerminalOutput/,
	'interactive bytes are acknowledged only after renderer write completion'
);
assert.doesNotMatch(
	state,
	/queuedMessages|renderer could not keep up with its bounded output window/,
	'frontend does not maintain a second 16-message count that can race backend acknowledgement credit'
);
assert.match(
	state,
	/raw\.sequence !== stream\.expectedSequence/,
	'stale and out-of-order messages are rejected'
);
assert.match(
	state,
	/if \(initPromise\) return initPromise/,
	'concurrent initialization shares one promise'
);
assert.match(
	state,
	/await renewTerminalConsumer\(id\)[\s\S]*?renewLoop\(token, id/,
	'renewals do not overlap'
);
assert.match(state, /async function recoverConsumer/, 'consumer recovery is explicit');
assert.match(
	state,
	/async function recoverConsumer\(\)[\s\S]*?const token = \+\+generation[\s\S]*?streams\.clear\(\)/,
	'recovery fences stale channel callbacks before accepting the replacement consumer'
);
assert.match(
	state,
	/stream\.processing = stream\.processing[\s\S]*?\.catch\(\(cause\) => failStream\(stream!, formatTerminalError\(cause\)\)\)[\s\S]*?function failStream[\s\S]*?cancelTerminalExecution\(stream\.consumerId, stream\.sessionId, stream\.executionId\)/,
	'output processing and acknowledgement failures cancel only their owning execution'
);
assert.match(state, /releaseTerminalConsumer\(oldId\)/, 'orderly disposal releases the lease');
assert.match(
	state,
	/const subscription = await startTerminalExecution\([\s\S]*?await activateTerminalOutput\(consumerId, sessionId, subscription\.executionId\)/,
	'managed output activation follows its execution subscription response'
);
const androidShellCreation = state.slice(
	state.indexOf('async function createAndroidShellSession'),
	state.indexOf('async function createLocalShellSession')
);
assert.match(
	androidShellCreation,
	/subscription = await createAndroidShellTerminalSession\([\s\S]*?attachStreamChannel\(stream, null\);[\s\S]*?activateAfterRendererReady\([\s\S]*?await activateTerminalOutput\(owner, stream!\.sessionId, stream!\.executionId\)/,
	'Android shell output activation follows renderer registration and readiness'
);
assert.match(
	state,
	/message\.kind === 'finished'[\s\S]*?settleStream/,
	'final messages settle without data acknowledgement'
);
assert.match(
	shell,
	/selected\.kind === 'globalAdbConsole'/,
	'managed command input remains scoped to the selected session'
);
assert.match(
	shell,
	/const outputLines = \$derived\.by\(\(\) => \{\s*void terminalState\.outputRevision;\s*return outputStore\?\.getRenderSnapshot\(\) \?\? \[\];/,
	'output lines depend directly on the revision and receive a new render snapshot'
);
assert.match(
	shell,
	/prefix="\$adb"[\s\S]*?onValueChange=\{handleCommandInput\}/,
	'managed command entry retains the permanent adb prefix and its managed input handler'
);
assert.match(
	commandEntry,
	/oninput=\{\(event\) => onValueChange\(event\.currentTarget\.value\)\}/,
	'shared command entry forwards text edits to the owning terminal handler'
);
assert.match(
	shell,
	/function handleCommandInput\(value: string\) \{\s*command = editableManagedCommand\(value, boundSerial, boundPromptIdentity\);\s*\}/,
	'managed command entry still normalizes pasted full commands against its fixed prefix'
);
assert.match(
	shell,
	/const submitted = buildManagedAdbCommand\([\s\S]*?editableManagedCommand\(command, session\.deviceBinding\?\.serial, promptIdentity\)[\s\S]*?terminalState\.startExecution/,
	'command is submitted after session-specific paste normalization'
);
assert.doesNotMatch(
	shell,
	/commandError/,
	'command-specific errors are not duplicated below the input'
);
assert.match(
	shell,
	/terminalState\.appendStatus\(session\.id, message\)/,
	'rejected command feedback is appended to output history'
);
assert.match(
	state,
	/store\.appendPrompt\([\s\S]*?histories\.set\(sessionId, appendTerminalHistory\(history, command\)\)[\s\S]*?byteLength > 128/,
	'rejected commands are echoed and retained in history before local validation'
);
const rejectedCommandStore = new TerminalOutputStore();
rejectedCommandStore.appendPrompt('$adb -s missing get-state');
rejectedCommandStore.appendStatus('Device not found. Check devices -l and use a current serial.');
const rejectedCommandHistory = rejectedCommandStore
	.getRenderSnapshot()
	.map((line) => line.segments.map((segment) => segment.text).join(''))
	.join('\n');
assert.equal(
	rejectedCommandHistory,
	'$adb -s missing get-state\nDevice not found. Check devices -l and use a current serial.\n',
	'rejected commands appear once in bounded output history with feedback after the prompt'
);
assert.deepEqual(
	rejectedCommandStore
		.getRenderSnapshot()
		.map((line) => line.segments.map((segment) => segment.text).join('')),
	['$adb -s missing get-state', 'Device not found. Check devices -l and use a current serial.', ''],
	'command and status occupy separate rendered output lines'
);
assert.match(
	shell,
	/command = editableManagedCommand\(history\[historyIndex\], boundSerial, boundPromptIdentity\)/,
	'history navigation restores only the editable command portion with the current session prompt alias'
);
assert.match(
	app,
	/<svelte:boundary>/,
	'terminal rendering errors are localized to the terminal panel'
);
assert.match(
	shell,
	/createDeviceSession\(device\.serial, device\.transportId\)/,
	'device creation supplies explicit identity'
);
assert.doesNotMatch(shell, /{@html/, 'terminal bytes are rendered as inert text');
assert.doesNotMatch(state, /localStorage|sessionStorage/, 'terminal content is not persisted');
assert.match(
	ipc,
	/adb_terminal_create_local_session/,
	'local shell creation has a typed IPC wrapper'
);
assert.match(
	ipc,
	/createAndroidShellTerminalSession[\s\S]*?adb_terminal_create_android_shell_session/,
	'Android shell creation has a typed IPC wrapper'
);
assert.match(ipc, /adb_terminal_write_input/, 'interactive input has a typed IPC wrapper');
assert.match(ipc, /adb_terminal_resize/, 'interactive resize has a typed IPC wrapper');
assert.match(
	ipc,
	/adb_terminal_local_shell_availability/,
	'platform support has a typed IPC query'
);
assert.doesNotMatch(shell, /toast|Toast/i, 'routine terminal outcomes stay in the console');
assert.match(
	shell,
	/w-1\/4[\s\S]*?max-w-64[\s\S]*?min-w-36/,
	'terminal navigation uses a bounded quarter-width sidebar'
);
assert.match(shell, /overflow-y-auto/, 'session navigation scrolls independently');
assert.match(
	shell,
	/shrink-0 border-b border-surface-200-800 p-2/,
	'new terminal action stays outside the scroll list'
);
assert.doesNotMatch(
	shell,
	/Supported commands|commandHints/,
	'supported-command disclosure is removed'
);
assert.match(
	shell,
	/selected\.deviceBinding\?\.serial/,
	'device command prefix uses the immutable session binding'
);
assert.match(
	shell,
	/boundPromptIdentity \?\? terminalDeviceLabel\(boundSerial, 18\)/,
	'device prefix uses a compact display identity while retaining the immutable serial fallback'
);
assert.match(
	shell,
	/terminalSessionDeviceLabel\(\s*session\.deviceBinding,[\s\S]*?deviceState\.devices,[\s\S]*?deviceState\.stale/,
	'device presentation metadata is resolved against the session binding and current tracker freshness'
);
assert.match(
	state,
	/formatTerminalCompletion\([\s\S]*?session\.deviceBinding\?\.status/,
	'completion feedback uses the bound session state for actionable failure distinctions'
);
assert.match(
	shell,
	/prefixTitle=\{boundSerial \? `\$adb@\$\{sanitizeTerminalText\(boundSerial\)\}` : '\$adb'\}/,
	'managed command entry receives the full bound serial for its prefix tooltip'
);
assert.match(
	commandEntry,
	/title=\{prefixTitle\}/,
	'full bound serial remains accessible through the shared command-entry tooltip'
);
assert.match(
	shell,
	/terminalState\.sessions\.filter\(\(item\) => item\.kind === 'localInteractiveShell' \|\| item\.kind === 'interactiveAndroidShell'\)[\s\S]*?<InteractiveTerminal[\s\S]*?visible=\{\(selected\.kind === 'localInteractiveShell' \|\|\s*selected\.kind === 'interactiveAndroidShell'\) &&\s*selected\.id === localSession\.id\}/,
	'interactive renderers stay mounted across managed-session selection and only expose the selected interactive session'
);
assert.match(
	shell,
	/terminalState\.selectSession\(session\.id\)/,
	'manual terminal selection remains independent'
);
assert.match(
	state,
	/TerminalAutoSessionCoordinator/,
	'automatic session coordination remains in terminal state'
);
assert.match(
	state,
	/autoSessions\.reconcile\(/,
	'layout changes preserve automatic session reconciliation'
);
assert.match(
	shell,
	/localAvailability\?\.supported !== true/,
	'local shell creation remains availability gated'
);
assert.match(backendParser, /\["adb", "version"\]/, 'global commands remain backend defined');
assert.match(
	backendParser,
	/\["adb", "devices", "-l"\]/,
	'global device listing remains backend defined'
);
assert.match(
	deviceParser,
	/parse_managed_adb_command/,
	'device command validation remains backend authoritative'
);
assert.match(terminalPanel, /overflow-hidden/, 'panel content does not add page-level scrolling');

console.log(
	'Terminal policy verification passed: contracts, bounded scrollback and frontend ownership.'
);
