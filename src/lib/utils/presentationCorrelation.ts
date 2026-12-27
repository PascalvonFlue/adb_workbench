import type {
	AdbServerSnapshot,
	CorrelationResult,
	CorrelatedTransport,
	MdnsCorrelationEvidence,
	MdnsDiscoveryResponse,
	MdnsService,
	MdnsServiceCorrelation,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';

export interface PresentationAssociation {
	service: Pick<MdnsService, 'id' | 'instanceName' | 'serviceType' | 'advertisedEndpoint'>;
	evidence: MdnsCorrelationEvidence;
	verifiedAtUnixMs: number;
	members: CorrelatedTransport[];
}

export interface ContinuityAuthority {
	server: AdbServerSnapshot | null;
	serverReady: boolean;
	serverStale: boolean;
	tracker: TrackerSnapshot;
	trackerReady: boolean;
	trackerStale: boolean;
}

const opaqueIdPattern = /^[A-Za-z0-9_-]{1,64}$/;
const OPERATIONAL_DISCOVERY_MAX_AGE_MS = 15_000;
const unavailableReasons = [
	'staleDiscovery',
	'discoveryNotAuthoritative',
	'invalidDiscoveryRecord',
	'ambiguousDiscovery',
	'trackerNotCurrent',
	'serverNotCurrent',
	'serverContextChanged',
	'ambiguousTrackerIdentity'
];

export function isOpaqueContinuityId(value: unknown): value is string {
	return typeof value === 'string' && opaqueIdPattern.test(value);
}

function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function isFiniteNonnegativeInteger(value: unknown): value is number {
	return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

function validMatch(value: unknown): value is CorrelatedTransport {
	if (!isRecord(value)) return false;
	return (
		typeof value.serial === 'string' &&
		value.serial.length > 0 &&
		Number.isSafeInteger(value.transportId) &&
		(value.transportId as number) > 0 &&
		(value.continuityId === null || isOpaqueContinuityId(value.continuityId)) &&
		typeof value.state === 'string' &&
		['usable', 'offline', 'unauthorized', 'ineligible'].includes(String(value.usability))
	);
}

function validCorrelation(value: unknown): value is MdnsServiceCorrelation {
	if (!isRecord(value) || typeof value.serviceId !== 'string' || !isRecord(value.result))
		return false;
	const result = value.result as unknown as CorrelationResult;
	if (
		!['noVerifiedMatch', 'oneMatch', 'multipleMatches', 'unavailable'].includes(result.outcome) ||
		!(result.unavailableReason === null || unavailableReasons.includes(result.unavailableReason)) ||
		!Array.isArray(result.matches) ||
		!result.matches.every(validMatch)
	) {
		return false;
	}
	switch (result.outcome) {
		case 'noVerifiedMatch':
			return result.matches.length === 0 && result.unavailableReason === null;
		case 'oneMatch':
			return result.matches.length === 1 && result.unavailableReason === null;
		case 'multipleMatches':
			return result.matches.length > 1 && result.unavailableReason === null;
		case 'unavailable':
			return result.matches.length === 0 && result.unavailableReason !== null;
	}
}

function validEvidence(value: unknown): value is MdnsCorrelationEvidence {
	if (!isRecord(value)) return false;
	return (
		isOpaqueContinuityId(value.serverContinuityId) &&
		typeof value.serverEndpoint === 'string' &&
		value.serverEndpoint.length > 0 &&
		value.serverEndpoint.length <= 256 &&
		isOpaqueContinuityId(value.trackerContinuityId) &&
		isFiniteNonnegativeInteger(value.trackerRevision) &&
		isFiniteNonnegativeInteger(value.observedAtUnixMs)
	);
}

export function isMdnsDiscoveryResponse(value: unknown): value is MdnsDiscoveryResponse {
	if (!isRecord(value) || !isRecord(value.snapshot)) return false;
	const snapshot = value.snapshot;
	return (
		['available', 'unsupported', 'indeterminate'].includes(String(snapshot.availability)) &&
		Array.isArray(snapshot.services) &&
		snapshot.services.every(
			(service) =>
				isRecord(service) &&
				typeof service.id === 'string' &&
				typeof service.instanceName === 'string' &&
				typeof service.serviceType === 'string' &&
				typeof service.advertisedEndpoint === 'string' &&
				(service.action === null || service.action === 'connect' || service.action === 'pair')
		) &&
		isFiniteNonnegativeInteger(snapshot.skippedRecords) &&
		Array.isArray(value.correlations) &&
		value.correlations.every(validCorrelation) &&
		(value.evidence === null || validEvidence(value.evidence))
	);
}

export function continuityIsCurrent(
	authority: ContinuityAuthority,
	evidence: MdnsCorrelationEvidence
): boolean {
	const server = authority.server;
	const tracker = authority.tracker;
	return (
		authority.serverReady &&
		!authority.serverStale &&
		server !== null &&
		server.lifecycle === 'running' &&
		isOpaqueContinuityId(server.continuityId) &&
		server.continuityId === evidence.serverContinuityId &&
		server.status !== null &&
		['reachable', 'discoveryUnsupported'].includes(server.status.status) &&
		server.status.endpoint === evidence.serverEndpoint &&
		!server.status.compatibilityMismatch &&
		authority.trackerReady &&
		!authority.trackerStale &&
		tracker.status === 'running' &&
		tracker.initialized &&
		trackerEvidenceIsWellFormed(tracker) &&
		tracker.revision >= evidence.trackerRevision &&
		tracker.continuityId === evidence.trackerContinuityId &&
		tracker.serverContinuityId === evidence.serverContinuityId &&
		tracker.serverEndpoint === evidence.serverEndpoint
	);
}

function trackerEvidenceIsWellFormed(tracker: TrackerSnapshot): boolean {
	if (!isOpaqueContinuityId(tracker.continuityId) || !Array.isArray(tracker.deviceContinuity)) {
		return false;
	}
	const serials = new Set<string>();
	const transportIds = new Set<number>();
	for (const member of tracker.deviceContinuity) {
		if (
			typeof member.serial !== 'string' ||
			member.serial.length === 0 ||
			!Number.isSafeInteger(member.transportId) ||
			member.transportId <= 0 ||
			!isOpaqueContinuityId(member.continuityId) ||
			serials.has(member.serial) ||
			transportIds.has(member.transportId)
		) {
			return false;
		}
		serials.add(member.serial);
		transportIds.add(member.transportId);
	}
	return true;
}

function memberEvidenceIsCurrent(member: CorrelatedTransport, tracker: TrackerSnapshot): boolean {
	if (member.continuityId === null || member.usability !== 'usable' || member.state !== 'device') {
		return false;
	}
	const evidenceRows = tracker.deviceContinuity.filter(
		(item) => item.serial === member.serial && item.transportId === member.transportId
	);
	const trackerRows = tracker.devices.filter(
		(item) => item.serial === member.serial || item.transportId === member.transportId
	);
	return (
		evidenceRows.length === 1 &&
		trackerRows.length === 1 &&
		trackerRows[0].serial === member.serial &&
		trackerRows[0].transportId === member.transportId &&
		trackerRows[0].state === 'device' &&
		evidenceRows[0].continuityId === member.continuityId
	);
}

export function associationContinuityWasInvalidated(
	association: PresentationAssociation,
	authority: ContinuityAuthority
): boolean {
	const server = authority.server;
	if (
		authority.serverReady &&
		!authority.serverStale &&
		server !== null &&
		isOpaqueContinuityId(server.continuityId) &&
		server.continuityId !== association.evidence.serverContinuityId
	) {
		return true;
	}
	const tracker = authority.tracker;
	if (
		isOpaqueContinuityId(tracker.continuityId) &&
		tracker.continuityId !== association.evidence.trackerContinuityId
	) {
		return true;
	}
	if (
		tracker.serverContinuityId !== null &&
		tracker.serverContinuityId !== association.evidence.serverContinuityId
	) {
		return true;
	}
	if (
		authority.trackerReady &&
		!authority.trackerStale &&
		tracker.status === 'running' &&
		tracker.initialized &&
		continuityIsCurrent(authority, association.evidence) &&
		!association.members.every((member) => memberEvidenceIsCurrent(member, tracker))
	) {
		return true;
	}
	return false;
}

function sameMembers(left: CorrelatedTransport[], right: CorrelatedTransport[]): boolean {
	if (left.length !== right.length) return false;
	const key = (item: CorrelatedTransport) =>
		`${item.serial}\u0000${item.transportId}\u0000${item.continuityId ?? ''}`;
	const leftKeys = left.map(key).sort();
	const rightKeys = right.map(key).sort();
	return leftKeys.every((item, index) => item === rightKeys[index]);
}

function serviceKey(service: Pick<MdnsService, 'instanceName' | 'serviceType'>): string {
	return `${service.instanceName}\u0000${service.serviceType}`;
}

function fullyAuthoritative(response: MdnsDiscoveryResponse): boolean {
	return (
		response.snapshot.availability === 'available' &&
		response.snapshot.skippedRecords === 0 &&
		response.evidence !== null &&
		response.evidence.observedAtUnixMs <= Date.now() &&
		Date.now() - response.evidence.observedAtUnixMs <= OPERATIONAL_DISCOVERY_MAX_AGE_MS
	);
}

export function reconcilePresentationAssociations(
	existing: PresentationAssociation[],
	response: MdnsDiscoveryResponse,
	authority: ContinuityAuthority
): PresentationAssociation[] {
	const evidence = response.evidence;
	let retained = existing.filter(
		(association) => !associationContinuityWasInvalidated(association, authority)
	);
	if (!evidence || !continuityIsCurrent(authority, evidence)) return retained;

	retained = retained.filter((association) =>
		association.members.every((member) => memberEvidenceIsCurrent(member, authority.tracker))
	);

	if (fullyAuthoritative(response)) {
		retained = retained.filter((association) => {
			const matchingServices = response.snapshot.services.filter(
				(service) => serviceKey(service) === serviceKey(association.service)
			);
			if (matchingServices.length === 0) return true;
			if (matchingServices.length !== 1) return false;
			const service = matchingServices[0];
			if (service.advertisedEndpoint !== association.service.advertisedEndpoint) return false;
			const matches = response.correlations.filter((item) => item.serviceId === service.id);
			return (
				matches.length === 1 &&
				matches[0].result.outcome === 'multipleMatches' &&
				matches[0].result.matches.every((member) =>
					memberEvidenceIsCurrent(member, authority.tracker)
				) &&
				sameMembers(association.members, matches[0].result.matches)
			);
		});
	}

	if (!fullyAuthoritative(response)) return retained;

	const additions: PresentationAssociation[] = [];
	for (const item of response.correlations) {
		if (item.result.outcome !== 'multipleMatches' || item.result.matches.length < 2) continue;
		const services = response.snapshot.services.filter((service) => service.id === item.serviceId);
		if (services.length !== 1) continue;
		if (!item.result.matches.every((member) => memberEvidenceIsCurrent(member, authority.tracker)))
			continue;
		const service = services[0];
		if (service.action !== 'connect') continue;
		additions.push({
			service: {
				id: service.id,
				instanceName: service.instanceName,
				serviceType: service.serviceType,
				advertisedEndpoint: service.advertisedEndpoint
			},
			evidence,
			verifiedAtUnixMs: evidence.observedAtUnixMs,
			members: item.result.matches
		});
	}

	for (const addition of additions) {
		const index = retained.findIndex(
			(item) => serviceKey(item.service) === serviceKey(addition.service)
		);
		if (index >= 0) retained[index] = addition;
		else retained.push(addition);
	}

	const ambiguousKeys = new Set<string>();
	for (let left = 0; left < retained.length; left++) {
		for (let right = left + 1; right < retained.length; right++) {
			const leftMembers = new Set(
				retained[left].members.map((member) => `${member.serial}\u0000${member.transportId}`)
			);
			if (
				retained[right].members.some((member) =>
					leftMembers.has(`${member.serial}\u0000${member.transportId}`)
				)
			) {
				ambiguousKeys.add(serviceKey(retained[left].service));
				ambiguousKeys.add(serviceKey(retained[right].service));
			}
		}
	}
	return retained.filter((item) => !ambiguousKeys.has(serviceKey(item.service)));
}
