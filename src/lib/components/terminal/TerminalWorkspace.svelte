<script lang="ts">
	import { tick } from 'svelte';
	import { SvelteSet } from 'svelte/reactivity';
	import { Dialog } from '@skeletonlabs/skeleton-svelte';
	import {
		Terminal,
		Smartphone,
		Monitor,
		Plus,
		Copy,
		Trash2,
		ArrowDownToLine,
		Square,
		X
	} from 'lucide-svelte';
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import { devicePresentationState } from '#lib/state/devicePresentation.state.svelte.ts';
	import { terminalState } from '#lib/state/terminal.state.svelte.ts';
	import {
		buildManagedAdbCommand,
		canCloseWithoutConfirmation,
		editableManagedCommand,
		formatTerminalError,
		terminalDeviceLabel,
		terminalSessionDeviceLabel,
		terminalPresentationStatus
	} from '#lib/utils/terminal.utils.ts';
	import { getDeviceConnectionLabel, getDeviceName } from '#lib/utils/device.utils.ts';
	import { sanitizeTerminalText } from '#lib/state/terminalOutputStore.ts';
	import type { TerminalSessionSnapshot } from '#lib/types/terminal.types.ts';
	import CommandEntry from '#lib/components/terminal/CommandEntry.svelte';
	import InteractiveTerminal from '#lib/components/terminal/InteractiveTerminal.svelte';

	interface Props {
		visible: boolean;
	}
	let { visible }: Props = $props();

	let showNew = $state(false);
	let showClose = $state<TerminalSessionSnapshot | null>(null);
	let newKind = $state<'global' | 'device' | 'android' | 'local'>('global');
	let localAvailability = $state<{ supported: boolean } | null>(null);
	let localAvailabilityError = $state(false);
	let createBusy = $state(false);
	let availabilityGeneration = 0;
	let deviceTarget = $state('');
	let command = $state('');
	let actionError = $state<string | null>(null);
	let outputElement = $state<HTMLDivElement | null>(null);
	let followOutput = $state(true);
	let showLatest = $state(false);
	let historyIndex = $state<number | null>(null);
	let historyDraft = '';
	let closeBusy = $state(false);
	let copyMessage = $state<string | null>(null);
	let beforeOutputRevision = 0;

	const selected = $derived(terminalState.selectedSession);
	const outputStore = $derived.by(() => {
		return selected ? terminalState.getOutputStore(selected.id) : null;
	});
	const outputLines = $derived.by(() => {
		void terminalState.outputRevision;
		return outputStore?.getRenderSnapshot() ?? [];
	});
	const deviceCounts = $derived.by(() => {
		const devices = deviceState.devices;
		return {
			serialCount: (serial: string) => devices.filter((device) => device.serial === serial).length,
			transportCount: (transport: number) =>
				devices.filter((device) => device.transportId === transport).length
		};
	});
	const eligibleDevices = $derived(
		deviceState.initialized && !deviceState.stale
			? deviceState.devices.filter(
					(device) =>
						device.state === 'device' &&
						device.transportId !== null &&
						deviceCounts.serialCount(device.serial) === 1 &&
						deviceCounts.transportCount(device.transportId) === 1
				)
			: []
	);
	const deviceTerminalPresentation = $derived.by(() => {
		const deviceSessions = terminalState.sessions.filter(
			(session) =>
				(session.kind === 'deviceAdbConsole' || session.kind === 'interactiveAndroidShell') &&
				session.deviceBinding
		);
		const assigned = new SvelteSet<string>();
		const entries = devicePresentationState.entries.map((entry) => {
			const members = entry.kind === 'group' ? entry.members : [entry.member];
			const currentMembers = members.map((member) => {
				const sessions = deviceSessions.filter(
					(session) =>
						session.deviceBinding?.status.state !== 'invalidated' &&
						session.deviceBinding?.serial === member.device.serial &&
						session.deviceBinding.transportId === member.device.transportId
				);
				for (const session of sessions) assigned.add(session.id);
				return { member, sessions };
			});
			return { entry, members: currentMembers };
		});
		return {
			entries: entries.filter(
				(item) =>
					item.members.some((member) => member.sessions.length > 0) ||
					(item.entry.kind === 'group' &&
						item.members.some((member) => member.member.device.state === 'device'))
			),
			historical: deviceSessions.filter((session) => !assigned.has(session.id))
		};
	});
	const status = $derived(selected ? terminalPresentationStatus(selected) : 'ready');
	const boundSerial = $derived(
		selected?.kind === 'deviceAdbConsole' ? (selected.deviceBinding?.serial ?? null) : null
	);
	const boundPromptIdentity = $derived(
		selected?.kind === 'deviceAdbConsole' && boundSerial ? sessionDeviceLabel(selected) : null
	);
	const canRun = $derived(
		Boolean(
			selected &&
			terminalState.available &&
			selected.lifecycle === 'idle' &&
			(!selected.latestExecution || canCloseWithoutConfirmation(selected)) &&
			selected.deviceBinding?.status.state !== 'invalidated' &&
			selected.deviceBinding?.status.state !== 'temporarilyUnavailable'
		)
	);
	const activeExecution = $derived(
		selected?.latestExecution &&
			(selected.latestExecution.cleanup === 'running' ||
				selected.latestExecution.cleanup === 'cancellationRequested')
			? selected.latestExecution
			: null
	);

	$effect(() => {
		const revision = terminalState.outputRevision;
		if (revision === beforeOutputRevision) return;
		beforeOutputRevision = revision;
		if (followOutput) void scrollToLatest();
	});
	$effect(() => {
		const selectedId = selected?.id;
		if (selectedId) {
			followOutput = true;
		}
	});
	$effect(() => {
		if (visible && followOutput) void scrollToLatest();
	});

	async function scrollToLatest() {
		await tick();
		if (outputElement && followOutput) {
			outputElement.scrollTop = outputElement.scrollHeight;
			showLatest = false;
		}
	}

	function onOutputScroll() {
		if (!outputElement) return;
		const distance =
			outputElement.scrollHeight - outputElement.scrollTop - outputElement.clientHeight;
		if (distance <= 32) {
			followOutput = true;
			showLatest = false;
		} else {
			followOutput = false;
			showLatest = true;
		}
	}

	async function createSession() {
		actionError = null;
		if (createBusy) return;
		createBusy = true;
		try {
			if (newKind === 'global') await terminalState.createGlobalSession();
			else if (newKind === 'device' || newKind === 'android') {
				let requested: [string, number] | null = null;
				try {
					const parsed: unknown = JSON.parse(deviceTarget);
					if (
						Array.isArray(parsed) &&
						typeof parsed[0] === 'string' &&
						typeof parsed[1] === 'number'
					) {
						requested = [parsed[0], parsed[1]];
					}
				} catch {
					requested = null;
				}
				const device = requested
					? eligibleDevices.find(
							(item) => item.serial === requested[0] && item.transportId === requested[1]
						)
					: null;
				if (!device || device.transportId === null)
					throw new Error('Select a currently available device.');
				if (newKind === 'android')
					await terminalState.createAndroidShellSession(device.serial, device.transportId);
				else await terminalState.createDeviceSession(device.serial, device.transportId);
			} else await terminalState.createLocalShellSession();
			showNew = false;
		} catch (cause) {
			actionError = String(cause).includes('Error:')
				? String(cause).replace(/^Error:\s*/, '')
				: 'The terminal session could not be created.';
		} finally {
			createBusy = false;
		}
	}

	async function openNewDialog() {
		const token = ++availabilityGeneration;
		actionError = null;
		showNew = true;
		localAvailability = null;
		localAvailabilityError = false;
		try {
			const result = await terminalState.localShellAvailability();
			if (token === availabilityGeneration && showNew) localAvailability = result;
		} catch {
			if (token === availabilityGeneration && showNew) localAvailabilityError = true;
		}
	}

	async function runCommand() {
		const session = selected;
		if (!session || !command.trim() || !canRun) return;
		const promptIdentity = boundPromptIdentity;
		const submitted = buildManagedAdbCommand(
			editableManagedCommand(command, session.deviceBinding?.serial, promptIdentity)
		);
		if (!submitted) return;
		command = '';
		historyIndex = null;
		followOutput = true;
		try {
			await terminalState.startExecution(session.id, submitted, promptIdentity ?? undefined);
			if (terminalState.selectedSession?.id === session.id) await scrollToLatest();
		} catch (cause) {
			const message = formatTerminalError(cause, session.kind === 'deviceAdbConsole');
			terminalState.appendStatus(session.id, message);
			if (terminalState.selectedSession?.id === session.id) await scrollToLatest();
		}
	}

	function moveHistory(direction: -1 | 1) {
		if (!selected) return;
		const history = terminalState.getHistory(selected.id);
		if (!history.length) return;
		if (historyIndex === null) {
			if (direction < 0) {
				historyDraft = command;
				historyIndex = history.length - 1;
			}
		} else {
			const next = historyIndex + direction;
			if (next < 0) return;
			if (next >= history.length) {
				historyIndex = null;
				command = historyDraft;
				return;
			}
			historyIndex = next;
		}
		if (historyIndex !== null)
			command = editableManagedCommand(history[historyIndex], boundSerial, boundPromptIdentity);
	}

	function handleCommandInput(value: string) {
		command = editableManagedCommand(value, boundSerial, boundPromptIdentity);
	}

	function handleInputKey(event: KeyboardEvent) {
		if (event.key === 'Enter') {
			event.preventDefault();
			void runCommand();
		} else if (event.key === 'ArrowUp' && !event.shiftKey) {
			event.preventDefault();
			moveHistory(-1);
		} else if (event.key === 'ArrowDown' && !event.shiftKey) {
			event.preventDefault();
			moveHistory(1);
		}
	}

	async function copyOutput() {
		try {
			const selection = window.getSelection()?.toString();
			const text =
				selection ||
				outputLines.map((line) => line.segments.map((segment) => segment.text).join('')).join('\n');
			await navigator.clipboard.writeText(text);
			copyMessage = selection ? 'Selection copied.' : 'Output copied.';
		} catch {
			copyMessage = 'Clipboard access is unavailable.';
		}
		setTimeout(() => (copyMessage = null), 2500);
	}

	async function confirmClose() {
		if (!showClose) return;
		closeBusy = true;
		actionError = null;
		try {
			const outcome = await terminalState.closeSession(showClose);
			if (outcome === 'cleanupUnresolved')
				actionError = 'Backend cleanup is unresolved. This session remains open for inspection.';
			else showClose = null;
		} catch {
			actionError = 'The session could not be closed. It remains available for inspection.';
		} finally {
			closeBusy = false;
		}
	}

	function sessionDeviceLabel(session: TerminalSessionSnapshot): string {
		if (session.deviceBinding) {
			return sanitizeTerminalText(
				terminalSessionDeviceLabel(session.deviceBinding, deviceState.devices, deviceState.stale)
			).slice(0, 256);
		}
		return session.kind === 'localInteractiveShell'
			? 'System shell'
			: session.kind === 'interactiveAndroidShell'
				? 'Android shell'
				: 'Global ADB';
	}

	function currentDeviceName(session: TerminalSessionSnapshot): string {
		const binding = session.deviceBinding;
		if (!binding) return 'Device';
		for (const entry of devicePresentationState.entries) {
			const members = entry.kind === 'group' ? entry.members : [entry.member];
			const member = members.find(
				(item) =>
					item.device.serial === binding.serial && item.device.transportId === binding.transportId
			);
			if (member) return getDeviceName(member.device);
		}
		return terminalDeviceLabel(sessionDeviceLabel(session));
	}

	function currentConnectionLabel(session: TerminalSessionSnapshot): string {
		const binding = session.deviceBinding;
		if (!binding) return 'Device ADB';
		for (const entry of devicePresentationState.entries) {
			const members = entry.kind === 'group' ? entry.members : [entry.member];
			const member = members.find(
				(item) =>
					item.device.serial === binding.serial && item.device.transportId === binding.transportId
			);
			if (member) return getDeviceConnectionLabel(member.device);
		}
		return 'Previous connection';
	}

	function openAlternativeTransport(serial: string, transportId: number) {
		void terminalState.openDeviceTransport(serial, transportId).catch(() => {
			actionError = 'That device transport is no longer available for a new terminal.';
		});
	}
