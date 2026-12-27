<script lang="ts">
	import { Dialog, Progress } from '@skeletonlabs/skeleton-svelte';
	import { onMount } from 'svelte';
	import {
		candidatePathChanged,
		createAdbExecutablePicker,
		pickerResultIsCurrent,
		validationResultIsCurrent
	} from '#lib/utils/adbExecutablePicker.ts';
	import { adbRuntimeState } from '#lib/state/adbRuntime.state.svelte.ts';
	import { adbInstallerState } from '#lib/state/adbInstaller.state.svelte.ts';
	import { getAdbErrorMessage } from '#lib/utils/adb.utils.ts';
	import { showAppToast } from '#lib/utils/toastUtil.ts';
	import {
		automaticRuntimeContext,
		mayActivateRuntime,
		mayOpenRuntimeWorkflow,
		recommendBuiltInRuntime,
		shouldMarkLimitedMode,
		type RuntimeWorkflowAction
	} from '#lib/utils/adbRuntimeManagement.policy.ts';
	import type {
		AdbRuntimeSource,
		AdbRuntimeValidation,
		InstallerLicenseReference
	} from '#lib/types/adb.types.ts';
	import {
		downloadProgress,
		installationMayStart,
		installerCanCancel,
		licenseAcceptanceMatches,
		setupMayDismiss,
		shouldAutoOpenRuntimeSetup
	} from '#lib/utils/adbInitialization.policy.ts';

	type Stage = 'detect' | 'choose' | 'validate' | 'review';
	type EntryContext = 'initial' | 'recovery' | 'change';
	let open = $state(false);
	let entryContext = $state<EntryContext>('initial');
	let stage = $state<Stage>('choose');
	let source = $state<AdbRuntimeSource>('managed');
	let installChoice = $state(false);
	let customPath = $state('');
	let candidate = $state<AdbRuntimeValidation | null>(null);
	let alternativeCandidate = $state<AdbRuntimeValidation | null>(null);
	let recommendedSource = $state<AdbRuntimeSource | null>(null);
	let error = $state<string | null>(null);
	let skipped = $state(false);
	let activeInstallSeen = $state(false);
	let dismissedByUser = $state(false);
	let installing = $state(false);
	let acceptedArchivedLicense = $state(false);
	let acceptedCurrentTerms = $state(false);
	let acceptedLicenseKey = $state('');
	let cancelPending = $state(false);
	let reviewedCompletionRevision = $state(-1);
	let validationGeneration = 0;
	let selectionContextRevision = 0;
	let pickerBusy = $state(false);
	const executablePicker = createAdbExecutablePicker();

	const isCancellable = $derived(
		adbInstallerState.snapshot !== null && installerCanCancel(adbInstallerState.snapshot.stage)
	);
	const isCommitting = $derived(adbInstallerState.snapshot?.stage === 'committing');
	const installActive = $derived(adbInstallerState.active || installing);
	const snapshotReady = $derived(adbRuntimeState.snapshot !== null);
	const installProgress = $derived.by(() => {
		const snapshot = adbInstallerState.snapshot;
		if (!snapshot || snapshot.stage !== 'downloading') return null;
		return downloadProgress(snapshot.downloadedBytes, snapshot.totalBytes);
	});
	$effect(() => {
		const offer = adbInstallerState.offer;
		if (!offer) return;
		const key = licenseKey(offer.license);
		if (key !== acceptedLicenseKey) {
			acceptedLicenseKey = key;
			acceptedArchivedLicense = false;
			acceptedCurrentTerms = false;
		}
	});

	onMount(() => {
		const handler = (event: Event) => {
			const detail = (
				event as CustomEvent<{
					context?: EntryContext;
					action?: RuntimeWorkflowAction;
				}>
			).detail;
			reopen(detail?.context ?? 'recovery', detail?.action);
		};
		window.addEventListener('adb-runtime-setup', handler);
		return () => {
			window.removeEventListener('adb-runtime-setup', handler);
			invalidateSelectionContext();
		};
	});

	$effect(() => {
		const runtime = adbRuntimeState.snapshot;
		if (!runtime) return;
		if (adbInstallerState.active) activeInstallSeen = true;
		if (
			activeInstallSeen &&
			adbInstallerState.snapshot?.stage === 'completed' &&
			adbInstallerState.snapshot.revision !== reviewedCompletionRevision
		) {
			reviewedCompletionRevision = adbInstallerState.snapshot.revision;
			activeInstallSeen = false;
			void validateManagedAfterInstall();
		}
		if (runtime.available) return;
		if (!open && shouldAutoOpenRuntimeSetup(runtime.readiness, true, skipped, dismissedByUser)) {
			entryContext = automaticRuntimeContext(runtime.readiness);
			open = true;
			void detectRecommended();
		}
	});

	function onOpenChange(details: { open: boolean }) {
		if (!details.open && !setupMayDismiss(installActive, isCommitting)) return;
		if (!details.open) invalidateSelectionContext();
		open = details.open;
		if (!details.open && snapshotReady) {
			if (shouldMarkLimitedMode(entryContext, adbRuntimeState.available)) {
				dismissedByUser = true;
				skipped = true;
			}
			resetAcceptance();
		}
	}

	function resetAcceptance() {
		acceptedArchivedLicense = false;
		acceptedCurrentTerms = false;
		acceptedLicenseKey = '';
	}

	function begin(next: AdbRuntimeSource) {
		invalidateSelectionContext();
		source = next;
		installChoice = false;
		candidate = null;
		alternativeCandidate = null;
		error = null;
		stage = 'validate';
		if (next === 'managed') void validateManaged();
		if (next === 'system') void validateSystem();
	}

	async function detectRecommended() {
		invalidateSelectionContext();
		const context = selectionContextRevision;
		stage = 'detect';
		candidate = null;
		alternativeCandidate = null;
		error = null;
		const current = adbRuntimeState.snapshot;
		const preserveCustomPreference =
			entryContext === 'change' &&
			current?.available &&
			current.source === 'custom' &&
			current.path;
		const custom = preserveCustomPreference
			? await adbRuntimeState.validateCandidate(current.path!)
			: null;
		if (context !== selectionContextRevision || !open) return;
		const system = await adbRuntimeState.validateSystemCandidate();
		if (context !== selectionContextRevision || !open) return;
		const managed = await adbRuntimeState.validateManagedCandidate();
		if (context !== selectionContextRevision || !open) return;
		const savedPreference =
			entryContext === 'change' && adbRuntimeState.snapshot?.available
				? adbRuntimeState.snapshot.source
				: null;
		const recommendation = recommendBuiltInRuntime(
			system.valid,
			managed.valid,
			savedPreference,
			custom?.valid ?? false
		);
		const recommendedCandidate =
			recommendation === 'custom'
				? custom
				: recommendation === 'system'
					? system
					: recommendation === 'managed'
						? managed
						: null;
		if (recommendedCandidate?.valid) {
			candidate = recommendedCandidate;
			alternativeCandidate =
				recommendation === 'system'
					? managed.valid
						? managed
						: null
					: system.valid
						? system
						: recommendation === 'custom' && managed.valid
							? managed
							: null;
			recommendedSource = recommendedCandidate.source;
			source = recommendedCandidate.source;
			stage = 'review';
			return;
		}
		stage = 'choose';
	}

	function beginCustom() {
		invalidateSelectionContext();
		source = 'custom';
		installChoice = false;
		candidate = null;
		alternativeCandidate = null;
		error = null;
		stage = 'validate';
	}

	function invalidateSelectionContext() {
		selectionContextRevision++;
		validationGeneration++;
		executablePicker.invalidate();
		pickerBusy = false;
	}

	function setCustomPath(path: string) {
		if (!candidatePathChanged(customPath, path)) return;
		customPath = path;
		candidate = null;
		error = null;
		validationGeneration++;
		selectionContextRevision++;
		executablePicker.invalidate();
		pickerBusy = false;
	}

	async function browseForExecutable() {
		if (pickerBusy || !open || stage !== 'validate' || source !== 'custom') return;
		pickerBusy = true;
		const requestRevision = selectionContextRevision;
		try {
			const result = await executablePicker.pick();
			if (
				!pickerResultIsCurrent(
					requestRevision,
					selectionContextRevision,
					open,
					stage === 'validate' && source === 'custom'
				)
			)
				return;
			if (result.kind === 'selected') setCustomPath(result.path);
			else if (result.kind === 'failed') {
				showAppToast('ADB_EXECUTABLE_PICKER_FAILED', { reason: result.message });
			}
		} finally {
			pickerBusy = executablePicker.busy;
		}
	}

	async function validateSystem() {
		const current = ++validationGeneration;
		error = null;
		try {
			const result = await adbRuntimeState.validateSystemCandidate();
			if (!validationResultIsCurrent(current, validationGeneration)) return;
			if (result.valid) {
				candidate = result;
				source = result.source;
				stage = 'review';
			} else {
				error = result.failure?.message ?? 'System ADB validation failed.';
			}
		} catch (cause) {
			if (!validationResultIsCurrent(current, validationGeneration)) return;
			error = getAdbErrorMessage(cause);
		}
	}

	async function validateManaged() {
		const current = ++validationGeneration;
		error = null;
		try {
			const result = await adbRuntimeState.validateManagedCandidate();
			if (!validationResultIsCurrent(current, validationGeneration)) return;
			if (result.valid) {
				candidate = result;
				source = result.source;
				stage = 'review';
			} else {
				error = result.failure?.message ?? 'Managed ADB validation failed.';
			}
		} catch (cause) {
			if (!validationResultIsCurrent(current, validationGeneration)) return;
			error = getAdbErrorMessage(cause);
		}
	}

	async function validateCustom() {
		const current = ++validationGeneration;
		error = null;
		if (!customPath.trim()) {
			error = 'Enter an absolute path to an ADB executable.';
			return;
		}
		try {
			const result = await adbRuntimeState.validateCandidate(customPath.trim());
			if (!validationResultIsCurrent(current, validationGeneration)) return;
			if (result.valid) {
				candidate = result;
				source = result.source;
				stage = 'review';
			} else {
				error = result.failure?.message ?? 'Custom ADB validation failed.';
			}
		} catch (cause) {
			if (!validationResultIsCurrent(current, validationGeneration)) return;
			error = getAdbErrorMessage(cause);
		}
	}

	function licenseKey(license: InstallerLicenseReference | null): string {
		const offer = adbInstallerState.offer;
		return [offer?.version, license?.id, license?.revision, offer?.currentTermsDate].join('|');
	}

	function installAllowed(): boolean {
		const offer = adbInstallerState.offer;
		if (!offer?.available || !offer.license) return false;
		const accepted = licenseAcceptanceMatches(
			acceptedArchivedLicense,
			acceptedCurrentTerms,
			acceptedLicenseKey,
			licenseKey(offer.license),
			offer.license
		);
		return installationMayStart(offer.available, accepted, acceptedCurrentTerms, installActive);
	}

	async function startInstall() {
		const offer = adbInstallerState.offer;
		if (!offer?.license || !installAllowed() || installActive) return;
		const artifactLicenseAccepted = acceptedArchivedLicense;
		const currentTermsAccepted = acceptedCurrentTerms;
		installing = true;
		activeInstallSeen = true;
		cancelPending = false;
		error = null;
		resetAcceptance();
		try {
			await adbInstallerState.start(
				offer.license,
				offer.currentTermsDate,
				artifactLicenseAccepted,
				currentTermsAccepted
			);
		} catch {
			error =
				adbInstallerState.snapshot?.failure?.message ??
				adbInstallerState.error ??
				'Installation failed.';
		} finally {
			installing = false;
		}
	}

	async function validateManagedAfterInstall() {
		const current = ++validationGeneration;
		acceptedArchivedLicense = false;
		acceptedCurrentTerms = false;
		error = null;
		stage = 'validate';
		source = 'managed';
		installChoice = false;
		await adbInstallerState.refreshOffer();
		if (!validationResultIsCurrent(current, validationGeneration)) return;
		const result = await adbRuntimeState.validateManagedCandidate();
		if (!validationResultIsCurrent(current, validationGeneration)) return;
		if (result.valid) {
			candidate = result;
			stage = 'review';
		} else
			error = result.failure?.message ?? 'Installation completed, but runtime validation failed.';
	}

	async function cancelInstallation() {
		if (!isCancellable || cancelPending) return;
		cancelPending = true;
		try {
			await adbInstallerState.cancel();
		} catch (cause) {
			error = getAdbErrorMessage(cause);
		}
		// The dialog remains tied to the authoritative terminal snapshot.
	}

	async function activate() {
		if (!mayActivateRuntime(candidate?.valid === true, true) || !candidate?.path) return;
		error = null;
		try {
			const selected = await adbRuntimeState.select(
				candidate.source,
				candidate.source === 'custom' ? candidate.path : undefined,
				candidate.path
			);
			if (selected.available && selected.source === candidate.source) {
				showAppToast('ADB_RUNTIME_SELECTION_SUCCESS');
				invalidateSelectionContext();
				open = false;
				dismissedByUser = false;
				skipped = false;
			} else {
				error =
					selected.failure?.message ??
					'Runtime selection was not confirmed. Check the executable and try again.';
			}
		} catch (cause) {
			error = getAdbErrorMessage(cause);
		}
	}

	function skip() {
		if (installActive) return;
		invalidateSelectionContext();
		if (entryContext !== 'change') skipped = true;
		resetAcceptance();
		open = false;
	}

	function returnToChoices() {
		if (installActive) return;
		invalidateSelectionContext();
		stage = 'choose';
		candidate = null;
		error = null;
		resetAcceptance();
	}

	function reopen(context: EntryContext = 'recovery', action?: RuntimeWorkflowAction) {
		if (!mayOpenRuntimeWorkflow(open)) return;
		invalidateSelectionContext();
		entryContext = context;
		if (context !== 'change') {
			dismissedByUser = false;
			skipped = false;
		}
		stage = action ? 'choose' : 'detect';
		if (action === 'installManaged') {
			source = 'managed';
			installChoice = true;
			stage = 'validate';
			resetAcceptance();
		}
		if (action === 'selectManaged') begin('managed');
		open = true;
		void adbInstallerState.refreshOffer();
		if (!action) void detectRecommended();
	}

	function formatBytes(bytes: number): string {
		return `${(bytes / 1_000_000).toFixed(1)} MB`;
	}

	function openExternal(url: string | null) {
		if (url) window.open(url, '_blank', 'noopener,noreferrer');
	}
