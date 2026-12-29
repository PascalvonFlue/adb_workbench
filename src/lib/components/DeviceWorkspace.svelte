<script lang="ts">
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import {
		getDeviceName,
		getDeviceConnectionLabel,
		getDeviceStatePreset,
		getDeviceStateLabel
	} from '#lib/utils/device.utils.ts';
	import { Tabs } from '@skeletonlabs/skeleton-svelte';
	import { Smartphone, LayoutDashboard, Network, PackageOpen } from 'lucide-svelte';
	import DeviceConnectivity from './device/DeviceConnectivity.svelte';
	import DeviceOverview from './device/DeviceOverview.svelte';
	import DeviceApplications from './device/DeviceApplications.svelte';

	const device = $derived(deviceState.selectedDevice);
	const selectedKey = $derived(
		device
			? `${device.serial}:${device.transportId ?? 'none'}:${deviceState.selectedIdentity?.continuityId ?? 'unknown'}`
			: ''
	);
	let activeTab = $state('overview');
</script>

{#if device}
	<div class="flex flex-col gap-4">
		<!-- Device header -->
		<header class="flex items-center justify-between gap-4">
			<div class="flex min-w-0 items-center gap-3">
				<div class="shrink-0 card preset-tonal-primary p-3">
					<Smartphone size={28} />
				</div>

				<div class="min-w-0">
					<h3 class="truncate h3">
						{getDeviceName(device)}
					</h3>

					<p class="text-sm break-all opacity-70">
						{device.serial}
					</p>
				</div>
			</div>

			<div class="flex shrink-0 flex-wrap items-center gap-2">
				<span class="badge preset-tonal">
					{getDeviceConnectionLabel(device)}
				</span>

				<span class="badge {getDeviceStatePreset(device.state)}">
					{getDeviceStateLabel(device.state)}
				</span>
			</div>
		</header>

		{#if deviceState.error}
			<div class="card preset-tonal-warning p-3" role="status">
				<p class="text-sm">Showing last known device data.</p>
			</div>
		{/if}

		<!-- Device navigation -->
		{#key selectedKey}
			<Tabs value={activeTab} onValueChange={(details) => (activeTab = details.value)}>
				<Tabs.List>
					<Tabs.Trigger value="overview">
						<LayoutDashboard size={16} />
						<span>Overview</span>
					</Tabs.Trigger>

					<Tabs.Trigger value="connectivity">
						<Network size={16} />
						<span>Connectivity</span>
					</Tabs.Trigger>

					<Tabs.Trigger value="applications">
						<PackageOpen size={16} />
						<span>Applications</span>
					</Tabs.Trigger>

					<Tabs.Indicator />
				</Tabs.List>

				<Tabs.Content value="overview">
					<div class="pt-4">
						<DeviceOverview {device} />
					</div>
				</Tabs.Content>

				<Tabs.Content value="connectivity">
					<div class="pt-4">
						<DeviceConnectivity {device} active={activeTab === 'connectivity'} />
					</div>
				</Tabs.Content>

				<Tabs.Content value="applications">
					<div class="pt-4">
						<DeviceApplications {device} active={activeTab === 'applications'} />
					</div>
				</Tabs.Content>
			</Tabs>
		{/key}
	</div>
{:else}
	<div class="flex min-h-64 flex-col items-center justify-center gap-3 p-8 text-center">
		<div class="card preset-tonal-surface p-4">
			<Smartphone size={40} />
		</div>

		{#if deviceState.selectionLost}
			<h4 class="h4">Selected connection unavailable</h4>
			<p class="text-sm opacity-70">
				The selected transport changed or disappeared. Choose a current connection or switch to
				Global ADB.
			</p>
		{:else}
			<h4 class="h4">No device selected</h4>
			<p class="text-sm opacity-70">Select a device from the sidebar to get started.</p>
		{/if}
	</div>
{/if}
