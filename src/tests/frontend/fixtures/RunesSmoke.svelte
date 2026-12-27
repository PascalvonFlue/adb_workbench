<script lang="ts">
	import { onDestroy } from 'svelte';

	let { onUnmount }: { onUnmount: () => void } = $props();
	let count = $state(0);

	function increment() {
		count += 1;
	}

	onDestroy(() => onUnmount());
</script>

<button type="button" onclick={increment}>Count: {count}</button>
