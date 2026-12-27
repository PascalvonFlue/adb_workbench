import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { mdnsState } from '#lib/state/mdns.state.svelte.ts';
import { projectDevicePresentations } from '#lib/utils/devicePresentation.ts';

/** Shared read-only device presentation and count projection. Tracker rows remain authoritative. */
function createDevicePresentationState() {
	const entries = $derived(
		projectDevicePresentations(deviceState.snapshot, mdnsState.presentationAssociations)
	);
	const transportOnlineCount = $derived(deviceState.onlineCount);
	const transportTotalCount = $derived(deviceState.devices.length);
	const entryOnlineCount = $derived(entries.filter((entry) => entry.status === 'device').length);
	const entryTotalCount = $derived(entries.length);
	const authoritative = $derived(
		deviceState.ready &&
			deviceState.initialized &&
			!deviceState.stale &&
			deviceState.status === 'running'
	);

	function containsCurrentTransport(
		entryKey: string,
		serial: string,
		transportId: number | null,
		continuityId: string | null
	): boolean {
		const entry = entries.find((candidate) => candidate.key === entryKey);
		if (!entry) return false;
		const members = entry.kind === 'group' ? entry.members : [entry.member];
		return members.some(
			(member) =>
				member.device.serial === serial &&
				member.device.transportId === transportId &&
				member.continuityId === continuityId
		);
	}

	return {
		get trackerRows() {
			return deviceState.devices;
		},
		get entries() {
			return entries;
		},
		get entryOnlineCount() {
			return entryOnlineCount;
		},
		get entryTotalCount() {
			return entryTotalCount;
		},
		get transportOnlineCount() {
			return transportOnlineCount;
		},
		get transportTotalCount() {
			return transportTotalCount;
		},
		get authoritative() {
			return authoritative;
		},
		containsCurrentTransport
	};
}

export const devicePresentationState = createDevicePresentationState();
