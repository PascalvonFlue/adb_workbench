import type { AdbServerSnapshot, AdbServerStatus } from '#lib/types/adb.types.ts';
import {
	getAdbServerSnapshot,
	listenAdbServerSnapshot,
	startAdbServer,
	stopAdbServer,
	restartAdbServer,
	getAdbErrorMessage
} from '#lib/utils/adb.utils.ts';
import { showAppToast } from '#lib/utils/toastUtil.ts';

function createServerState() {
	let status = $state<AdbServerStatus | null>(null);
	let refreshing = $state(false);
	let initialized = $state(false);
	let refreshError = $state<string | null>(null);
	let transientRefreshError = $state(false);
	let stale = $state(false);
	let snapshot = $state<AdbServerSnapshot | null>(null);
	let unlisten: (() => void) | null = null;
	let staleTimer: ReturnType<typeof setTimeout> | null = null;
	let generation = 0;
	let request = 0;

	async function refresh(notifyUser = false) {
		if (refreshing) return;

		const currentGeneration = generation;
		const currentRequest = ++request;
		refreshing = true;
		refreshError = null;
		transientRefreshError = false;

		try {
			const next = await getAdbServerSnapshot();
			if (currentGeneration !== generation || currentRequest !== request) return;
			if (snapshot && snapshot.revision > next.revision) return;
			snapshot = next;
			status = next.status;
			initialized = true;
			stale = false;
			if (staleTimer) clearTimeout(staleTimer);
			staleTimer = setTimeout(() => {
				stale = true;
			}, 30_000);
		} catch (error) {
			if (currentGeneration !== generation || currentRequest !== request) return;
			refreshError = getAdbErrorMessage(error);
			transientRefreshError = notifyUser;
			if (notifyUser) showAppToast('ADB_SERVER_REFRESH_FAILED', { reason: refreshError });
			stale = status !== null;
		} finally {
			if (currentGeneration === generation && currentRequest === request) {
				refreshing = false;
			}
		}
	}

	async function runLifecycle(action: 'start' | 'stop' | 'restart') {
		try {
			if (action === 'start') await startAdbServer();
			else if (action === 'stop') await stopAdbServer();
			else await restartAdbServer();
			await refresh();
			showAppToast(
				action === 'start'
					? 'ADB_SERVER_START_SUCCESS'
					: action === 'stop'
						? 'ADB_SERVER_STOP_SUCCESS'
						: 'ADB_SERVER_RESTART_SUCCESS'
			);
		} catch (cause) {
			showAppToast('ADB_SERVER_OPERATION_FAILED', { reason: getAdbErrorMessage(cause) });
		}
	}

	async function initialize() {
		const current = generation;
		try {
			const stopListening = await listenAdbServerSnapshot((next) => {
				if (current !== generation || (snapshot && next.revision <= snapshot.revision)) return;
				snapshot = next;
				status = next.status;
				initialized = true;
				stale = false;
			});
			if (current !== generation) stopListening();
			else unlisten = stopListening;
		} catch {
			/* Snapshot fetch below remains the fallback. */
		}
		await refresh();
	}

	function dispose() {
		generation++;
		request++;
		refreshing = false;
		if (staleTimer) clearTimeout(staleTimer);
		unlisten?.();
		unlisten = null;
		staleTimer = null;
		if (status) stale = true;
	}

	return {
		get status() {
			return status;
		},
		get snapshot() {
			return snapshot;
		},
		get lifecycle() {
			return snapshot?.lifecycle ?? 'checking';
		},
		get available() {
			return snapshot?.lifecycle === 'running';
		},
		get lifecycleBusy() {
			return ['starting', 'stopping', 'restarting', 'checking'].includes(
				snapshot?.lifecycle ?? 'checking'
			);
		},
		get unavailableReason() {
			return (
				snapshot?.lastFailure?.message ??
				snapshot?.reason ??
				(snapshot?.lifecycle === 'notListening' ? 'ADB server is not listening.' : null)
			);
		},
		get refreshing() {
			return refreshing;
		},
		get initialized() {
			return initialized;
		},
		get refreshError() {
			return refreshError;
		},
		get refreshErrorIsTransient() {
			return transientRefreshError;
		},
		get stale() {
			return stale;
		},
		refresh,
		runLifecycle,
		initialize,
		dispose
	};
}

export const serverState = createServerState();
