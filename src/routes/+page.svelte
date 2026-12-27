<script lang="ts">
	import DeviceList from '#lib/components/DeviceList.svelte';
	import DeviceWorkspace from '#lib/components/DeviceWorkspace.svelte';
	import SettingsWorkspace from '#lib/components/SettingsWorkspace.svelte';
	import ActivityBar from '#lib/components/layout/ActivityBar.svelte';
	import TerminalPanel from '#lib/components/layout/TerminalPanel.svelte';
	import Workbench from '#lib/components/layout/Workbench.svelte';
	import WorkspacePlaceholder from '#lib/components/layout/WorkspacePlaceholder.svelte';
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import { workbenchState } from '#lib/state/workbench.state.svelte.ts';
	import { serverState } from '#lib/state/adbServer.state.svelte.ts';
	import { adbRuntimeState } from '#lib/state/adbRuntime.state.svelte.ts';
	import { adbInstallerState } from '#lib/state/adbInstaller.state.svelte.ts';
	import { terminalState } from '#lib/state/terminal.state.svelte.ts';
	import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
	import TerminalWorkspace from '#lib/components/terminal/TerminalWorkspace.svelte';
	import AdbInitializationCoordinator from '#lib/components/AdbInitializationCoordinator.svelte';
	import ToastRenderer from '#lib/components/Toast.svelte';
	import PresentationAcquisitionCoordinator from '#lib/components/PresentationAcquisitionCoordinator.svelte';
	import ApplicationStatusSummary from '#lib/components/ApplicationStatusSummary.svelte';
	import { devicePresentationState } from '#lib/state/devicePresentation.state.svelte.ts';
	import { presentationCandidateSignature } from '#lib/utils/presentationAcquisition.ts';
	import { onMount } from 'svelte';
	import { untrack } from 'svelte';

	onMount(() => {
		void deviceState.initialize();
		void serverState.initialize();
		void adbRuntimeState.initialize();
		void adbInstallerState.initialize();
		void terminalState.initialize();

		return () => {
			mdnsState.dispose();
			deviceState.dispose();
			serverState.dispose();
			adbRuntimeState.dispose();
			adbInstallerState.dispose();
			void terminalState.dispose();
		};
	});

	$effect(() => {
		const tracker = deviceState.snapshot;
		const authoritativeReady = deviceState.ready && !deviceState.stale;
		const entries = devicePresentationState.entries;
		const server = serverState.snapshot;
		const serverReady = serverState.initialized;
		const serverStale = serverState.stale;
		const selectedIdentity = deviceState.selectedIdentity;
		const selectionLost = deviceState.selectionLost;
		const activeView = workbenchState.activeView;
		const signature = presentationCandidateSignature({
			server,
			serverReady,
			serverStale,
			tracker,
			trackerReady: deviceState.ready,
			trackerStale: deviceState.stale
		});
		untrack(() => mdnsState.observeAutomaticCandidate(signature));
		const settlement = mdnsState.acquisitionSettlement;
		untrack(() =>
			terminalState.updateAutomaticSessions(
				tracker,
				authoritativeReady,
				entries,
				signature,
				settlement,
				selectionLost ? null : selectedIdentity,
				activeView
			)
		);
	});

	$effect(() => {
		const tracker = deviceState.snapshot;
		const trackerReady = deviceState.ready;
		const trackerStale = deviceState.stale;
		const server = serverState.snapshot;
		const serverStale = serverState.stale;
		void tracker;
		void trackerReady;
		void trackerStale;
		void server;
		void serverStale;
		untrack(() => {
			mdnsState.reconcileCurrentContinuity();
			deviceState.reconcileServerContinuity(server, serverState.initialized, serverStale);
		});
	});

	$effect(() => {
		const server = serverState.snapshot;
		const serverReady = serverState.initialized;
		const serverStale = serverState.stale;
		const selection = deviceState.selectedIdentity;
		const selectionLost = deviceState.selectionLost;
		void selection;
		void selectionLost;
		untrack(() => deviceState.reconcileServerContinuity(server, serverReady, serverStale));
	});

	$effect(() => {
		const view = workbenchState.activeView;
		const serial = deviceState.selectedSerial;
		const transportId = deviceState.selectedTransportId;
		const selectionLost = deviceState.selectionLost;
		if (selectionLost || (serial !== null && transportId === null)) return;
		untrack(() => terminalState.syncWorkspaceSelection(view, serial, transportId));
	});
