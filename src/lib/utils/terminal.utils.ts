import type {
	TerminalCleanupState,
	TerminalDeliveryOutcome,
	TerminalExecutionOutcome,
	TerminalIpcError,
	TerminalMetadataSnapshot,
	TerminalOutputEnvelope,
	TerminalSessionSnapshot
} from '#lib/types/terminal.types.ts';
import type { AdbDevice } from '#lib/types/adb.types.ts';
import type { DeviceBindingSnapshot, DeviceBindingStatus } from '#lib/types/terminal.types.ts';

const DECIMAL = /^(0|[1-9]\d*)$/;
export const TERMINAL_COMMAND_HISTORY_LIMIT = 100;

/** Removes one optional complete-command prefix for the managed ADB editor/history. */
export function editableManagedCommand(
	value: string,
	deviceSerial?: string | null,
	devicePromptIdentity?: string | null
): string {
	const trimmed = value.replace(/^\s*\$\s*/, '').trimStart();
	for (const identity of [devicePromptIdentity, deviceSerial]) {
		if (!identity) continue;
		const identities = [identity, identity.replace(/\s+/g, '')];
		for (const promptIdentity of identities) {
			const devicePrefix = `adb@${promptIdentity}`;
			if (
				trimmed.startsWith(devicePrefix) &&
				(trimmed.length === devicePrefix.length || /\s/.test(trimmed[devicePrefix.length]))
			) {
				return trimmed.slice(devicePrefix.length).replace(/^\s+/, '');
			}
		}
	}
	return trimmed.replace(/^adb(?:\s+|$)/, '');
}

/** Constructs the full backend command from the text after the permanent `$ adb` prefix. */
export function buildManagedAdbCommand(value: string): string {
	const body = editableManagedCommand(value).trimStart();
	return body.trim() ? `adb ${body}` : '';
}

/** Presentation-only echo using the session's immutable device serial. */
export function formatManagedCommandPrompt(command: string, deviceSerial?: string | null): string {
	const body = command.replace(/^adb(?:\s+|$)/, '');
	const identity = deviceSerial?.replace(/\s+/g, '');
	return `$adb${identity ? `@${identity}` : ''}${body ? ` ${body}` : ''}`;
}

/** Compact sidebar labels never replace the full accessible identity. */
export function terminalDeviceLabel(serial: string, maxLength = 22): string {
	if (serial.length <= maxLength) return serial;
	const keep = Math.max(4, Math.floor((maxLength - 1) / 2));
	return `${serial.slice(0, keep)}…${serial.slice(-keep)}`;
}

/** Presentation label for a bound identity; current metadata is supplied only for a matching valid binding. */
export function terminalDeviceDisplayName(
	serial: string,
	model: string | null,
	duplicateName = false,
	maxLength = 22
): string {
	const displayName = model?.replaceAll('_', ' ').trim();
	if (!displayName) return terminalDeviceLabel(serial, maxLength);
	if (!duplicateName)
		return displayName.length > maxLength ? `${displayName.slice(0, maxLength - 1)}…` : displayName;
	const identity = terminalDeviceLabel(serial, 10);
	const nameLength = Math.max(4, maxLength - identity.length - 3);
	const compactName =
		displayName.length > nameLength ? `${displayName.slice(0, nameLength - 1)}…` : displayName;
	return `${compactName} · ${identity}`;
}

/** Resolve presentation metadata only while the tracker confirms the exact immutable binding. */
export function terminalSessionDeviceLabel(
	binding: DeviceBindingSnapshot,
	devices: readonly AdbDevice[],
	trackerStale: boolean
): string {
	if (binding.status.state !== 'valid' || trackerStale) return terminalDeviceLabel(binding.serial);
	const device = devices.find(
		(candidate) =>
			candidate.serial === binding.serial && candidate.transportId === binding.transportId
	);
	const model = device?.model?.replaceAll('_', ' ').trim() || null;
	const duplicateName = Boolean(
		model &&
		devices.filter((candidate) => candidate.model?.replaceAll('_', ' ').trim() === model).length > 1
	);
	return terminalDeviceDisplayName(binding.serial, model, duplicateName);
}

