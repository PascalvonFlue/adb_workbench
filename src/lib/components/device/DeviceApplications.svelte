<script lang="ts">
	import { onDestroy, untrack } from 'svelte';
	import { RefreshCw, Search, PackageOpen, Info } from 'lucide-svelte';
	import type {
		AdbDevice,
		PackageClassification,
		PackageDeviceIdentity,
		PackageListItem
	} from '#lib/types/adb.types.ts';
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import { inspectDevicePackage, listDevicePackages } from '#lib/utils/adb.utils.ts';
	import {
		cancelPackageRequests,
		runPackageRequest,
		type PackageRequestOwner
	} from '#lib/utils/packageRequestCoordinator.ts';

	interface Props {
		device: AdbDevice;
		active: boolean;
	}
	let { device, active }: Props = $props();
	const owner: PackageRequestOwner = {};
	const identityWatch = $derived(
		[
			deviceState.selectedIdentity?.serial,
			deviceState.selectedIdentity?.transportId,
			deviceState.selectedIdentity?.continuityId,
			deviceState.selectedIdentity?.trackerContinuityId,
			deviceState.selectedIdentity?.serverContinuityId,
			deviceState.snapshot.continuityId,
			deviceState.snapshot.serverContinuityId,
			deviceState.snapshot.status,
			deviceState.selectedDevice?.serial,
			deviceState.selectedDevice?.transportId
		].join('|')
	);
	let contextKey = $state<string | null>(null);
	let packages = $state<PackageListItem[]>([]);
	let listLoading = $state(false);
	let listError = $state<string | null>(null);
	let listUnsupported = $state(false);
	let search = $state('');
	let filter = $state<'all' | 'thirdParty' | 'system'>('all');
	let selectedId = $state<string | null>(null);
	let detailLoading = $state(false);
	let detailError = $state<string | null>(null);
	let detailUnavailable = $state(false);
	let detailPaths = $state<string[] | null>(null);
	let scrollTop = $state(0);
	let viewport = $state<HTMLDivElement | undefined>();
	let inventoryGeneration = 0;
	let detailGeneration = 0;
	const rowHeight = 68;
	const viewportHeight = 384;
	const visibleRows = $derived.by(() => {
		const rows = filteredPackages;
		const start = Math.max(0, Math.floor(scrollTop / rowHeight) - 8);
		const end = Math.min(rows.length, Math.ceil((scrollTop + viewportHeight) / rowHeight) + 8);
		return {
			rows: rows.slice(start, end),
			top: start * rowHeight,
			bottom: Math.max(0, (rows.length - end) * rowHeight)
		};
	});
	const selected = $derived(packages.find((item) => item.packageId === selectedId) ?? null);
	const filteredPackages = $derived(
		packages.filter(
			(item) =>
				(filter === 'all' || item.classification === filter) &&
				item.packageId.toLowerCase().includes(search.trim().toLowerCase())
		)
	);
	const counts = $derived({
		all: packages.length,
		thirdParty: packages.filter((item) => item.classification === 'thirdParty').length,
		system: packages.filter((item) => item.classification === 'system').length
	});

	function captureIdentity(): PackageDeviceIdentity | null {
		const identity = deviceState.selectedIdentity;
		const selectedDevice = deviceState.selectedDevice;
		const snapshot = deviceState.snapshot;
		if (!identity || !selectedDevice || snapshot.status !== 'running' || !snapshot.initialized)
			return null;
		if (
			selectedDevice.serial !== device.serial ||
			selectedDevice.transportId !== device.transportId ||
			identity.transportId === null
		)
			return null;
		if (
			identity.serial !== device.serial ||
			identity.transportId !== device.transportId ||
			!identity.continuityId ||
			!identity.serverContinuityId
		)
			return null;
		return {
			serial: identity.serial,
			transportId: identity.transportId,
			trackerContinuityId: identity.trackerContinuityId,
			serverContinuityId: identity.serverContinuityId,
			deviceContinuityId: identity.continuityId
		};
	}

	function identityKey(identity: PackageDeviceIdentity): string {
		return `${identity.serial}\u0000${identity.transportId}\u0000${identity.trackerContinuityId}\u0000${identity.serverContinuityId}\u0000${identity.deviceContinuityId}`;
	}

	function currentMatches(key: string): boolean {
		const current = captureIdentity();
		return active && current !== null && identityKey(current) === key;
	}

	function safeError(code: string): string {
		if (code === 'shellV2Unsupported' || code === 'packagePathUnsupported')
			return 'Package inspection is not supported by this device.';
		if (
			code === 'deviceInvalidated' ||
			code === 'trackerContinuityChanged' ||
			code === 'serverContinuityChanged' ||
			code === 'invalidDeviceIdentity'
		)
			return 'The selected device connection changed. Select it again to continue.';
		if (code === 'operationInProgress')
			return 'Another package inspection is still finishing. Try again shortly.';
		if (code === 'cancelled') return 'The request was cancelled.';
		if (code === 'timeout')
			return 'The device did not respond in time. You can refresh and try again.';
		if (code === 'serverUnavailable')
			return 'The ADB connection is unavailable. Check the device connection and retry.';
		return 'Package information could not be retrieved. Refresh and try again.';
	}

	async function refreshInventory() {
		const identity = captureIdentity();
		if (!active || !identity) return;
		const key = identityKey(identity);
		const generation = ++inventoryGeneration;
		++detailGeneration;
		detailLoading = false;
		detailError = null;
		detailUnavailable = false;
		detailPaths = null;
		listLoading = true;
		listError = null;
		listUnsupported = false;
		await cancelPackageRequests(owner);
		let result;
		try {
			result = await runPackageRequest(
				owner,
				() => listDevicePackages(identity),
				() => generation === inventoryGeneration && currentMatches(key)
			);
		} catch {
			if (generation === inventoryGeneration && currentMatches(key)) {
				listLoading = false;
				listError = 'Package information could not be retrieved. Refresh and try again.';
			}
			return;
		}
		if (generation !== inventoryGeneration || !currentMatches(key) || !result) return;
		listLoading = false;
		if (result.status === 'error') {
			listError = safeError(result.data);
			listUnsupported = result.data === 'shellV2Unsupported';
			return;
		}
		if (identityKey(result.data.device) !== key) return;
		packages = result.data.packages;
		if (selectedId && !packages.some((item) => item.packageId === selectedId)) {
			selectedId = null;
			detailPaths = null;
		}
		if (selectedId) void loadDetail(selectedId, packages, generation);
	}

	async function loadDetail(
		packageId: string,
		inventory: PackageListItem[],
		listGeneration: number
	) {
		const identity = captureIdentity();
		if (!identity || !active || !inventory.some((item) => item.packageId === packageId)) return;
		const key = identityKey(identity);
		const generation = ++detailGeneration;
		selectedId = packageId;
		detailLoading = true;
		detailError = null;
		detailUnavailable = false;
		detailPaths = null;
		await cancelPackageRequests(owner);
		let result;
		try {
			result = await runPackageRequest(
				owner,
				() => inspectDevicePackage(identity, packageId),
				() =>
					generation === detailGeneration &&
					listGeneration === inventoryGeneration &&
					selectedId === packageId &&
					currentMatches(key)
			);
		} catch {
			if (generation === detailGeneration && selectedId === packageId && currentMatches(key)) {
				detailLoading = false;
				detailError = 'Package information could not be retrieved. Refresh and try again.';
			}
			return;
		}
		if (
			!result ||
			generation !== detailGeneration ||
			listGeneration !== inventoryGeneration ||
			selectedId !== packageId ||
			!currentMatches(key)
		)
			return;
		detailLoading = false;
		if (result.status === 'error') {
			detailError = safeError(result.data);
			return;
		}
		if (identityKey(result.data.device) !== key || result.data.detail.packageId !== packageId)
			return;
		detailUnavailable = result.data.detail.availability === 'unavailable';
		detailPaths = result.data.detail.apkPaths;
	}

	function selectPackage(packageId: string) {
		if (selectedId === packageId) return;
		void loadDetail(packageId, packages, inventoryGeneration);
	}

	function changeFilter(value: 'all' | 'thirdParty' | 'system') {
		filter = value;
		scrollTop = 0;
		if (viewport) viewport.scrollTop = 0;
	}

	$effect(() => {
		const shouldBeActive = active;
		if (identityWatch === '') return;
		const identity = untrack(captureIdentity);
		if (!shouldBeActive || !identity) {
			if (contextKey !== null) {
				contextKey = null;
				++inventoryGeneration;
				++detailGeneration;
				listLoading = false;
				void cancelPackageRequests(owner);
			}
			return;
		}
		const key = identityKey(identity);
		if (contextKey !== key) {
			if (contextKey !== null) {
				search = '';
				filter = 'all';
				scrollTop = 0;
			}
			contextKey = key;
			packages = [];
			selectedId = null;
			listError = null;
			listUnsupported = false;
			void refreshInventory();
		}
	});

	onDestroy(() => {
		++inventoryGeneration;
		++detailGeneration;
		void cancelPackageRequests(owner);
	});

	function classificationLabel(value: PackageClassification): string {
		if (value === 'system') return 'System';
		if (value === 'thirdParty') return 'Third-party';
		return 'Unknown classification';
	}

	function enabledLabel(value: PackageListItem['enabledState']): string {
		if (value === 'enabled') return 'Enabled';
		if (value === 'disabled') return 'Disabled';
		return 'State unknown';
	}

	function retryDetail() {
		if (selectedId) void loadDetail(selectedId, packages, inventoryGeneration);
	}
