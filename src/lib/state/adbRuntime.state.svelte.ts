import type {
	AdbRuntimeSnapshot,
	AdbRuntimeSource,
	AdbRuntimeValidation
} from '#lib/types/adb.types.ts';
import {
	getAdbErrorMessage,
	getAdbRuntimeSnapshot,
	listenAdbRuntimeSnapshot,
	refreshAdbRuntime,
	selectAdbRuntime,
	validateCustomAdbRuntime,
	validateManagedAdbRuntime,
	validateSystemAdbRuntime
} from '#lib/utils/adb.utils.ts';
import { runtimeSnapshotIsNewer } from '#lib/utils/adbRuntimeManagement.policy.ts';
import { showAppToast } from '#lib/utils/toastUtil.ts';

function createAdbRuntimeState() {
	let snapshot = $state<AdbRuntimeSnapshot | null>(null);
	let refreshing = $state(false);
	let validatingCandidate = $state(false);
	let error = $state<string | null>(null);
	let transientRefreshError = $state(false);
	let unlisten: (() => void) | null = null;
	let generation = 0;
	let request = 0;
	let candidateRequest = 0;
	let managedValidation = $state<AdbRuntimeValidation | null>(null);
	let managedValidationRevision = $state<number | null>(null);
	let managedValidationError = $state<string | null>(null);

	function accept(next: AdbRuntimeSnapshot) {
		if (!runtimeSnapshotIsNewer(snapshot?.revision ?? null, next.revision)) return;
		snapshot = next;
		error = null;
		transientRefreshError = false;
	}

	async function initialize() {
		const current = generation;
		try {
			const stopListening = await listenAdbRuntimeSnapshot((next) => {
				if (current === generation) accept(next);
			});
			if (current !== generation) stopListening();
			else unlisten = stopListening;
		} catch {
			/* Fetch remains the fallback if event registration is unavailable. */
		}
		const currentRequest = ++request;
		try {
			const next = await getAdbRuntimeSnapshot();
			if (current === generation && currentRequest === request) accept(next);
		} catch (cause) {
			if (current === generation) error = getAdbErrorMessage(cause);
		}
	}

	async function refresh(notifyUser = false) {
		if (refreshing || validatingCandidate) return;
		const current = generation;
		const currentRequest = ++request;
		refreshing = true;
		try {
			const next = await refreshAdbRuntime();
			if (current === generation && currentRequest === request) accept(next);
		} catch (cause) {
			if (current === generation && currentRequest === request) {
				error = getAdbErrorMessage(cause);
				transientRefreshError = notifyUser;
				if (notifyUser) showAppToast('ADB_RUNTIME_REFRESH_FAILED', { reason: error });
			}
		} finally {
			if (current === generation && currentRequest === request) refreshing = false;
		}
	}

	async function validateCandidate(path: string): Promise<AdbRuntimeValidation> {
		return validateAndTrack(() => validateCustomAdbRuntime(path));
	}

	async function validateSystemCandidate(): Promise<AdbRuntimeValidation> {
		return validateAndTrack(validateSystemAdbRuntime);
	}

	async function validateManagedCandidate(): Promise<AdbRuntimeValidation> {
		const revision = snapshot?.revision ?? null;
		managedValidation = null;
		managedValidationError = null;
		try {
			const result = await validateAndTrack(validateManagedAdbRuntime);
			if (
				revision === (snapshot?.revision ?? null) &&
				result.failure?.kind !== 'operationInProgress'
			) {
				managedValidation = result;
				managedValidationRevision = revision;
			}
			return result;
		} catch (cause) {
			if (revision === (snapshot?.revision ?? null))
				managedValidationError =
					cause instanceof Error ? cause.message : 'Managed runtime validation failed.';
			throw cause;
		}
	}

	async function validateAndTrack(
		operation: () => Promise<AdbRuntimeValidation>
	): Promise<AdbRuntimeValidation> {
		if (refreshing || validatingCandidate) {
			return {
				source: 'system',
				valid: false,
				path: null,
				version: null,
				protocolVersion: null,
				failure: {
					kind: 'operationInProgress',
					message: refreshing
						? 'Runtime refresh is still in progress.'
						: 'Another runtime candidate validation is still in progress.'
				}
			};
		}
		const current = generation;
		const candidate = ++candidateRequest;
		validatingCandidate = true;
		try {
			return await operation();
		} finally {
			if (current === generation && candidate === candidateRequest) validatingCandidate = false;
		}
	}

	async function select(source: AdbRuntimeSource, customPath?: string, expectedPath?: string) {
		if (refreshing || validatingCandidate)
			throw new Error(
				'Wait for the current runtime operation to finish before selecting a runtime.'
			);
		const next = await selectAdbRuntime(source, customPath, expectedPath);
		accept(next);
		return next;
	}

	function dispose() {
		generation++;
		request++;
		candidateRequest++;
		unlisten?.();
		unlisten = null;
		refreshing = false;
		validatingCandidate = false;
	}

	return {
		get managedValidation() {
			return managedValidationRevision === (snapshot?.revision ?? null) ? managedValidation : null;
		},
		get managedValidationError() {
			return managedValidationError;
		},
		get snapshot() {
			return snapshot;
		},
		get source() {
			return snapshot?.source ?? 'system';
		},
		get available() {
			return snapshot?.available ?? false;
		},
		get readiness() {
			return snapshot?.readiness ?? 'validationInProgress';
		},
		get validation() {
			return snapshot?.validation ?? 'notChecked';
		},
		get recovering() {
			return snapshot?.recoveryRequired ?? false;
		},
		get refreshing() {
			return refreshing || snapshot?.validation === 'checking';
		},
		get validatingCandidate() {
			return validatingCandidate;
		},
		get error() {
			return error;
		},
		get errorIsTransient() {
			return transientRefreshError;
		},
		initialize,
		refresh,
		validateCandidate,
		validateSystemCandidate,
		validateManagedCandidate,
		select,
		dispose
	};
}

export const adbRuntimeState = createAdbRuntimeState();
