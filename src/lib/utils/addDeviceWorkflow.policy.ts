import type { ConnectivityResult } from '#lib/types/adb.types.ts';

export type AddDeviceMode = 'choose' | 'connect' | 'pair' | 'usb';
export type AddDeviceOperation = 'connect' | 'pair';

export interface AddDeviceWorkflowState {
	open: boolean;
	mode: AddDeviceMode;
	submittedOperation: AddDeviceOperation | null;
	workflowRevision: number;
	connectHost: string;
	connectPort: string;
	pairingHost: string;
}

/** Translate only the current operation's confirmed success into an overlay transition. */
export function transitionAddDeviceWorkflow(
	state: AddDeviceWorkflowState,
	operationRevision: number,
	operation: AddDeviceOperation,
	result: ConnectivityResult | null
): AddDeviceWorkflowState | null {
	if (
		!state.open ||
		state.workflowRevision !== operationRevision ||
		state.submittedOperation !== operation
	)
		return null;

	if (operation === 'pair' && state.mode === 'pair' && result?.outcome === 'paired') {
		return {
			...state,
			mode: 'connect',
			submittedOperation: null,
			connectHost: state.pairingHost
		};
	}

	if (
		operation === 'connect' &&
		state.mode === 'connect' &&
		(result?.outcome === 'connected' || result?.outcome === 'alreadyConnected')
	) {
		return { ...state, open: false, submittedOperation: null };
	}

	return null;
}
