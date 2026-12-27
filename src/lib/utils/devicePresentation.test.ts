import { expect, test } from 'vitest';
import type { AdbDevice, MdnsCorrelationEvidence, TrackerSnapshot } from '#lib/types/adb.types.ts';
import type { PresentationAssociation } from './presentationCorrelation.ts';
import { projectDevicePresentations } from './devicePresentation.ts';

const direct: AdbDevice = {
	serial: '192.0.2.10:5555',
	state: 'device',
	product: 'tablet',
	model: 'SM_T510',
	device: null,
	transportId: 31,
	usb: null
};
const tls: AdbDevice = {
	serial: 'adb-R52M30._adb-tls-connect._tcp',
	state: 'device',
	product: 'tablet',
	model: 'SM_T510',
	device: null,
	transportId: 30,
	usb: null
};
const unrelated: AdbDevice = {
	serial: '192.0.2.20:5555',
	state: 'device',
	product: 'tablet',
	model: 'SM_T510',
	device: null,
	transportId: 32,
	usb: null
};

function snapshot(devices: AdbDevice[] = [direct, tls, unrelated]): TrackerSnapshot {
	return {
		revision: 8,
		continuityId: 'tracker-A',
		serverContinuityId: 'server-A',
		serverEndpoint: '127.0.0.1:5037',
		deviceContinuity: devices
			.filter((device) => device.state === 'device' && device.transportId !== null)
			.map((device) => ({
				serial: device.serial,
				transportId: device.transportId!,
				continuityId:
					device.serial === direct.serial
						? 'direct-A'
						: device.serial === tls.serial
							? 'tls-A'
							: 'other-A'
			})),
		status: 'running',
		devices,
		initialized: true,
		error: null,
		retryInMs: null
	};
}

const evidence: MdnsCorrelationEvidence = {
	serverContinuityId: 'server-A',
	serverEndpoint: '127.0.0.1:5037',
	trackerContinuityId: 'tracker-A',
	trackerRevision: 4,
	observedAtUnixMs: 1
};

function association(members = [direct, tls]): PresentationAssociation {
	return {
		service: {
			id: 'service-A',
			instanceName: 'adb-R52M30',
			serviceType: '_adb-tls-connect._tcp',
			advertisedEndpoint: '192.0.2.10:5555'
		},
		evidence,
		verifiedAtUnixMs: 1,
		members: members.map((device) => ({
			serial: device.serial,
			transportId: device.transportId!,
			continuityId:
				device.serial === direct.serial
					? 'direct-A'
					: device.serial === tls.serial
						? 'tls-A'
						: 'other-A',
			state: 'device',
			usability: 'usable'
		}))
	};
}

test('groups only exact current correlated transports and preserves every other row once', () => {
	const result = projectDevicePresentations(snapshot(), [association()]);
	expect(result).toHaveLength(2);
	const group = result.find((entry) => entry.kind === 'group');
	expect(group?.kind).toBe('group');
	if (group?.kind !== 'group') throw new Error('Expected grouped transport presentation');
	expect(group.members.map((member) => [member.device.serial, member.device.transportId])).toEqual([
		[direct.serial, 31],
		[tls.serial, 30]
	]);
	const serials = result.flatMap((entry) =>
		entry.kind === 'group'
			? entry.members.map((member) => member.device.serial)
			: [entry.member.device.serial]
	);
	expect(serials.sort()).toEqual([direct.serial, tls.serial, unrelated.serial].sort());
	expect(result.find((entry) => entry.kind === 'single')?.kind).toBe('single');
});

test('identical model names never group without verified correlation', () => {
	const result = projectDevicePresentations(snapshot(), []);
	expect(result).toHaveLength(3);
	expect(result.every((entry) => entry.kind === 'single')).toBe(true);
});

test('overlapping associations fail closed and all tracker rows remain independently visible', () => {
	const overlapping: PresentationAssociation = {
		...association([direct, unrelated]),
		service: {
			id: 'service-B',
			instanceName: 'other',
			serviceType: '_adb-tls-connect._tcp',
			advertisedEndpoint: '192.0.2.20:5555'
		}
	};
	const result = projectDevicePresentations(snapshot(), [association(), overlapping]);
	expect(result).toHaveLength(3);
	expect(result.every((entry) => entry.kind === 'single')).toBe(true);
});

test('a changed tracker continuity context dissolves historical presentation groups', () => {
	const changed = { ...snapshot(), continuityId: 'tracker-B' };
	const result = projectDevicePresentations(changed, [association()]);
	expect(result).toHaveLength(3);
	expect(result.every((entry) => entry.kind === 'single')).toBe(true);
});
