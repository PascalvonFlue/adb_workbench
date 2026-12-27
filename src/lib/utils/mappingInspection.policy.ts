import type { MappingInvalidationEvent, PortMappingDirection } from '#lib/types/adb.types.ts';

export function mappingInvalidationMatches(
	event: MappingInvalidationEvent,
	serial: string,
	transportId: number | null,
	direction: PortMappingDirection
): boolean {
	return (
		transportId !== null &&
		event.serial === serial &&
		event.transportId === transportId &&
		event.direction === direction
	);
}

export function mappingRefreshWasSuperseded(
	startedRevision: number,
	currentRevision: number
): boolean {
	return currentRevision !== startedRevision;
}
