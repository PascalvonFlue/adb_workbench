<script lang="ts">
	import { onDestroy } from 'svelte';
	import { Progress } from '@skeletonlabs/skeleton-svelte';
	import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
	import { serverState } from '#lib/state/adbServer.state.svelte.ts';
	import { connectivityState } from '#lib/state/connectivity.state.svelte.ts';
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import type { MdnsService } from '#lib/types/adb.types.ts';
	import { mdnsMessageKind } from '#lib/utils/mdnsPresentation.policy.ts';
	import { getDeviceName, getDeviceStateLabel } from '#lib/utils/device.utils.ts';
	import { discoveryServicePresentation } from '#lib/utils/discoveryConnection.policy.ts';
	import { RefreshCw } from 'lucide-svelte';

	interface Props {
		active: boolean;
		onUseConnection: (service: MdnsService) => void;
		onUseManualConnection: (service: MdnsService) => void;
		onUsePairing: (service: MdnsService) => void;
		onGoToDevice: (serial: string, transportId: number) => void;
	}

	let { active, onUseConnection, onUseManualConnection, onUsePairing, onGoToDevice }: Props =
		$props();
	let expanded = $state(false);
	const actionsDisabled = $derived(
		!active ||
			mdnsState.stale ||
			mdnsState.refreshing ||
			!['available', 'indeterminate'].includes(mdnsState.status) ||
			connectivityState.busy
	);
	const messageKind = $derived(
		mdnsMessageKind(mdnsState.status, mdnsState.snapshot?.services.length ?? null)
	);

	$effect(() => {
		if (active && expanded) mdnsState.start();
		else mdnsState.stop();
	});

	onDestroy(() => mdnsState.stop());

	function handleToggle(event: Event) {
		expanded = (event.currentTarget as HTMLDetailsElement).open;
	}

	function statusLabel(): string {
		switch (mdnsState.status) {
			case 'notChecked':
				return 'Not checked';
			case 'available':
				return 'Available';
			case 'indeterminate':
				return 'Status unknown';
			case 'unsupported':
				return 'Unsupported';
			case 'unavailable':
				return 'Unavailable';
			case 'serverUnavailable':
				return 'ADB server unavailable';
			case 'timedOut':
				return 'Request timed out';
			case 'invalidResponse':
				return 'Invalid server response';
			default:
				return 'Discovery error';
		}
	}

	function refreshTime(value: number | null): string {
		return value === null ? 'Not yet refreshed' : new Date(value).toLocaleTimeString();
	}

	function correlationFor(serviceId: string) {
		return mdnsState.correlationFor(serviceId);
	}

	function deviceName(serial: string, transportId: number): string {
		const device = deviceState.devices.find(
			(item) => item.serial === serial && item.transportId === transportId
		);
		return device ? getDeviceName(device) : serial;
	}

	function correlationLabel(usability: string): string {
		if (usability === 'usable') return 'Connected';
		if (usability === 'offline') return 'Offline';
		if (usability === 'unauthorized') return 'Unauthorized';
		return 'Connection not ready';
	}
</script>

<details
	class="rounded-container border border-surface-300 dark:border-surface-700"
	ontoggle={handleToggle}
