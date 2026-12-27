import type { ToastSeverity } from './toastMessages.ts';

export const DEFAULT_TOAST_DURATIONS: Record<ToastSeverity, number> = {
	success: 3000,
	info: 4000,
	warning: 5000,
	error: 7000
};

export function toastDuration(
	severity: ToastSeverity,
	definitionDuration?: number,
	override?: number
) {
	return override ?? definitionDuration ?? DEFAULT_TOAST_DURATIONS[severity];
}

export function operationResultIsCurrent(requestId: number, currentRequestId: number): boolean {
	return requestId === currentRequestId;
}

export type InstallerToastOutcome = 'success' | 'failed' | 'cancelled' | null;

export function installerToastOutcome(
	ownedByCurrentUser: boolean,
	stage: string
): InstallerToastOutcome {
	if (!ownedByCurrentUser) return null;
	if (stage === 'completed') return 'success';
	if (stage === 'failed') return 'failed';
	if (stage === 'cancelled') return 'cancelled';
	return null;
}

export function connectivityToastSeverity(
	kind: 'connect' | 'pair' | 'disconnect',
	outcome: string
): 'success' | 'info' | 'error' | null {
	if (kind === 'connect') {
		if (outcome === 'connected' || outcome === 'alreadyConnected' || outcome === 'unconfirmed')
			return null;
		return outcome === 'serviceUnsupported' ? 'info' : 'error';
	}
	if (kind === 'pair') {
		if (outcome === 'paired') return 'success';
		if (outcome === 'unconfirmed') return null;
		return outcome === 'serviceUnsupported' ? 'info' : 'error';
	}
	return outcome === 'disconnected' || outcome === 'notConnected' ? 'success' : 'error';
}

export function mappingToastSeverity(outcome: string): 'success' | 'error' | null {
	if (outcome === 'created' || outcome === 'removed') return 'success';
	if (outcome === 'conflict' || outcome === 'unconfirmed') return null;
	return 'error';
}
