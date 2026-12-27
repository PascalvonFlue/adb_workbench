<script lang="ts">
	import type { AdbDiagnosticsResult } from '#lib/utils/adbDiagnostics.policy.ts';
	let { diagnostics }: { diagnostics: AdbDiagnosticsResult } = $props();
</script>

<section class="flex flex-col gap-3 card preset-filled-surface-100-900 p-3" aria-live="polite">
	<header class="flex items-center justify-between gap-3">
		<h3 class="h5">Compatibility &amp; Diagnostics</h3>
		{#if diagnostics.state === 'issues'}
			<span class="badge preset-tonal-warning">
				{diagnostics.issues.length} issue{diagnostics.issues.length === 1 ? '' : 's'}
			</span>
		{/if}
	</header>
	{#if diagnostics.state === 'checking'}
		<p class="text-sm opacity-70" role="status">
			Checking runtime, server and device discovery state…
		</p>
	{:else if diagnostics.state === 'healthy'}
		<p class="text-sm">No compatibility issues detected.</p>
	{:else}
		<ul class="flex flex-col gap-2">
			{#each diagnostics.issues as issue (issue.id)}
				<li
					class="rounded-container border-l-4 p-3 {issue.severity === 'error'
						? 'border-error-500 bg-error-500/5'
						: issue.severity === 'warning'
							? 'border-warning-500 bg-warning-500/5'
							: 'border-primary-500 bg-primary-500/5'}"
				>
					<div class="flex flex-wrap items-center gap-3">
						<span aria-hidden="true">
							{issue.severity === 'error' ? '⛔' : issue.severity === 'warning' ? '⚠' : 'ⓘ'}
						</span>
						<strong>{issue.title}</strong>
						<span class="badge shrink-0 preset-tonal-surface">{issue.severity}</span>
					</div>
					<p class="mt-1 text-sm">{issue.explanation}</p>
					<p class="mt-1 text-xs">
						<span class="font-semibold">Affected:</span>
						{issue.affectedCapabilities.join(', ')}
					</p>
					<p class="mt-1 text-xs">
						<span class="font-semibold">Recommended action:</span>
						{issue.recommendedAction}
					</p>
				</li>
			{/each}
		</ul>
	{/if}
</section>
