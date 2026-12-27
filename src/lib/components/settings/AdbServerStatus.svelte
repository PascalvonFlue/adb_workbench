<script lang="ts">
	import { onMount } from 'svelte';
	import { Dialog, Progress } from '@skeletonlabs/skeleton-svelte';
	import { serverState } from '#lib/state/adbServer.state.svelte.ts';
	import type { DiagnosticSeverity } from '#lib/utils/adbDiagnostics.policy.ts';
	let { severity }: { severity?: DiagnosticSeverity } = $props();
	const sectionTone = $derived(
		severity === 'error'
			? 'border-2 border-error-500'
			: severity === 'warning'
				? 'border-2 border-warning-500'
				: severity === 'information'
					? 'border-2 border-primary-500'
					: 'border border-surface-300-700'
	);
	let confirmAction = $state<'stop' | 'restart' | null>(null);
	let actionBusy = $state(false);
	let confirmationOpen = $state(false);
	async function refreshServer(manual = false) {
		await serverState.refresh(manual);
	}
	async function runAction(action: 'start' | 'stop' | 'restart') {
		actionBusy = true;
		await serverState.runLifecycle(action);
		actionBusy = false;
	}

	onMount(() => {
		void serverState.refresh();
	});

	function statusLabel(status: string | undefined): string {
		switch (status) {
			case 'reachable':
				return 'Reachable';
			case 'discoveryUnsupported':
				return 'Reachable · extended discovery unsupported';
			case 'notListening':
				return 'Not listening';
			case 'timedOut':
				return 'Timed out';
			case 'invalidConfiguration':
				return 'Invalid endpoint';
			case 'invalidProtocolResponse':
				return 'Invalid protocol response';
			case 'connectionFailed':
				return 'Connection failed';
			default:
				return 'Not checked';
		}
	}

	function statusPreset(status: string | undefined): string {
		if (status === 'reachable') return 'badge preset-filled-success-500';
		if (status === 'discoveryUnsupported') return 'badge preset-tonal-warning';
		if (!status) return 'badge preset-tonal-surface';
		return 'badge preset-tonal-error';
	}
</script>

<section
	class="flex flex-col gap-3 card preset-filled-surface-100-900 p-3 {sectionTone}"
	aria-labelledby="adb-server-heading"
>
	<header class="flex flex-wrap items-center justify-between gap-3">
		<div>
			<h3 id="adb-server-heading" class="h5">ADB server</h3>
			{#if severity}<span
					class={severity === 'error'
						? 'badge preset-tonal-error'
						: severity === 'warning'
							? 'badge preset-tonal-warning'
							: 'badge preset-tonal-primary'}
				>
					{severity}
				</span>{/if}
		</div>
		<button
			type="button"
			class="btn preset-tonal btn-sm"
			onclick={() => refreshServer(true)}
			disabled={serverState.refreshing}
			aria-busy={serverState.refreshing}
		>
			{serverState.refreshing ? 'Checking…' : 'Refresh'}
		</button>
		{#if serverState.lifecycle === 'notListening'}
			<button
				class="preset-filled-primary btn btn-sm"
				onclick={() => runAction('start')}
				disabled={actionBusy}
			>
				Start
			</button>
		{:else if serverState.lifecycle === 'running'}
			<button
				class="btn preset-tonal-error btn-sm"
				onclick={() => {
					confirmAction = 'stop';
					confirmationOpen = true;
				}}
				disabled={actionBusy}
			>
				Stop
			</button>
			<button
				class="btn preset-tonal btn-sm"
				onclick={() => {
					confirmAction = 'restart';
					confirmationOpen = true;
				}}
				disabled={actionBusy}
			>
				Restart
			</button>
		{:else if serverState.lifecycle === 'starting'}<span class="text-sm" role="status">
				Starting…
			</span>
		{:else if serverState.lifecycle === 'stopping'}<span class="text-sm" role="status">
				Stopping…
			</span>
		{:else if serverState.lifecycle === 'restarting'}<span class="text-sm" role="status">
				Restarting…
			</span>{/if}
	</header>

	{#if serverState.refreshing && !serverState.status}
		<Progress value={null}>
			<Progress.Label class="text-xs">Checking configured endpoint…</Progress.Label>
			<Progress.Track><Progress.Range /></Progress.Track>
		</Progress>
	{/if}

	{#if serverState.refreshError && !serverState.refreshErrorIsTransient}
		<div class="card preset-tonal-error p-2 text-sm" role="alert">
			<p>{serverState.refreshError}</p>
		</div>
	{/if}

	<div class="flex flex-wrap items-center gap-2">
		<span class={statusPreset(serverState.status?.status)}>
			{statusLabel(serverState.status?.status)}
		</span>
		{#if serverState.stale}<span class="badge preset-tonal-warning">Stale</span>{/if}
	</div>

	<dl
		class="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-sm sm:grid-cols-[auto_1fr_auto_1fr] sm:gap-x-3"
	>
		<dt class="opacity-65">Endpoint</dt>
		<dd class="font-mono break-all">{serverState.status?.endpoint ?? 'Not resolved'}</dd>
		<dt class="opacity-65">Protocol version</dt>
		<dd>{serverState.status?.serverProtocolVersion ?? 'Not reported'}</dd>
		<dt class="opacity-65">Extended discovery</dt>
		<dd>
			{serverState.status?.discoverySupported === null || serverState.status === null
				? 'Not determined'
				: serverState.status.discoverySupported
					? 'Supported'
					: 'Unsupported'}
		</dd>
	</dl>
</section>

<Dialog open={confirmationOpen} onOpenChange={(details) => (confirmationOpen = details.open)}>
	<Dialog.Backdrop class="fixed inset-0 z-40 bg-black/50" />
	<Dialog.Positioner class="fixed inset-0 z-50 flex items-center justify-center p-4">
		<Dialog.Content class="w-full max-w-md card preset-filled-surface-100-900 p-5 shadow-xl">
			<Dialog.Title class="h4">
				{confirmAction === 'stop'
					? 'Stop the shared ADB server?'
					: 'Restart the shared ADB server?'}
			</Dialog.Title>
			<Dialog.Description class="mt-3 text-sm opacity-80">
				This may interrupt other applications, device connections, active mappings, and ongoing
				operations. Workbench will not restore connections or mappings.
			</Dialog.Description>
			<div class="mt-5 flex justify-end gap-2">
				<Dialog.CloseTrigger class="btn preset-tonal">Cancel</Dialog.CloseTrigger>
				<button
					class="btn preset-filled-error-500"
					disabled={actionBusy}
					onclick={async () => {
						const action = confirmAction;
						confirmationOpen = false;
						if (action) await runAction(action);
					}}
				>
					{confirmAction === 'stop' ? 'Stop server' : 'Restart server'}
				</button>
			</div>
		</Dialog.Content>
	</Dialog.Positioner>
</Dialog>
