import type {
	InstallerLicenseReference,
	InstallerOffer,
	InstallerSnapshot
} from '#lib/types/adb.types.ts';
import {
	cancelManagedInstaller,
	getInstallerSnapshot,
	getInstallerOffer,
	listenInstallerSnapshot,
	startManagedInstaller,
	getAdbErrorMessage
} from '#lib/utils/adb.utils.ts';
import { showAppToast } from '#lib/utils/toastUtil.ts';
import { installerToastOutcome } from '#lib/utils/toastPolicy.ts';

function createInstallerState() {
	let snapshot = $state<InstallerSnapshot | null>(null);
	let offer = $state<InstallerOffer | null>(null);
	let offerLoading = $state(false);
	let error = $state<string | null>(null);
	let generation = 0;
	let request = 0;
	let reportInstallCompletion = false;
	let reportCancellation = false;
	let unlisten: (() => void) | null = null;

	function accept(next: InstallerSnapshot) {
		if (snapshot && next.revision <= snapshot.revision) return;
		snapshot = next;
		error = null;
		const terminalOutcome = installerToastOutcome(reportInstallCompletion, next.stage);
		if (terminalOutcome) {
			reportInstallCompletion = false;
			if (terminalOutcome === 'success') showAppToast('MANAGED_INSTALLATION_SUCCESS');
			// Failure remains visible in the installer workflow; cancellation is explicitly confirmed.
			else if (terminalOutcome === 'cancelled' && reportCancellation)
				showAppToast('MANAGED_INSTALLATION_CANCELLED');
			reportCancellation = false;
		}
	}

	async function initialize() {
		const currentGeneration = generation;
		try {
			const stop = await listenInstallerSnapshot((next) => {
				if (generation === currentGeneration) accept(next);
			});
			if (generation === currentGeneration) unlisten = stop;
			else stop();
		} catch {
			/* Snapshot IPC remains the fallback if event registration fails. */
		}
		const currentRequest = ++request;
		try {
			const next = await getInstallerSnapshot();
			if (generation === currentGeneration && request === currentRequest) accept(next);
		} catch (cause) {
			if (generation === currentGeneration)
				error = cause instanceof Error ? cause.message : 'Installer state unavailable.';
		}
		await refreshOffer();
	}

	async function refreshOffer() {
		offerLoading = true;
		try {
			offer = await getInstallerOffer();
		} catch {
			offer = null;
		} finally {
			offerLoading = false;
		}
	}

	async function start(
		license: InstallerLicenseReference,
		currentTermsDate: string,
		artifactLicenseAccepted: boolean,
		currentTermsAccepted: boolean
	) {
		const currentGeneration = generation;
		const currentRequest = ++request;
		reportInstallCompletion = true;
		try {
			const next = await startManagedInstaller(
				license,
				currentTermsDate,
				artifactLicenseAccepted,
				currentTermsAccepted
			);
			if (generation === currentGeneration && request === currentRequest) accept(next);
			return next;
		} catch (cause) {
			if (generation === currentGeneration && request === currentRequest) {
				error = getAdbErrorMessage(cause);
				reportInstallCompletion = false;
			}
			throw cause;
		}
	}

	async function cancel() {
		reportCancellation = true;
		try {
			const result = await cancelManagedInstaller();
			if (!result) reportCancellation = false;
			return result;
		} catch (cause) {
			reportCancellation = false;
			error = getAdbErrorMessage(cause);
			throw cause;
		}
	}

	function dispose() {
		generation++;
		request++;
		unlisten?.();
		unlisten = null;
	}

	return {
		get snapshot() {
			return snapshot;
		},
		get offer() {
			return offer;
		},
		get offerLoading() {
			return offerLoading;
		},
		get error() {
			return error;
		},
		get active() {
			return !!snapshot && !['idle', 'completed', 'cancelled', 'failed'].includes(snapshot.stage);
		},
		initialize,
		refreshOffer,
		start,
		cancel,
		dispose
	};
}

export const adbInstallerState = createInstallerState();