export function formatTerminalCompletion(
	outcome: TerminalExecutionOutcome | null,
	cleanup: string,
	delivery: { state: string; reason?: string },
	bindingStatus?: DeviceBindingStatus | null
): string {
	if (outcome === 'mappingMutationSettling')
		return 'Stop requested; the submitted mapping operation is still settling. It will not be rolled back.';
	if (typeof outcome === 'object' && outcome !== null && 'mappingMutation' in outcome) {
		const { outcome: result, direction } = outcome.mappingMutation;
		const mappingName = direction === 'forward' ? 'Forward' : 'Reverse';
		switch (result) {
			case 'created':
				return `${mappingName} mapping created.`;
			case 'removed':
				return `${mappingName} mapping removed.`;
			case 'conflict':
				return `${mappingName} mapping conflict; the requested mapping was not changed.`;
			case 'unsupported':
				return `${mappingName} mapping operation is unsupported by this ADB server.`;
			case 'unconfirmed':
				return `${mappingName} mapping outcome is unconfirmed. Refresh Connectivity before retrying.`;
			case 'failed':
				return `${mappingName} mapping operation failed.`;
		}
	}
	if (cleanup === 'unresolved') return 'Execution cleanup could not be confirmed.';
	if (delivery.state === 'failed')
		return `Output delivery failed (${delivery.reason ?? 'unknown'}).`;
	if (outcome === 'cancelled') return 'Execution cancelled.';
	if (outcome === 'completed') return 'Execution completed.';
	if (typeof outcome === 'object' && outcome !== null && 'remoteExitCode' in outcome)
		return `Remote command exited with code ${outcome.remoteExitCode}.`;
	if (outcome === 'invalidated' || bindingStatus?.state === 'invalidated')
		return 'Original device connection lost. Open a new terminal.';
	if (outcome === 'targetInvalidated')
		return 'The selected device connection changed or was lost. Check devices -l and choose its current serial.';
	if (outcome === 'targetTemporarilyUnavailable')
		return 'The selected device or ADB server is temporarily unavailable. Check devices -l and ADB status.';
	if (outcome === 'temporarilyUnavailable') {
		if (bindingStatus?.state === 'temporarilyUnavailable') {
			switch (bindingStatus.reason) {
				case 'serverUnavailable':
					return 'The ADB server is unavailable. Restore the configured server, then retry.';
				case 'serverIncompatible':
					return 'The ADB server is incompatible with the selected runtime. Resolve the compatibility issue in Settings.';
				case 'trackerUnavailable':
					return 'Device tracking is unavailable. Restore the device list before retrying.';
			}
		}
		return 'The bound device or ADB server is temporarily unavailable. Restore it, then retry.';
	}
	if (outcome === 'serverAdmissionFailed')
		return 'The ADB server could not accept this operation. Check server availability and compatibility.';
	if (outcome === 'runtimeUnavailable')
		return 'The selected ADB runtime is unavailable. Select or repair a runtime in Settings.';
	if (outcome === 'serverUnavailable')
		return 'The ADB server is unavailable. Start or restore the configured server, then retry.';
	if (outcome === 'serverIncompatible')
		return 'The ADB server is incompatible with the selected runtime. Resolve the compatibility issue in Settings.';
	if (outcome === 'trackerUnavailable')
		return 'Device tracking is unavailable. Restore the device list before retrying.';
	if (outcome === 'operationInProgress')
		return 'Another ADB operation or server lifecycle change is in progress. Try again shortly.';
	if (outcome === 'failed') return 'The ADB operation failed. Review the command output above.';
	return outcome ? `Execution ended: ${outcome}.` : 'Execution finished.';
}

export function appendTerminalHistory(history: readonly string[], command: string): string[] {
	return [...history, command].slice(-TERMINAL_COMMAND_HISTORY_LIMIT);
}

/** Compare arbitrary-size canonical non-negative decimal strings without Number conversion. */
export function compareDecimalStrings(left: string, right: string): number {
	if (!DECIMAL.test(left) || !DECIMAL.test(right)) throw new TypeError('Invalid decimal value');
	if (left.length !== right.length) return left.length < right.length ? -1 : 1;
	return left === right ? 0 : left < right ? -1 : 1;
}

export function incrementDecimalString(value: string): string {
	if (!DECIMAL.test(value)) throw new TypeError('Invalid decimal value');
	const digits = value.split('');
	for (let index = digits.length - 1; index >= 0; index--) {
		if (digits[index] !== '9') {
			digits[index] = String(Number(digits[index]) + 1);
			return digits.join('');
		}
		digits[index] = '0';
	}
	return `1${digits.join('')}`;
}

