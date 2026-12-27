import type {
	ConnectivityResult,
	CorrelationResult,
	DiscoveryConnectResult,
	MdnsAction,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';

export type DiscoveryServicePresentation = 'pairing' | 'uncertain' | 'existing' | 'noMatch';

export function discoveryServicePresentation(
	action: MdnsAction | null,
	correlation: CorrelationResult | null,
	stale: boolean
): DiscoveryServicePresentation {
	if (action === 'pair') return 'pairing';
	if (stale || !correlation || correlation.outcome === 'unavailable') return 'uncertain';
	if (correlation.matches.length > 0) return 'existing';
	return 'noMatch';
}

export type DiscoveryConnectPresentation =
	| { kind: 'existing'; message: string }
	| { kind: 'changed'; message: string }
	| { kind: 'unavailable'; message: string }
	| { kind: 'submitted'; connectivity: ConnectivityResult | null };

export function discoveryConnectPresentation(
	result: DiscoveryConnectResult
): DiscoveryConnectPresentation {
	switch (result.outcome) {
		case 'existingConnections':
			return { kind: 'existing', message: result.message };
		case 'serviceChanged':
			return { kind: 'changed', message: result.message };
		case 'correlationUnavailable':
			return { kind: 'unavailable', message: result.message };
		case 'submitted':
			return { kind: 'submitted', connectivity: result.connectivity };
	}
}

export function discoveryConnectClosesOverlay(connectivity: ConnectivityResult | null): boolean {
	return connectivity?.outcome === 'connected' || connectivity?.outcome === 'alreadyConnected';
}

export function trackerHasExactTransport(
	snapshot: TrackerSnapshot,
	initialized: boolean,
	stale: boolean,
	serial: string,
	transportId: number
): boolean {
	if (!initialized || stale || snapshot.status !== 'running') return false;
	const rowsForSerial = snapshot.devices.filter((device) => device.serial === serial);
	const rowsForTransport = snapshot.devices.filter((device) => device.transportId === transportId);
	return (
		rowsForSerial.length === 1 &&
		rowsForTransport.length === 1 &&
		rowsForSerial[0].transportId === transportId
	);
}
