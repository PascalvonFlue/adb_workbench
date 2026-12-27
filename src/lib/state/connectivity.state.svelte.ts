import type { ConnectivityResult } from '#lib/types/adb.types.ts';
import {
	connectAdbDiscoveredDevice,
	connectAdbDevice,
	disconnectAdbDevice,
	getAdbErrorMessage,
	pairAdbDevice
} from '#lib/utils/adb.utils.ts';
import { showAppToast } from '#lib/utils/toastUtil.ts';
import { connectivityToastSeverity, operationResultIsCurrent } from '#lib/utils/toastPolicy.ts';

type ConnectivityOperation = 'connect' | 'disconnect' | 'pair';

function createConnectivityState() {
	let operation = $state<ConnectivityOperation | null>(null);
	let lastOperation = $state<ConnectivityOperation | null>(null);
	let result = $state<ConnectivityResult | null>(null);
	let generation = 0;

	async function run(
		kind: ConnectivityOperation,
		action: () => Promise<ConnectivityResult>
	): Promise<ConnectivityResult | null> {
		if (operation) return null;
		const current = ++generation;
		operation = kind;
		lastOperation = kind;
		result = null;
		try {
			const next = await action();
			if (operationResultIsCurrent(current, generation)) {
				result = next;
				reportResult(kind, next);
				return next;
			}
			return null;
		} catch (cause) {
			if (operationResultIsCurrent(current, generation)) {
				const reason = getAdbErrorMessage(cause);
				if (kind === 'connect') showAppToast('DEVICE_CONNECT_FAILED', { reason });
				else if (kind === 'pair') showAppToast('WIRELESS_PAIR_FAILED', { reason });
				else showAppToast('DEVICE_DISCONNECT_FAILED', { reason });
			}
			return null;
		} finally {
			if (operationResultIsCurrent(current, generation)) operation = null;
		}
	}

	function reportResult(kind: ConnectivityOperation, next: ConnectivityResult) {
		const severity = connectivityToastSeverity(kind, next.outcome);
		if (!severity) return;
		if (kind === 'connect') {
			if (severity === 'info') showAppToast('DEVICE_CONNECT_UNSUPPORTED');
			else showAppToast('DEVICE_CONNECT_FAILED', { reason: next.message });
		} else if (kind === 'pair') {
			if (severity === 'success') showAppToast('WIRELESS_PAIR_SUCCESS');
			else if (severity === 'info') showAppToast('WIRELESS_PAIR_UNSUPPORTED');
			else showAppToast('WIRELESS_PAIR_FAILED', { reason: next.message });
		} else if (severity === 'success') showAppToast('DEVICE_DISCONNECT_SUCCESS');
		else showAppToast('DEVICE_DISCONNECT_FAILED', { reason: next.message });
	}

	function connect(host: string, port: string) {
		return run('connect', () => connectAdbDevice(host, port));
	}
	async function connectDiscovered(serviceId: string, authorizedEndpoint: string) {
		if (operation) return null;
		const current = ++generation;
		operation = 'connect';
		lastOperation = 'connect';
		result = null;
		try {
			const next = await connectAdbDiscoveredDevice(serviceId, authorizedEndpoint);
			if (!operationResultIsCurrent(current, generation)) return null;
			if (next.connectivity) {
				result = next.connectivity;
				reportResult('connect', next.connectivity);
			}
			return next;
		} finally {
			if (operationResultIsCurrent(current, generation)) operation = null;
		}
	}
	function disconnect(serial: string, transportId: number) {
		return run('disconnect', () => disconnectAdbDevice(serial, transportId));
	}
	function pair(host: string, port: string, pairingCode: string) {
		return run('pair', () => pairAdbDevice(host, port, pairingCode));
	}
	return {
		get operation() {
			return operation;
		},
		get lastOperation() {
			return lastOperation;
		},
		get busy() {
			return operation !== null;
		},
		get result() {
			return result;
		},
		connect,
		connectDiscovered,
		disconnect,
		pair
	};
}

export const connectivityState = createConnectivityState();