</script>

{#if snapshotReady && !adbRuntimeState.available && skipped}
	<div
		class="flex items-center justify-between gap-3 border-b border-surface-300-700 bg-surface-100-900 px-4 py-2 text-sm"
	>
		<p>
			ADB runtime setup is incomplete. Workbench remains in limited mode for runtime-dependent
			features.
		</p>
		<button class="btn preset-tonal btn-sm" onclick={() => reopen('recovery')}>Set up ADB</button>
	</div>
{/if}

<Dialog {open} {onOpenChange}>
	<Dialog.Backdrop class="fixed inset-0 z-40 bg-black/50" />
	<Dialog.Positioner class="fixed inset-0 z-50 flex items-center justify-center p-4">
		<Dialog.Content
			class="max-h-[calc(100dvh-2rem)] w-full max-w-2xl overflow-y-auto card preset-filled-surface-100-900 p-4 shadow-xl sm:p-5"
		>
			<header class="flex items-start justify-between gap-3">
				<div>
					<Dialog.Title class="h4">
						{entryContext === 'change'
							? 'Change ADB runtime'
							: entryContext === 'recovery'
								? 'Recover ADB runtime'
								: 'Set up ADB runtime'}
					</Dialog.Title>
					<p class="mt-1 text-sm opacity-70">
						{entryContext === 'change'
							? 'Choose and explicitly activate another runtime. Cancelling keeps the current selection.'
							: 'Choose a runtime for Workbench. This does not start or replace an ADB server.'}
					</p>
				</div>
				{#if !installActive}<Dialog.CloseTrigger
						class="preset-ghost-surface btn"
						aria-label="Close setup"
					>
						Close
					</Dialog.CloseTrigger>{/if}
			</header>

			{#if stage === 'detect'}
				<p class="mt-4 text-sm" role="status">
					Checking for a working System ADB and Workbench-managed installation…
				</p>
				<Progress value={null}><Progress.Track><Progress.Range /></Progress.Track></Progress>
			{:else if stage === 'choose'}
				{#if adbRuntimeState.snapshot?.failure}<div
						class="mt-4 card preset-tonal-warning p-3 text-sm"
						role="status"
					>
						{adbRuntimeState.snapshot.failure.message}
					</div>{/if}
				<div class="mt-4 grid gap-2">
					<button
						class="btn justify-start preset-filled-primary-500"
						onclick={() => {
							source = 'managed';
							installChoice = true;
							stage = 'validate';
							resetAcceptance();
						}}
					>
						Install official Platform Tools {#if adbInstallerState.offer?.available}<span
								class="ml-auto badge preset-tonal"
							>
								Recommended · {adbInstallerState.offer.version}
							</span>{/if}
					</button>
					{#if adbRuntimeState.snapshot?.managedCandidateAvailable}<button
							class="btn justify-start preset-tonal"
							onclick={() => begin('managed')}
						>
							Use existing managed runtime
						</button>{/if}
					<button class="btn justify-start preset-tonal" onclick={beginCustom}>
						Use an existing executable path
					</button>
					<button
						class="btn justify-start preset-tonal"
						disabled={adbRuntimeState.refreshing}
						onclick={async () => {
							await adbRuntimeState.refresh();
							await validateSystem();
						}}
					>
						Check system PATH again
					</button>
				</div>
				<div class="mt-4 flex justify-end">
					<button class="preset-ghost-surface btn" onclick={skip}>
						{entryContext === 'change' ? 'Cancel' : 'Skip for now'}
					</button>
				</div>
			{:else if stage === 'validate' && source === 'managed' && installChoice}
				{#if !adbInstallerState.offer && adbInstallerState.offerLoading}
					<p class="mt-4 text-sm" role="status">Loading the approved installation offer…</p>
					<Progress value={null}><Progress.Track><Progress.Range /></Progress.Track></Progress>
				{:else if !adbInstallerState.offer}
					<div class="mt-4 card preset-tonal-warning p-3" role="alert">
						The installation offer could not be loaded. Refresh it or select another runtime.
					</div>
					<div class="mt-3 flex justify-between">
						<button class="preset-ghost-surface btn" onclick={returnToChoices}>Back</button><button
							class="btn preset-tonal"
							onclick={adbInstallerState.refreshOffer}
						>
							Refresh offer
						</button>
					</div>
				{:else if adbInstallerState.offer.available}
					<section class="mt-4 flex flex-col gap-3 text-sm">
						<dl class="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1">
							<dt class="opacity-60">Version</dt>
							<dd>{adbInstallerState.offer.version}</dd>
							<dt class="opacity-60">Host</dt>
							<dd>{adbInstallerState.offer.hostOs} {adbInstallerState.offer.hostArchitecture}</dd>
							<dt class="opacity-60">Download</dt>
							<dd>
								{adbInstallerState.offer.expectedDownloadBytes
									? formatBytes(adbInstallerState.offer.expectedDownloadBytes)
									: 'Size not published'}
							</dd>
							<dt class="opacity-60">Official source</dt>
							<dd class="break-all">
								<button
									class="text-left anchor"
									onclick={() => openExternal(adbInstallerState.offer?.sourceUrl ?? null)}
								>
									{adbInstallerState.offer.sourceUrl}
								</button>
							</dd>
							<dt class="opacity-60">Install location</dt>
							<dd class="font-mono break-all">{adbInstallerState.offer.managedDestination}</dd>
						</dl>
						<div class="card preset-tonal-surface p-3">
							<p class="font-semibold">
								Artifact-associated Android SDK License ({adbInstallerState.offer.license
									?.revision})
							</p>
							<p class="mt-1 text-xs opacity-70">
								This is the exact license text dated January 16, 2019, whose fingerprint is pinned
								by the artifact manifest. It is distinct from Google's current public terms below.
							</p>
							<details class="mt-2">
								<summary class="cursor-pointer font-semibold">
									Read the complete artifact-associated agreement
								</summary>
								<pre
									class="mt-2 max-h-40 overflow-auto rounded-container bg-surface-200-800 p-2 text-xs whitespace-pre-wrap">{adbInstallerState
										.offer.licenseText}</pre>
							</details>
							<label class="mt-2 flex items-start gap-2">
								<input type="checkbox" bind:checked={acceptedArchivedLicense} /><span>
									I have read and accept this exact artifact-associated agreement.
								</span>
							</label>
						</div>
						<div class="card preset-tonal-surface p-3">
							<p class="font-semibold">
								Current Google terms ({adbInstallerState.offer.currentTermsDate})
							</p>
							<p class="mt-1">
								Google's current public terms are separate from the pinned artifact agreement.
							</p>
							<button
								class="anchor"
								onclick={() => openExternal(adbInstallerState.offer?.currentTermsUrl ?? null)}
							>
								Read current Google terms
							</button><label class="mt-2 flex items-start gap-2">
								<input type="checkbox" bind:checked={acceptedCurrentTerms} /><span>
									I have reviewed and accept the current Google terms for this download.
								</span>
							</label>
						</div>
						{#if adbInstallerState.snapshot?.stage === 'failed'}<div
								class="card preset-tonal-error p-3"
								role="alert"
							>
								{adbInstallerState.snapshot.failure?.message ?? 'Installation failed.'}
							</div>{/if}
						{#if adbInstallerState.active}
							<div class="card preset-tonal-primary p-3" role="status">
								<p class="font-semibold">{adbInstallerState.snapshot?.stage}</p>
								{#if adbInstallerState.snapshot?.stage === 'downloading'}<p>
										{formatBytes(
											adbInstallerState.snapshot.downloadedBytes
										)}{#if adbInstallerState.snapshot.totalBytes}
											/ {formatBytes(adbInstallerState.snapshot.totalBytes)}{/if}
									</p>{/if}<Progress value={installProgress}>
									<Progress.Track><Progress.Range /></Progress.Track>
								</Progress>{#if isCancellable}<button
										class="mt-2 btn preset-tonal-error btn-sm"
										disabled={cancelPending}
										onclick={cancelInstallation}
									>
										{cancelPending ? 'Cancelling…' : 'Cancel installation'}
									</button>{:else}<p class="mt-2 text-xs">
										Commit is in progress and cannot be cancelled. Keep this window open.
									</p>{/if}
							</div>
						{/if}
						<div class="flex flex-wrap justify-between gap-2">
							<button
								class="preset-ghost-surface btn"
								disabled={installActive}
								onclick={returnToChoices}
							>
								Back
							</button><button
								class="btn preset-filled-primary-500"
								disabled={!installAllowed()}
								onclick={startInstall}
							>
								{adbInstallerState.snapshot?.stage === 'failed' ||
								adbInstallerState.snapshot?.stage === 'cancelled'
									? 'Retry installation'
									: 'Accept and install'}
							</button>
						</div>
					</section>
				{:else}
					<div class="mt-4 card preset-tonal-warning p-3" role="status">
						<p class="font-semibold">Installation is unavailable</p>
						<p>
							{adbInstallerState.offer.failure?.message ?? 'No approved artifact is available.'}
						</p>
					</div>
					<div class="mt-4 flex justify-between">
						<button class="preset-ghost-surface btn" onclick={returnToChoices}>Back</button><button
							class="btn preset-tonal"
							onclick={adbInstallerState.refreshOffer}
						>
							Refresh offer
						</button>
					</div>
				{/if}
			{:else if stage === 'validate'}
				{#if source === 'custom'}
					<div class="mt-4 flex flex-col gap-3">
						<div class="card preset-tonal-warning p-3 text-sm">
							Selecting a custom executable is a trust decision. Workbench will execute this file
							with the fixed <code>version</code> argument to validate it.
						</div>
						<label class="flex flex-col gap-1 text-sm">
							Absolute path to adb executable<input
								class="input"
								value={customPath}
								oninput={(event) => setCustomPath(event.currentTarget.value)}
								placeholder="/path/to/adb or C:\\Android\\platform-tools\\adb.exe"
							/>
						</label>
						<div class="flex flex-wrap items-center gap-2">
							<button
								class="btn preset-tonal"
								disabled={pickerBusy || adbRuntimeState.validatingCandidate}
								onclick={browseForExecutable}
							>
								{pickerBusy ? 'Opening picker…' : 'Browse…'}
							</button>
						</div>
						<button
							class="btn self-start preset-filled-primary-500"
							disabled={adbRuntimeState.validatingCandidate}
							onclick={validateCustom}
						>
							{adbRuntimeState.validatingCandidate ? 'Validating…' : 'Validate executable'}
						</button>
					</div>
				{:else if source === 'system'}
					<p class="mt-4 text-sm">Checking the current system PATH runtime…</p>
				{:else}
					<p class="mt-4 text-sm">Validating the existing managed runtime…</p>
				{/if}
				{#if adbRuntimeState.validatingCandidate}<Progress value={null}>
						<Progress.Label>Validating candidate</Progress.Label><Progress.Track>
							<Progress.Range />
						</Progress.Track>
					</Progress>{/if}
				<div class="mt-4 flex justify-between">
					<button
						class="preset-ghost-surface btn"
						disabled={installActive}
						onclick={returnToChoices}
					>
						Back
					</button>{#if error && source !== 'custom'}<button
							class="btn preset-tonal"
							onclick={() => (source === 'managed' ? validateManaged() : validateSystem())}
						>
							Try again
						</button>{/if}
				</div>
			{:else if stage === 'review' && candidate}
				<div class="mt-4 card preset-tonal-success p-4">
					<p class="font-semibold">
						{candidate.source === 'system'
							? 'Use existing ADB installation'
							: candidate.source === 'managed'
								? 'Use Workbench-managed Platform Tools'
								: 'Use custom ADB executable'}
					</p>
					{#if candidate.source === 'system'}<p class="mt-1 text-sm">
							A working ADB installation was detected on your system.
						</p>{:else if candidate.source === 'managed'}<p class="mt-1 text-sm">
							Workbench maintains this dedicated Platform Tools installation.
						</p>{/if}
					{#if candidate.source === recommendedSource}<span class="mt-2 badge preset-tonal-success">
							Recommended
						</span>{/if}
					<dl class="mt-3 grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-sm">
						<dt class="opacity-60">Source</dt>
						<dd>
							{candidate.source === 'system'
								? 'System'
								: candidate.source === 'managed'
									? 'Workbench-managed'
									: 'Custom'}
						</dd>
						<dt class="opacity-60">Executable</dt>
						<dd class="font-mono break-all">{candidate.path}</dd>
						<dt class="opacity-60">Version</dt>
						<dd>{candidate.version ?? 'Unknown'}</dd>
						<dt class="opacity-60">ADB protocol</dt>
						<dd>{candidate.protocolVersion ?? 'Unknown'}</dd>
						<dt class="opacity-60">Validation</dt>
						<dd>{candidate.valid ? 'Passed' : 'Failed'}</dd>
					</dl>
				</div>
				{#if alternativeCandidate}<div class="mt-3 card preset-tonal-surface p-3 text-sm">
						<p class="font-semibold">
							Alternative: {alternativeCandidate.source === 'system'
								? 'System ADB'
								: 'Workbench-managed Platform Tools'}
						</p>
						<p>
							Version {alternativeCandidate.version ?? 'Unknown'} ·
							<span class="font-mono break-all">{alternativeCandidate.path}</span>
						</p>
						<button
							class="mt-2 btn preset-tonal btn-sm"
							onclick={() => {
								const alternative = alternativeCandidate;
								if (!alternative) return;
								candidate = alternative;
								source = alternative.source;
							}}
						>
							Choose this runtime instead
						</button>
					</div>{/if}
				{#if error}<div class="mt-3 card preset-tonal-error p-3" role="alert">{error}</div>{/if}
				<div class="mt-4 flex justify-between">
					<button class="preset-ghost-surface btn" onclick={returnToChoices}>
						Choose another
					</button><button class="btn preset-filled-primary-500" onclick={activate}>
						{candidate.source === 'system' ? 'Use detected runtime' : 'Use this runtime'}
					</button>
				</div>
			{/if}
			{#if error && stage !== 'review'}<div
					class="mt-3 card preset-tonal-error p-3 text-sm"
					role="alert"
				>
					{error}
				</div>{/if}
		</Dialog.Content>
	</Dialog.Positioner>
</Dialog>
