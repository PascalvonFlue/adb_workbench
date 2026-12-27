<script lang="ts">
	import { Progress } from '@skeletonlabs/skeleton-svelte';
	import type { DiagnosticSeverity } from '#lib/utils/adbDiagnostics.policy.ts';
	let {
		runtimeSeverity,
		managedSeverity
	}: { runtimeSeverity?: DiagnosticSeverity; managedSeverity?: DiagnosticSeverity } = $props();
	function sectionTone(severity?: DiagnosticSeverity) {
		return severity === 'error'
			? 'border-2 border-error-500'
			: severity === 'warning'
				? 'border-2 border-warning-500'
				: severity === 'information'
					? 'border-2 border-primary-500'
					: 'border border-surface-300-700';
	}
	import { adbRuntimeState } from '#lib/state/adbRuntime.state.svelte.ts';
	import { adbInstallerState } from '#lib/state/adbInstaller.state.svelte.ts';
	import {
		managedInstallPresentation,
		managedRuntimeDescription,
		type RuntimeWorkflowAction
	} from '#lib/utils/adbRuntimeManagement.policy.ts';

	function openRuntimeWorkflow(context: 'recovery' | 'change', action?: RuntimeWorkflowAction) {
		window.dispatchEvent(new CustomEvent('adb-runtime-setup', { detail: { context, action } }));
	}

	const sourceLabel = $derived.by(() => {
		switch (adbRuntimeState.source) {
			case 'managed':
				return 'Managed';
			case 'custom':
				return 'Custom';
			default:
				return 'System';
		}
	});
	const managedValidationState = $derived.by(() => {
		const snapshot = adbRuntimeState.snapshot;
		if (adbRuntimeState.managedValidation)
			return adbRuntimeState.managedValidation.valid ? 'valid' : 'invalid';
		if (adbRuntimeState.source === 'managed' && snapshot)
			return snapshot.available
				? 'valid'
				: snapshot.validation === 'checking'
					? 'unknown'
					: 'invalid';
		return 'unknown';
	});
	const managedInstallStatus = $derived(
		managedInstallPresentation(
			adbRuntimeState.snapshot?.managedInstallationPresent ?? false,
			adbRuntimeState.snapshot?.managedCandidateAvailable ?? false,
			managedValidationState,
			adbInstallerState.active,
			adbInstallerState.snapshot?.stage === 'failed',
			adbInstallerState.offer?.available ?? false,
			adbInstallerState.offer?.failure?.kind === 'installationConflict',
			adbInstallerState.offer?.version ?? adbInstallerState.snapshot?.installedVersion ?? null
		)
	);

	async function validateManagedRuntime() {
		if (
			adbRuntimeState.validatingCandidate ||
			adbInstallerState.active ||
			adbRuntimeState.refreshing
		)
			return;
		try {
			await adbRuntimeState.validateManagedCandidate();
		} catch {
			/* The shared runtime state presents its current validation failure inline. */
		}
	}
</script>

<section
	class="flex flex-col gap-3 card preset-filled-surface-100-900 p-3 {sectionTone(runtimeSeverity)}"
