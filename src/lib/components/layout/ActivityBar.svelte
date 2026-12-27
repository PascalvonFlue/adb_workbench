<script lang="ts">
	import { workbenchState } from '#lib/state/workbench.state.svelte.ts';
	import type { WorkbenchView } from '#lib/types/workbench.types.ts';
	import appLogo from '#lib/assets/ADBWorkbenchLogo-transparent.svg';
	import { Smartphone, Terminal, History, Settings } from 'lucide-svelte';

	const items = [
		{
			id: 'devices',
			label: 'Devices',
			icon: Smartphone
		},
		{
			id: 'commands',
			label: 'Commands',
			icon: Terminal
		},
		{
			id: 'history',
			label: 'History',
			icon: History
		}
	] satisfies {
		id: WorkbenchView;
		label: string;
		icon: typeof Smartphone;
	}[];
</script>

<nav class="flex h-full flex-col items-center gap-2 p-2" aria-label="Workbench navigation">
	<img src={appLogo} alt="ADB Workbench" width="32" height="32" class="mt-1 mb-1" />
	{#each items as item (item.id)}
		<button
			type="button"
			class="btn-icon {workbenchState.activeView === item.id
				? workbenchState.sidebarVisible
					? 'preset-tonal-primary'
					: 'preset-tonal-surface'
				: 'preset-ghost-surface'}"
			title={item.label}
			aria-label={item.label}
			aria-pressed={workbenchState.activeView === item.id}
			aria-expanded={workbenchState.activeView === item.id && workbenchState.sidebarVisible}
			onclick={() => workbenchState.navigate(item.id)}
		>
			<item.icon size={22} />
		</button>
	{/each}

	<div class="flex-1"></div>

	<button
		type="button"
		class="btn-icon {workbenchState.activeView === 'settings'
			? workbenchState.sidebarVisible
				? 'preset-tonal-primary'
				: 'preset-tonal-surface'
			: 'preset-ghost-surface'}"
		title="Settings"
		aria-label="Settings"
		aria-pressed={workbenchState.activeView === 'settings'}
		aria-expanded={workbenchState.activeView === 'settings' && workbenchState.sidebarVisible}
		onclick={() => workbenchState.navigate('settings')}
	>
		<Settings size={22} />
	</button>
</nav>