</script>

{#snippet deviceTerminalButton(session: TerminalSessionSnapshot, label: string, deviceName: string)}
	<button
		class="flex w-full min-w-0 items-center gap-2 rounded-container px-2 py-1.5 text-left text-xs {selected?.id ===
		session.id
			? 'preset-tonal-primary'
			: 'hover:bg-surface-100-800'}"
		aria-current={selected?.id === session.id ? 'page' : undefined}
		aria-label={`${deviceName} · ${label} · ${sanitizeTerminalText(session.deviceBinding?.serial ?? '')}`}
		title={sanitizeTerminalText(session.deviceBinding?.serial ?? 'Device ADB console')}
		onclick={() => terminalState.selectSession(session.id)}
	>
		<Smartphone size={14} class="shrink-0" />
		<span class="min-w-0 flex-1 truncate">{label}</span>
		{#if session.deviceBinding?.status.state === 'invalidated'}<span
				class="text-error-600-300"
				title="Binding invalidated"
				aria-label="Invalidated"
			>
				!
			</span>
		{:else if session.deviceBinding?.status.state === 'temporarilyUnavailable'}<span
				class="text-warning-700-300"
				title="Temporarily unavailable"
				aria-label="Temporarily unavailable"
			>
				●
			</span>{/if}
		{#if session.lifecycle === 'executing'}<span
				class="text-primary-500"
				aria-label="Execution active"
			>
				●
			</span>{/if}
	</button>
{/snippet}

<div class="flex h-full min-h-0 min-w-0 overflow-hidden">
	<aside
		class="flex h-full min-h-0 w-1/4 max-w-64 min-w-36 shrink-0 flex-col border-r border-surface-200-800"
	>
		<div class="shrink-0 border-b border-surface-200-800 p-2">
			<button
				class="btn w-full justify-start gap-2 preset-tonal-primary btn-sm"
				title="Create a terminal session"
				onclick={() => {
					void openNewDialog();
				}}
			>
				<Plus size={15} /><span>New Terminal</span>
			</button>
		</div>
		<nav class="min-h-0 flex-1 overflow-y-auto p-2" aria-label="Terminal sessions">
			{#if terminalState.sessions.some((session) => session.kind === 'globalAdbConsole')}
				<h2 class="px-2 pt-1 pb-1 text-[0.65rem] font-semibold tracking-wide uppercase opacity-60">
					Global ADB
				</h2>
				<div class="mb-2 space-y-1">
					{#each terminalState.sessions.filter((session) => session.kind === 'globalAdbConsole') as session (session.id)}
						<button
							class="flex w-full min-w-0 items-center gap-2 rounded-container px-2 py-1.5 text-left text-xs {selected?.id ===
							session.id
								? 'preset-tonal-primary'
								: 'hover:bg-surface-100-800'}"
							aria-current={selected?.id === session.id ? 'page' : undefined}
							title="Global ADB console"
							onclick={() => terminalState.selectSession(session.id)}
						>
							<Terminal size={14} class="shrink-0" /><span class="min-w-0 flex-1 truncate">
								Global ADB
							</span>
							{#if session.lifecycle === 'executing'}<span
									class="text-primary-500"
									aria-label="Execution active"
								>
									●
								</span>{/if}
						</button>
					{/each}
				</div>
			{/if}
			{#if deviceTerminalPresentation.entries.length > 0 || deviceTerminalPresentation.historical.length > 0}
				<h2 class="px-2 pt-1 pb-1 text-[0.65rem] font-semibold tracking-wide uppercase opacity-60">
					Device ADB
				</h2>
				<div class="mb-2 space-y-1">
					{#each deviceTerminalPresentation.entries as presented (presented.entry.key)}
						{#if presented.entry.kind === 'group'}
							<div class="rounded-container border border-surface-200-800 p-1">
								<h3
									class="truncate px-2 py-1 text-xs font-semibold"
									title={presented.members.map((item) => item.member.device.serial).join('\n')}
								>
									{getDeviceName(presented.members[0].member.device)}
								</h3>
								{#each presented.members as item (`${item.member.device.serial}:${item.member.device.transportId}`)}
									{@const connection = getDeviceConnectionLabel(item.member.device)}
									{#if item.sessions.length}
										{#each item.sessions as session, index (session.id)}
											{@render deviceTerminalButton(
												session,
												`${session.kind === 'interactiveAndroidShell' ? 'Android shell' : 'ADB console'} · ${connection}${item.sessions.length > 1 ? ` · Session ${index + 1}` : ''}`,
												getDeviceName(item.member.device)
											)}
										{/each}
									{:else if item.member.device.state === 'device'}
										<button
											class="hover:bg-surface-100-800 flex w-full min-w-0 items-center gap-2 rounded-container px-2 py-1.5 text-left text-xs"
											aria-label={`Create ${getDeviceName(item.member.device)} terminal via ${connection}; ${item.member.device.serial}`}
											title={item.member.device.serial}
											onclick={() =>
												openAlternativeTransport(
													item.member.device.serial,
													item.member.device.transportId!
												)}
										>
											<Plus size={13} class="shrink-0" />
											<span class="min-w-0 flex-1 truncate">{connection} · Create console</span>
										</button>
									{/if}
									{#if item.member.device.state === 'device' && item.member.device.transportId !== null}
										{@const shellOpen = terminalState.sessions.some(
											(candidate) =>
												candidate.kind === 'interactiveAndroidShell' &&
												candidate.deviceBinding?.serial === item.member.device.serial &&
												candidate.deviceBinding?.transportId === item.member.device.transportId
										)}
										<button
											class="hover:bg-surface-100-800 flex w-full items-center gap-2 rounded-container px-2 py-1.5 text-left text-xs disabled:opacity-50"
											disabled={shellOpen || createBusy}
											onclick={() => {
												newKind = 'android';
												deviceTarget = JSON.stringify([
													item.member.device.serial,
													item.member.device.transportId
												]);
												void openNewDialog();
											}}
										>
											<Plus size={13} />{shellOpen ? 'Android shell open' : 'Create Android shell'}
										</button>
									{/if}
								{/each}
							</div>
						{:else}
							{@const item = presented.members[0]}
							{@const name = getDeviceName(item.member.device)}
							{@const connection = getDeviceConnectionLabel(item.member.device)}
							{#each item.sessions as session, index (session.id)}
								{@render deviceTerminalButton(
									session,
									`${name} · ${session.kind === 'interactiveAndroidShell' ? 'Android shell' : 'ADB console'} · ${connection}${item.sessions.length > 1 ? ` · Session ${index + 1}` : ''}`,
									name
								)}
							{/each}
						{/if}
					{/each}
					{#if deviceTerminalPresentation.historical.length > 0}
						<h3 class="px-2 pt-2 text-[0.65rem] font-semibold uppercase opacity-60">
							Previous device sessions
						</h3>
						{#each deviceTerminalPresentation.historical as session (session.id)}
							{@render deviceTerminalButton(
								session,
								`${currentDeviceName(session)} · ${currentConnectionLabel(session)}`,
								currentDeviceName(session)
							)}
						{/each}
					{/if}
				</div>
			{/if}
			{#if terminalState.sessions.some((session) => session.kind === 'localInteractiveShell')}
				<h2 class="px-2 pt-1 pb-1 text-[0.65rem] font-semibold tracking-wide uppercase opacity-60">
					Local system shells
				</h2>
				<div class="space-y-1">
					{#each terminalState.sessions.filter((session) => session.kind === 'localInteractiveShell') as session (session.id)}
						<button
							class="flex w-full min-w-0 items-center gap-2 rounded-container px-2 py-1.5 text-left text-xs {selected?.id ===
							session.id
								? 'preset-tonal-primary'
								: 'hover:bg-surface-100-800'}"
							aria-current={selected?.id === session.id ? 'page' : undefined}
							title="Local system shell · current-user privileges"
							onclick={() => terminalState.selectSession(session.id)}
						>
							<Monitor size={14} class="shrink-0" /><span class="min-w-0 flex-1 truncate">
								System shell
							</span>
							{#if session.lifecycle === 'executing'}<span
									class="text-primary-500"
									aria-label="Shell active"
								>
									●
								</span>{/if}
						</button>
					{/each}
				</div>
			{/if}
		</nav>
	</aside>

	<section class="flex h-full min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
		{#if terminalState.autoNotice}
			<div
				class="shrink-0 border-b border-surface-200-800 px-2 py-1 text-xs text-warning-700-300"
				role="status"
			>
				{terminalState.autoNotice}
			</div>
		{/if}
		{#if terminalState.autoDeviceCreationNotice}
			<div
				class="shrink-0 border-b border-surface-200-800 px-2 py-1 text-xs text-warning-700-300"
				role="status"
			>
				A device terminal could not be created. Its binding may have changed; it will be
				reconsidered after device state changes.
			</div>
		{/if}
		{#if !terminalState.available}
			<div
				class="flex shrink-0 items-center justify-between gap-2 border-b border-surface-200-800 px-2 py-1 text-xs"
				role="status"
			>
				<span class="min-w-0 truncate">
					{terminalState.error ??
						(terminalState.initializing
							? 'Connecting terminal services…'
							: 'Terminal consumer unavailable.')}
				</span>
				<button
					class="btn preset-tonal btn-xs"
					disabled={terminalState.initializing}
					onclick={() =>
						terminalState.initialized
							? terminalState.recoverConsumer()
							: terminalState.initialize()}
				>
					{terminalState.initialized ? 'Reconnect' : 'Retry'}
				</button>
			</div>
		{/if}
		{#if actionError}<div
				class="text-error-600-300 shrink-0 border-b border-surface-200-800 px-2 py-1 text-xs"
				role="alert"
			>
				{actionError}
			</div>{/if}

		{#if !selected}
			<div class="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 p-4 text-center">
				<h3 class="h4">No terminal sessions</h3>
				<p class="text-xs opacity-70">
					Create a managed ADB console or choose an existing terminal.
				</p>
			</div>
		{:else}
			<div class="flex min-h-0 flex-1 flex-col overflow-hidden">
				<div
					class="flex min-h-9 shrink-0 items-center justify-between gap-2 border-b border-surface-200-800 px-2 py-1 text-xs"
				>
					<div class="flex min-w-0 items-center gap-2">
						<span
							class="truncate font-medium"
							title={selected.kind === 'deviceAdbConsole'
								? sanitizeTerminalText(selected.deviceBinding?.serial ?? '')
								: undefined}
						>
							{selected.kind === 'globalAdbConsole'
								? 'Global ADB'
								: selected.kind === 'deviceAdbConsole'
									? `${currentDeviceName(selected)} · ${currentConnectionLabel(selected)}`
									: 'Local System Shell'}
						</span>
						<span class="shrink-0" role="status">
							{status === 'ready'
								? 'Ready'
								: status === 'running'
									? 'Running'
									: status === 'cancelling'
										? 'Cancelling'
										: status === 'finishingOutput'
											? 'Finishing output'
											: status === 'temporarilyUnavailable'
												? 'Unavailable'
												: status === 'invalidated'
													? 'Invalidated'
													: status === 'closing'
														? 'Closing'
														: status === 'cleanupUnresolved'
															? 'Cleanup unresolved'
															: 'Delivery failed'}
						</span>
					</div>
					<div class="flex shrink-0 items-center gap-0.5">
						{#if selected.kind !== 'localInteractiveShell' && selected.kind !== 'interactiveAndroidShell'}
							<button
								class="preset-ghost-surface btn-icon btn-icon-sm"
								title="Clear output"
								aria-label="Clear output"
								onclick={() => terminalState.clearOutput(selected.id)}
							>
								<Trash2 size={14} />
							</button>
							<button
								class="preset-ghost-surface btn-icon btn-icon-sm"
								title="Copy output or selection"
								aria-label="Copy output or selection"
								onclick={() => copyOutput()}
							>
								<Copy size={14} />
							</button>
							{#if showLatest}<button
									class="preset-ghost-surface btn-icon btn-icon-sm"
									title="Follow latest output"
									aria-label="Follow latest output"
									onclick={() => {
										followOutput = true;
										void scrollToLatest();
									}}
								>
									<ArrowDownToLine size={14} />
								</button>{/if}
						{/if}
						{#if activeExecution && (selected.kind === 'localInteractiveShell' || selected.kind === 'interactiveAndroidShell')}
							<button
								class="btn-icon preset-tonal-error btn-icon-sm"
								title={selected.kind === 'localInteractiveShell' ? 'Stop shell' : 'Stop execution'}
								aria-label={selected.kind === 'localInteractiveShell'
									? 'Stop shell'
									: 'Stop execution'}
								onclick={() => terminalState.cancelExecution(selected)}
							>
								<Square size={14} />
							</button>
						{/if}
						<button
							class="preset-ghost-surface btn-icon btn-icon-sm"
							title="Close terminal session"
							aria-label="Close terminal session"
							disabled={closeBusy}
							onclick={() => (showClose = selected)}
						>
							<X size={15} />
						</button>
					</div>
				</div>
				{#if selected.deviceBinding?.status.state === 'invalidated'}
					<div
						class="border-error-600-300/30 bg-error-600-300/5 text-error-600-300 shrink-0 border-b px-2 py-1 text-xs"
						role="status"
					>
						Original device connection lost. Open a new terminal.
					</div>
				{/if}
				{#if selected.kind !== 'localInteractiveShell' && selected.kind !== 'interactiveAndroidShell'}
					<div
						bind:this={outputElement}
						onscroll={onOutputScroll}
						class="min-h-0 min-w-0 flex-1 overflow-auto bg-surface-50-950 px-2 py-1 font-mono text-xs leading-4 selection:bg-primary-500/30"
						aria-label="Terminal output"
						role="log"
						aria-live="off"
					>
						{#each outputLines as line (line.id)}
							{#if line.segments.length}<div class="min-h-4 break-all whitespace-pre-wrap">
									{#each line.segments as segment, index (`${line.id}-${index}`)}<span
											class={segment.channel === 'stderr'
												? 'text-error-600-300'
												: segment.channel === 'prompt'
													? 'font-semibold text-primary-500'
													: segment.channel === 'status'
														? 'opacity-70'
														: ''}
										>
											{segment.text}
										</span>{/each}
								</div>{/if}
						{/each}
					</div>
					{#if copyMessage}<div
							class="shrink-0 px-2 py-0.5 text-[0.65rem] opacity-70"
							role="status"
						>
							{copyMessage}
						</div>{/if}
					<div class="shrink-0 border-t border-surface-200-800 p-1.5">
						<CommandEntry
							value={command}
							prefix="$adb"
							prefixIdentity={boundSerial
								? `@${sanitizeTerminalText((boundPromptIdentity ?? terminalDeviceLabel(boundSerial, 18)).replace(/\s+/g, ''))}`
								: null}
							prefixIdentityAriaLabel={boundSerial
								? `Bound device ${sanitizeTerminalText(sessionDeviceLabel(selected))}; identifier ${sanitizeTerminalText(boundSerial)}`
								: null}
							prefixTitle={boundSerial ? `$adb@${sanitizeTerminalText(boundSerial)}` : '$adb'}
							ariaLabel="Command after adb"
							placeholder={selected.kind === 'globalAdbConsole' ? 'version' : 'get-state'}
							actionLabel={activeExecution ? 'Stop' : 'Run'}
							actionKind={activeExecution ? 'button' : 'submit'}
							actionDisabled={activeExecution ? false : !canRun || !command.trim()}
							actionTone={activeExecution ? 'error' : 'primary'}
							disabled={!canRun}
							onValueChange={handleCommandInput}
							onKeydown={handleInputKey}
							onSubmit={() => {
								void runCommand();
							}}
							onAction={() => terminalState.cancelExecution(selected)}
						/>
					</div>
				{:else if !activeExecution}<div
						class="shrink-0 border-b border-surface-200-800 px-2 py-1 text-xs"
						role="status"
					>
						Shell exited
					</div>
				{/if}
				{#each terminalState.sessions.filter((item) => item.kind === 'localInteractiveShell' || item.kind === 'interactiveAndroidShell') as localSession (localSession.id)}
					<InteractiveTerminal
						session={localSession}
						visible={(selected.kind === 'localInteractiveShell' ||
							selected.kind === 'interactiveAndroidShell') &&
							selected.id === localSession.id}
						panelVisible={visible}
					/>
				{/each}
			</div>
		{/if}
	</section>
</div>

<Dialog
	open={showNew}
	onOpenChange={(details) => {
		showNew = details.open;
		if (!details.open) availabilityGeneration++;
	}}
>
	<Dialog.Backdrop class="fixed inset-0 z-40 bg-black/50" />
	<Dialog.Positioner class="fixed inset-0 z-50 flex items-center justify-center p-4">
		<Dialog.Content
			class="w-full max-w-lg space-y-4 card preset-filled-surface-100-900 p-5 shadow-xl"
		>
			<Dialog.Title class="h4">New Terminal</Dialog.Title>
			<p class="-mt-3 text-sm opacity-70">
				Choose a terminal type. Local shells run with your current-user privileges.
			</p>
			<div class="flex gap-2">
				<button
					class="btn flex-1 {newKind === 'global' ? 'preset-filled-primary' : 'preset-tonal'}"
					onclick={() => (newKind = 'global')}
				>
					Global ADB Console
				</button><button
					class="btn flex-1 {newKind === 'device' ? 'preset-filled-primary' : 'preset-tonal'}"
					onclick={() => {
						newKind = 'device';
						const selected = deviceState.selectedDevice;
						if (selected?.transportId !== null && selected?.transportId !== undefined) {
							deviceTarget ||= JSON.stringify([selected.serial, selected.transportId]);
						}
					}}
				>
					Device ADB Console
				</button>
				<button
					class="btn flex-1 {newKind === 'android' ? 'preset-filled-primary' : 'preset-tonal'}"
					onclick={() => {
						newKind = 'android';
					}}
				>
					Android Shell
				</button><button
					class="btn flex-1 {newKind === 'local' ? 'preset-filled-primary' : 'preset-tonal'}"
					onclick={() => (newKind = 'local')}
				>
					Local System Shell
				</button>
			</div>
			{#if newKind === 'local'}
				<p class="text-sm">
					This opens an interactive shell as your current OS user. Input and output are not saved.
				</p>
				{#if localAvailabilityError}<p class="text-xs text-warning-700-300" role="alert">
						Could not verify local shell availability. Close and reopen this dialog to retry.
					</p>
				{:else if localAvailability === null}<p class="text-xs opacity-70" role="status">
						Checking platform support…
					</p>
				{:else if !localAvailability.supported}<p
						class="text-xs text-warning-700-300"
						role="status"
					>
						Local interactive shells are currently available on Linux only.
					</p>{/if}
			{/if}
			{#if newKind === 'device' || newKind === 'android'}
				<p class="text-sm">
					{newKind === 'android'
						? 'This opens an interactive remote shell on exactly the selected transport. Input and output are not saved.'
						: 'This console is permanently bound to the chosen device identity. Its binding cannot be changed later.'}
				</p>
				<label class="label">
					<span>Available device</span><select
						class="select"
						bind:value={deviceTarget}
						disabled={!eligibleDevices.length}
					>
						<option value="">
							Choose a device…
						</option>{#each eligibleDevices as device (`${device.serial}:${device.transportId}`)}<option
								value={JSON.stringify([device.serial, device.transportId])}
							>
								{sanitizeTerminalText((device.model || device.serial).slice(0, 128))} · {sanitizeTerminalText(
									device.serial.slice(0, 128)
								)}
							</option>{/each}
					</select>
				</label>
				{#if !eligibleDevices.length}<p class="text-xs text-warning-700-300">
						No unambiguous, authorized devices with a current transport identity are available.
					</p>{/if}
			{/if}
			{#if actionError}<p class="text-error-600-300 text-sm" role="alert">{actionError}</p>{/if}
			<footer class="flex justify-end gap-2">
				<button class="btn preset-tonal" disabled={createBusy} onclick={() => (showNew = false)}>
					Cancel
				</button><button
					class="preset-filled-primary btn"
					disabled={createBusy ||
						!terminalState.available ||
						((newKind === 'device' || newKind === 'android') && !deviceTarget) ||
						(newKind === 'local' && localAvailability?.supported !== true)}
					onclick={() => createSession()}
				>
					{createBusy
						? 'Creating…'
						: newKind === 'local'
							? 'Open Local Shell'
							: newKind === 'android'
								? 'Open Android Shell'
								: 'Create Console'}
				</button>
			</footer>
		</Dialog.Content>
	</Dialog.Positioner>
</Dialog>

<Dialog
	open={showClose !== null}
	onOpenChange={(details) => {
		if (!details.open && !closeBusy) showClose = null;
	}}
>
	<Dialog.Backdrop class="fixed inset-0 z-40 bg-black/50" />
	<Dialog.Positioner class="fixed inset-0 z-50 flex items-center justify-center p-4">
		<Dialog.Content
			class="w-full max-w-md space-y-4 card preset-filled-surface-100-900 p-5 shadow-xl"
		>
			<Dialog.Title class="h4">Close terminal session?</Dialog.Title>
			{#if showClose}<Dialog.Description class="text-sm">
					{canCloseWithoutConfirmation(showClose)
						? 'This session and its local scrollback will be closed.'
						: 'An execution or output stream is still unsettled. Closing requests cancellation and cleanup. The session will remain visible if cleanup cannot be confirmed.'}
				</Dialog.Description>{/if}
			<div class="flex justify-end gap-2">
				<button class="btn preset-tonal" disabled={closeBusy} onclick={() => (showClose = null)}>
					Keep Open
				</button><button
					class="preset-filled-error btn"
					disabled={closeBusy || !showClose}
					onclick={() => confirmClose()}
				>
					{closeBusy ? 'Closing…' : 'Close Session'}
				</button>
			</div>
		</Dialog.Content>
	</Dialog.Positioner>
</Dialog>