export function isNewerTerminalRevision(current: string, incoming: string): boolean {
	return compareDecimalStrings(incoming, current) > 0;
}

export function isTerminalId(value: unknown): value is string {
	return typeof value === 'string' && /^[1-9]\d*$/.test(value);
}

export function isTerminalSequence(value: unknown): value is string {
	return typeof value === 'string' && DECIMAL.test(value);
}

export function isTerminalDeliverySettled(outcome: TerminalDeliveryOutcome): boolean {
	return outcome.state !== 'pending';
}

export function isExecutionSettled(
	cleanup: TerminalCleanupState,
	delivery: TerminalDeliveryOutcome
): boolean {
	return cleanup === 'completed' && isTerminalDeliverySettled(delivery);
}

export function canCloseWithoutConfirmation(session: TerminalSessionSnapshot): boolean {
	const execution = session.latestExecution;
	return !execution || isExecutionSettled(execution.cleanup, execution.delivery);
}

export type TerminalPresentationStatus =
	| 'ready'
	| 'running'
	| 'cancelling'
	| 'finishingOutput'
	| 'temporarilyUnavailable'
	| 'invalidated'
	| 'closing'
	| 'cleanupUnresolved'
	| 'deliveryFailed';

export function terminalPresentationStatus(
	session: TerminalSessionSnapshot
): TerminalPresentationStatus {
	if (session.lifecycle === 'closing') return 'closing';
	if (session.deviceBinding?.status.state === 'invalidated') return 'invalidated';
	if (session.deviceBinding?.status.state === 'temporarilyUnavailable')
		return 'temporarilyUnavailable';

	const execution = session.latestExecution;
	if (execution) {
		if (execution.cleanup === 'unresolved') return 'cleanupUnresolved';
		if (execution.cleanup === 'cancellationRequested') return 'cancelling';
		if (execution.cleanup === 'running') return 'running';
		if (execution.delivery.state === 'pending') return 'finishingOutput';
		if (execution.delivery.state === 'failed') return 'deliveryFailed';
	}
	return 'ready';
}

export function isValidTerminalOutcome(value: unknown): value is TerminalExecutionOutcome | null {
	if (value === null) return true;
	if (typeof value === 'string') {
		return [
			'completed',
			'failed',
			'cancelled',
			'outputDeliveryFailed',
			'outputLimitExceeded',
			'invalidated',
			'temporarilyUnavailable',
			'targetInvalidated',
			'targetTemporarilyUnavailable',
			'serverAdmissionFailed',
			'runtimeUnavailable',
			'serverUnavailable',
			'serverIncompatible',
			'trackerUnavailable',
			'operationInProgress',
			'unsupportedCapability',
			'capabilityFailed',
			'connectionFailed',
			'protocolFailed',
			'missingExitStatus',
			'timedOut',
			'mappingMutationSettling'
		].includes(value);
	}
	if (
		typeof value === 'object' &&
		value !== null &&
		'remoteExitCode' in value &&
		typeof value.remoteExitCode === 'number' &&
		Number.isInteger(value.remoteExitCode) &&
		value.remoteExitCode >= 0 &&
		value.remoteExitCode <= 255
	)
		return true;
	if (typeof value === 'object' && value !== null && 'mappingMutation' in value) {
		const mutation = value.mappingMutation;
		return (
			typeof mutation === 'object' &&
			mutation !== null &&
			'direction' in mutation &&
			(mutation.direction === 'forward' || mutation.direction === 'reverse') &&
			'outcome' in mutation &&
			['created', 'removed', 'conflict', 'unsupported', 'failed', 'unconfirmed'].includes(
				String(mutation.outcome)
			)
		);
	}
	return false;
}

export function isValidTerminalDelivery(value: unknown): value is TerminalDeliveryOutcome {
	if (typeof value !== 'object' || value === null || !('state' in value)) return false;
	if (value.state === 'pending' || value.state === 'completed') return true;
	return (
		value.state === 'failed' &&
		'reason' in value &&
		[
			'consumerAbandoned',
			'consumerStalled',
			'managerShutdown',
			'outputLimitExceeded',
			'workerFailed'
		].includes(String(value.reason))
	);
}

