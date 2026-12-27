<script lang="ts">
	import { tick } from 'svelte';
	import { Dialog } from '@skeletonlabs/skeleton-svelte';
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import { serverState } from '#lib/state/adbServer.state.svelte.ts';
	import { connectivityState } from '#lib/state/connectivity.state.svelte.ts';
	import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
	import { workbenchState } from '#lib/state/workbench.state.svelte.ts';
	import type { MdnsService } from '#lib/types/adb.types.ts';
	import MdnsServicePicker from '#lib/components/MdnsServicePicker.svelte';
	import {
		getDeviceEndpointValidationMessage,
		validateDeviceEndpoint
	} from '#lib/utils/deviceEndpoint.utils.ts';
	import { getAdbErrorMessage } from '#lib/utils/adb.utils.ts';
	import {
		discoveryConnectClosesOverlay,
		discoveryConnectPresentation,
		trackerHasExactTransport
	} from '#lib/utils/discoveryConnection.policy.ts';
	import {
		transitionAddDeviceWorkflow,
		type AddDeviceMode,
		type AddDeviceOperation
	} from '#lib/utils/addDeviceWorkflow.policy.ts';
	import { Plus, ArrowLeft, Cable, Wifi, ShieldCheck } from 'lucide-svelte';

	let open = $state(false);
	let workflowRevision = 0;
	let mode = $state<AddDeviceMode>('choose');
	let connectHost = $state('');
	let connectPort = $state('5555');
	let connectError = $state<string | null>(null);
	let pairingHost = $state('');
	let pairingPort = $state('');
	let pairingCode = $state('');
	let pairingError = $state<string | null>(null);
	let submittedOperation = $state<'connect' | 'pair' | null>(null);
	let discoveryContext = $state<{ serviceId: string; authorizedEndpoint: string } | null>(null);
	let navigatingTransport = $state(false);

	const knownServerDown = $derived(
		serverState.status !== null &&
			!['reachable', 'discoveryUnsupported'].includes(serverState.status.status)
	);
	const connectTrackerConfirmation = $derived.by(() => {
		const result = connectivityState.result;
		if (
			submittedOperation !== 'connect' ||
			connectivityState.lastOperation !== 'connect' ||
			!result ||
			!['connected', 'alreadyConnected'].includes(result.outcome)
		) {
			return null;
		}
		if (!deviceState.initialized) {
			return 'The ADB server accepted the request; device tracking has not produced an initial snapshot yet.';
		}
		if (deviceState.stale) {
			return 'The ADB server accepted the request; the current tracker snapshot cannot confirm the device.';
		}
		const tracked = deviceState.devices.find((device) => device.serial === result.target);
		return tracked
			? `The current tracker snapshot sees this endpoint (${tracked.state}). Device authorization is not implied.`
			: 'The ADB server accepted the request, but the current tracker snapshot has not reported this endpoint.';
	});

	function resetFormState() {
		connectHost = '';
		connectPort = '5555';
		connectError = null;
		pairingHost = '';
		pairingPort = '';
		pairingCode = '';
		pairingError = null;
		submittedOperation = null;
		discoveryContext = null;
		mode = 'choose';
	}

	function handleOpenChange(details: { open: boolean }) {
		if (details.open !== open) workflowRevision++;
		if (details.open && !open) resetFormState();
		if (!details.open) submittedOperation = null;
		open = details.open;
		if (!open) {
			pairingCode = '';
		}
	}

	function invalidateWorkflow() {
		workflowRevision++;
		discoveryContext = null;
		connectError = null;
		if (connectivityState.busy) submittedOperation = null;
	}

	function applyConnectivitySuccess(
		operation: AddDeviceOperation,
		operationRevision: number,
		result: Awaited<ReturnType<typeof connectivityState.connect>>
	) {
		const next = transitionAddDeviceWorkflow(
			{
				open,
				mode,
				submittedOperation,
				workflowRevision,
				connectHost,
				connectPort,
				pairingHost
			},
			operationRevision,
			operation,
			result
		);
		if (!next) return;
		mode = next.mode;
		connectHost = next.connectHost;
		submittedOperation = next.submittedOperation;
		if (operation === 'pair') clearPairingCode();
		if (next.open !== open) handleOpenChange({ open: next.open });
	}

	function clearPairingCode() {
		pairingCode = '';
		pairingError = null;
	}

	async function recheckUnavailableServer(): Promise<boolean> {
		if (!knownServerDown || serverState.refreshing) return true;
		await serverState.refresh();
		if (serverState.refreshError) return true;
		return (
			serverState.status !== null &&
			['reachable', 'discoveryUnsupported'].includes(serverState.status.status)
		);
	}

	async function connect() {
		connectError = null;
		const host = connectHost;
		const port = connectPort;
		const operationRevision = workflowRevision;
		const validation = validateDeviceEndpoint(host, port);
		if (!validation.valid) {
			connectError = getDeviceEndpointValidationMessage(validation.error);
			return;
		}
		if (!(await recheckUnavailableServer())) {
			connectError = 'The configured ADB server is still unavailable after a status refresh.';
			return;
		}
		if (!open || operationRevision !== workflowRevision || mode !== 'connect') return;
		submittedOperation = 'connect';
		const selectedDiscovery = discoveryContext;
		if (selectedDiscovery) {
			try {
				const discovered = await connectivityState.connectDiscovered(
					selectedDiscovery.serviceId,
					selectedDiscovery.authorizedEndpoint
				);
				if (!open || operationRevision !== workflowRevision || !discovered) return;
				const presentation = discoveryConnectPresentation(discovered);
				if (presentation.kind === 'existing') {
					mdnsState.updateCorrelation(selectedDiscovery.serviceId, discovered.correlation);
					connectError = presentation.message;
					submittedOperation = null;
					return;
				}
				if (presentation.kind === 'changed') {
					connectError = presentation.message;
					submittedOperation = null;
					void mdnsState.refresh();
					return;
				}
				if (presentation.kind === 'unavailable') {
					connectError = presentation.message;
					mdnsState.markStale();
					submittedOperation = null;
					return;
				}
				if (presentation.kind === 'submitted' && presentation.connectivity) {
					if (discoveryConnectClosesOverlay(presentation.connectivity)) {
						applyConnectivitySuccess('connect', operationRevision, presentation.connectivity);
					} else {
						connectError =
							presentation.connectivity.outcome === 'unconfirmed'
								? presentation.connectivity.message
								: null;
						submittedOperation = null;
					}
				}
			} catch (cause) {
				if (!open || operationRevision !== workflowRevision) return;
				connectError = `The selected service could not be revalidated: ${getAdbErrorMessage(cause)}`;
				mdnsState.markStale();
				submittedOperation = null;
			}
			return;
		}
		const result = await connectivityState.connect(host, port);
		applyConnectivitySuccess('connect', operationRevision, result);
	}

	async function pair(event: SubmitEvent) {
		event.preventDefault();
		const host = pairingHost;
		const port = pairingPort;
		const code = pairingCode;
		const operationRevision = workflowRevision;
		pairingCode = '';
		pairingError = null;
		const validation = validateDeviceEndpoint(host, port);
		if (!validation.valid) {
			pairingError = getDeviceEndpointValidationMessage(validation.error);
			return;
		}
		if (!/^[0-9]{6}$/.test(code)) {
			pairingError = 'Pairing code must contain exactly six ASCII digits.';
			return;
		}
		submittedOperation = 'pair';
		const result = await connectivityState.pair(host, port, code);
		applyConnectivitySuccess('pair', operationRevision, result);
	}

	async function useConnectionEndpoint(service: MdnsService) {
		if (!service.host || !service.port || !service.endpoint) return;
		mode = 'connect';
		connectHost = service.host;
		connectPort = String(service.port);
		discoveryContext = { serviceId: service.id, authorizedEndpoint: service.endpoint };
		connectError = null;
		await tick();
		document.getElementById('add-device-connect-host')?.focus();
	}

	async function useManualConnectionEndpoint(service: MdnsService) {
		if (!service.host || !service.port) return;
		mode = 'connect';
		connectHost = service.host;
		connectPort = String(service.port);
		discoveryContext = null;
		connectError = 'Manual route selected. Workbench will use only the endpoint shown above.';
		await tick();
		document.getElementById('add-device-connect-host')?.focus();
	}

	async function goToExistingTransport(serial: string, transportId: number) {
		if (navigatingTransport || deviceState.busy) return;
		const revision = workflowRevision;
		navigatingTransport = true;
		connectError = null;
		try {
			await deviceState.refresh();
			if (!open || revision !== workflowRevision) return;
			if (
				deviceState.operationError !== null ||
				!trackerHasExactTransport(
					deviceState.snapshot,
					deviceState.initialized,
					deviceState.stale,
					serial,
					transportId
				)
			) {
				connectError =
					'This transport changed or disappeared. Refresh device tracking and select a current connection.';
				void mdnsState.refresh();
				return;
			}
			if (!deviceState.select(serial, transportId)) {
				connectError =
					'This transport changed or disappeared. Refresh device tracking and select a current connection.';
				return;
			}
			if (workbenchState.activeView !== 'devices' || !workbenchState.sidebarVisible) {
				workbenchState.navigate('devices');
			}
			handleOpenChange({ open: false });
		} finally {
			navigatingTransport = false;
		}
	}

	async function usePairingEndpoint(service: MdnsService) {
		if (!service.host || !service.port) return;
		mode = 'pair';
		discoveryContext = null;
		pairingHost = service.host;
		pairingPort = String(service.port);
		clearPairingCode();
		await tick();
		document.getElementById('add-device-pair-host')?.focus();
	}

	function choose(next: AddDeviceMode) {
		if (next !== mode) invalidateWorkflow();
		mode = next;
		connectError = null;
		pairingError = null;
	}