>
	<header class="flex items-center justify-between gap-3">
		<h3 class="h5">ADB Runtime</h3>
		{#if runtimeSeverity}<span
				class={runtimeSeverity === 'error'
					? 'badge preset-tonal-error'
					: runtimeSeverity === 'warning'
						? 'badge preset-tonal-warning'
						: 'badge preset-tonal-primary'}
			>
				{runtimeSeverity}
			</span>{/if}

		<div class="flex gap-2">
			<button
				type="button"
				class="btn preset-tonal btn-sm"
				onclick={() => adbRuntimeState.refresh(true)}
				disabled={adbRuntimeState.refreshing ||
					adbRuntimeState.validatingCandidate ||
					adbInstallerState.active}
			>
				{adbRuntimeState.refreshing ? 'Refreshing…' : 'Refresh'}
			</button>
			<button
				type="button"
				class="btn preset-filled-primary-500 btn-sm"
				onclick={() => openRuntimeWorkflow(adbRuntimeState.available ? 'change' : 'recovery')}
				disabled={adbRuntimeState.validatingCandidate ||
					adbRuntimeState.refreshing ||
					adbInstallerState.active}
			>
				{adbRuntimeState.available ? 'Change runtime' : 'Recover runtime'}
			</button>
		</div>
	</header>
	{#if !adbRuntimeState.available && adbRuntimeState.snapshot}
		<div
			class="flex items-center justify-between gap-3 rounded-container preset-tonal-warning p-2 text-sm"
			role="status"
		>
			<span>ADB runtime setup is incomplete. Runtime-dependent actions may be unavailable.</span>
			<button
				class="btn preset-tonal btn-xs"
				onclick={() => window.dispatchEvent(new Event('adb-runtime-setup'))}
				disabled={adbRuntimeState.validatingCandidate ||
					adbRuntimeState.refreshing ||
					adbInstallerState.active}
			>
				Recover
			</button>
		</div>
	{/if}

	{#if adbRuntimeState.refreshing}
		<Progress value={null}>
			<Progress.Label class="text-xs">Validating selected ADB runtime…</Progress.Label>
			<Progress.Track>
				<Progress.Range />
			</Progress.Track>
		</Progress>
	{/if}

	{#if adbRuntimeState.error && !adbRuntimeState.errorIsTransient}
		<div class="card preset-tonal-error p-3" role="alert">
			<p class="font-semibold">Runtime refresh failed</p>
			<p class="text-sm">{adbRuntimeState.error}</p>
		</div>
	{/if}

	{#if adbRuntimeState.snapshot}
		<div class="flex items-center justify-between">
			<span class="font-semibold">Status</span>

			{#if adbRuntimeState.refreshing}
				<span class="badge preset-tonal"> Checking </span>
			{:else if adbRuntimeState.available}
				<span class="badge preset-filled-success-500"> Available </span>
			{:else}
				<span class="badge preset-filled-warning-500"> Recovery required </span>
			{/if}
		</div>

		<p class="text-sm opacity-70">Selected source: {sourceLabel}</p>
		{#if adbRuntimeState.available}
			<hr class="hr" />

			<dl class="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-sm">
				<dt class="opacity-60">Version</dt>
				<dd class="font-medium">
					{adbRuntimeState.snapshot.version ?? 'Unknown'}
				</dd>

				<dt class="opacity-60">Protocol version</dt>
				<dd class="font-medium">
					{adbRuntimeState.snapshot.protocolVersion ?? 'Unknown'}
				</dd>
				<dt class="opacity-60">Validation</dt>
				<dd class="font-medium">{adbRuntimeState.snapshot.validation}</dd>

				<dt class="opacity-60">Executable</dt>
				<dd class="font-mono break-all">
					{adbRuntimeState.snapshot.path ?? 'Unknown'}
				</dd>
			</dl>
		{:else if adbRuntimeState.snapshot.failure}
			<p class="text-sm" role="status">{adbRuntimeState.snapshot.failure.message}</p>
		{/if}
	{/if}
</section>

<section
	class="flex flex-col gap-3 card preset-filled-surface-100-900 p-3 {sectionTone(managedSeverity)}"
	aria-labelledby="managed-runtime-heading"
>
	<header class="flex items-center justify-between gap-3">
		<h3 id="managed-runtime-heading" class="h5">Managed Platform Tools</h3>
		{#if managedSeverity}<span
				class={managedSeverity === 'error'
					? 'badge preset-tonal-error'
					: managedSeverity === 'warning'
						? 'badge preset-tonal-warning'
						: 'badge preset-tonal-primary'}
			>
				{managedSeverity}
			</span>{/if}
		<span
			class={managedInstallStatus.status === 'installed'
				? managedValidationState === 'valid'
					? 'badge preset-filled-success-500'
					: 'badge preset-tonal-warning'
				: managedInstallStatus.status === 'installing' || managedInstallStatus.status === 'failed'
					? 'badge preset-tonal-primary'
					: 'badge preset-tonal-surface'}
		>
			{managedInstallStatus.status === 'installed'
				? managedValidationState === 'valid'
					? 'Installed · valid'
					: managedValidationState === 'invalid'
						? 'Installed · invalid'
						: 'Installed'
				: managedInstallStatus.status === 'installing'
					? 'Installing'
					: managedInstallStatus.status === 'failed'
						? 'Installation failed'
						: managedInstallStatus.status === 'available'
							? 'Available'
							: managedInstallStatus.status === 'conflict'
								? 'Destination conflict'
								: 'Not installed'}
		</span>
	</header>
	<dl class="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-sm">
		<dt class="opacity-60">Version</dt>
		<dd>
			{adbRuntimeState.managedValidation?.version ??
				adbInstallerState.snapshot?.installedVersion ??
				(adbRuntimeState.source === 'managed' ? adbRuntimeState.snapshot?.version : null) ??
				'Not validated'}
		</dd>
		<dt class="opacity-60">Path</dt>
		<dd class="font-mono break-all">
			{adbInstallerState.offer?.managedDestination ?? 'Loading installation location…'}
		</dd>
		<dt class="opacity-60">Validation</dt>
		<dd>
			{adbRuntimeState.managedValidationError ??
				(adbRuntimeState.managedValidation
					? adbRuntimeState.managedValidation.valid
						? 'Valid'
						: (adbRuntimeState.managedValidation.failure?.message ?? 'Invalid')
					: adbRuntimeState.source === 'managed' && adbRuntimeState.snapshot?.failure
						? adbRuntimeState.snapshot.failure.message
						: managedInstallStatus.status === 'installed'
							? managedValidationState === 'valid'
								? 'Valid'
								: managedValidationState === 'invalid'
									? 'Invalid'
									: 'Not checked'
							: managedRuntimeDescription(
									adbRuntimeState.snapshot?.managedCandidateAvailable ?? false,
									adbRuntimeState.source,
									adbRuntimeState.snapshot?.validation ?? null
								))}
		</dd>
		<dt class="opacity-60">Installation</dt>
		<dd>
			{adbInstallerState.offerLoading ? 'Checking eligibility…' : managedInstallStatus.label}
		</dd>
	</dl>
	<div class="flex flex-wrap gap-2">
		{#if adbRuntimeState.snapshot?.managedInstallationPresent}
			<button
				class="preset-ghost-surface btn btn-sm"
				onclick={validateManagedRuntime}
				disabled={adbRuntimeState.validatingCandidate ||
					adbRuntimeState.refreshing ||
					adbInstallerState.active}
			>
				{adbRuntimeState.validatingCandidate ? 'Validating…' : 'Validate managed runtime'}
			</button>
			{#if adbRuntimeState.snapshot?.managedCandidateAvailable}<button
					class="btn preset-tonal btn-sm"
					onclick={() =>
						openRuntimeWorkflow(adbRuntimeState.available ? 'change' : 'recovery', 'selectManaged')}
					disabled={adbRuntimeState.validatingCandidate ||
						adbRuntimeState.refreshing ||
						adbInstallerState.active}
				>
					Select managed runtime
				</button>{/if}
		{/if}
		{#if adbInstallerState.offer?.available}
			<button
				class="btn preset-tonal btn-sm"
				onclick={() =>
					openRuntimeWorkflow(adbRuntimeState.available ? 'change' : 'recovery', 'installManaged')}
				disabled={adbRuntimeState.validatingCandidate ||
					adbRuntimeState.refreshing ||
					adbInstallerState.active}
			>
				Install managed runtime
			</button>
		{/if}
	</div>
</section>