>
	<summary
		class="flex cursor-pointer flex-wrap items-center justify-between gap-2 p-3 text-sm font-medium"
	>
		<span>Nearby devices</span>
		<span class="badge preset-tonal">{statusLabel()}</span>
	</summary>
	{#if expanded}
		<div class="flex flex-col gap-2 border-t border-surface-300 p-3 dark:border-surface-700">
			<div class="flex flex-wrap items-center justify-between gap-2">
				<button
					type="button"
					class="btn preset-tonal btn-sm"
					disabled={!active || mdnsState.refreshing || !serverState.available}
					aria-busy={mdnsState.refreshing}
					onclick={() => mdnsState.refreshNearby(true)}
				>
					<RefreshCw size={14} class={mdnsState.refreshing ? 'animate-spin' : ''} />
					{mdnsState.refreshing ? 'Refreshing…' : 'Refresh'}
				</button>
			</div>

			{#if mdnsState.lastSuccessfulAt !== null}<p class="text-xs opacity-65">
					Updated {refreshTime(mdnsState.lastSuccessfulAt)}
				</p>{/if}

			{#if mdnsState.refreshing && !mdnsState.snapshot}
				<Progress value={null}>
					<Progress.Label class="text-xs">Checking wireless services…</Progress.Label>
					<Progress.Track><Progress.Range /></Progress.Track>
				</Progress>
			{/if}
			{#if mdnsState.stale}
				<p class="card preset-tonal-warning p-2 text-xs" role="status">
					Showing stale results. Refresh before using an endpoint.
				</p>
			{/if}
			{#if mdnsState.error && !mdnsState.errorIsTransient}<p
					class="card preset-tonal-error p-2 text-sm"
					role="alert"
				>
					{mdnsState.error}
				</p>{/if}
			{#if messageKind === 'unsupported'}
				<p class="text-sm opacity-70">
					This ADB server does not support discovery. You can still enter a host and port.
				</p>
			{:else if messageKind === 'unavailable'}
				<p class="card preset-tonal-warning p-2 text-sm" role="status">
					The ADB server reports that nearby-device discovery is unavailable. No discovery results
					can be treated as current.
				</p>
			{:else if messageKind === 'indeterminateEmpty'}
				<p class="card preset-tonal-warning p-2 text-sm" role="status">
					The server did not report discovery status. No services were returned.
				</p>
				<p class="text-xs opacity-70">
					Some ADB builds may not provide functional discovery. The managed runtime may be more
					compatible; manual pairing and connection remain available.
				</p>
			{:else if messageKind === 'indeterminateWithServices'}
				<p class="card preset-tonal-warning p-2 text-sm" role="status">
					The server did not report discovery status. The returned service records are shown below.
				</p>
			{/if}
			{#if mdnsState.snapshot?.services.length}
				<ul class="divide-y divide-surface-300 dark:divide-surface-700">
					{#each mdnsState.snapshot.services as service (service.id)}
						{@const correlation = correlationFor(service.id)}
						{@const presentation = discoveryServicePresentation(
							service.action,
							correlation,
							mdnsState.stale
						)}
						<li class="flex flex-wrap items-center justify-between gap-2 py-2">
							<div class="min-w-0">
								<p class="text-sm font-medium break-all">{service.instanceName}</p>
								<p class="font-mono text-xs opacity-70">
									{service.serviceType} · {service.endpoint ?? service.advertisedEndpoint}
								</p>
							</div>
							{#if service.action === 'connect'}
								<div class="flex flex-col items-end gap-1">
									{#if presentation === 'uncertain'}
										<span class="badge preset-tonal-warning">Connection status unknown</span>
										<p class="max-w-64 text-right text-xs opacity-70">
											Existing connection could not be verified; this does not confirm
											disconnection.
										</p>
										<button
											type="button"
											class="btn preset-tonal btn-sm"
											disabled={actionsDisabled ||
												!service.host ||
												!service.port ||
												!serverState.available}
											onclick={() => onUseManualConnection(service)}
										>
											Enter endpoint manually
										</button>
									{:else if presentation === 'existing' && correlation}
										<span class="badge preset-tonal">
											{correlation.outcome === 'multipleMatches'
												? 'Multiple connections'
												: correlationLabel(correlation.matches[0].usability)}
										</span>
										{#each correlation.matches as match (`${match.serial}:${match.transportId}`)}
											<div class="flex items-center gap-2 text-xs">
												<span>
													{deviceName(match.serial, match.transportId)} · {match.usability ===
													'ineligible'
														? getDeviceStateLabel(match.state)
														: correlationLabel(match.usability)} · Transport {match.transportId}
												</span>
												<button
													type="button"
													class="btn preset-tonal-primary btn-sm"
													disabled={!active || connectivityState.busy || mdnsState.refreshing}
													onclick={() => onGoToDevice(match.serial, match.transportId)}
												>
													{match.usability === 'usable' ? 'Go to device' : 'Review device'}
												</button>
											</div>
										{/each}
									{:else if presentation === 'noMatch'}
										<button
											type="button"
											class="btn preset-tonal-primary btn-sm"
											disabled={actionsDisabled ||
												!service.host ||
												!service.port ||
												!service.endpoint ||
												!serverState.available}
											onclick={() => onUseConnection(service)}
										>
											Connect
										</button>
									{/if}
								</div>
							{:else if service.action === 'pair'}
								<button
									type="button"
									class="btn preset-tonal-primary btn-sm"
									disabled={actionsDisabled ||
										!service.host ||
										!service.port ||
										!serverState.available}
									onclick={() => onUsePairing(service)}
								>
									Use pairing endpoint
								</button>
							{:else}
								<span class="text-xs opacity-60">No action available</span>
							{/if}
						</li>
					{/each}
				</ul>
			{:else if messageKind === 'emptyAvailable' && !mdnsState.stale}
				<p class="text-sm opacity-70">No devices discovered.</p>
			{/if}
			{#if mdnsState.snapshot?.skippedRecords}
				<p class="text-xs text-warning-700-300" role="status">
					{mdnsState.snapshot.skippedRecords} result(s) could not be displayed.
				</p>
			{/if}
		</div>
	{/if}
</details>