</script>

<PresentationAcquisitionCoordinator />

<Workbench
	sidebarVisible={workbenchState.sidebarVisible}
	sidebarWidth={workbenchState.sidebarWidth}
	sidebarMinWidth={workbenchState.sidebarMinWidth}
	sidebarMaxWidth={workbenchState.sidebarMaxWidth}
	onSidebarResize={workbenchState.resizeSidebar}
	onSidebarReset={workbenchState.resetSidebarWidth}
	terminalVisible={workbenchState.terminalVisible}
	terminalMaximized={workbenchState.terminalMaximized}
	terminalHeight={workbenchState.terminalHeight}
	terminalMinHeight={workbenchState.terminalMinHeight}
	terminalMaxHeight={workbenchState.terminalMaxHeight}
	onTerminalResize={workbenchState.resizeTerminal}
	onTerminalReset={workbenchState.resetTerminalHeight}
>
	{#snippet activityBar()}
		<ActivityBar />
	{/snippet}

	{#snippet sidebar()}
		<div class="flex flex-col gap-2 p-2">
			{#if workbenchState.activeView === 'devices'}
				<DeviceList />
			{:else if workbenchState.activeView === 'settings'}
				<div class="flex flex-col gap-2 p-2">
					<h4 class="px-2 h4">Settings</h4>
					<div class="rounded-container preset-tonal-primary px-3 py-2 text-sm" aria-current="page">
						ADB
					</div>
				</div>
			{:else}
				<h4 class="p-2 h4 capitalize">
					{workbenchState.activeView}
				</h4>
			{/if}
		</div>
	{/snippet}

	{#snippet workspace()}
		{#if workbenchState.activeView === 'devices'}
			<div class="flex flex-col gap-4 p-4">
				<DeviceWorkspace />
			</div>
		{:else if workbenchState.activeView === 'commands'}
			<WorkspacePlaceholder title="Commands" description="Reusable ADB commands." />
		{:else if workbenchState.activeView === 'history'}
			<WorkspacePlaceholder title="History" description="Commands from this session." />
		{:else if workbenchState.activeView === 'settings'}
			<SettingsWorkspace />
		{/if}
	{/snippet}

	{#snippet terminal()}
		<TerminalPanel
			visible={workbenchState.terminalVisible}
			maximized={workbenchState.terminalMaximized}
			onToggle={workbenchState.toggleTerminal}
			onMaximize={workbenchState.toggleTerminalMaximized}
		>
			<svelte:boundary>
				<TerminalWorkspace visible={workbenchState.terminalVisible} />
				{#snippet failed(error, reset)}
					<div
						class="flex h-full min-h-32 flex-col items-center justify-center gap-3 p-6 text-center"
						data-terminal-render-error={Boolean(error)}
					>
						<p class="text-surface-600-300 text-sm" role="alert">
							The terminal panel could not be displayed. Your other workspace tools are still
							available.
						</p>
						<button class="btn preset-tonal-primary btn-sm" onclick={reset}>
							Retry terminal panel
						</button>
					</div>
				{/snippet}
			</svelte:boundary>
		</TerminalPanel>
	{/snippet}

	{#snippet statusBar()}
		<div class="flex flex-wrap items-center justify-between gap-x-4 gap-y-1 px-3 py-1 text-xs">
			<ApplicationStatusSummary />
		</div>
	{/snippet}
</Workbench>
<AdbInitializationCoordinator />
<ToastRenderer />
