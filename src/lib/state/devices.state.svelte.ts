import type { TrackerSnapshot, AdbDevice } from '#lib/types/adb.types.ts';
import {
	getAdbErrorMessage,
	getAdbTrackerSnapshot,
	listenToAdbTracker,
	startAdbTracker,
	stopAdbTracker
} from '#lib/utils/adb.utils.ts';
import type { UnlistenFn } from '@tauri-apps/api/event';
import type { AdbServerSnapshot } from '#lib/types/adb.types.ts';

export interface DeviceSelectionIdentity {
	serial: string;
	transportId: number | null;
	state: string;
	continuityId: string | null;
	trackerContinuityId: string;
	serverContinuityId: string | null;
}

function createDeviceState() {
	let snapshot = $state<TrackerSnapshot>({
		revision: 0,
		continuityId: '0',
		serverContinuityId: null,
		serverEndpoint: null,
		deviceContinuity: [],
		status: 'stopped',
		devices: [],
		initialized: false,
		error: null,
		retryInMs: null
	});

	let selectedIdentity = $state<DeviceSelectionIdentity | null>(null);
	let selectionLost = $state(false);
	let busy = $state(false);
	let ready = $state(false);
	let ipcError = $state<string | null>(null);

	let unlisten: UnlistenFn | null = null;
	let generation = 0;
	let lastRevision = -1;

	const devices = $derived(snapshot.devices);
	const status = $derived(snapshot.status);
	const initialized = $derived(snapshot.initialized);

	const loading = $derived(busy || status === 'starting');

	const stale = $derived(initialized && (!ready || status !== 'running'));

	const error = $derived(ipcError ?? (snapshot.error ? getAdbErrorMessage(snapshot.error) : null));

	function currentSelectionDevice() {
		if (!selectedIdentity || selectionLost) return null;
		const identity = selectedIdentity;
		const candidates = devices.filter(
			(device) => device.serial === identity.serial && device.transportId === identity.transportId
		);
		if (candidates.length !== 1) return null;
		const row = candidates[0];
		const evidence = snapshot.deviceContinuity.filter(
			(item) => item.serial === identity.serial && item.transportId === identity.transportId
		);
		if (
			snapshot.continuityId !== identity.trackerContinuityId ||
			snapshot.serverContinuityId !== identity.serverContinuityId ||
			row.state !== identity.state ||
			(evidence.length === 1 ? evidence[0].continuityId : null) !== identity.continuityId
		) {
			return null;
		}
		return row;
	}

	const selectedDevice = $derived(currentSelectionDevice());

	const onlineCount = $derived(devices.filter((device) => device.state === 'device').length);

	function applySnapshot(next: TrackerSnapshot) {
		if (next.revision <= lastRevision) return;

		lastRevision = next.revision;
		snapshot = next;

		if (!selectedIdentity || selectionLost) return;
		const identity = selectedIdentity;
		const rows = next.devices.filter(
			(device) => device.serial === identity.serial && device.transportId === identity.transportId
		);
		const evidence = next.deviceContinuity.filter(
			(item) => item.serial === identity.serial && item.transportId === identity.transportId
		);
		const currentToken = evidence.length === 1 ? evidence[0].continuityId : null;
		if (
			next.continuityId !== identity.trackerContinuityId ||
			next.serverContinuityId !== identity.serverContinuityId ||
			rows.length !== 1 ||
			rows[0]?.state !== identity.state ||
			currentToken !== identity.continuityId ||
			(next.status === 'running' && !next.devices.some((device) => device === rows[0]))
		) {
			selectionLost = true;
		}
	}

	async function synchronize(currentGeneration: number) {
		const next = await getAdbTrackerSnapshot();

		if (currentGeneration !== generation) return;

		applySnapshot(next);
	}

	async function initialize() {
		if (busy || ready) return;

		const currentGeneration = generation;

		busy = true;
		ipcError = null;

		try {
			const cleanup = await listenToAdbTracker((next) => {
				if (currentGeneration !== generation) return;

				applySnapshot(next);
			});

			if (currentGeneration !== generation) {
				cleanup();
				return;
			}

			unlisten = cleanup;

			await synchronize(currentGeneration);

			if (currentGeneration !== generation) return;

			ready = true;
		} catch (err) {
			if (currentGeneration !== generation) return;

			unlisten?.();
			unlisten = null;

			ready = false;
			ipcError = getAdbErrorMessage(err);
		} finally {
			if (currentGeneration === generation) {
				busy = false;
			}
		}
	}

	async function executeOperation(operation: () => Promise<unknown>) {
		if (busy || !ready) return;

		const currentGeneration = generation;

		busy = true;
		ipcError = null;

		try {
			await operation();

			if (currentGeneration !== generation) return;

			await synchronize(currentGeneration);
		} catch (err) {
			if (currentGeneration !== generation) return;

			ipcError = getAdbErrorMessage(err);
		} finally {
			if (currentGeneration === generation) {
				busy = false;
			}
		}
	}

	async function start() {
		await executeOperation(startAdbTracker);
	}

	async function stop() {
		await executeOperation(stopAdbTracker);
	}

	async function refresh() {
		if (!ready) {
			await initialize();
			return;
		}

		await executeOperation(async () => {});
	}

	function canSelect(serial: string, transportId: number | null): boolean {
		const candidates = devices.filter(
			(device) => device.serial === serial && device.transportId === transportId
		);
		if (candidates.length !== 1) return false;
		const row = candidates[0];
		const evidence = snapshot.deviceContinuity.filter(
			(item) => item.serial === serial && item.transportId === transportId
		);
		return !(evidence.length > 1 || (row.state === 'device' && evidence.length !== 1));
	}

	function select(serial: string, transportId: number | null): boolean {
		if (!canSelect(serial, transportId)) return false;
		const row = devices.find(
			(device) => device.serial === serial && device.transportId === transportId
		);
		if (!row) return false;
		const evidence = snapshot.deviceContinuity.filter(
			(item) => item.serial === serial && item.transportId === transportId
		);
		selectedIdentity = {
			serial,
			transportId,
			state: row.state,
			continuityId: evidence[0]?.continuityId ?? null,
			trackerContinuityId: snapshot.continuityId,
			serverContinuityId: snapshot.serverContinuityId
		};
		selectionLost = false;
		return true;
	}

	function clearSelection() {
		selectedIdentity = null;
		selectionLost = false;
	}

	function reconcileServerContinuity(
		server: AdbServerSnapshot | null,
		serverReady: boolean,
		serverStale: boolean
	) {
		if (
			selectedIdentity &&
			!selectionLost &&
			serverReady &&
			!serverStale &&
			server !== null &&
			server.continuityId !== selectedIdentity.serverContinuityId
		) {
			selectionLost = true;
		}
	}

	function dispose() {
		generation++;

		unlisten?.();
		unlisten = null;

		ready = false;
		busy = false;
		selectedIdentity = null;
		selectionLost = false;
	}

	return {
		get snapshot() {
			return snapshot;
		},
		get devices() {
			return devices;
		},
		get status() {
			return status;
		},
		get revision() {
			return snapshot.revision;
		},
		get selectedSerial() {
			return selectedIdentity?.serial ?? null;
		},
		get selectedTransportId() {
			return selectedIdentity?.transportId ?? null;
		},
		get selectedIdentity() {
			return selectedIdentity;
		},
		get selectionLost() {
			return selectionLost;
		},
		get selectedDevice(): AdbDevice | null {
			return selectedDevice;
		},
		get onlineCount() {
			return onlineCount;
		},
		get loading() {
			return loading;
		},
		get busy() {
			return busy;
		},
		get ready() {
			return ready;
		},
		get error() {
			return error;
		},
		get snapshotError() {
			return snapshot.error ? getAdbErrorMessage(snapshot.error) : null;
		},
		get operationError() {
			return ipcError;
		},
		get initialized() {
			return initialized;
		},
		get stale() {
			return stale;
		},
		get retryInMs() {
			return snapshot.retryInMs;
		},

		initialize,
		start,
		stop,
		refresh,
		select,
		canSelect,
		clearSelection,
		reconcileServerContinuity,
		dispose
	};
}

export const deviceState = createDeviceState();
