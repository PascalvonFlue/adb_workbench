import type {
	AdbError,
	CorrelationResult,
	MdnsServiceCorrelation,
	MdnsSnapshot
} from '#lib/types/adb.types.ts';
import { getAdbErrorMessage, getAdbMdnsSnapshot } from '#lib/utils/adb.utils.ts';
import { showAppToast } from '#lib/utils/toastUtil.ts';
import type { MdnsUiStatus } from '#lib/utils/mdnsPresentation.policy.ts';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import { presentationCandidateSignature } from '#lib/utils/presentationAcquisition.ts';
import {
	continuityIsCurrent,
	associationContinuityWasInvalidated,
	isMdnsDiscoveryResponse,
	reconcilePresentationAssociations,
	type PresentationAssociation
} from '#lib/utils/presentationCorrelation.ts';

const REFRESH_INTERVAL_MS = 10_000;
const FAILURE_BACKOFF_MS = 30_000;

export type MdnsStateStatus = MdnsUiStatus;

export type AutomaticAcquisitionState =
	'notRequired' | 'pending' | 'settled' | 'failedOrUnavailable';

export interface AutomaticAcquisitionSettlement {
	signature: string | null;
	state: AutomaticAcquisitionState;
	generation: number;
	supersededSignature: string | null;
}

