<script lang="ts">
	import { onMount } from 'svelte';
	import type { TerminalSessionSnapshot } from '#lib/types/terminal.types.ts';
	import { terminalState } from '#lib/state/terminal.state.svelte.ts';
	import { registerInteractiveRenderer } from '#lib/state/terminalInteractiveRegistry.ts';
	import CommandEntry from '#lib/components/terminal/CommandEntry.svelte';
	import {
		clampTerminalSize,
		encodeInteractiveBinary,
		encodeInteractiveLine,
		encodeInteractiveText,
		InteractiveInputQueue
	} from '#lib/state/terminalInteractive.policy.ts';
	import '@xterm/xterm/css/xterm.css';

	interface Props {
		session: TerminalSessionSnapshot;
		visible: boolean;
		panelVisible: boolean;
	}
	let { session, visible, panelVisible }: Props = $props();
	let host = $state<HTMLDivElement | null>(null);
	let notice = $state<string | null>(null);
	let lineValue = $state('');
	let lineError = $state<string | null>(null);
	let inputQueueReady = $state(false);
	let lineSubmissionActive = $state(false);
	let terminalInstance: import('@xterm/xterm').Terminal | null = null;
	let fitAddon: import('@xterm/addon-fit').FitAddon | null = null;
	let inputQueue: InteractiveInputQueue | null = null;
	let resizeObserver: ResizeObserver | null = null;
	let resizeTimer: ReturnType<typeof setTimeout> | null = null;
	let disposed = false;
	let lastSize = '';
	const disposables: Array<{ dispose(): void }> = [];
	const pendingWrites: Array<(error?: Error) => void> = [];

	const execution = $derived(session.latestExecution);
	const running = $derived(execution?.cleanup === 'running');
	const canSendLine = $derived(
		visible &&
			terminalState.available &&
			terminalState.selectedSession?.id === session.id &&
			running &&
			inputQueueReady &&
			session.deviceBinding?.status.state !== 'invalidated' &&
			session.deviceBinding?.status.state !== 'temporarilyUnavailable'
	);

	function themeFor(element: HTMLElement) {
		const style = getComputedStyle(element);
		const dark = document.documentElement.classList.contains('dark');
		return {
			background: style.backgroundColor || (dark ? '#111318' : '#fafafa'),
			foreground: style.color || (dark ? '#f4f5f7' : '#1b1c1f'),
			cursor: style.color || (dark ? '#f4f5f7' : '#1b1c1f'),
			selectionBackground: 'rgba(128, 160, 220, 0.35)'
		};
	}

	function sendResize() {
		resizeTimer = null;
		if (!terminalInstance || !fitAddon || !host || !visible || !panelVisible || disposed) return;
		if (host.clientWidth < 1 || host.clientHeight < 1) return;
		try {
			fitAddon.fit();
		} catch {
			return;
		}
		const size = clampTerminalSize(terminalInstance.rows, terminalInstance.cols);
		if (terminalInstance.rows !== size.rows || terminalInstance.cols !== size.columns) {
			terminalInstance.resize(size.columns, size.rows);
		}
		const key = `${size.rows}x${size.columns}`;
		if (key === lastSize || !execution || execution.cleanup !== 'running') return;
		lastSize = key;
		void terminalState
			.resizeInteractive(session.id, execution.id, size.rows, size.columns)
			.catch(() => {
				if (!disposed) notice = 'The terminal size could not be synchronized with the shell.';
			});
	}

	function scheduleResize() {
		if (resizeTimer) clearTimeout(resizeTimer);
		resizeTimer = setTimeout(sendResize, 70);
	}

	function acceptInput(bytes: Uint8Array) {
		if (!inputQueue || !running || disposed) return;
		if (!inputQueue.enqueue(bytes))
			notice = notice ?? 'Input was not sent; check the terminal input status.';
	}

	function acceptEncodedInput(bytes: Uint8Array | null) {
		if (!bytes) {
			notice = 'This input event exceeds the 64 KiB pending input limit and was rejected.';
			return;
		}
		acceptInput(bytes);
	}

	function submitLine(): boolean {
		if (lineSubmissionActive || !canSendLine || !execution || !inputQueue) return false;
		const submittedExecutionId = execution.id;
		if (
			terminalState.selectedSession?.id !== session.id ||
			session.latestExecution?.id !== submittedExecutionId ||
			session.latestExecution.cleanup !== 'running'
		)
			return false;
		const bytes = encodeInteractiveLine(lineValue);
		if (!bytes) {
			lineError = 'Enter one line without control characters; the 64 KiB limit includes Enter.';
			return false;
		}
		lineSubmissionActive = true;
		try {
			if (!inputQueue.enqueue(bytes)) {
				lineError =
					'The line was not accepted into the local input queue. Review input status before retrying.';
				return false;
			}
			lineValue = '';
			lineError = null;
			return true;
		} finally {
			lineSubmissionActive = false;
		}
	}

	onMount(() => {
		let unregister: (() => void) | null = null;
		let observer: MutationObserver | null = null;
		void (async () => {
			try {
				const [{ Terminal }, { FitAddon }] = await Promise.all([
					import('@xterm/xterm'),
					import('@xterm/addon-fit')
				]);
				if (disposed || !host) return;
				const term = new Terminal({
					cols: 80,
					rows: 24,
					scrollback: 5_000,
					fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Consolas, monospace',
					fontSize: 13,
					cursorBlink: true,
					allowProposedApi: true,
					windowOptions: {},
					theme: themeFor(host)
				});
				const fit = new FitAddon();
				term.loadAddon(fit);
				term.open(host);
				terminalInstance = term;
				fitAddon = fit;
				term.parser.registerOscHandler(52, () => true);
				for (const osc of [0, 1, 2, 8]) term.parser.registerOscHandler(osc, () => true);
				disposables.push(
					term.onData((data) => acceptEncodedInput(encodeInteractiveText(data))),
					term.onBinary((data) => acceptEncodedInput(encodeInteractiveBinary(data)))
				);
				inputQueue = new InteractiveInputQueue(
					(bytes) => {
						if (!execution) throw new Error('The interactive shell has exited.');
						return terminalState.sendInteractiveInput(session.id, execution.id, bytes);
					},
					(message) => {
						if (!disposed) notice = message;
					}
				);
				const executionId = execution?.id;
				if (!executionId) throw new Error('The interactive shell execution identity is missing.');
				inputQueueReady = true;
				unregister = registerInteractiveRenderer(session.id, {
					write(bytes) {
						if (disposed) return Promise.reject(new Error('Renderer disposed.'));
						return new Promise<void>((resolve, reject) => {
							const settle = (error?: Error) => {
								const index = pendingWrites.indexOf(settle);
								if (index >= 0) pendingWrites.splice(index, 1);
								if (error) reject(error);
								else resolve();
							};
							pendingWrites.push(settle);
							try {
								term.write(bytes, () => settle());
							} catch (error) {
								settle(error instanceof Error ? error : new Error('Terminal write failed.'));
							}
						});
					},
					focus() {
						if (visible && panelVisible && !disposed) term.focus();
					}
				});
				if (typeof ResizeObserver !== 'undefined') {
					resizeObserver = new ResizeObserver(scheduleResize);
					resizeObserver.observe(host);
				} else {
					window.addEventListener('resize', scheduleResize);
				}
				observer = new MutationObserver(() => {
					if (terminalInstance && host) terminalInstance.options.theme = themeFor(host);
				});
				observer.observe(document.documentElement, {
					attributes: true,
					attributeFilter: ['class', 'data-theme']
				});
				if (visible && panelVisible) scheduleResize();
			} catch {
				if (!disposed)
					notice =
						'Interactive terminal initialization failed. Close and recreate this session to try again.';
			}
		})();
		return () => {
			disposed = true;
			if (resizeTimer) clearTimeout(resizeTimer);
			resizeObserver?.disconnect();
			window.removeEventListener('resize', scheduleResize);
			observer?.disconnect();
			inputQueue?.close();
			inputQueueReady = false;
			unregister?.();
			for (const settle of pendingWrites) settle(new Error('Renderer disposed.'));
			for (const disposable of disposables) disposable.dispose();
			fitAddon?.dispose();
			terminalInstance?.dispose();
		};
	});

	$effect(() => {
		if (visible && panelVisible && terminalInstance) {
			scheduleResize();
			terminalInstance.focus();
		}
	});
	$effect(() => {
		if (execution && execution.cleanup !== 'running') {
			inputQueue?.close();
		}
	});
	$effect(() => {
		if (!visible) {
			lineValue = '';
			lineError = null;
		}
	});
	const lifecycleNotice = $derived.by(() => {
		if (session.deviceBinding?.status.state === 'invalidated')
			return 'The selected device transport was invalidated. This shell will not reconnect or select another transport.';
		if (session.deviceBinding?.status.state === 'temporarilyUnavailable')
			return 'The selected device transport is temporarily unavailable. This shell will not reconnect automatically.';
		if (execution?.cleanup === 'unresolved')
			return 'The backend could not confirm native process cleanup.';
		if (execution?.delivery.state === 'failed')
			return `Terminal output delivery failed (${execution.delivery.reason}).`;
		if (execution?.outcome === 'cancelled') return 'The shell was cancelled locally.';
		if (execution?.outcome === 'unsupportedCapability')
			return 'This device does not support the required interactive shell-v2 service.';
		if (execution?.outcome === 'invalidated' || execution?.outcome === 'targetInvalidated')
			return 'The device connection or selected transport was invalidated. This shell will not reconnect automatically.';
		if (
			execution?.outcome === 'temporarilyUnavailable' ||
			execution?.outcome === 'targetTemporarilyUnavailable'
		)
			return 'The device is temporarily unavailable. This shell will not reconnect automatically.';
		if (execution?.outcome === 'connectionFailed' || execution?.outcome === 'protocolFailed')
			return 'Android shell transport failed.';
		if (execution?.outcome === 'failed') return 'The shell ended with an execution failure.';
		if (execution?.cleanup === 'completed') {
			if (
				session.kind === 'interactiveAndroidShell' &&
				typeof execution.outcome === 'object' &&
				execution.outcome !== null &&
				'remoteExitCode' in execution.outcome
			)
				return `Android shell exited with code ${execution.outcome.remoteExitCode}. Its final screen remains until this session is closed.`;
			return `The ${session.kind === 'interactiveAndroidShell' ? 'Android shell' : 'system shell'} exited. Its final screen remains until this session is closed.`;
		}
		return null;
	});
