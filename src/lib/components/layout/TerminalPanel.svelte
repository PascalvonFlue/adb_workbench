<script lang="ts">
	import type { Snippet } from 'svelte';

	import { Terminal, ChevronUp, ChevronDown, Maximize2, Minimize2 } from 'lucide-svelte';

	interface Props {
		visible: boolean;
		maximized: boolean;
		onToggle: () => void;
		onMaximize: () => void;
		children: Snippet;
	}

	let { visible, maximized, onToggle, onMaximize, children }: Props = $props();
</script>

<div class="flex h-full min-h-0 flex-col">
	<header
		class="flex h-10 shrink-0 items-center justify-between
			gap-2 border-b border-surface-200-800 px-3"
	>
		<div class="flex items-center gap-2">
			<Terminal size={16} />

			<span class="text-sm font-semibold"> Terminal </span>
		</div>

		<div class="flex items-center gap-1">
			<button
				type="button"
				class="preset-ghost-surface btn-icon btn-icon-sm"
				title={maximized ? 'Restore terminal' : 'Maximize terminal'}
				aria-label={maximized ? 'Restore terminal' : 'Maximize terminal'}
				onclick={onMaximize}
			>
				{#if maximized}
					<Minimize2 size={16} />
				{:else}
					<Maximize2 size={16} />
				{/if}
			</button>

			<button
				type="button"
				class="preset-ghost-surface btn-icon btn-icon-sm"
				title={visible ? 'Collapse terminal' : 'Expand terminal'}
				aria-label={visible ? 'Collapse terminal' : 'Expand terminal'}
				aria-expanded={visible}
				aria-controls="terminal-content"
				onclick={onToggle}
			>
				{#if visible}
					<ChevronDown size={18} />
				{:else}
					<ChevronUp size={18} />
				{/if}
			</button>
		</div>
	</header>

	<div id="terminal-content" class="min-h-0 flex-1 overflow-hidden" class:hidden={!visible}>
		{@render children()}
	</div>
</div>
