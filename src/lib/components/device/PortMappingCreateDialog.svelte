<script lang="ts">
	import { Dialog } from '@skeletonlabs/skeleton-svelte';
	import type { MappingOperationResult, PortMappingDirection } from '#lib/types/adb.types.ts';
	import { getMappingPortValidationError } from '#lib/utils/mappingPort.utils.ts';
	import { getAdbErrorMessage } from '#lib/utils/adb.utils.ts';

	interface Props {
		direction: PortMappingDirection;
		deviceLabel: string;
		identityKey: string;
		disabled: boolean;
		onCreate: (
			sourcePort: string,
			destinationPort: string
		) => Promise<MappingOperationResult | null>;
	}

	let { direction, deviceLabel, identityKey, disabled, onCreate }: Props = $props();
	let open = $state(false);
	let sourcePort = $state('');
	let destinationPort = $state('');
	let error = $state<string | null>(null);
	let submitting = $state(false);
	let previousIdentity = $state<string | null>(null);

	const sourceLabel = $derived(direction === 'forward' ? 'Host port' : 'Device port');
	const destinationLabel = $derived(direction === 'forward' ? 'Device port' : 'Host port');
	const directionLabel = $derived(direction === 'forward' ? 'forward' : 'reverse');

	$effect(() => {
		if (previousIdentity === null) {
			previousIdentity = identityKey;
			return;
		}
		if (identityKey !== previousIdentity) {
			previousIdentity = identityKey;
			open = false;
			reset();
		}
	});

	function handleOpenChange(details: { open: boolean }) {
		if (!details.open && submitting) return;
		open = details.open;
		if (!open) reset();
	}

	function reset() {
		sourcePort = '';
		destinationPort = '';
		error = null;
	}

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		error =
			getMappingPortValidationError(sourcePort) ?? getMappingPortValidationError(destinationPort);
		if (error || submitting) return;
		submitting = true;
		try {
			const result = await onCreate(sourcePort, destinationPort);
			if (result && result.outcome !== 'conflict') {
				open = false;
				reset();
			} else if (result) error = result.message;
		} catch (cause) {
			error = getAdbErrorMessage(cause);
		} finally {
			submitting = false;
		}
	}
</script>

<Dialog {open} onOpenChange={handleOpenChange}>
	<Dialog.Trigger class="btn preset-tonal" {disabled}>Add</Dialog.Trigger>
	<Dialog.Backdrop class="fixed inset-0 z-40 bg-black/50" />
	<Dialog.Positioner class="fixed inset-0 z-50 flex items-center justify-center p-4">
		<Dialog.Content class="w-full max-w-md card preset-filled-surface-100-900 p-4 shadow-xl">
			<header class="flex items-center justify-between gap-3">
				<Dialog.Title class="h4">Add {directionLabel} mapping</Dialog.Title>
			</header>
			<p class="mt-1 text-xs opacity-65">{deviceLabel}</p>
			<form class="mt-4 flex flex-col gap-3" onsubmit={submit}>
				<label class="flex flex-col gap-1 text-sm">
					{sourceLabel}
					<input
						class="input font-mono"
						type="text"
						inputmode="numeric"
						bind:value={sourcePort}
						required
					/>
				</label>
				<label class="flex flex-col gap-1 text-sm">
					{destinationLabel}
					<input
						class="input font-mono"
						type="text"
						inputmode="numeric"
						bind:value={destinationPort}
						required
					/>
				</label>
				{#if error}<p class="text-sm text-error-700-300" role="alert">{error}</p>{/if}
				{#if submitting}<p class="text-xs opacity-65" role="status">
						Request in progress; it cannot be cancelled.
					</p>{/if}
				<footer class="flex justify-end gap-2">
					<button
						type="button"
						class="preset-ghost-surface btn"
						onclick={() => handleOpenChange({ open: false })}
						disabled={submitting}
					>
						Cancel
					</button>
					<button
						type="submit"
						class="btn preset-filled-primary-500"
						disabled={disabled || submitting}
						aria-busy={submitting}
					>
						{submitting ? 'Creating…' : 'Create'}
					</button>
				</footer>
			</form>
		</Dialog.Content>
	</Dialog.Positioner>
</Dialog>