</script>

<section class="flex flex-col gap-4" aria-label="Applications">
	<header class="flex flex-wrap items-center justify-between gap-3">
		<div>
			<h4 class="h4">Applications</h4>
			<p class="text-sm opacity-70">Installed packages for Android user 0.</p>
		</div>
		<button
			class="btn preset-tonal"
			type="button"
			onclick={refreshInventory}
			disabled={listLoading || !active}
			aria-label="Refresh applications"
		>
			<RefreshCw size={16} class={listLoading ? 'animate-spin' : ''} />
			<span>{listLoading ? 'Refreshing…' : 'Refresh'}</span>
		</button>
	</header>

	{#if listLoading && packages.length === 0}
		<div class="card preset-filled-surface-100-900 p-6 text-sm" role="status">
			Loading packages for user 0…
		</div>
	{:else if listUnsupported}
		<div class="card preset-tonal-warning p-4" role="status">
			<h5 class="h5">Package listing unsupported</h5>
			<p class="mt-1 text-sm">
				This device does not support the required package inspection operation.
			</p>
		</div>
	{:else if listError && packages.length === 0}
		<div class="card preset-tonal-error p-4" role="alert">
			<p>{listError}</p>
			<button class="mt-3 btn preset-tonal" type="button" onclick={refreshInventory}>
				Try again
			</button>
		</div>
	{:else}
		<div class="grid grid-cols-1 gap-4 xl:grid-cols-[minmax(20rem,0.9fr)_minmax(22rem,1.1fr)]">
			<section
				class="min-w-0 card preset-filled-surface-100-900 p-3"
				aria-label="Package inventory"
			>
				<div class="flex flex-wrap items-center gap-2">
					<label class="relative min-w-48 flex-1">
						<span class="sr-only">Search package identifiers</span><Search
							class="pointer-events-none absolute top-1/2 left-3 -translate-y-1/2 opacity-60"
							size={16}
						/>
						<input
							class="input pl-9"
							type="search"
							placeholder="Search package identifiers"
							bind:value={search}
						/>
					</label>
				</div>
				<div class="mt-3 flex flex-wrap gap-2" aria-label="Package classification filter">
					{#each [{ key: 'all', label: 'All' }, { key: 'thirdParty', label: 'Third-party' }, { key: 'system', label: 'System' }] as option (option.key)}
						<button
							type="button"
							class="btn btn-sm"
							class:preset-filled-primary={filter === option.key}
							class:preset-tonal={filter !== option.key}
							aria-pressed={filter === option.key}
							onclick={() => changeFilter(option.key as 'all' | 'thirdParty' | 'system')}
						>
							{option.label}
							<span class="ml-1 tabular-nums">
								{counts[option.key as 'all' | 'thirdParty' | 'system']}
							</span>
						</button>
					{/each}
				</div>
				{#if listError}<p class="mt-3 text-sm text-warning-700-300" role="status">
						Refresh failed: {listError} Showing the last inventory.
					</p>{/if}
				{#if packages.length === 0}
					<div class="py-10 text-center text-sm opacity-70">
						<PackageOpen class="mx-auto mb-2" size={24} />No installed packages were returned for
						user 0.
					</div>
				{:else if filteredPackages.length === 0}
					<p class="py-10 text-center text-sm opacity-70">
						No packages match this search and filter.
					</p>
				{:else}
					<div
						bind:this={viewport}
						class="rounded-container-token mt-3 max-h-96 overflow-auto border border-surface-300 dark:border-surface-700"
						onscroll={(event) => (scrollTop = event.currentTarget.scrollTop)}
						aria-label="Package list"
					>
						<div style={`height:${visibleRows.top}px`} aria-hidden="true"></div>
						{#each visibleRows.rows as item (item.packageId)}
							<button
								type="button"
								class="flex h-[68px] w-full flex-col justify-center border-b border-surface-300 px-3 text-left hover:preset-tonal-primary focus-visible:outline focus-visible:outline-2 focus-visible:outline-primary-500 dark:border-surface-700"
								class:preset-tonal-primary={selectedId === item.packageId}
								aria-pressed={selectedId === item.packageId}
								onclick={() => selectPackage(item.packageId)}
							>
								<span class="truncate font-mono text-sm" title={item.packageId}>
									{item.packageId}
								</span>
								<span class="mt-1 flex flex-wrap gap-x-2 text-xs opacity-70">
									<span>{classificationLabel(item.classification)}</span><span>·</span><span>
										{enabledLabel(item.enabledState)}
									</span>{#if item.versionCode}<span>·</span><span>
											Version code {item.versionCode}
										</span>{/if}
								</span>
							</button>
						{/each}
						<div style={`height:${visibleRows.bottom}px`} aria-hidden="true"></div>
					</div>
				{/if}
			</section>

			<section
				class="min-h-56 min-w-0 card preset-filled-surface-100-900 p-4"
				aria-label="Package details"
				aria-live="polite"
			>
				{#if !selected}
					<div
						class="flex h-full min-h-48 flex-col items-center justify-center gap-2 text-center opacity-70"
					>
						<Info size={24} />
						<p>Select a package to inspect its APK paths.</p>
					</div>
				{:else}
					<h5 class="font-mono text-base font-semibold break-all">{selected.packageId}</h5>
					<dl class="mt-4 grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-2 text-sm">
						<dt class="opacity-70">Classification</dt>
						<dd>{classificationLabel(selected.classification)}</dd>
						<dt class="opacity-70">State</dt>
						<dd>{enabledLabel(selected.enabledState)}</dd>
						<dt class="opacity-70">Version code</dt>
						<dd class="break-all">{selected.versionCode ?? 'Not reported'}</dd>
						<dt class="opacity-70">Android user</dt>
						<dd>0</dd>
					</dl>
					<div class="mt-5 border-t border-surface-300 pt-4 dark:border-surface-700">
						<h6 class="font-semibold">APK paths</h6>
						{#if detailLoading}<p class="mt-2 text-sm opacity-70" role="status">
								Loading package details…
							</p>
						{:else if detailUnavailable}<p class="mt-2 text-sm" role="status">
								This package is no longer available on the device. Refresh the inventory to update
								the list.
							</p>
						{:else if detailError}<p class="mt-2 text-sm text-warning-700-300" role="alert">
								{detailError}
							</p>
							<button class="mt-3 btn preset-tonal" type="button" onclick={retryDetail}>
								Retry details
							</button>
						{:else if detailPaths === null}<p class="mt-2 text-sm opacity-70">
								Select this package to retrieve its paths.
							</p>
						{:else if detailPaths.length === 0}<p class="mt-2 text-sm opacity-70">
								No APK paths were reported.
							</p>
						{:else}<ul class="mt-2 space-y-2">
								{#each detailPaths as path, index (index)}<li
										class="rounded-container-token bg-surface-200 p-2 font-mono text-xs break-all dark:bg-surface-800"
									>
										{path}
									</li>{/each}
							</ul>{/if}
					</div>
				{/if}
			</section>
		</div>
	{/if}
</section>
