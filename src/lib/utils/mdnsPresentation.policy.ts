import type { MdnsAvailability } from '#lib/types/adb.types.ts';

export type MdnsUiStatus =
	'notChecked' | MdnsAvailability | 'serverUnavailable' | 'timedOut' | 'invalidResponse' | 'error';

export type MdnsMessageKind =
	| 'unsupported'
	| 'unavailable'
	| 'indeterminateEmpty'
	| 'indeterminateWithServices'
	| 'emptyAvailable';

export function mdnsMessageKind(
	status: MdnsUiStatus,
	serviceCount: number | null
): MdnsMessageKind | null {
	if (status === 'unsupported') return 'unsupported';
	if (status === 'unavailable') return 'unavailable';
	if (status === 'indeterminate' && serviceCount === 0) return 'indeterminateEmpty';
	if (status === 'indeterminate' && serviceCount !== null && serviceCount > 0)
		return 'indeterminateWithServices';
	if (status === 'available' && serviceCount === 0) return 'emptyAvailable';
	return null;
}
