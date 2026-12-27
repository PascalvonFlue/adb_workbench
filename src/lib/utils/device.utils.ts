import type { AdbDevice, AdbServerStatusKind, TrackerStatus } from '#lib/types/adb.types.ts';

export interface DisconnectTrackerEvidence {
	initialized: boolean;
	stale: boolean;
	status: TrackerStatus;
}

export function getDeviceName(device: AdbDevice): string {
	return device.model?.replaceAll('_', ' ') || device.serial;
}

export function getDeviceStateLabel(state: string): string {
	switch (state) {
		case 'device':
			return 'Online';
		case 'offline':
			return 'Offline';
		case 'unauthorized':
			return 'Unauthorized';
		case 'recovery':
			return 'Recovery';
		case 'bootloader':
			return 'Bootloader';
		case 'sideload':
			return 'Sideload';
		default:
			return state;
	}
}

export function getDeviceStatePreset(state: string): string {
	switch (state) {
		case 'device':
			return 'preset-tonal-success';
		case 'offline':
			return 'preset-tonal-error';
		case 'unauthorized':
			return 'preset-tonal-warning';
		default:
			return 'preset-tonal';
	}
}

export function getDeviceConnectionLabel(device: AdbDevice): string {
	if (device.serial.startsWith('emulator-')) {
		return 'Emulator';
	}

	if (device.usb) {
		return 'USB';
	}

	if (isSupportedTlsTransportSerial(device.serial)) {
		return 'Wireless TLS';
	}

	if (/:\d+$/.test(device.serial)) {
		return 'TCP/IP';
	}

	return 'Unknown';
}

/** Recognize the two ADB tracker serial spellings without rewriting either identity. */
export function isSupportedTlsTransportSerial(serial: string): boolean {
	const suffix = '._adb-tls-connect._tcp';
	const candidate = serial.endsWith(`${suffix}.`)
		? serial.slice(0, -`${suffix}.`.length)
		: serial.endsWith(suffix)
			? serial.slice(0, -suffix.length)
			: null;
	return (
		candidate !== null &&
		candidate.length > 0 &&
		candidate.length <= 200 &&
		!/\.$/.test(candidate) &&
		/^[a-zA-Z0-9._-]+$/.test(candidate)
	);
}

/** A conservative display gate; the backend revalidates the live tracker identity. */
export function canDisconnectNetworkDevice(device: AdbDevice): boolean {
	if (device.usb || device.serial.startsWith('emulator-') || device.transportId === null)
		return false;
	const serial = device.serial;
	if (isSupportedTlsTransportSerial(serial)) return true;
	const match = serial.startsWith('[')
		? /^\[([0-9a-fA-F:.]+)\]:(\d+)$/.exec(serial)
		: /^([^:[\]]+):(\d+)$/.exec(serial);
	if (!match || Number(match[2]) < 1 || Number(match[2]) > 65535) return false;
	const host = match[1];
	if (host.includes(':')) {
		try {
			return new URL(`http://[${host}]/`).hostname.length > 0;
		} catch {
			return false;
		}
	}
	if (/^(?:\d{1,3}\.){3}\d{1,3}$/.test(host)) {
		return host.split('.').every((part) => Number(part) <= 255);
	}
	return (
		host.length <= 253 &&
		host
			.split('.')
			.every(
				(label) =>
					label.length > 0 &&
					label.length <= 63 &&
					/^[a-zA-Z0-9](?:[a-zA-Z0-9-]*[a-zA-Z0-9])?$/.test(label)
			)
	);
}

/**
 * Current tracker evidence is the primary UI gate. A recent explicit negative
 * server result temporarily blocks the action; once that status is stale, the
 * tracker is authoritative again. The backend still revalidates the snapshot.
 */
export function canRequestDeviceDisconnect(
	device: AdbDevice,
	tracker: DisconnectTrackerEvidence,
	mutationInProgress: boolean,
	serverStatus: AdbServerStatusKind | null,
	serverStatusStale: boolean
): boolean {
	const freshServerNegative =
		serverStatus !== null &&
		!serverStatusStale &&
		!['reachable', 'discoveryUnsupported'].includes(serverStatus);

	return (
		canDisconnectNetworkDevice(device) &&
		tracker.initialized &&
		!tracker.stale &&
		tracker.status === 'running' &&
		!freshServerNegative &&
		!mutationInProgress
	);
}
