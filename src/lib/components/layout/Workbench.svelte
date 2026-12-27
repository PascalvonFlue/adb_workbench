<script lang="ts">
	import type { Snippet } from 'svelte';
	import ResizeHandle from './ResizeHandle.svelte';

	interface Props {
		activityBar: Snippet;
		sidebar: Snippet;
		workspace: Snippet;
		terminal: Snippet;
		statusBar: Snippet;

		sidebarVisible: boolean;
		sidebarWidth: number;
		sidebarMinWidth: number;
		sidebarMaxWidth: number;

		onSidebarResize: (width: number) => void;
		onSidebarReset: () => void;

		terminalVisible: boolean;
		terminalMaximized: boolean;
		terminalHeight: number;
		terminalMinHeight: number;
		terminalMaxHeight: number;

		onTerminalResize: (height: number) => void;
		onTerminalReset: () => void;
	}

	let {
		activityBar,
		sidebar,
		workspace,
		terminal,
		statusBar,

		sidebarVisible,
		sidebarWidth,
		sidebarMinWidth,
		sidebarMaxWidth,

		onSidebarResize,
		onSidebarReset,

		terminalVisible,
		terminalMaximized,
		terminalHeight,
		terminalMinHeight,
		terminalMaxHeight,

		onTerminalResize,
		onTerminalReset
	}: Props = $props();
</script>

<div class="flex h-dvh w-full flex-col overflow-hidden">
	<div class="flex min-h-0 flex-1 overflow-hidden">
		<!-- Activity bar -->
		<aside class="w-14 shrink-0 border-r border-surface-200-800">
			{@render activityBar()}
		</aside>

		<!-- Sidebar -->
		<aside
			id="workbench-sidebar"
			class="shrink-0 overflow-y-auto"
			class:hidden={!sidebarVisible}
			style:width={`${sidebarWidth}px`}
		>
			{@render sidebar()}
		</aside>

		{#if sidebarVisible}
			<ResizeHandle
				direction="horizontal"
				value={sidebarWidth}
				min={sidebarMinWidth}
				max={sidebarMaxWidth}
				label="Resize sidebar"
				controls="workbench-sidebar"
				onResize={onSidebarResize}
				onReset={onSidebarReset}
			/>
		{/if}

		<!-- Main content -->
		<div class="flex min-h-0 min-w-0 flex-1 flex-col">
			<!-- Workspace -->
			<main class="min-h-0 flex-1 overflow-auto" class:hidden={terminalMaximized}>
				{@render workspace()}
			</main>

			{#if terminalVisible && !terminalMaximized}
				<ResizeHandle
					direction="vertical"
					inverted={true}
					value={terminalHeight}
					min={terminalMinHeight}
					max={terminalMaxHeight}
					label="Resize terminal"
					controls="workbench-terminal"
					onResize={onTerminalResize}
					onReset={onTerminalReset}
				/>
			{/if}

			<!-- Terminal -->
			<section
				id="workbench-terminal"
				aria-label="Terminal panel"
				class="min-h-0 overflow-hidden"
				class:flex-1={terminalMaximized}
				class:shrink-0={!terminalMaximized}
				style:height={terminalMaximized
					? undefined
					: terminalVisible
						? `${terminalHeight}px`
						: '40px'}
			>
				{@render terminal()}
			</section>
		</div>
	</div>

	<!-- Status bar -->
	<footer class="shrink-0 border-t border-surface-200-800">
		{@render statusBar()}
	</footer>
</div>