</script>

<div class="flex min-h-0 flex-1 flex-col" class:hidden={!visible}>
	{#if notice}<div class="shrink-0 px-3 py-1 text-xs text-warning-700-300" role="status">
			{notice}
		</div>{/if}
	{#if lifecycleNotice}<div class="shrink-0 px-3 py-1 text-xs opacity-70" role="status">
			{lifecycleNotice}
		</div>{/if}
	<div
		bind:this={host}
		class="interactive-terminal-host min-h-0 flex-1 overflow-hidden bg-surface-50-950 px-2 py-1 font-mono"
		aria-label={session.kind === 'interactiveAndroidShell'
			? 'Interactive Android shell'
			: 'Local interactive shell'}
	></div>
	<div class="shrink-0 border-t border-surface-200-800 p-1.5">
		{#if lineError}<div class="pb-1 text-xs text-warning-700-300" role="status">
				{lineError}
			</div>{/if}
		<CommandEntry
			value={lineValue}
			prefix="›"
			ariaLabel={`Command to send to ${session.kind === 'interactiveAndroidShell' ? 'Android shell' : 'system shell'}`}
			placeholder="Enter one command; use the terminal above for interactive input"
			actionLabel="Send line"
			disabled={!canSendLine || lineSubmissionActive}
			keepFocusOnSubmit
			onValueChange={(value: string) => {
				lineValue = value;
				lineError = null;
			}}
			onSubmit={submitLine}
		/>
	</div>
</div>

<style>
	.interactive-terminal-host :global(.xterm) {
		height: 100%;
	}
	.interactive-terminal-host :global(.xterm-viewport) {
		overscroll-behavior: contain;
	}
</style>
