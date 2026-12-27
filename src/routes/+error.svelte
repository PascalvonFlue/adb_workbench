<script lang="ts">
	import { page } from '$app/state';
	import { resolve } from '$app/paths';

	const message = $derived(
		page.status >= 500
			? 'ADB Workbench encountered an unexpected application error.'
			: 'This page could not be opened.'
	);

	function retry() {
		if (typeof window !== 'undefined') window.location.reload();
	}
</script>

<svelte:head>
	<title>{page.status} · ADB Workbench</title>
</svelte:head>

<main class="flex min-h-screen items-center justify-center bg-surface-50-950 p-6">
	<section
		class="w-full max-w-xl rounded-container border border-surface-200-800 bg-surface-100-900 p-6 shadow-lg"
	>
		<p class="text-surface-600-300 mb-2 text-sm">Error {page.status}</p>
		<h1 class="mb-3 h3">Something went wrong</h1>
		<p class="text-surface-700-200 mb-6">
			{message} No terminal output or diagnostic details are shown here.
		</p>
		<div class="flex flex-wrap gap-2">
			<a class="preset-filled-primary btn" href={resolve('/')}>Return to Workbench</a>
			<button class="btn preset-tonal" onclick={retry}>Retry</button>
		</div>
	</section>
</main>
