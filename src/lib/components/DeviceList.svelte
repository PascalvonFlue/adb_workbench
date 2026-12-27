<script lang="ts">
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import { devicePresentationState } from '#lib/state/devicePresentation.state.svelte.ts';
	import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
	import {
		getDeviceName,
		getDeviceStatePreset,
		getDeviceStateLabel,
		getDeviceConnectionLabel
	} from '#lib/utils/device.utils.ts';
	import { RefreshCw, Smartphone } from 'lucide-svelte';
	import AddDeviceDialog from '#lib/components/AddDeviceDialog.svelte';

	const presentations = $derived(devicePresentationState.entries);

	function isSelected(serial: string, transportId: number | null, continuityId: string | null) {
		const selected = deviceState.selectedIdentity;
		return Boolean(
			selected &&
			!deviceState.selectionLost &&
			selected.serial === serial &&
			selected.transportId === transportId &&
			selected.continuityId === continuityId
		);
	}

	function select(serial: string, transportId: number | null) {
		deviceState.select(serial, transportId);
	}

	function displayTime(value: number) {
		return new Date(value).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
	}
</script>

<section class="flex flex-col gap-3">
	<header class="flex flex-col gap-2 px-2">
		<div class="flex items-center justify-between gap-2">
			<h4 class="h4">Devices</h4>
			<button
				type="button"
				class="btn preset-tonal-surface btn-sm"
				disabled={mdnsState.refreshing}
				aria-busy={mdnsState.refreshing}
				title="Refresh verified device associations"
				onclick={() => void mdnsState.refresh()}
			>
				<RefreshCw size={15} class={mdnsState.refreshing ? 'animate-spin' : ''} />
				<span>{mdnsState.refreshing ? 'Refreshing…' : 'Refresh'}</span>
			</button>
		</div>
		<AddDeviceDialog />
	</header>

	{#if mdnsState.error}
		<p class="px-2 text-xs text-warning-700-300" role="status">
			Discovery refresh failed. Existing verified associations remain subject to current connection
			identity.
		</p>
	{:else if mdnsState.snapshot && mdnsState.status !== 'available' && mdnsState.status !== 'notChecked'}
		<p class="px-2 text-xs opacity-70" role="status">
			Discovery is unavailable; no new transport associations were established.
		</p>
	{/if}

	<div class="flex flex-col gap-2">
		{#each presentations as presentation (presentation.key)}
			{#if presentation.kind === 'group'}
				<article class="flex flex-col gap-2 card preset-tonal-surface p-3">
					<header class="flex min-w-0 items-center gap-2">
						<Smartphone size={18} class="shrink-0" />
						<span class="min-w-0 flex-1 truncate font-medium">
							{getDeviceName(presentation.members[0].device)}
						</span>
						<span class="badge preset-tonal-success">Online</span>
					</header>
					<div class="flex flex-col gap-1">
						{#each presentation.members as member (member.continuityId + ':' + member.device.serial + ':' + member.device.transportId)}
							{@const device = member.device}
							{@const selected = isSelected(device.serial, device.transportId, member.continuityId)}
							<button
								type="button"
								class="flex w-full min-w-0 flex-col items-start gap-1 rounded-lg p-2 text-left outline-none focus-visible:ring-2 focus-visible:ring-primary-500
									{selected ? 'preset-tonal-primary' : 'preset-tonal'}
									{deviceState.stale ? 'opacity-70' : ''}"
								disabled={!deviceState.canSelect(device.serial, device.transportId)}
								aria-pressed={selected}
								title={device.serial}
								onclick={() => select(device.serial, device.transportId)}
							>
								<span class="flex w-full min-w-0 flex-wrap items-center gap-1">
									<span class="badge preset-tonal-surface">{getDeviceConnectionLabel(device)}</span>
									{#if device.transportId !== null}
										<span class="badge preset-tonal-surface">Transport {device.transportId}</span>
									{/if}
									<span class="badge {getDeviceStatePreset(device.state)}">
										{getDeviceStateLabel(device.state)}
									</span>
									{#if selected}<span class="preset-filled-primary badge">Selected</span>{/if}
									{#if deviceState.stale}<span class="badge preset-tonal-warning">
											Last known
										</span>{/if}
								</span>
								<span class="w-full text-xs break-all opacity-70">{device.serial}</span>
							</button>
						{/each}
					</div>
					<p
						class="truncate text-[0.7rem] opacity-60"
						title="Previously matched to {presentation.serviceInstance} ({presentation.serviceType})"
					>
						Last matched to Nearby Devices · {displayTime(presentation.verifiedAtUnixMs)}
					</p>
				</article>
			{:else}
				{@const device = presentation.member.device}
				{@const selected = isSelected(
					device.serial,
					device.transportId,
					presentation.member.continuityId
				)}
				<button
					type="button"
					class="flex w-full flex-col gap-2 card p-3 text-left
						{deviceState.stale ? 'opacity-70' : ''}
						{selected ? 'preset-tonal-primary' : 'preset-tonal-surface'}"
					disabled={!deviceState.canSelect(device.serial, device.transportId)}
					aria-pressed={selected}
					title={device.serial}
					onclick={() => select(device.serial, device.transportId)}
				>
					<div class="flex items-center gap-2">
						<Smartphone size={18} class="shrink-0" />
						<span class="min-w-0 flex-1 truncate font-medium">{getDeviceName(device)}</span>
						<span class="badge {getDeviceStatePreset(device.state)}">
							{getDeviceStateLabel(device.state)}
						</span>
						{#if selected}<span class="preset-filled-primary badge">Selected</span>{/if}
						{#if deviceState.stale}<span class="badge preset-tonal-warning">Last known</span>{/if}
					</div>
					<p class="text-xs break-all opacity-70">{device.serial}</p>
					<div class="flex flex-wrap items-center gap-1">
						<span class="badge preset-tonal-surface">{getDeviceConnectionLabel(device)}</span>
						{#if device.transportId !== null}
							<span class="badge preset-tonal-surface">Transport {device.transportId}</span>
						{/if}
					</div>
				</button>
			{/if}
		{/each}
	</div>

	{#if presentations.length === 0}
		<div class="flex flex-col items-center gap-2 card preset-tonal-surface p-4 text-center">
			<Smartphone size={28} class="opacity-50" />
			{#if deviceState.status === 'stopped'}
				<p class="text-sm font-medium">Monitoring stopped</p>
				<p class="text-xs opacity-70">Start monitoring to discover devices.</p>
			{:else if deviceState.status === 'running' && deviceState.initialized}
				<p class="text-sm font-medium">No connected devices</p>
			{:else}
				<p class="text-sm font-medium">Waiting for devices</p>
			{/if}
		</div>
	{/if}
</section>