</script>

<Dialog {open} onOpenChange={handleOpenChange}>
	<Dialog.Trigger class="btn w-full justify-center preset-filled-primary-500">
		<Plus size={16} />
		Add device
	</Dialog.Trigger>
	<Dialog.Backdrop class="fixed inset-0 z-40 bg-black/50" />
	<Dialog.Positioner class="fixed inset-0 z-50 flex items-center justify-center p-4">
		<Dialog.Content
			class="max-h-[calc(100dvh-2rem)] w-full max-w-2xl overflow-y-auto card preset-filled-surface-100-900 p-4 shadow-xl sm:p-5"
		>
			<header class="flex items-start justify-between gap-3">
				<div>
					<Dialog.Title class="h4">Add device</Dialog.Title>
				</div>
				<Dialog.CloseTrigger class="preset-ghost-surface btn" aria-label="Close Add device dialog">
					Close
				</Dialog.CloseTrigger>
			</header>

			{#if mode === 'choose'}
				<div class="mt-5 grid gap-3 sm:grid-cols-3">
					<button
						type="button"
						class="flex flex-col items-start gap-2 card preset-tonal-surface p-4 text-left"
						onclick={() => choose('connect')}
					>
						<Wifi size={20} />
						<span class="font-semibold">Connect wirelessly</span>
					</button>
					<button
						type="button"
						class="flex flex-col items-start gap-2 card preset-tonal-surface p-4 text-left"
						onclick={() => choose('pair')}
					>
						<ShieldCheck size={20} />
						<span class="font-semibold">Pair wirelessly</span>
					</button>
					<button
						type="button"
						class="flex flex-col items-start gap-2 card preset-tonal-surface p-4 text-left"
						onclick={() => choose('usb')}
					>
						<Cable size={20} />
						<span class="font-semibold">Connect via USB</span>
					</button>
				</div>
			{:else}
				<div class="mt-4 flex flex-wrap items-center justify-between gap-2">
					<button
						type="button"
						class="preset-ghost-surface btn btn-sm"
						onclick={() => choose('choose')}
					>
						<ArrowLeft size={14} />
						Change method
					</button>
					<div class="flex flex-wrap gap-1" role="group" aria-label="Connection method">
						<button
							class="btn btn-sm {mode === 'connect'
								? 'preset-tonal-primary'
								: 'preset-ghost-surface'}"
							type="button"
							aria-pressed={mode === 'connect'}
							onclick={() => choose('connect')}
						>
							Connect
						</button>
						<button
							class="btn btn-sm {mode === 'pair' ? 'preset-tonal-primary' : 'preset-ghost-surface'}"
							type="button"
							aria-pressed={mode === 'pair'}
							onclick={() => choose('pair')}
						>
							Pair
						</button>
						<button
							class="btn btn-sm {mode === 'usb' ? 'preset-tonal-primary' : 'preset-ghost-surface'}"
							type="button"
							aria-pressed={mode === 'usb'}
							onclick={() => choose('usb')}
						>
							USB
						</button>
					</div>
				</div>

				{#if mode === 'connect'}
					<section class="mt-4 flex flex-col gap-3" aria-labelledby="add-device-connect-heading">
						<div>
							<h3 id="add-device-connect-heading" class="h5">Connect wirelessly</h3>
							<p class="text-sm opacity-70">
								Enter the host and debugging port shown in Android’s Wireless debugging settings.
							</p>
						</div>
						<form
							class="grid items-end gap-3 sm:grid-cols-[1fr_9rem_auto]"
							onsubmit={(event) => {
								event.preventDefault();
								void connect();
							}}
						>
							<label class="flex flex-col gap-1 text-sm">
								Device host<input
									id="add-device-connect-host"
									class="input"
									bind:value={connectHost}
									oninput={invalidateWorkflow}
									autocomplete="off"
									autocapitalize="off"
									spellcheck="false"
									placeholder="192.0.2.10 or device.example"
								/>
							</label>
							<label class="flex flex-col gap-1 text-sm">
								Debugging port<input
									class="input"
									bind:value={connectPort}
									oninput={invalidateWorkflow}
									inputmode="numeric"
									autocomplete="off"
								/>
							</label>
							<button
								class="btn preset-filled-primary-500"
								type="submit"
								disabled={connectivityState.busy || !connectHost || !serverState.available}
								aria-busy={connectivityState.operation === 'connect'}
							>
								{connectivityState.operation === 'connect' ? 'Connecting…' : 'Connect'}
							</button>
						</form>
						{#if connectError}<p class="text-sm text-error-700-300" role="alert">
								{connectError}
							</p>{/if}
						{#if discoveryContext && connectError && !connectivityState.busy}
							<button
								type="button"
								class="btn w-fit preset-tonal btn-sm"
								onclick={() => (discoveryContext = null)}
							>
								Continue manually with this endpoint
							</button>
						{/if}
						{#if submittedOperation === 'connect' && connectivityState.lastOperation === 'connect'}
							{#if connectivityState.result}
								{#if connectivityState.result.outcome === 'unconfirmed'}<p
										class="card preset-tonal-warning p-3 text-sm"
										role="status"
									>
										Connection outcome is unconfirmed. Check current device discovery before
										retrying.
									</p>{/if}
								{#if connectTrackerConfirmation}<p class="text-sm" role="status">
										{connectTrackerConfirmation}
									</p>{/if}
							{/if}
						{/if}
					</section>
				{:else if mode === 'pair'}
					<section class="mt-4 flex flex-col gap-3" aria-labelledby="add-device-pair-heading">
						<div>
							<h3 id="add-device-pair-heading" class="h5">Pair wirelessly</h3>
							<p class="text-sm opacity-70">
								On Android, open Developer options → Wireless debugging → Pair device with pairing
								code.
							</p>
						</div>
						<form
							class="grid items-end gap-3 sm:grid-cols-2 xl:grid-cols-[1fr_8rem_11rem_auto]"
							onsubmit={pair}
						>
							<label class="flex flex-col gap-1 text-sm">
								Device host<input
									id="add-device-pair-host"
									class="input"
									bind:value={pairingHost}
									oninput={() => {
										invalidateWorkflow();
										clearPairingCode();
									}}
									autocomplete="off"
									autocapitalize="off"
									spellcheck="false"
									placeholder="192.0.2.10 or device.example"
								/>
							</label>
							<label class="flex flex-col gap-1 text-sm">
								Temporary pairing port<input
									class="input"
									bind:value={pairingPort}
									oninput={() => {
										invalidateWorkflow();
										clearPairingCode();
									}}
									inputmode="numeric"
									autocomplete="off"
								/>
							</label>
							<label class="flex flex-col gap-1 text-sm">
								Six-digit code<input
									class="input font-mono tracking-widest"
									bind:value={pairingCode}
									type="text"
									inputmode="numeric"
									maxlength="6"
									autocomplete="off"
									autocapitalize="off"
									spellcheck="false"
									aria-describedby="add-device-pair-help"
								/>
							</label>
							<button
								class="btn preset-filled-primary-500"
								type="submit"
								disabled={connectivityState.busy || !serverState.available}
								aria-busy={connectivityState.operation === 'pair'}
							>
								{connectivityState.operation === 'pair' ? 'Pairing…' : 'Pair'}
							</button>
						</form>
						<p id="add-device-pair-help" class="text-xs opacity-65">
							Use the temporary pairing port; it differs from the debugging port.
						</p>
						{#if pairingError}<p class="text-sm text-error-700-300" role="alert">
								{pairingError}
							</p>{/if}
						{#if submittedOperation === 'pair' && connectivityState.lastOperation === 'pair'}
							{#if connectivityState.result}
								{#if connectivityState.result.outcome === 'paired'}<p class="text-sm" role="status">
										Pairing establishes trust; it does not confirm a connection. If the device does
										not appear, connect using its debugging endpoint.
									</p>{/if}
								{#if connectivityState.result.outcome === 'unconfirmed'}<p
										class="card preset-tonal-warning p-3 text-sm"
										role="status"
									>
										Pairing outcome is unconfirmed. Verify device state before retrying.
									</p>{/if}
							{/if}
						{/if}
					</section>
				{:else}
					<section class="mt-4 flex flex-col gap-3" aria-labelledby="add-device-usb-heading">
						<div>
							<h3 id="add-device-usb-heading" class="h5">Connect via USB</h3>
						</div>
						<ol class="list-decimal space-y-2 pl-5 text-sm">
							<li>Enable USB debugging in Android Developer options.</li>
							<li>Connect the device to this computer and unlock its screen.</li>
							<li>Review and approve the computer’s debugging authorization prompt on Android.</li>
						</ol>
						<button
							type="button"
							class="btn w-fit preset-tonal"
							disabled={deviceState.busy}
							aria-busy={deviceState.busy}
							onclick={() => deviceState.refresh()}
						>
							{deviceState.busy ? 'Checking device list…' : 'Check device list'}
						</button>
						{#if deviceState.error}
							<p class="text-sm text-error-700-300" role="alert">{deviceState.error}</p>
						{/if}
					</section>
				{/if}

				{#if mode === 'connect' || mode === 'pair'}
					<div class="mt-4">
						<MdnsServicePicker
							active={open}
							onUseConnection={useConnectionEndpoint}
							onUseManualConnection={useManualConnectionEndpoint}
							onUsePairing={usePairingEndpoint}
							onGoToDevice={goToExistingTransport}
						/>
					</div>
				{/if}
			{/if}
		</Dialog.Content>
	</Dialog.Positioner>
</Dialog>
