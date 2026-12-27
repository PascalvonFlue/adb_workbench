export function getMappingPortValidationError(value: string): string | null {
	if (!/^[0-9]+$/.test(value)) return 'Enter a port from 1 to 65535.';
	const port = Number(value);
	return Number.isInteger(port) && port >= 1 && port <= 65535
		? null
		: 'Enter a port from 1 to 65535.';
}

export function isSafeMappingRemovalEndpoint(raw: string): boolean {
	const separator = raw.indexOf(':');
	if (separator < 1) return false;
	const kind = raw.slice(0, separator);
	const value = raw.slice(separator + 1);
	if (kind === 'tcp') {
		return /^[0-9]+$/.test(value) && Number(value) >= 1 && Number(value) <= 65535;
	}
	return (
		['local', 'localabstract', 'localreserved', 'localfilesystem'].includes(kind) &&
		value.length > 0 &&
		value.length <= 512 &&
		!value.includes(';') &&
		[...value].every((character) => {
			const code = character.charCodeAt(0);
			return code >= 0x20 && code <= 0x7e;
		})
	);
}