function createMdnsState() {
	let snapshot = $state<MdnsSnapshot | null>(null);
	let correlations = $state<MdnsServiceCorrelation[]>([]);
	let status = $state<MdnsStateStatus>('notChecked');
	let refreshing = $state(false);
	let stale = $state(false);
	let error = $state<string | null>(null);
	let transientError = $state(false);
	let lastSuccessfulAt = $state<number | null>(null);
	let presentationAssociations = $state<PresentationAssociation[]>([]);
	let active = false;
	let generation = 0;
	let timer: ReturnType<typeof setTimeout> | null = null;
	let inFlight: Promise<void> | null = null;
	let inFlightToken: object | null = null;
	let inFlightCandidateSignature: string | null = null;
	let lastCompletedCandidateSignature: string | null = null;
	let lastCompletedCandidateState: Exclude<AutomaticAcquisitionState, 'pending' | 'notRequired'> =
		'settled';
	let acquisitionGeneration = 0;
	let acquisitionSettlement = $state<AutomaticAcquisitionSettlement>({
		signature: null,
		state: 'notRequired',
		generation: 0,
		supersededSignature: null
	});
	let inFlightGeneration = -1;
	let inFlightApplicationOwned = false;
	let queuedAutomaticSignature: string | null = null;

	function clearTimer() {
		if (timer) clearTimeout(timer);
		timer = null;
	}

	function schedule(delay: number) {
		clearTimer();
		if (!active) return;
		timer = setTimeout(() => {
			timer = null;
			void refreshNearby();
		}, delay);
	}

	function statusFromError(cause: unknown): MdnsStateStatus {
		if (typeof cause === 'object' && cause !== null && 'code' in cause) {
			switch ((cause as AdbError).code) {
				case 'serverUnavailable':
				case 'connectionFailed':
					return 'serverUnavailable';
				case 'timeout':
					return 'timedOut';
				case 'invalidResponse':
					return 'invalidResponse';
			}
		}
		return 'error';
	}

	function authority() {
		return {
			server: serverState.snapshot,
			serverReady: serverState.initialized,
			serverStale: serverState.stale,
			tracker: deviceState.snapshot,
			trackerReady: deviceState.ready,
			trackerStale: deviceState.stale
		};
	}

	function associationIsCurrent(association: PresentationAssociation): boolean {
		const current = authority();
		return (
			continuityIsCurrent(current, association.evidence) &&
			association.members.every((member) => {
				const matches = current.tracker.deviceContinuity.filter(
					(item) => item.serial === member.serial && item.transportId === member.transportId
				);
				return (
					member.continuityId !== null &&
					member.usability === 'usable' &&
					member.state === 'device' &&
					matches.length === 1 &&
					matches[0].continuityId === member.continuityId
				);
			})
		);
	}

	function refresh(notifyUser = false): Promise<void> {
		return requestSharedRefresh(notifyUser, true, null);
	}

	function refreshNearby(notifyUser = false): Promise<void> {
		return requestSharedRefresh(notifyUser, false, null);
	}

	function requestSharedRefresh(
		notifyUser: boolean,
		applicationOwned: boolean,
		candidateSignature: string | null
	): Promise<void> {
		if (inFlight) {
			if (inFlightGeneration !== generation) {
				const currentGeneration = generation;
				return inFlight.then(() => {
					if (currentGeneration !== generation) return;
					return requestSharedRefresh(notifyUser, applicationOwned, candidateSignature);
				});
			}
			if (applicationOwned) inFlightApplicationOwned = true;
			return inFlight;
		}
		return startRefresh(notifyUser, candidateSignature, applicationOwned);
	}

	function refreshAutomatic(candidateSignature: string | null): Promise<void> {
		if (candidateSignature === null) {
			queuedAutomaticSignature = null;
			return Promise.resolve();
		}
		observeAutomaticCandidate(candidateSignature);
		if (inFlight) {
			if (inFlightGeneration !== generation) {
				const currentGeneration = generation;
				const pending = inFlight;
				return pending.then(() =>
					currentGeneration === generation ? refreshAutomatic(candidateSignature) : undefined
				);
			}
			inFlightApplicationOwned = true;
			if (inFlightCandidateSignature === candidateSignature) {
				queuedAutomaticSignature = null;
				return inFlight;
			}
			queuedAutomaticSignature = candidateSignature;
			const currentGeneration = generation;
			const pending = inFlight;
			return pending.then(() => {
				if (currentGeneration !== generation || queuedAutomaticSignature !== candidateSignature) {
					return;
				}
				queuedAutomaticSignature = null;
				return refreshAutomatic(candidateSignature);
			});
		}
		if (lastCompletedCandidateSignature === candidateSignature) return Promise.resolve();
		return startRefresh(false, candidateSignature, true);
	}

	function observeAutomaticCandidate(
		candidateSignature: string | null
	): AutomaticAcquisitionSettlement {
		if (candidateSignature === acquisitionSettlement.signature) return acquisitionSettlement;
		const previousSignature = acquisitionSettlement.signature;
		const nextGeneration = ++acquisitionGeneration;
		if (candidateSignature === null) {
			acquisitionSettlement = {
				signature: null,
				state: 'notRequired',
				generation: nextGeneration,
				supersededSignature: previousSignature
			};
			queuedAutomaticSignature = null;
			return acquisitionSettlement;
		}
		if (lastCompletedCandidateSignature === candidateSignature) {
			acquisitionSettlement = {
				signature: candidateSignature,
				state: lastCompletedCandidateState,
				generation: nextGeneration,
				supersededSignature: previousSignature
			};
			return acquisitionSettlement;
		}
		acquisitionSettlement = {
			signature: candidateSignature,
			state: 'pending',
			generation: nextGeneration,
			supersededSignature: previousSignature
		};
		return acquisitionSettlement;
	}

	function settleAutomaticCandidate(
		candidateSignature: string | null,
		state: Exclude<AutomaticAcquisitionState, 'pending' | 'notRequired'>
	) {
		if (!candidateSignature) return;
		lastCompletedCandidateSignature = candidateSignature;
		lastCompletedCandidateState = state;
		if (
			acquisitionSettlement.signature !== candidateSignature ||
			acquisitionSettlement.state !== 'pending'
		) {
			return;
		}
		acquisitionSettlement = { ...acquisitionSettlement, state };
	}

	function startRefresh(
		notifyUser: boolean,
		candidateSignature: string | null,
		applicationOwned: boolean
	): Promise<void> {
		if (inFlight) return inFlight;
		const current = generation;
		const requestToken = {};
		const requestCandidateSignature =
			candidateSignature ?? presentationCandidateSignature(authority());
		let completionState: Exclude<AutomaticAcquisitionState, 'pending' | 'notRequired'> =
			'failedOrUnavailable';
		refreshing = true;
		error = null;
		transientError = false;
		const request = (async () => {
			try {
				const raw: unknown = await getAdbMdnsSnapshot();
				if (!isMdnsDiscoveryResponse(raw)) {
					const invalidResponse = new Error('Unexpected mDNS response shape') as Error & {
						code: string;
					};
					invalidResponse.code = 'invalidResponse';
					throw invalidResponse;
				}
				const next = raw;
				if (current !== generation) return;
				const currentAuthority = authority();
				presentationAssociations = reconcilePresentationAssociations(
					presentationAssociations,
					next,
					currentAuthority
				);
				completionState =
					next.snapshot.availability === 'available' ? 'settled' : 'failedOrUnavailable';
				snapshot = next.snapshot;
				correlations = next.correlations;
				status = next.snapshot.availability;
				stale = false;
				lastSuccessfulAt = Date.now();
				if (next.snapshot.availability === 'available') schedule(REFRESH_INTERVAL_MS);
				else if (next.snapshot.availability === 'indeterminate') schedule(FAILURE_BACKOFF_MS);
			} catch (cause) {
				if (current !== generation) return;
				status = statusFromError(cause);
				error = getAdbErrorMessage(cause);
				transientError = notifyUser;
				if (notifyUser) showAppToast('MDNS_REFRESH_FAILED', { reason: error });
				stale = snapshot !== null;
				if (active) schedule(FAILURE_BACKOFF_MS);
			} finally {
				if (current === generation) {
					settleAutomaticCandidate(requestCandidateSignature, completionState);
				}
				refreshing = false;
				if (inFlightToken === requestToken) {
					inFlight = null;
					inFlightToken = null;
					inFlightCandidateSignature = null;
					inFlightGeneration = -1;
					inFlightApplicationOwned = false;
				}
			}
		})();
		inFlight = request;
		inFlightToken = requestToken;
		inFlightCandidateSignature = requestCandidateSignature;
		inFlightGeneration = current;
		inFlightApplicationOwned = applicationOwned;
		return request;
	}

	function start() {
		if (active) return;
		active = true;
		if (snapshot) stale = true;
		void refreshNearby();
	}

	function stop() {
		active = false;
		if (inFlight && !inFlightApplicationOwned && inFlightGeneration === generation) {
			generation++;
		}
		clearTimer();
		if (snapshot) stale = true;
	}

	function correlationFor(serviceId: string): CorrelationResult | null {
		const matches = correlations.filter((item) => item.serviceId === serviceId);
		return matches.length === 1 ? matches[0].result : null;
	}

	function updateCorrelation(serviceId: string, result: CorrelationResult) {
		const matches = correlations.filter((item) => item.serviceId === serviceId);
		if (matches.length !== 1) return;
		correlations = correlations.map((item) =>
			item.serviceId === serviceId ? { ...item, result } : item
		);
	}

	function markStale() {
		if (snapshot) stale = true;
	}

	function dispose() {
		active = false;
		generation++;
		clearTimer();
		queuedAutomaticSignature = null;
		lastCompletedCandidateSignature = null;
		lastCompletedCandidateState = 'settled';
		acquisitionGeneration++;
		acquisitionSettlement = {
			signature: null,
			state: 'notRequired',
			generation: acquisitionGeneration,
			supersededSignature: acquisitionSettlement.signature
		};
		refreshing = false;
		presentationAssociations = [];
		correlations = [];
		if (snapshot) stale = true;
	}

	function reconcileCurrentContinuity() {
		const current = authority();
		presentationAssociations = presentationAssociations.filter(
			(association) => !associationContinuityWasInvalidated(association, current)
		);
	}

	return {
		get snapshot() {
			return snapshot;
		},
		get correlations() {
			return correlations;
		},
		get status() {
			return status;
		},
		get refreshing() {
			return refreshing;
		},
		get stale() {
			return stale;
		},
		get error() {
			return error;
		},
		get errorIsTransient() {
			return transientError;
		},
		get lastSuccessfulAt() {
			return lastSuccessfulAt;
		},
		get presentationAssociations() {
			return presentationAssociations.filter(associationIsCurrent);
		},
		get acquisitionSettlement() {
			return acquisitionSettlement;
		},
		start,
		stop,
		refresh,
		refreshNearby,
		refreshAutomatic,
		observeAutomaticCandidate,
		correlationFor,
		updateCorrelation,
		markStale,
		reconcileCurrentContinuity,
		dispose
	};
}

export const mdnsState = createMdnsState();