export function formatTerminalError(error: unknown, deviceBound = false): string {
	const parsed = parseError(error);
	const kinds = findKinds(parsed);
	if (kinds.includes('explicitDeviceSelection'))
		return deviceBound
			? 'This terminal is already bound to a device.'
			: 'Explicit device selection is not supported in a managed console.';
	if (kinds.includes('invalidCommand')) {
		if (kinds.includes('unsupported')) return 'This ADB command is not supported by Workbench yet.';
		if (kinds.includes('empty')) return 'Enter an ADB command.';
		if (kinds.includes('tooLong'))
			return 'Commands are limited to 128 UTF-8 bytes, including the adb prefix.';
		return 'Invalid arguments for this ADB command.';
	}
	if (kinds.includes('targetNotFound'))
		return 'Device not found. Check devices -l and use a current serial.';
	if (kinds.includes('targetAmbiguous'))
		return 'This serial matches multiple device entries. Refresh devices -l and resolve the ambiguity.';
	if (kinds.includes('targetUnauthorized'))
		return 'The selected device is unauthorized. Authorize it, then retry.';
	if (kinds.includes('targetUnavailable'))
		return 'The selected device is unavailable. Check devices -l and retry when it is ready.';
	switch (kinds.find((kind) => kind !== 'manager' && kind !== 'deviceBinding')) {
		case 'sessionLimit':
			return 'The maximum number of terminal sessions is open. Close a session before creating another.';
		case 'wrongSessionScope':
			return deviceBound
				? 'This terminal is already bound to a device.'
				: 'That ADB operation is not supported in this console.';
		case 'operationInProgress':
			return 'An ADB operation or server lifecycle change is in progress. Try again shortly.';
		case 'temporarilyUnavailable':
			if (kinds.includes('serverIncompatible'))
				return 'The ADB server is incompatible with the selected runtime. Resolve the compatibility issue in Settings.';
			if (kinds.includes('trackerUnavailable'))
				return 'Device tracking is unavailable. Restore the device list before retrying.';
			return 'The device or ADB server is temporarily unavailable. Restore it, then retry.';
		case 'trackerUnavailable':
			return 'Device tracking is unavailable. Restore the device list before retrying.';
		case 'serverUnavailable':
			return 'The ADB server is unavailable. Start or restore the configured server, then retry.';
		case 'serverIncompatible':
			return 'The ADB server is incompatible with the selected runtime. Resolve the compatibility issue in Settings.';
		case 'invalidated':
			return 'Original device connection lost. Open a new terminal.';
		case 'invalidTarget':
			return deviceBound
				? 'This terminal device could not be validated. Refresh device state or open a new terminal.'
				: 'The selected device identity could not be validated. Refresh devices -l and choose a current serial.';
		case 'invalidConsumer':
			return 'The terminal consumer has expired. Reconnect the terminal panel to continue.';
		case 'executionBusy':
			return 'This console is still finishing its previous execution.';
		case 'sessionClosing':
			return 'This console is closing and cannot start a command.';
		case 'invalidSession':
			return 'This terminal session is no longer available. Create a new session.';
		case 'cleanupUnresolved':
			return 'The backend could not confirm cleanup. Keep this session open and review its status.';
		case 'shuttingDown':
			return 'The application is shutting down; terminal actions are unavailable.';
		case 'unsupportedPlatform':
			return 'Local interactive shells are currently available on Linux only.';
		case 'inputTooLarge':
			return 'The input request exceeds the 16 KiB limit.';
		case 'inputBackpressure':
			return 'The shell input queue is full. Wait before sending more input.';
		case 'inputClosed':
			return 'This interactive shell is no longer accepting input.';
		case 'emptyInput':
			return 'Empty input is not accepted.';
		case 'invalidTerminalSize':
			return 'Terminal size must be between 1–200 rows and 1–240 columns.';
		default:
			return 'The terminal request failed. Review ADB status and try again.';
	}
}

function parseError(error: unknown): unknown {
	if (error instanceof Error) return parseError(error.message);
	if (typeof error !== 'string') return error;
	try {
		return JSON.parse(error) as unknown;
	} catch {
		return error;
	}
}

