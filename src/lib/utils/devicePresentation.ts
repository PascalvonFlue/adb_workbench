import type { AdbDevice, TrackerSnapshot } from '#lib/types/adb.types.ts';
import type { PresentationAssociation } from '#lib/utils/presentationCorrelation.ts';

export interface PresentedDeviceMember {
	device: AdbDevice;
	continuityId: string | null;
}

export type DevicePresentation =
	| { kind: 'single'; key: string; member: PresentedDeviceMember; status: string }
	| {
			kind: 'group';
			key: string;
			members: PresentedDeviceMember[];
			status: 'device' | 'offline';
			verifiedAtUnixMs: number;
			serviceInstance: string;
			serviceType: string;
	  };

function pairKey(serial: string, transportId: number | null): string {
	return `${serial}\u0000${transportId ?? 'no-transport'}`;
}

function rowEvidence(snapshot: TrackerSnapshot, device: AdbDevice): string | null {
	if (device.transportId === null) return null;
	const matches = snapshot.deviceContinuity.filter(
		(item) => item.serial === device.serial && item.transportId === device.transportId
	);
	return matches.length === 1 ? matches[0].continuityId : null;
}

function associationIsCurrent(
	snapshot: TrackerSnapshot,
	association: PresentationAssociation
): boolean {
	if (
		association.members.length < 2 ||
		association.evidence.serverContinuityId !== snapshot.serverContinuityId ||
		association.evidence.trackerContinuityId !== snapshot.continuityId ||
		snapshot.status !== 'running' ||
		!snapshot.initialized ||
		snapshot.error !== null
	) {
		return false;
	}
	const seen = new Set<string>();
	for (const member of association.members) {
		const key = pairKey(member.serial, member.transportId);
		if (seen.has(key) || member.continuityId === null || member.usability !== 'usable')
			return false;
		seen.add(key);
		const rows = snapshot.devices.filter(
			(device) => device.serial === member.serial || device.transportId === member.transportId
		);
		if (
			rows.length !== 1 ||
			rows[0].serial !== member.serial ||
			rows[0].transportId !== member.transportId ||
			rows[0].state !== 'device' ||
			rowEvidence(snapshot, rows[0]) !== member.continuityId
		) {
			return false;
		}
	}
	return true;
}

function rowKey(snapshot: TrackerSnapshot, device: AdbDevice, duplicate: number): string {
	const token = rowEvidence(snapshot, device);
	const key = pairKey(device.serial, device.transportId);
	return `transport:${key}\u0000${token ?? `tracker:${snapshot.continuityId}:state:${device.state}`}\u0000${duplicate}`;
}

/** A display-only projection. It never changes tracker rows or creates operation targets. */
export function projectDevicePresentations(
	snapshot: TrackerSnapshot,
	associations: readonly PresentationAssociation[]
): DevicePresentation[] {
	const used = new Set<AdbDevice>();
	const presentations: DevicePresentation[] = [];
	const currentAssociations = associations.filter((association) =>
		associationIsCurrent(snapshot, association)
	);
	const memberships = currentAssociations.map(
		(association) =>
			new Set(association.members.map((member) => pairKey(member.serial, member.transportId)))
	);
	const conflicting = new Set<number>();
	for (let left = 0; left < memberships.length; left++) {
		for (let right = left + 1; right < memberships.length; right++) {
			if ([...memberships[left]].some((member) => memberships[right].has(member))) {
				conflicting.add(left);
				conflicting.add(right);
			}
		}
	}
	const validAssociations = currentAssociations
		.filter((_, index) => !conflicting.has(index))
		.sort((a, b) => a.service.instanceName.localeCompare(b.service.instanceName));

	for (const association of validAssociations) {
		const members: PresentedDeviceMember[] = [];
		for (const identity of association.members) {
			const candidates = snapshot.devices.filter(
				(device) => device.serial === identity.serial && device.transportId === identity.transportId
			);
			if (candidates.length !== 1 || used.has(candidates[0])) break;
			members.push({ device: candidates[0], continuityId: identity.continuityId });
		}
		if (members.length !== association.members.length) continue;
		for (const member of members) used.add(member.device);
		members.sort((a, b) =>
			pairKey(a.device.serial, a.device.transportId).localeCompare(
				pairKey(b.device.serial, b.device.transportId)
			)
		);
		const identity = members
			.map(
				(member) =>
					`${pairKey(member.device.serial, member.device.transportId)}\u0000${member.continuityId}`
			)
			.join('\u0001');
		presentations.push({
			kind: 'group',
			key: `group:${association.evidence.serverContinuityId}:${identity}`,
			members,
			status: members.some((member) => member.device.state === 'device') ? 'device' : 'offline',
			verifiedAtUnixMs: association.verifiedAtUnixMs,
			serviceInstance: association.service.instanceName,
			serviceType: association.service.serviceType
		});
	}

	const duplicates = new Map<string, number>();
	for (const device of snapshot.devices) {
		if (used.has(device)) continue;
		const base = `${pairKey(device.serial, device.transportId)}\u0000${rowEvidence(snapshot, device) ?? `tracker:${snapshot.continuityId}:state:${device.state}`}`;
		const duplicate = duplicates.get(base) ?? 0;
		duplicates.set(base, duplicate + 1);
		presentations.push({
			kind: 'single',
			key: rowKey(snapshot, device, duplicate),
			member: { device, continuityId: rowEvidence(snapshot, device) },
			status: device.state
		});
	}
	return presentations;
}
