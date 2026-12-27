<script lang="ts">
	import type {
		AdbDevice,
		MappingOperationResult,
		PortMapping,
		PortMappingDirection,
		PortMappingSnapshot
	} from '#lib/types/adb.types.ts';
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import { connectivityState } from '#lib/state/connectivity.state.svelte.ts';
	import { serverState } from '#lib/state/adbServer.state.svelte.ts';
	import {
		getAdbErrorMessage,
		createAdbForwardMapping,
		createAdbReverseMapping,
		getAdbForwardMappings,
		getAdbReverseMappings,
		removeAdbForwardMapping,
		removeAdbReverseMapping,
		listenPortMappingInvalidation
	} from '#lib/utils/adb.utils.ts';
	import { RefreshCw, Trash2 } from 'lucide-svelte';
	import { onDestroy, onMount } from 'svelte';
	import { Dialog } from '@skeletonlabs/skeleton-svelte';
	import PortMappingCreateDialog from './PortMappingCreateDialog.svelte';
	import { isSafeMappingRemovalEndpoint } from '#lib/utils/mappingPort.utils.ts';
	import {
		mappingInvalidationMatches,
		mappingRefreshWasSuperseded
	} from '#lib/utils/mappingInspection.policy.ts';
	import { showAppToast } from '#lib/utils/toastUtil.ts';
	import { mappingToastSeverity } from '#lib/utils/toastPolicy.ts';

	interface Props {
		device: AdbDevice;
		active: boolean;
	}

	interface InspectionState {
		snapshot: PortMappingSnapshot | null;
		refreshing: boolean;
		error: string | null;
		lastSuccessfulAt: number | null;
		requestRevision: number;
	}
	interface MutationState {
		busy: boolean;
		result: MappingOperationResult | null;
	}

	let { device, active }: Props = $props();
	let forward = $state<InspectionState>({
		snapshot: null,
		refreshing: false,
		error: null,
		lastSuccessfulAt: null,
		requestRevision: 0
	});
	let reverse = $state<InspectionState>({
		snapshot: null,
		refreshing: false,
		error: null,
		lastSuccessfulAt: null,
		requestRevision: 0
	});
	let forwardMutation = $state<MutationState>({ busy: false, result: null });
	let reverseMutation = $state<MutationState>({ busy: false, result: null });
	let removeTarget = $state<{ direction: PortMappingDirection; mapping: PortMapping } | null>(null);
	let identityKey = '';
	let generation = 0;
	let autoStartedKey = '';
	let previousActive = false;
	let previousEligible = false;
	let alive = true;

	const currentKey = $derived(`${device.serial}\u0000${device.transportId ?? 'missing'}`);
	const matchingDevices = $derived(
		deviceState.devices.filter((candidate) => candidate.serial === device.serial)
	);
	const matchingTransportIds = $derived(
		device.transportId === null
			? []
			: deviceState.devices.filter((candidate) => candidate.transportId === device.transportId)
	);
	const identityCurrent = $derived(
		device.transportId !== null &&
			matchingDevices.length === 1 &&
			matchingDevices[0]?.transportId === device.transportId &&
			matchingTransportIds.length === 1
	);
	const eligible = $derived(
		deviceState.initialized &&
			!deviceState.stale &&
			deviceState.status === 'running' &&
			serverState.available &&
			identityCurrent &&
			device.state === 'device'
	);
	const anyMutationBusy = $derived(forwardMutation.busy || reverseMutation.busy);
	const unavailableReason = $derived.by(() => {
		if (!deviceState.initialized) return 'Waiting for a current device snapshot.';
		if (deviceState.stale || deviceState.status !== 'running')
			return 'Device discovery is stopped or its snapshot is stale.';
		if (!identityCurrent) return 'The selected device transport is missing or has changed.';
		if (device.state !== 'device') return 'Device is not online.';
		return null;
	});

	function newInspectionState(): InspectionState {
		return {
			snapshot: null,
			refreshing: false,
			error: null,
			lastSuccessfulAt: null,
			requestRevision: 0
		};
	}

	function errorMessage(error: unknown): string {
		if (
			typeof error === 'object' &&
			error !== null &&
			'code' in error &&
			error.code === 'serviceRejected'
		) {
			return 'The ADB server rejected this port mapping inspection.';
		}
		return getAdbErrorMessage(error);
	}

	async function inspect(
		direction: 'forward' | 'reverse',
		expectedKey: string,
		expectedGeneration: number
	) {
		const state = direction === 'forward' ? forward : reverse;
		if (!active || !eligible || expectedKey !== currentKey) return;
		state.requestRevision++;
		if (state.refreshing) return;
		const serial = device.serial;
		const transportId = device.transportId;
		if (transportId === null) return;
		state.refreshing = true;
		try {
			let completedRevision = -1;
			while (
				alive &&
				expectedGeneration === generation &&
				expectedKey === currentKey &&
				active &&
				eligible
			) {
				const requestRevision = state.requestRevision;
				try {
					const result =
						direction === 'forward'
							? await getAdbForwardMappings(serial, transportId)
							: await getAdbReverseMappings(serial, transportId);
					if (!alive || expectedGeneration !== generation || expectedKey !== currentKey) return;
					if (requestRevision === state.requestRevision) {
						state.snapshot = result;
						state.lastSuccessfulAt = Date.now();
						state.error = null;
					}
				} catch (error) {
					if (!alive || expectedGeneration !== generation || expectedKey !== currentKey) return;
					if (requestRevision === state.requestRevision) state.error = errorMessage(error);
				}
				completedRevision = requestRevision;
				if (!mappingRefreshWasSuperseded(completedRevision, state.requestRevision)) break;
			}
		} finally {
			if (alive && expectedGeneration === generation && expectedKey === currentKey)
				state.refreshing = false;
		}
	}

	function mutationState(direction: PortMappingDirection): MutationState {
		return direction === 'forward' ? forwardMutation : reverseMutation;
	}

	async function createMapping(
		direction: PortMappingDirection,
		sourcePort: string,
		destinationPort: string
	): Promise<MappingOperationResult | null> {
		return runMutation(direction, () =>
			direction === 'forward'
				? createAdbForwardMapping(device.serial, device.transportId!, sourcePort, destinationPort)
				: createAdbReverseMapping(device.serial, device.transportId!, sourcePort, destinationPort)
		);
	}

	function createForwardMapping(sourcePort: string, destinationPort: string) {
		return createMapping('forward', sourcePort, destinationPort);
	}

	function createReverseMapping(sourcePort: string, destinationPort: string) {
		return createMapping('reverse', sourcePort, destinationPort);
	}

	async function removeMapping(): Promise<void> {
		if (!removeTarget) return;
		const { direction, mapping } = removeTarget;
		const result = await runMutation(direction, () =>
			direction === 'forward'
				? removeAdbForwardMapping(device.serial, device.transportId!, mapping.id)
				: removeAdbReverseMapping(device.serial, device.transportId!, mapping.id)
		);
		if (result) removeTarget = null;
	}

	async function runMutation(
		direction: PortMappingDirection,
		request: () => Promise<MappingOperationResult>
	): Promise<MappingOperationResult | null> {
		const operation = mutationState(direction);
		const expectedKey = currentKey;
		const expectedGeneration = generation;
		if (!eligible || operation.busy || device.transportId === null) return null;
		operation.busy = true;
		operation.result = null;
		try {
			const result = await request();
			if (!alive || expectedGeneration !== generation || expectedKey !== currentKey) return null;
			operation.result = result;
			if (mappingToastSeverity(result.outcome) === 'success') {
				if (result.outcome === 'created') showAppToast('MAPPING_CREATE_SUCCESS');
				else showAppToast('MAPPING_REMOVE_SUCCESS');
			} else if (mappingToastSeverity(result.outcome) === 'error') {
				showAppToast('MAPPING_OPERATION_FAILED', { reason: result.message });
			}
			if (
				result.outcome === 'created' ||
				result.outcome === 'removed' ||
				result.outcome === 'unconfirmed'
			) {
				queueMicrotask(() => void inspect(direction, expectedKey, expectedGeneration));
			}
			return result;
		} catch (error) {
			if (alive && expectedGeneration === generation && expectedKey === currentKey) {
				showAppToast('MAPPING_OPERATION_FAILED', { reason: getAdbErrorMessage(error) });
			}
			return null;
		} finally {
			if (alive && expectedGeneration === generation && expectedKey === currentKey) {
				operation.busy = false;
			}
		}
	}

	function canRemove(mapping: PortMapping): boolean {
		return isSafeMappingRemovalEndpoint(mapping.source.raw);
	}

	function refresh(direction: 'forward' | 'reverse') {
		void inspect(direction, currentKey, generation);
	}

	$effect(() => {
		const nextKey = currentKey;
		const keyChanged = nextKey !== identityKey;
		if (keyChanged) {
			identityKey = nextKey;
			generation++;
			forward = newInspectionState();
			reverse = newInspectionState();
			forwardMutation = { busy: false, result: null };
			reverseMutation = { busy: false, result: null };
			removeTarget = null;
			autoStartedKey = '';
		}
		if (
			active &&
			eligible &&
			(!previousActive || !previousEligible || autoStartedKey !== nextKey)
		) {
			autoStartedKey = nextKey;
			const expectedGeneration = generation;
			queueMicrotask(() => {
				void inspect('forward', nextKey, expectedGeneration);
				void inspect('reverse', nextKey, expectedGeneration);
			});
		}
		previousActive = active;
		previousEligible = eligible;
	});

	onMount(() => {
		let disposed = false;
		let unlisten: (() => void) | undefined;
		void listenPortMappingInvalidation((event) => {
			if (
				disposed ||
				!active ||
				!eligible ||
				!mappingInvalidationMatches(event, device.serial, device.transportId, event.direction)
			)
				return;
			const expectedKey = currentKey;
			const expectedGeneration = generation;
			void inspect(event.direction, expectedKey, expectedGeneration);
		}).then((stop) => {
			if (disposed) stop();
			else unlisten = stop;
		});
		return () => {
			disposed = true;
			unlisten?.();
		};
	});

	onDestroy(() => {
		alive = false;
		generation++;
	});

	function endpointSummary(mapping: PortMapping): string {
		return `${mapping.source.raw} → ${mapping.destination.raw}`;
	}

	function timeLabel(timestamp: number | null): string {
		return timestamp === null ? 'Not yet refreshed' : new Date(timestamp).toLocaleTimeString();
	}