function findKinds(value: unknown, depth = 0): string[] {
	if (depth > 5 || typeof value !== 'object' || value === null) return [];
	const found: string[] = [];
	if ('kind' in value && typeof value.kind === 'string') found.push(value.kind);
	if ('details' in value) {
		const nested = value.details;
		if (typeof nested === 'string') found.push(nested);
		else found.push(...findKinds(nested, depth + 1));
	}
	return found;
}

export function isTerminalIpcError(value: unknown): value is TerminalIpcError {
	if (typeof value !== 'object' || value === null || !('kind' in value)) return false;
	return [
		'manager',
		'invalidConsumer',
		'invalidAcknowledgement',
		'wrongWebview',
		'shuttingDown'
	].includes(String(value.kind));
}

export function isTerminalMetadataSnapshot(value: unknown): value is TerminalMetadataSnapshot {
	if (
		typeof value !== 'object' ||
		value === null ||
		!('revision' in value) ||
		!isTerminalSequence(value.revision) ||
		!('sessions' in value) ||
		!Array.isArray(value.sessions)
	)
		return false;
	return value.sessions.every(isTerminalSessionSnapshot);
}

export function isTerminalOutputEnvelope(value: unknown): value is TerminalOutputEnvelope {
	if (typeof value !== 'object' || value === null) return false;
	if (
		!('consumerId' in value) ||
		typeof value.consumerId !== 'string' ||
		!('sessionId' in value) ||
		!isTerminalId(value.sessionId) ||
		!('executionId' in value) ||
		!isTerminalId(value.executionId) ||
		!('sequence' in value) ||
		!isTerminalSequence(value.sequence) ||
		!('message' in value) ||
		typeof value.message !== 'object' ||
		value.message === null ||
		!('kind' in value.message)
	)
		return false;

	if (value.message.kind === 'data') {
		return (
			'channel' in value.message &&
			['workbench', 'stdout', 'stderr', 'terminal'].includes(String(value.message.channel)) &&
			'bytes' in value.message &&
			Array.isArray(value.message.bytes) &&
			value.message.bytes.length <= 16_384 &&
			value.message.bytes.every(
				(byte) => typeof byte === 'number' && Number.isInteger(byte) && byte >= 0 && byte <= 255
			)
		);
	}
	return (
		value.message.kind === 'finished' &&
		'cleanup' in value.message &&
		isCleanupState(value.message.cleanup) &&
		'outcome' in value.message &&
		isValidTerminalOutcome(value.message.outcome) &&
		'delivery' in value.message &&
		isValidTerminalDelivery(value.message.delivery)
	);
}

function isTerminalSessionSnapshot(value: unknown): value is TerminalSessionSnapshot {
	if (typeof value !== 'object' || value === null) return false;
	if (
		!('id' in value) ||
		!isTerminalId(value.id) ||
		!('kind' in value) ||
		![
			'globalAdbConsole',
			'deviceAdbConsole',
			'localInteractiveShell',
			'interactiveAndroidShell'
		].includes(String(value.kind)) ||
		!('lifecycle' in value) ||
		!['idle', 'executing', 'closing'].includes(String(value.lifecycle)) ||
		!('latestExecution' in value) ||
		!('deviceBinding' in value)
	)
		return false;
	if (value.deviceBinding !== null) {
		const binding = value.deviceBinding;
		if (
			typeof binding !== 'object' ||
			binding === null ||
			!('serial' in binding) ||
			typeof binding.serial !== 'string' ||
			!('transportId' in binding) ||
			typeof binding.transportId !== 'number' ||
			!Number.isInteger(binding.transportId) ||
			!('status' in binding) ||
			typeof binding.status !== 'object' ||
			binding.status === null ||
			!('state' in binding.status) ||
			!['valid', 'temporarilyUnavailable', 'invalidated'].includes(String(binding.status.state))
		)
			return false;
	}
	if (value.latestExecution === null) return true;
	const execution = value.latestExecution;
	return (
		typeof execution === 'object' &&
		execution !== null &&
		'id' in execution &&
		isTerminalId(execution.id) &&
		'cleanup' in execution &&
		isCleanupState(execution.cleanup) &&
		'outcome' in execution &&
		isValidTerminalOutcome(execution.outcome) &&
		'delivery' in execution &&
		isValidTerminalDelivery(execution.delivery)
	);
}

function isCleanupState(value: unknown): value is TerminalCleanupState {
	return ['running', 'cancellationRequested', 'completed', 'unresolved'].includes(String(value));
}
