<script lang="ts">
	import type { AdbDevice } from '#lib/types/adb.types.ts';
	import {
		getDeviceName,
		getDeviceStatePreset,
		getDeviceStateLabel,
		getDeviceConnectionLabel
	} from '#lib/utils/device.utils.ts';

	interface Props {
		device: AdbDevice;
	}

	let { device }: Props = $props();
</script>

<div class="flex flex-col gap-4">
	<section class="card preset-filled-surface-100-900 p-4">
		<h4 class="mb-4 h4">Information</h4>

		<dl class="grid grid-cols-2 gap-3 text-sm">
			<dt class="opacity-70">Name</dt>
			<dd>{getDeviceName(device)}</dd>

			<dt class="opacity-70">Model</dt>
			<dd>{device.model ?? 'Unknown'}</dd>

			<dt class="opacity-70">Product</dt>
			<dd>{device.product ?? 'Unknown'}</dd>

			<dt class="opacity-70">Device</dt>
			<dd>{device.device ?? 'Unknown'}</dd>

			<dt class="opacity-70">Serial</dt>
			<dd class="break-all">{device.serial}</dd>
		</dl>
	</section>

	<section class="card preset-filled-surface-100-900 p-4">
		<h4 class="mb-4 h4">Status</h4>

		<dl class="grid grid-cols-2 items-center gap-3 text-sm">
			<dt class="opacity-70">ADB state</dt>
			<dd>
				<span class="badge {getDeviceStatePreset(device.state)}">
					{getDeviceStateLabel(device.state)}
				</span>
			</dd>

			<dt class="opacity-70">Connection</dt>
			<dd>{getDeviceConnectionLabel(device)}</dd>

			<dt class="opacity-70">Transport ID</dt>
			<dd>{device.transportId ?? 'Unknown'}</dd>
		</dl>
	</section>
</div>
