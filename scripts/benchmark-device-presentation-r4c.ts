import { performance } from 'node:perf_hooks';
import type { AdbDevice, TrackerSnapshot } from '../src/lib/types/adb.types.ts';
import type { PresentationAssociation } from '../src/lib/utils/presentationCorrelation.ts';
import { projectDevicePresentations } from '../src/lib/utils/devicePresentation.ts';

const warmups = 2;
const samples = 31;
const serverContinuityId = 'server-r4c';
const trackerContinuityId = 'tracker-r4c';

function registry(count: number): {
	snapshot: TrackerSnapshot;
	associations: PresentationAssociation[];
} {
	const devices: AdbDevice[] = Array.from({ length: count }, (_, index) => ({
		serial: `transport-${index}`,
		state: 'device',
		product: null,
		model: `model-${index % 5}`,
		device: null,
		transportId: index + 1,
		usb: null
	}));
	const snapshot: TrackerSnapshot = {
		revision: 100,
		continuityId: trackerContinuityId,
		serverContinuityId,
		serverEndpoint: '127.0.0.1:5037',
		deviceContinuity: devices.map((device, index) => ({
			serial: device.serial,
			transportId: device.transportId!,
			continuityId: `continuity-${index}`
		})),
		status: 'running',
		devices,
		initialized: true,
		error: null,
		retryInMs: null
	};
	const associations: PresentationAssociation[] = [];
	for (let index = 0; index + 1 < count; index += 2) {
		const members = devices.slice(index, index + 2).map((device, offset) => ({
			serial: device.serial,
			transportId: device.transportId!,
			continuityId: `continuity-${index + offset}`,
			state: 'device',
			usability: 'usable' as const
		}));
		associations.push({
			service: {
				id: `service-${index}`,
				instanceName: `instance-${index}`,
				serviceType: '_adb-tls-connect._tcp',
				advertisedEndpoint: `192.0.2.1:${30000 + index}`
			},
			evidence: {
				serverContinuityId,
				serverEndpoint: '127.0.0.1:5037',
				trackerContinuityId,
				trackerRevision: 100,
				observedAtUnixMs: 1
			},
			verifiedAtUnixMs: 1,
			members
		});
	}
	return { snapshot, associations };
}

function report(name: string, run: () => number, expected: number): void {
	const times: number[] = [];
	for (let sample = 0; sample < warmups + samples; sample++) {
		const start = performance.now();
		const entries = run();
		const duration = performance.now() - start;
		if (entries !== expected)
			throw new Error(`${name}: expected ${expected} entries, received ${entries}`);
		if (sample >= warmups) times.push(duration);
	}
	times.sort((a, b) => a - b);
	const percentile = (p: number) => times[Math.round((times.length - 1) * p)];
	console.log(
		`presentation workload=${name} warmups=${warmups} samples=${samples} median_ms=${percentile(0.5).toFixed(3)} p95_ms=${percentile(0.95).toFixed(3)} min_ms=${times[0].toFixed(3)} max_ms=${times.at(-1)!.toFixed(3)}`
	);
}

for (const count of [0, 3, 64, 256, 512]) {
	const { snapshot, associations } = registry(count);
	const expected = count - associations.length;
	report(`independent-${count}`, () => projectDevicePresentations(snapshot, []).length, count);
	if (count > 0) {
		report(
			`grouped-${count}`,
			() => projectDevicePresentations(snapshot, associations).length,
			expected
		);
	}
}

const overlap = registry(256);
const overlapping = [
	...overlap.associations,
	...overlap.associations.slice(0, 64).map((entry) => ({
		...entry,
		service: {
			...entry.service,
			id: `${entry.service.id}-overlap`,
			instanceName: `${entry.service.instanceName}-overlap`
		}
	}))
];
report(
	'overlapping-128-associations-256-transports',
	() => projectDevicePresentations(overlap.snapshot, overlapping).length,
	192
);

const unchanged = registry(256);
report(
	'repeated-same-256-row-observation',
	() => projectDevicePresentations(unchanged.snapshot, unchanged.associations).length,
	128
);
