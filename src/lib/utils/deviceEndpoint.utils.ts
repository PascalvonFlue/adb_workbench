export type DeviceEndpointValidationError =
	| 'hostRequired'
	| 'hostTooLong'
	| 'hostControlCharacter'
	| 'hostUnsupportedCharacter'
	| 'invalidIpAddress'
	| 'invalidHostname'
	| 'portRequired'
	| 'invalidPort';

export type DeviceEndpointValidationResult =
	{ valid: true } | { valid: false; field: 'host' | 'port'; error: DeviceEndpointValidationError };

const MAX_HOST_LENGTH = 253;

/** Mirrors the Rust DeviceEndpoint syntax for immediate UI feedback. Rust remains authoritative. */
export function validateDeviceEndpoint(host: string, port: string): DeviceEndpointValidationResult {
	const hostError = validateHost(host);
	if (hostError) return { valid: false, field: 'host', error: hostError };

	if (!port) return { valid: false, field: 'port', error: 'portRequired' };
	if (!/^[0-9]+$/.test(port)) return { valid: false, field: 'port', error: 'invalidPort' };

	const portNumber = Number(port);
	if (!Number.isInteger(portNumber) || portNumber < 1 || portNumber > 65535) {
		return { valid: false, field: 'port', error: 'invalidPort' };
	}

	return { valid: true };
}

export function getDeviceEndpointValidationMessage(error: DeviceEndpointValidationError): string {
	switch (error) {
		case 'hostRequired':
			return 'Enter a device host.';
		case 'hostTooLong':
			return 'Host must be no longer than 253 ASCII characters.';
		case 'hostControlCharacter':
			return 'Host cannot contain whitespace or control characters.';
		case 'hostUnsupportedCharacter':
			return 'Enter an IP address or hostname without URL syntax, brackets, scope IDs, or delimiters.';
		case 'invalidIpAddress':
			return 'Enter a valid IPv4 or IPv6 address.';
		case 'invalidHostname':
			return 'Enter a valid ASCII hostname.';
		case 'portRequired':
			return 'Enter an explicit TCP port.';
		case 'invalidPort':
			return 'Port must be a decimal number from 1 to 65535.';
	}
}

function validateHost(host: string): DeviceEndpointValidationError | null {
	if (!host) return 'hostRequired';
	if (host.length > MAX_HOST_LENGTH) return 'hostTooLong';
	if (containsAsciiControlOrWhitespace(host)) return 'hostControlCharacter';
	if (['/', '\\', '@', '?', '#', '%', '[', ']'].some((character) => host.includes(character))) {
		return 'hostUnsupportedCharacter';
	}

	if (isIpv4Address(host) || isIpv6Address(host)) return null;
	if (looksLikeDottedNumericAddress(host)) return 'invalidIpAddress';
	return isHostname(host) ? null : 'invalidHostname';
}

function containsAsciiControlOrWhitespace(value: string): boolean {
	for (let index = 0; index < value.length; index += 1) {
		const code = value.charCodeAt(index);
		if (code <= 0x20 || code === 0x7f) return true;
	}
	return false;
}

function isIpv4Address(value: string): boolean {
	const octets = value.split('.');
	if (octets.length !== 4) return false;
	return octets.every((octet) => /^(0|[1-9][0-9]{0,2})$/.test(octet) && Number(octet) <= 255);
}

function looksLikeDottedNumericAddress(value: string): boolean {
	const labels = value.split('.');
	return labels.length === 4 && labels.every((label) => /^[0-9]+$/.test(label));
}

function isIpv6Address(value: string): boolean {
	if (!value.includes(':') || value.includes('%')) return false;

	const compressionIndex = value.indexOf('::');
	if (compressionIndex !== -1 && value.indexOf('::', compressionIndex + 2) !== -1) {
		return false;
	}

	const compressed = compressionIndex !== -1;
	const halves = compressed ? value.split('::') : [value];
	const groups = halves.flatMap((half) => (half ? half.split(':') : []));
	let groupCount = 0;

	for (let index = 0; index < groups.length; index += 1) {
		const group = groups[index];
		if (group.includes('.')) {
			if (index !== groups.length - 1 || !isIpv4Address(group)) return false;
			groupCount += 2;
		} else {
			if (!/^[0-9a-fA-F]{1,4}$/.test(group)) return false;
			groupCount += 1;
		}
	}

	return compressed ? groupCount < 8 : groupCount === 8;
}

function isHostname(host: string): boolean {
	if (host.endsWith('.')) return false;
	const labels = host.split('.');
	return labels.every(
		(label) =>
			label.length > 0 &&
			label.length <= 63 &&
			/^[a-zA-Z0-9](?:[a-zA-Z0-9-]*[a-zA-Z0-9])?$/.test(label)
	);
}
