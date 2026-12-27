<script lang="ts">
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import type { TrackerStatus } from '#lib/types/adb.types.ts';
	import { Progress } from '@skeletonlabs/skeleton-svelte';
	import { Play, Square, RefreshCw } from 'lucide-svelte';
	import type { DiagnosticSeverity } from '#lib/utils/adbDiagnostics.policy.ts';
	let {
		severity,
		centralErrorExplainsTracker = false
	}: { severity?: DiagnosticSeverity; centralErrorExplainsTracker?: boolean } = $props();
	const sectionTone = $derived(
		severity === 'error'
			? 'border-2 border-error-500'
			: severity === 'warning'
				? 'border-2 border-warning-500'
				: severity === 'information'
					? 'border-2 border-primary-500'
					: 'border border-surface-300-700'
	);

	const statusConfig = {
		stopped: {
			label: 'Stopped',
			preset: 'preset-tonal-surface'
		},
		starting: {
			label: 'Starting',
			preset: 'preset-tonal-primary'
		},
		running: {
			label: 'Live',
			preset: 'preset-tonal-success'
		},
		retrying: {
			label: 'Retrying',
			preset: 'preset-tonal-warning'
		}
	} satisfies Record<TrackerStatus, { label: string; preset: string }>;

	const status = $derived(statusConfig[deviceState.status]);
</script>

<section class="flex flex-col gap-3 card preset-filled-surface-100-900 p-3 {sectionTone}">
	<div class="flex items-center justify-between gap-2">
		<span class="text-sm font-medium">Device Discovery</span>
		{#if severity}<span
				class={severity === 'error'
					? 'badge preset-tonal-error'
					: severity === 'warning'
						? 'badge preset-tonal-warning'
						: 'badge preset-tonal-primary'}
			>
				{severity}
			</span>{/if}

		<span class="badge {status.preset}">
			{status.label}
		</span>
	</div>

	{#if deviceState.status === 'starting'}
		<Progress value={null}>
			<Progress.Label>Waiting for devices…</Progress.Label>

			<Progress.Track>
				<Progress.Range />
			</Progress.Track>
		</Progress>
	{/if}

	{#if deviceState.status === 'retrying'}
		<p class="text-xs opacity-70">
			Monitoring interrupted.
			{#if deviceState.retryInMs !== null}
				Retry in {Math.ceil(deviceState.retryInMs / 1000)}s.
			{/if}
		</p>
	{/if}

	{#if deviceState.operationError}
		<div class="card preset-tonal-error p-2 text-xs" role="alert">
			{deviceState.operationError}
		</div>
	{/if}
	{#if deviceState.snapshotError && !centralErrorExplainsTracker}
		<div class="card preset-tonal-error p-2 text-xs" role="alert">
			{deviceState.snapshotError}
		</div>
	{/if}

	{#if deviceState.stale}
		<div class="card preset-tonal-warning p-2 text-xs">Showing stale device data.</div>
	{/if}

	<div class="flex items-center gap-2">
		{#if deviceState.status === 'stopped'}
			<button
				type="button"
				class="btn flex-1 preset-filled-primary-500 btn-sm"
				disabled={deviceState.busy || !deviceState.ready}
				onclick={() => deviceState.start()}
			>
				<Play size={14} />
				Start monitoring
			</button>
		{:else}
			<button
				type="button"
				class="btn flex-1 preset-tonal btn-sm"
				disabled={deviceState.busy || !deviceState.ready}
				onclick={() => deviceState.stop()}
			>
				<Square size={14} />
				Stop monitoring
			</button>
		{/if}

		<button
			type="button"
			class="preset-ghost-surface btn-icon btn-icon-sm"
			disabled={deviceState.busy}
			onclick={() => deviceState.refresh()}
			title="Refresh device list"
			aria-label="Refresh device list"
		>
			<RefreshCw size={16} />
		</button>
	</div>
</section>
