import type { AdbServerSnapshot, TrackerSnapshot } from '#lib/types/adb.types.ts';
import {
	getDeviceConnectionLabel,
	isSupportedTlsTransportSerial
} from '#lib/utils/device.utils.ts';
import { isOpaqueContinuityId } from '#lib/utils/presentationCorrelation.ts';

export interface AcquisitionAuthority {
	server: AdbServerSnapshot | null;
	serverReady: boolean;
	serverStale: boolean;
	tracker: TrackerSnapshot;
	trackerReady: boolean;
	trackerStale: boolean;
}

const RELEVANT_CONNECTIONS = new Set(['TCP/IP', 'Wireless TLS']);

/** Returns a stable signature only when exact current TCP/TLS rows can be correlated. */
export function presentationCandidateSignature(authority: AcquisitionAuthority): string | null {
	const { server, tracker } = authority;
	if (
		!authority.serverReady ||
		authority.serverStale ||
		!server ||
		server.lifecycle !== 'running' ||
		!server.status ||
		!['reachable', 'discoveryUnsupported'].includes(server.status.status) ||
		server.status.compatibilityMismatch ||
		!isOpaqueContinuityId(server.continuityId) ||
		!authority.trackerReady ||
		authority.trackerStale ||
		tracker.status !== 'running' ||
		!tracker.initialized ||
		tracker.error !== null ||
		!isOpaqueContinuityId(tracker.continuityId) ||
		tracker.serverContinuityId !== server.continuityId ||
		tracker.serverEndpoint !== server.status.endpoint
	) {
		return null;
	}

	const relevant = tracker.devices.filter((device) => {
		if (device.state !== 'device' || device.transportId === null || device.transportId <= 0)
			return false;
		if (device.usb !== null || device.serial.startsWith('emulator-')) return false;
		const connection = getDeviceConnectionLabel(device);
		return (
			RELEVANT_CONNECTIONS.has(connection) &&
			(connection !== 'Wireless TLS' || isSupportedTlsTransportSerial(device.serial))
		);
	});
	const direct = relevant.filter((device) => getDeviceConnectionLabel(device) === 'TCP/IP');
	const tls = relevant.filter((device) => getDeviceConnectionLabel(device) === 'Wireless TLS');
	if (direct.length === 0 || tls.length === 0) return null;

	const members = relevant.map((device) => {
		const continuity = tracker.deviceContinuity.filter(
			(item) => item.serial === device.serial && item.transportId === device.transportId
		);
		const serialMatches = tracker.devices.filter((item) => item.serial === device.serial);
		const transportMatches = tracker.devices.filter(
			(item) => item.transportId === device.transportId
		);
		if (
			continuity.length !== 1 ||
			!isOpaqueContinuityId(continuity[0].continuityId) ||
			serialMatches.length !== 1 ||
			transportMatches.length !== 1
		) {
			return null;
		}
		return [device.serial, device.transportId, continuity[0].continuityId] as const;
	});
	if (members.some((member) => member === null)) return null;

	return JSON.stringify([
		server.continuityId,
		server.status.endpoint,
		tracker.continuityId,
		...(members as NonNullable<(typeof members)[number]>[]).sort((a, b) =>
			`${a[0]}\u0000${a[1]}`.localeCompare(`${b[0]}\u0000${b[1]}`)
		)
	]);
}

/** One bounded in-memory signature; equivalent candidates are attempted at most once. */
export class PresentationAcquisitionCoordinator {
	private latestSignature: string | null = null;
	private attemptedSignature: string | null = null;
	private timer: ReturnType<typeof setTimeout> | null = null;
	private inFlight = false;
	private pendingAcquisition: { signature: string | null; promise: Promise<void> } | null = null;
	private disposed = false;

	constructor(
		private readonly acquire: (signature: string | null) => Promise<void>,
		private readonly debounceMs = 80
	) {}

	update(signature: string | null): void {
		if (this.disposed) return;
		this.latestSignature = signature;
		if (this.inFlight) {
			if (this.pendingAcquisition?.signature !== signature) {
				this.pendingAcquisition = {
					signature,
					promise: this.acquire(signature).catch(() => undefined)
				};
			}
			return;
		}
		if (!signature || signature === this.attemptedSignature) {
			this.clearTimer();
			return;
		}
		this.schedule(signature);
	}

	private schedule(signature: string): void {
		this.clearTimer();
		this.timer = setTimeout(() => {
			this.timer = null;
			if (
				this.disposed ||
				this.inFlight ||
				this.latestSignature !== signature ||
				signature === this.attemptedSignature
			) {
				return;
			}
			void this.run(signature);
		}, this.debounceMs);
	}

	private async run(signature: string): Promise<void> {
		this.inFlight = true;
		let completedSignature: string | null = signature;
		try {
			try {
				await this.acquire(signature);
			} catch {
				// Automatic acquisition is best-effort; the existing manual refresh reports errors.
			}
			while (!this.disposed) {
				const pending = this.pendingAcquisition;
				if (!pending || pending.signature !== this.latestSignature) break;
				this.pendingAcquisition = null;
				completedSignature = pending.signature;
				try {
					await pending.promise;
				} catch {
					// The pending best-effort request is latched just like the first attempt.
				}
			}
		} finally {
			this.inFlight = false;
			this.pendingAcquisition = null;
			if (!this.disposed) {
				this.attemptedSignature = completedSignature;
				const latest = this.latestSignature;
				if (latest && latest !== completedSignature && latest !== this.attemptedSignature) {
					this.schedule(latest);
				}
			}
		}
	}

	private clearTimer(): void {
		if (this.timer) clearTimeout(this.timer);
		this.timer = null;
	}

	dispose(): void {
		this.disposed = true;
		this.latestSignature = null;
		this.pendingAcquisition = null;
		void this.acquire(null).catch(() => undefined);
		this.clearTimer();
	}
}
