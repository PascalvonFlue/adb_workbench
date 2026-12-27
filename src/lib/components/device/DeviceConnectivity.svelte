<script lang="ts">
	import type { AdbDevice } from '#lib/types/adb.types.ts';
	import {
		getDeviceConnectionLabel,
		getDeviceStatePreset,
		getDeviceStateLabel
	} from '#lib/utils/device.utils.ts';
	import {
		canDisconnectNetworkDevice,
		canRequestDeviceDisconnect
	} from '#lib/utils/device.utils.ts';
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import { serverState } from '#lib/state/adbServer.state.svelte.ts';
	import { connectivityState } from '#lib/state/connectivity.state.svelte.ts';
	import DisconnectDeviceAction from '#lib/components/DisconnectDeviceAction.svelte';
	import PortMappingInspection from '#lib/components/device/PortMappingInspection.svelte';

	interface Props {
		device: AdbDevice;
		active: boolean;
	}

	let { device, active }: Props = $props();
	const disconnectEligible = $derived(
		canRequestDeviceDisconnect(
			device,
			deviceState,
			connectivityState.busy,
			serverState.status?.status ?? null,
			serverState.stale
		) && serverState.available
	);
</script>

<div class="flex flex-col gap-4">
	<section class="card preset-filled-surface-100-900 p-4">
		<h4 class="mb-4 h4">Connection</h4>

		<dl class="grid grid-cols-2 items-center gap-3 text-sm">
			<dt class="opacity-70">Connection type</dt>
			<dd>{getDeviceConnectionLabel(device)}</dd>

			<dt class="opacity-70">USB path</dt>
			<dd>{device.usb ?? 'Not reported'}</dd>

			<dt class="opacity-70">Connection state</dt>
			<dd>
				<span class="badge {getDeviceStatePreset(device.state)}">
					{getDeviceStateLabel(device.state)}
				</span>
			</dd>
		</dl>
		{#if canDisconnectNetworkDevice(device)}
			<div
				class="mt-4 flex flex-wrap items-center gap-3 border-t border-surface-300 pt-4 dark:border-surface-700"
			>
				<DisconnectDeviceAction {device} disabled={!disconnectEligible} />
				{#if serverState.status && !serverState.stale && !['reachable', 'discoveryUnsupported'].includes(serverState.status.status)}
					<p class="text-sm text-warning-700-300" role="status">
						Recent server status temporarily blocks disconnect. Refresh in Settings → ADB.
					</p>
				{/if}
			</div>
		{/if}
	</section>

	<PortMappingInspection {device} {active} />
</div>
