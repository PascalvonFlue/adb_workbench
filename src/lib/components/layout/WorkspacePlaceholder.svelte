<script lang="ts">
	interface Props {
		title: string;
		description: string;
	}

	let { title, description }: Props = $props();
</script>

<section class="flex h-full flex-col items-center justify-center gap-2 p-8 text-center">
	<h3 class="h3">{title}</h3>

	<p class="max-w-md text-sm opacity-70">
		{description}
	</p>

	<span class="badge preset-tonal"> Coming soon </span>
</section>
