<script lang="ts">
	import { onDestroy } from 'svelte';
	import { deviceState } from '#lib/state/devices.state.svelte.ts';
	import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
	import { serverState } from '#lib/state/adbServer.state.svelte.ts';
	import {
		presentationCandidateSignature,
		PresentationAcquisitionCoordinator
	} from '#lib/utils/presentationAcquisition.ts';

	const coordinator = new PresentationAcquisitionCoordinator((signature) =>
		mdnsState.refreshAutomatic(signature)
	);

	$effect(() => {
		const signature = presentationCandidateSignature({
			server: serverState.snapshot,
			serverReady: serverState.initialized,
			serverStale: serverState.stale,
			tracker: deviceState.snapshot,
			trackerReady: deviceState.ready,
			trackerStale: deviceState.stale
		});
		mdnsState.observeAutomaticCandidate(signature);
		coordinator.update(signature);
	});

	onDestroy(() => coordinator.dispose());
</script>

<span hidden aria-hidden="true" data-presentation-acquisition="active"></span>
