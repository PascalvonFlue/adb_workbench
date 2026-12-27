import { afterEach, expect, test, vi } from 'vitest';
import type { AdbServerSnapshot, TrackerSnapshot } from '#lib/types/adb.types.ts';
import {
	presentationCandidateSignature,
	PresentationAcquisitionCoordinator
} from './presentationAcquisition.ts';

const server: AdbServerSnapshot = {
	revision: 1,
	continuityId: 'server-1',
	lifecycle: 'running',
	status: {
		status: 'reachable',
		endpoint: '127.0.0.1:5037',
		serverProtocolVersion: 41,
		discoverySupported: true,
		error: null,
		checkedRuntimeProtocolVersion: '1.0.41',
		compatibilityVerified: true,
		compatibilityMismatch: false
	},
	reason: null,
	lastFailure: null
};

const direct = {
	serial: '192.0.2.10:5555',
	state: 'device',
	product: 'fixture',
	model: 'SHARED_MODEL',
	device: null,
	transportId: 11,
	usb: null
};
const tls = {
	serial: 'adb-FIXTURE._adb-tls-connect._tcp',
	state: 'device',
	product: 'fixture',
	model: 'SHARED_MODEL',
	device: null,
	transportId: 12,
	usb: null
};

function tracker(overrides: Partial<TrackerSnapshot> = {}): TrackerSnapshot {
	return {
		revision: 20,
		continuityId: 'tracker-1',
		serverContinuityId: 'server-1',
		serverEndpoint: '127.0.0.1:5037',
		deviceContinuity: [
			{ serial: direct.serial, transportId: 11, continuityId: 'member-11' },
			{ serial: tls.serial, transportId: 12, continuityId: 'member-12' }
		],
		status: 'running',
		devices: [direct, tls],
		initialized: true,
		error: null,
		retryInMs: null,
		...overrides
	};
}

function authority(overrides: Partial<TrackerSnapshot> = {}) {
	return {
		server,
		serverReady: true,
		serverStale: false,
		tracker: tracker(overrides),
		trackerReady: true,
		trackerStale: false
	};
}

afterEach(() => vi.useRealTimers());

test('candidate signature requires current exact online TCP and TLS transports', () => {
	const initial = presentationCandidateSignature(authority());
	expect(initial).not.toBeNull();
	expect(presentationCandidateSignature(authority({ revision: 21 }))).toBe(initial);
	const unrelatedUsb = {
		serial: 'USB_FIXTURE',
		state: 'device',
		product: 'OTHER',
		model: 'OTHER_MODEL',
		device: null,
		transportId: 55,
		usb: '1-2'
	};
	expect(
		presentationCandidateSignature(
			authority({
				devices: [direct, tls, unrelatedUsb],
				deviceContinuity: [
					{ serial: direct.serial, transportId: 11, continuityId: 'member-11' },
					{ serial: tls.serial, transportId: 12, continuityId: 'member-12' },
					{ serial: unrelatedUsb.serial, transportId: 55, continuityId: 'usb-member' }
				]
			})
		)
	).toBe(initial);
	expect(
		presentationCandidateSignature(
			authority({ devices: [direct, { ...tls, model: 'OTHER_MODEL' }] })
		)
	).toBe(initial);
	expect(
		presentationCandidateSignature(authority({ devices: [direct, { ...tls, usb: '1-2' }] }))
	).toBeNull();
	expect(presentationCandidateSignature(authority({ status: 'retrying' }))).toBeNull();
	expect(
		presentationCandidateSignature(
			authority({
				deviceContinuity: [
					{ serial: direct.serial, transportId: 11, continuityId: 'new-member' },
					{ serial: tls.serial, transportId: 12, continuityId: 'member-12' }
				]
			})
		)
	).not.toBe(initial);
});

test('coordinator debounces candidate changes and attempts an unchanged failed signature once', async () => {
	vi.useFakeTimers();
	const acquire = vi.fn(() => Promise.reject(new Error('best effort failure')));
	const coordinator = new PresentationAcquisitionCoordinator(acquire, 50);
	coordinator.update('A');
	coordinator.update('A');
	await vi.advanceTimersByTimeAsync(50);
	await vi.waitFor(() => expect(acquire).toHaveBeenCalledTimes(1));
	coordinator.update('A');
	await vi.advanceTimersByTimeAsync(200);
	expect(acquire).toHaveBeenCalledTimes(1);
	coordinator.dispose();
});

test('coordinator follows a pending request once for the latest changed signature', async () => {
	vi.useFakeTimers();
	let finishFirst!: () => void;
	const acquire = vi
		.fn<() => Promise<void>>()
		.mockImplementationOnce(() => new Promise((resolve) => (finishFirst = resolve)))
		.mockResolvedValue(undefined);
	const coordinator = new PresentationAcquisitionCoordinator(acquire, 25);
	coordinator.update('A');
	await vi.advanceTimersByTimeAsync(25);
	coordinator.update('B');
	coordinator.update('C');
	finishFirst();
	await vi.advanceTimersByTimeAsync(25);
	await vi.waitFor(() => expect(acquire).toHaveBeenCalledTimes(3));
	expect(acquire).toHaveBeenNthCalledWith(1, 'A');
	expect(acquire).toHaveBeenNthCalledWith(2, 'B');
	expect(acquire).toHaveBeenNthCalledWith(3, 'C');
	coordinator.dispose();
});

test('disposal cancels scheduled acquisition', async () => {
	vi.useFakeTimers();
	const acquire = vi.fn(() => Promise.resolve());
	const coordinator = new PresentationAcquisitionCoordinator(acquire, 25);
	coordinator.update('A');
	coordinator.dispose();
	await vi.advanceTimersByTimeAsync(50);
	expect(acquire).toHaveBeenCalledTimes(1);
	expect(acquire).toHaveBeenCalledWith(null);
});
