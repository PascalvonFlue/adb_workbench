<script lang="ts">
	import AdbStatus from '#lib/components/AdbStatus.svelte';
	import DeviceMonitorStatus from '#lib/components/device/DeviceMonitorStatus.svelte';
	import AdbServerStatus from '#lib/components/settings/AdbServerStatus.svelte';
	import AdbDiagnostics from '#lib/components/settings/AdbDiagnostics.svelte';
	import { adbRuntimeState } from '#lib/state/adbRuntime.state.svelte.ts';
	import { serverState } from '#lib/state/adbServer.state.svelte.ts';
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import { adbInstallerState } from '#lib/state/adbInstaller.state.svelte.ts';
	import {
		deriveAdbDiagnostics,
		trackerErrorExplainedByDiagnostics
	} from '#lib/utils/adbDiagnostics.policy.ts';
	const diagnostics = $derived(
		deriveAdbDiagnostics({
			runtime: adbRuntimeState.snapshot,
			server: serverState.snapshot,
			tracker: deviceState.snapshot,
			installer: adbInstallerState.snapshot,
			installerOfferFailure: adbInstallerState.offer?.failure?.message ?? null,
			installerOfferConflict: adbInstallerState.offer?.failure?.kind === 'installationConflict',
			installerOfferAvailable: adbInstallerState.offer?.available ?? false,
			managedValidation: adbRuntimeState.managedValidation
				? adbRuntimeState.managedValidation.valid
					? 'valid'
					: 'invalid'
				: adbRuntimeState.validatingCandidate
					? 'pending'
					: null,
			managedValidationFailed: adbRuntimeState.managedValidationError !== null,
			runtimePending:
				adbRuntimeState.refreshing ||
				adbRuntimeState.snapshot?.validation === 'checking' ||
				adbRuntimeState.snapshot?.readiness === 'validationInProgress',
			serverPending: serverState.refreshing,
			trackerPending: !deviceState.initialized,
			trackerError: deviceState.error
		})
	);
	const trackerErrorExplained = $derived(trackerErrorExplainedByDiagnostics(diagnostics));
</script>

<div class="flex flex-col gap-4 p-4">
	<section aria-labelledby="settings-adb-heading" class="flex flex-col gap-3">
		<div>
			<h3 id="settings-adb-heading" class="h4">ADB</h3>
		</div>

		<AdbDiagnostics {diagnostics} />
		<div class="grid items-start gap-3 xl:grid-cols-2">
			<AdbStatus
				runtimeSeverity={diagnostics.sectionSeverity.runtime}
				managedSeverity={diagnostics.sectionSeverity.managed}
			/>
			<AdbServerStatus severity={diagnostics.sectionSeverity.server} />
			<div class="xl:col-span-2">
				<DeviceMonitorStatus
					severity={diagnostics.sectionSeverity.discovery}
					centralErrorExplainsTracker={trackerErrorExplained}
				/>
			</div>
		</div>
	</section>
</div>
