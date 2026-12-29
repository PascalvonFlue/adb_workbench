// @vitest-environment jsdom
import { fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { expect, test, vi } from 'vitest';
import InteractiveTerminal from './InteractiveTerminal.svelte';
import { getInteractiveRenderer } from '#lib/state/terminalInteractiveRegistry.ts';
import type { TerminalSessionSnapshot } from '#lib/types/terminal.types.ts';

interface MockTerminal {
	focus: ReturnType<typeof vi.fn>;
	dataListener: ((value: string) => void) | null;
	binaryListener: ((value: string) => void) | null;
	options: { theme?: unknown };
	rows: number;
	cols: number;
}

const harness = vi.hoisted(() => ({
	selectedId: 'shell-1',
	available: true,
	send: vi.fn<(sessionId: string, executionId: string, bytes: Uint8Array) => Promise<unknown>>(),
	resize:
		vi.fn<
			(sessionId: string, executionId: string, rows: number, columns: number) => Promise<'queued'>
		>(),
	fit: vi.fn(),
	term: null as MockTerminal | null
}));

vi.mock('#lib/state/terminal.state.svelte.ts', () => ({
	terminalState: {
		get available() {
			return harness.available;
		},
		get selectedSession() {
			return { id: harness.selectedId };
		},
		sendInteractiveInput: (...args: Parameters<typeof harness.send>) => harness.send(...args),
		resizeInteractive: (sessionId: string, executionId: string, rows: number, columns: number) =>
			harness.resize(sessionId, executionId, rows, columns)
	}
}));

vi.mock('@xterm/xterm', () => ({
	Terminal: class {
		focus = vi.fn();
		dataListener: ((value: string) => void) | null = null;
		binaryListener: ((value: string) => void) | null = null;
		options: { theme?: unknown } = {};
		rows = 24;
		cols = 80;
		parser = { registerOscHandler: vi.fn() };
		constructor() {
			harness.term = this;
		}
		loadAddon() {}
		open() {}
		onData(listener: (value: string) => void) {
			this.dataListener = listener;
			return { dispose() {} };
		}
		onBinary(listener: (value: string) => void) {
			this.binaryListener = listener;
			return { dispose() {} };
		}
		write(_bytes: Uint8Array, callback: () => void) {
			callback();
		}
		dispose() {}
	}
}));

vi.mock('@xterm/addon-fit', () => ({
	FitAddon: class {
		fit() {
			harness.fit();
		}
		dispose() {}
	}
}));

function shellSession(
	kind: 'localInteractiveShell' | 'interactiveAndroidShell'
): TerminalSessionSnapshot {
	return {
		id: 'shell-1',
		kind,
		lifecycle: 'executing',
		latestExecution: {
			id: 'execution-1',
			cleanup: 'running',
			outcome: null,
			delivery: { state: 'pending' }
		},
		deviceBinding:
			kind === 'interactiveAndroidShell'
				? { serial: 'ANDROID-1', transportId: 7, status: { state: 'valid' } }
				: null
	};
}

function deferred<T>() {
	let resolve!: (value: T) => void;
	const promise = new Promise<T>((done) => (resolve = done));
	return { promise, resolve };
}

for (const kind of ['localInteractiveShell', 'interactiveAndroidShell'] as const) {
	test(`${kind} line entry is bounded, queue accepted, refocuses itself and leaves xterm input intact`, async () => {
		harness.selectedId = 'shell-1';
		harness.available = true;
		harness.send.mockReset();
		const firstSend = deferred<unknown>();
		harness.send
			.mockImplementationOnce(() => firstSend.promise)
			.mockResolvedValue({ acceptedBytes: 2 });
		const view = render(InteractiveTerminal, {
			props: { session: shellSession(kind), visible: true, panelVisible: true }
		});
		const entry = await screen.findByRole('textbox', {
			name: `Command to send to ${kind === 'interactiveAndroidShell' ? 'Android shell' : 'system shell'}`
		});
		await waitFor(() => expect(getInteractiveRenderer('shell-1')).not.toBeNull());
		getInteractiveRenderer('shell-1')?.focus();
		expect(harness.term?.focus).toHaveBeenCalledTimes(1);
		const terminal = harness.term!;
		const host = screen.getByLabelText(
			kind === 'interactiveAndroidShell' ? 'Interactive Android shell' : 'Local interactive shell'
		);
		const form = entry.closest('form')!;
		expect(host.compareDocumentPosition(form) & Node.DOCUMENT_POSITION_FOLLOWING).not.toBe(0);
		expect(form.parentElement).toBe(host.parentElement?.lastElementChild);
		expect(host.classList.contains('flex-1')).toBe(true);
		expect(host.classList.contains('min-h-0')).toBe(true);
		await fireEvent.input(entry, { target: { value: 'printf café' } });
		const sendButton = screen.getByRole('button', { name: 'Send line' });
		await fireEvent.click(sendButton);
		expect(harness.send).toHaveBeenCalledTimes(1);
		expect(Array.from(harness.send.mock.calls[0][2])).toEqual([
			...new TextEncoder().encode('printf café'),
			0x0d
		]);
		expect((entry as HTMLInputElement).value).toBe('');
		expect(document.activeElement).toBe(entry);
		await fireEvent.click(sendButton);
		expect(harness.send).toHaveBeenCalledTimes(1);

		await fireEvent.input(entry, { target: { value: 'second line' } });
		await fireEvent.click(sendButton);
		expect((entry as HTMLInputElement).value).toBe('');
		// The local queue owns the second line while the first IPC request is still pending.
		expect(harness.send).toHaveBeenCalledTimes(1);
		firstSend.resolve({ acceptedBytes: 10 });
		await waitFor(() => expect(harness.send).toHaveBeenCalledTimes(2));
		await waitFor(() =>
			expect(Array.from(harness.send.mock.calls[1][2])).toEqual([
				...new TextEncoder().encode('second line'),
				0x0d
			])
		);

		terminal.dataListener?.('\u0003');
		await waitFor(() => expect(harness.send).toHaveBeenCalledTimes(3));
		expect(Array.from(harness.send.mock.calls[2][2])).toEqual([0x03]);
		expect(terminal.focus).toHaveBeenCalledTimes(1);
		view.unmount();
	});
}

test('interactive xterm fits the central host and sends its remaining-space dimensions', async () => {
	vi.stubGlobal('ResizeObserver', undefined);
	harness.selectedId = 'shell-1';
	harness.available = true;
	harness.send.mockReset().mockResolvedValue({ acceptedBytes: 0 });
	harness.resize.mockReset().mockResolvedValue('queued');
	harness.fit.mockReset().mockImplementation(() => {
		if (!harness.term) return;
		harness.term.cols = 100;
		harness.term.rows = 20;
	});
	const view = render(InteractiveTerminal, {
		props: { session: shellSession('interactiveAndroidShell'), visible: true, panelVisible: true }
	});
	await screen.findByRole('textbox', { name: 'Command to send to Android shell' });
	const host = screen.getByLabelText('Interactive Android shell');
	Object.defineProperty(host, 'clientWidth', { configurable: true, value: 800 });
	Object.defineProperty(host, 'clientHeight', { configurable: true, value: 320 });
	window.dispatchEvent(new Event('resize'));
	await waitFor(() => expect(harness.fit).toHaveBeenCalled());
	await waitFor(() =>
		expect(harness.resize).toHaveBeenCalledWith('shell-1', 'execution-1', 20, 100)
	);
	view.unmount();
	vi.unstubAllGlobals();
});

test('interactive line submit rejects multiline and oversized text and cannot submit after switching sessions', async () => {
	harness.selectedId = 'shell-1';
	harness.available = true;
	harness.send.mockReset().mockResolvedValue({ acceptedBytes: 2 });
	const view = render(InteractiveTerminal, {
		props: { session: shellSession('localInteractiveShell'), visible: true, panelVisible: true }
	});
	const entry = await screen.findByRole('textbox', { name: 'Command to send to system shell' });
	const sendButton = screen.getByRole('button', { name: 'Send line' });
	await fireEvent.input(entry, { target: { value: 'one\ntwo' } });
	await fireEvent.click(sendButton);
	expect(harness.send).not.toHaveBeenCalled();
	await fireEvent.input(entry, { target: { value: 'x'.repeat(65_536) } });
	await fireEvent.click(sendButton);
	expect(harness.send).not.toHaveBeenCalled();
	await fireEvent.input(entry, { target: { value: 'do not retarget' } });
	harness.selectedId = 'another-session';
	await view.rerender({
		session: shellSession('localInteractiveShell'),
		visible: false,
		panelVisible: true
	});
	expect((entry as HTMLInputElement).disabled).toBe(true);
	await waitFor(() => expect((entry as HTMLInputElement).value).toBe(''));
	await fireEvent.submit(entry.closest('form')!);
	expect(harness.send).not.toHaveBeenCalled();
	view.unmount();
});

test('interactive line stays in the field when the local queue rejects it after uncertain delivery', async () => {
	harness.selectedId = 'shell-1';
	harness.available = true;
	harness.send.mockReset().mockRejectedValue(new Error('uncertain transport failure'));
	const view = render(InteractiveTerminal, {
		props: { session: shellSession('localInteractiveShell'), visible: true, panelVisible: true }
	});
	const entry = await screen.findByRole('textbox', { name: 'Command to send to system shell' });
	const sendButton = screen.getByRole('button', { name: 'Send line' });
	await waitFor(() => expect(getInteractiveRenderer('shell-1')).not.toBeNull());
	await fireEvent.input(entry, { target: { value: 'first line' } });
	await fireEvent.click(sendButton);
	await waitFor(() => expect(harness.send).toHaveBeenCalledTimes(1));
	await waitFor(() => expect(screen.getByRole('status').textContent).toContain('uncertain'));
	await fireEvent.input(entry, { target: { value: 'keep for review' } });
	await fireEvent.click(sendButton);
	expect((entry as HTMLInputElement).value).toBe('keep for review');
	expect(harness.send).toHaveBeenCalledTimes(1);
	view.unmount();
});
