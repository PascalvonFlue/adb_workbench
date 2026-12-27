<script lang="ts">
	import { connectivityState } from '#lib/state/connectivity.state.svelte.ts';
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import { devicePresentationState } from '#lib/state/devicePresentation.state.svelte.ts';
	import { serverState } from '#lib/state/adbServer.state.svelte.ts';
	import { workbenchState } from '#lib/state/workbench.state.svelte.ts';

	function serverStatusLabel(status: string | undefined): string {
		switch (status) {
			case 'reachable':
				return 'reachable';
			case 'discoveryUnsupported':
				return 'reachable · discovery unsupported';
			case 'notListening':
				return 'not listening';
			case 'timedOut':
				return 'timed out';
			case 'invalidConfiguration':
				return 'invalid endpoint';
			case 'invalidProtocolResponse':
				return 'invalid response';
			case 'connectionFailed':
				return 'connection failed';
			default:
				return 'not checked';
		}
	}
</script>

<div class="flex flex-wrap items-center gap-x-3 gap-y-1" aria-label="Application status">
	{#if !deviceState.initialized}
		<span>Device entries: not checked</span>
		<span>Connections: not checked</span>
	{:else if devicePresentationState.authoritative}
		<span>
			Device entries: {devicePresentationState.entryOnlineCount} online · {devicePresentationState.entryTotalCount}
			total
		</span>
		<span>
			Connections: {devicePresentationState.transportOnlineCount} online · {devicePresentationState.transportTotalCount}
			total
		</span>
	{:else}
		<span>
			Device entries: last known {devicePresentationState.entryTotalCount} total · status unavailable
		</span>
		<span>
			Connections: last known {devicePresentationState.transportTotalCount} total · status unavailable
		</span>
	{/if}
	{#if deviceState.initialized}<span
			class="opacity-60"
			title="These counts describe presentation entries and tracker rows, not physical hardware."
		>
			Unassociated connections count separately
		</span>{/if}
	{#if deviceState.initialized && deviceState.stale}<span>Tracker data stale</span>{/if}
	<span>
		Tracker: {deviceState.status}{#if deviceState.retryInMs !== null && deviceState.status === 'retrying'}
			· retry in {Math.ceil(deviceState.retryInMs / 1000)}s{/if}
	</span>
	<span>
		ADB: {serverState.lifecycle}{#if serverState.stale}
			· stale{/if}
	</span>
	{#if !serverState.available && serverState.lifecycle !== 'checking'}
		<span class="text-warning-700-300" role="status">
			Device operations temporarily disabled: {serverState.unavailableReason ??
				serverStatusLabel(serverState.status?.status)}
		</span>
		{#if serverState.lifecycle === 'notListening'}<button
				class="btn preset-tonal btn-xs"
				onclick={async () => {
					await serverState.runLifecycle('start');
				}}
			>
				Start ADB
			</button>
		{:else}<button
				class="btn preset-tonal btn-xs"
				onclick={() => workbenchState.navigate('settings')}
			>
				ADB server settings
			</button>{/if}
	{/if}
	{#if connectivityState.busy}<span role="status">
			{connectivityState.operation} in progress
		</span>{/if}
</div>