</script>

<section class="card preset-filled-surface-100-900 p-4" aria-labelledby="forward-heading">
	<header class="mb-3 flex flex-wrap items-start justify-between gap-2">
		<div>
			<h4 id="forward-heading" class="h4">Port forwarding</h4>
			<p class="text-sm opacity-70">Host → Android device</p>
		</div>
		<div class="flex items-center gap-2">
			<PortMappingCreateDialog
				direction="forward"
				deviceLabel={device.serial}
				identityKey={currentKey}
				disabled={!eligible ||
					connectivityState.busy ||
					anyMutationBusy ||
					forward.snapshot?.availability === 'unsupported' ||
					forwardMutation.result?.outcome === 'unsupported'}
				onCreate={createForwardMapping}
			/>
			<button
				class="btn preset-tonal"
				type="button"
				disabled={!eligible || forward.refreshing || forwardMutation.busy}
				onclick={() => refresh('forward')}
			>
				<RefreshCw size={16} class={forward.refreshing ? 'animate-spin' : ''} />
				<span>{forward.refreshing ? 'Refreshing' : 'Refresh'}</span>
			</button>
		</div>
	</header>
	{#if !eligible}
		<p class="text-sm text-warning-700-300" role="status">{unavailableReason}</p>
	{/if}
	{#if forward.refreshing && !forward.snapshot}<p class="text-sm opacity-70" role="status">
			Loading forward mappings…
		</p>{/if}
	{#if forward.error}<p class="text-sm text-error-700-300" role="alert">{forward.error}</p>{/if}
	{#if !forward.snapshot && !forward.refreshing && !forward.error}
		<p class="text-sm opacity-70">Not inspected.</p>
	{/if}
	{#if forward.snapshot && (!eligible || forward.error)}
		<p class="text-xs opacity-60" role="status">
			Showing the last successful snapshot; it may be stale.
		</p>
	{/if}
	{#if forward.snapshot?.availability === 'unsupported'}
		<p class="text-sm opacity-70" role="status">
			Forward inspection is unsupported by this ADB server.
		</p>
	{:else if forward.snapshot?.mappings.length}
		<ul class="flex flex-col gap-2" aria-label="Forward mappings">
			{#each forward.snapshot.mappings as mapping (mapping.id)}
				<li class="rounded-container border border-surface-300 p-3 dark:border-surface-700">
					<div class="flex items-center justify-between gap-2">
						<p class="font-mono text-sm break-all">{endpointSummary(mapping)}</p>
						<button
							type="button"
							class="preset-ghost-surface btn-icon text-error-700-300 btn-icon-sm"
							title={canRemove(mapping)
								? 'Remove this mapping'
								: 'This endpoint cannot be removed safely'}
							aria-label={`Remove forward mapping ${endpointSummary(mapping)} for ${device.serial}`}
							disabled={!eligible ||
								!canRemove(mapping) ||
								connectivityState.busy ||
								anyMutationBusy}
							onclick={() => (removeTarget = { direction: 'forward', mapping })}
						>
							<Trash2 size={16} />
						</button>
					</div>
					{#if !canRemove(mapping)}<p class="mt-1 text-xs opacity-65">
							Removal unsupported for this endpoint.
						</p>{/if}
				</li>
			{/each}
		</ul>
	{:else if forward.snapshot}
		<p class="text-sm opacity-70">No forward mappings.</p>
	{/if}
	{#if forwardMutation.result?.outcome === 'unconfirmed'}<p
			class="rounded-container preset-tonal-warning p-2 text-sm"
			role="status"
		>
			Forward mapping outcome is unconfirmed. Refresh the mapping list before retrying.
		</p>{/if}
	{#if forwardMutation.result?.outcome === 'conflict'}<p
			class="rounded-container preset-tonal-warning p-2 text-sm"
			role="status"
		>
			The mapping conflicts with an existing mapping. Change the ports and try again.
		</p>{/if}
	{#if forward.lastSuccessfulAt !== null}<p class="mt-3 text-xs opacity-60">
			Updated {timeLabel(forward.lastSuccessfulAt)}
		</p>{/if}
	{#if (forward.snapshot?.skippedRows ?? 0) > 0}
		<p class="mt-1 text-xs text-warning-700-300" role="status">
			Some forward mappings could not be displayed ({forward.snapshot?.skippedRows}).
		</p>
	{/if}
</section>

<section class="card preset-filled-surface-100-900 p-4" aria-labelledby="reverse-heading">
	<header class="mb-3 flex flex-wrap items-start justify-between gap-2">
		<div>
			<h4 id="reverse-heading" class="h4">Reverse port forwarding</h4>
			<p class="text-sm opacity-70">Android device → Host</p>
		</div>
		<div class="flex items-center gap-2">
			<PortMappingCreateDialog
				direction="reverse"
				deviceLabel={device.serial}
				identityKey={currentKey}
				disabled={!eligible ||
					connectivityState.busy ||
					anyMutationBusy ||
					reverse.snapshot?.availability === 'unsupported' ||
					reverseMutation.result?.outcome === 'unsupported'}
				onCreate={createReverseMapping}
			/>
			<button
				class="btn preset-tonal"
				type="button"
				disabled={!eligible || reverse.refreshing || reverseMutation.busy}
				onclick={() => refresh('reverse')}
			>
				<RefreshCw size={16} class={reverse.refreshing ? 'animate-spin' : ''} />
				<span>{reverse.refreshing ? 'Refreshing' : 'Refresh'}</span>
			</button>
		</div>
	</header>
	{#if !eligible}
		<p class="text-sm text-warning-700-300" role="status">{unavailableReason}</p>
	{/if}
	{#if reverse.refreshing && !reverse.snapshot}<p class="text-sm opacity-70" role="status">
			Loading reverse mappings…
		</p>{/if}
	{#if reverse.error}<p class="text-sm text-error-700-300" role="alert">{reverse.error}</p>{/if}
	{#if !reverse.snapshot && !reverse.refreshing && !reverse.error}
		<p class="text-sm opacity-70">Not inspected.</p>
	{/if}
	{#if reverse.error && !reverse.snapshot}
		<p class="text-xs opacity-60">Support is unknown.</p>
	{/if}
	{#if reverse.snapshot && (!eligible || reverse.error)}
		<p class="text-xs opacity-60" role="status">
			Showing the last successful snapshot; it may be stale.
		</p>
	{/if}
	{#if reverse.snapshot?.availability === 'unsupported'}
		<p class="text-sm opacity-70" role="status">
			Reverse inspection is unsupported by this ADB server.
		</p>
	{:else if reverse.snapshot?.mappings.length}
		<ul class="flex flex-col gap-2" aria-label="Reverse mappings">
			{#each reverse.snapshot.mappings as mapping (mapping.id)}
				<li class="rounded-container border border-surface-300 p-3 dark:border-surface-700">
					<div class="flex items-center justify-between gap-2">
						<p class="font-mono text-sm break-all">{endpointSummary(mapping)}</p>
						<button
							type="button"
							class="preset-ghost-surface btn-icon text-error-700-300 btn-icon-sm"
							title={canRemove(mapping)
								? 'Remove this mapping'
								: 'This endpoint cannot be removed safely'}
							aria-label={`Remove reverse mapping ${endpointSummary(mapping)} for ${device.serial}`}
							disabled={!eligible ||
								!canRemove(mapping) ||
								connectivityState.busy ||
								anyMutationBusy}
							onclick={() => (removeTarget = { direction: 'reverse', mapping })}
						>
							<Trash2 size={16} />
						</button>
					</div>
					{#if !canRemove(mapping)}<p class="mt-1 text-xs opacity-65">
							Removal unsupported for this endpoint.
						</p>{/if}
				</li>
			{/each}
		</ul>
	{:else if reverse.snapshot}
		<p class="text-sm opacity-70">No reverse mappings.</p>
	{/if}
	{#if reverseMutation.result?.outcome === 'unconfirmed'}<p
			class="rounded-container preset-tonal-warning p-2 text-sm"
			role="status"
		>
			Reverse mapping outcome is unconfirmed. Refresh the mapping list before retrying.
		</p>{/if}
	{#if reverseMutation.result?.outcome === 'conflict'}<p
			class="rounded-container preset-tonal-warning p-2 text-sm"
			role="status"
		>
			The mapping conflicts with an existing mapping. Change the ports and try again.
		</p>{/if}
	{#if reverse.lastSuccessfulAt !== null}<p class="mt-3 text-xs opacity-60">
			Updated {timeLabel(reverse.lastSuccessfulAt)}
		</p>{/if}
	{#if (reverse.snapshot?.skippedRows ?? 0) > 0}
		<p class="mt-1 text-xs text-warning-700-300" role="status">
			Some reverse mappings could not be displayed ({reverse.snapshot?.skippedRows}).
		</p>
	{/if}
</section>

<Dialog
	open={removeTarget !== null}
	onOpenChange={(details) => {
		if (!details.open && !anyMutationBusy) removeTarget = null;
	}}
>
	<Dialog.Backdrop class="fixed inset-0 z-40 bg-black/50" />
	<Dialog.Positioner class="fixed inset-0 z-50 flex items-center justify-center p-4">
		<Dialog.Content class="w-full max-w-md card preset-filled-surface-100-900 p-4 shadow-xl">
			<Dialog.Title class="h4">Remove mapping?</Dialog.Title>
			{#if removeTarget}
				<p class="mt-2 text-sm">
					{removeTarget.mapping.source.raw} → {removeTarget.mapping.destination.raw}
				</p>
				<p class="text-xs opacity-65">{device.serial}</p>
			{/if}
			{#if anyMutationBusy}<p class="mt-2 text-xs opacity-65" role="status">
					Request in progress; it cannot be cancelled.
				</p>{/if}
			<footer class="mt-4 flex justify-end gap-2">
				<Dialog.CloseTrigger class="preset-ghost-surface btn" disabled={anyMutationBusy}>
					Cancel
				</Dialog.CloseTrigger>
				<button
					type="button"
					class="btn preset-filled-error-500"
					onclick={() => void removeMapping()}
					disabled={!removeTarget || !eligible || anyMutationBusy}
				>
					Remove
				</button>
			</footer>
		</Dialog.Content>
	</Dialog.Positioner>
</Dialog>
