<script lang="ts">
	import { Dialog } from '@skeletonlabs/skeleton-svelte';
	import type { AdbDevice } from '#lib/types/adb.types.ts';
	import { connectivityState } from '#lib/state/connectivity.state.svelte.ts';
	import { getDeviceName } from '#lib/utils/device.utils.ts';
	interface Props {
		device: AdbDevice;
		disabled?: boolean;
	}
	let { device, disabled = false }: Props = $props();
	let open = $state(false);
	const label = $derived(getDeviceName(device));
	async function confirm() {
		if (device.transportId === null) return;
		open = false;
		await connectivityState.disconnect(device.serial, device.transportId);
	}
</script>

<Dialog {open} onOpenChange={(details) => (open = details.open)}>
	<Dialog.Trigger class="btn preset-tonal-error" disabled={disabled || connectivityState.busy}>
		Disconnect
	</Dialog.Trigger>
	<Dialog.Backdrop class="fixed inset-0 z-40 bg-black/50" />
	<Dialog.Positioner class="fixed inset-0 z-50 flex items-center justify-center p-4">
		<Dialog.Content class="w-full max-w-lg card preset-filled-surface-100-900 p-5 shadow-xl">
			<Dialog.Title class="h4">Disconnect {label}?</Dialog.Title>
			<Dialog.Description class="mt-3 text-sm opacity-80">
				This disconnects <span class="font-mono">{device.serial}</span> from the shared ADB server. Other
				applications using this device may be interrupted.
			</Dialog.Description>
			<div class="mt-5 flex justify-end gap-2">
				<Dialog.CloseTrigger class="btn preset-tonal">Cancel</Dialog.CloseTrigger>
				<button
					class="btn preset-filled-error-500"
					type="button"
					disabled={connectivityState.busy}
					onclick={confirm}
				>
					Disconnect device
				</button>
			</div>
		</Dialog.Content>
	</Dialog.Positioner>
</Dialog>
