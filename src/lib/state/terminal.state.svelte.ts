import { SvelteMap, SvelteSet } from 'svelte/reactivity';
import type {
	TerminalId,
	TerminalMetadataSnapshot,
	TerminalOutputEnvelope,
	TerminalSessionSnapshot
} from '#lib/types/terminal.types.ts';
import { TerminalOutputStore } from '#lib/state/terminalOutputStore.ts';
import {
	activateTerminalOutput,
	acknowledgeTerminalOutput,
	cancelTerminalExecution,
	closeTerminalSession,
	createDeviceTerminalSession,
	createAndroidShellTerminalSession,
	createGlobalTerminalSession,
	createTerminalOutputChannel,
	listTerminalSessions,
	listenToTerminalMetadata,
	openTerminalConsumer,
	releaseTerminalConsumer,
	renewTerminalConsumer,
	startTerminalExecution,
	createLocalTerminalSession,
	getLocalShellAvailability,
	writeTerminalInput,
	resizeTerminal
} from '#lib/utils/adb.utils.ts';
import {
	appendTerminalHistory,
	formatManagedCommandPrompt,
	formatTerminalCompletion,
	formatTerminalError,
	incrementDecimalString,
	isExecutionSettled,
	isNewerTerminalRevision,
	isTerminalMetadataSnapshot,
	isTerminalOutputEnvelope
} from '#lib/utils/terminal.utils.ts';
import type { UnlistenFn } from '@tauri-apps/api/event';
import {
	TerminalAutoSessionCoordinator,
	type AutoDeviceCandidate
} from '#lib/state/terminalAutoSessions.ts';
import type { AdbDevice, TrackerSnapshot } from '#lib/types/adb.types.ts';
import type { DeviceSelectionIdentity } from '#lib/state/devices.state.svelte.ts';
import type { DevicePresentation } from '#lib/utils/devicePresentation.ts';
import type { AutomaticAcquisitionSettlement } from '#lib/state/mdns.state.svelte.ts';
import { getDeviceConnectionLabel } from '#lib/utils/device.utils.ts';
import { isOpaqueContinuityId } from '#lib/utils/presentationCorrelation.ts';
import {
	waitForInteractiveRenderer,
	getInteractiveRenderer
} from '#lib/state/terminalInteractiveRegistry.ts';
import {
	INTERACTIVE_RENDERER_CALLBACK_TIMEOUT_MS,
	activateAfterRendererReady,
	writeThenAcknowledge
} from '#lib/state/terminalInteractive.policy.ts';

const RENEW_INTERVAL_MS = 5_000;
const ASSOCIATION_STARTUP_OBSERVATION_MS = 1_500;

interface ActiveStream {
	consumerId: string;
	sessionId: TerminalId;
	executionId: TerminalId;
	expectedSequence: string;
	channel: ReturnType<typeof createTerminalOutputChannel>;
	settled: boolean;
	interactive: boolean;
	processing: Promise<void>;
}

function isInteractiveSession(kind: TerminalSessionSnapshot['kind']): boolean {
	return kind === 'localInteractiveShell' || kind === 'interactiveAndroidShell';
}

function createTerminalState() {
	let initialized = $state(false);
	let initializing = $state(false);
	let available = $state(false);
	let consumerId = $state<string | null>(null);
	let leaseDeadline = 0;
	let renewalTimer: ReturnType<typeof setTimeout> | null = null;
	let unlisten: UnlistenFn | null = null;
	let snapshot = $state<TerminalMetadataSnapshot>({ revision: '0', sessions: [] });
	let selectedSessionId = $state<TerminalId | null>(null);
	let selectionEpoch = 0;
	let error = $state<string | null>(null);
	let outputRevision = $state(0);
	let disposed = false;
	let generation = 0;
	let initPromise: Promise<void> | null = null;
	let autoNotice = $state<string | null>(null);
	let autoDeviceCreationNotice = $state(false);
	let workspaceTarget = 'uninitialized';
	let workspaceView: string | null = null;
	let metadataReady = false;
	let latestCandidates: AutoDeviceCandidate[] = [];
	let allCurrentCandidates: AutoDeviceCandidate[] = [];
	let latestExplicitBinding: Pick<AutoDeviceCandidate, 'serial' | 'transportId'> | null = null;
	let latestAcquisitionSignature: string | null = null;
	let latestAcquisitionSettlement: AutomaticAcquisitionSettlement = {
		signature: null,
		state: 'notRequired',
		generation: 0,
		supersededSignature: null
	};
	let acquisitionWaitSignature: string | null = null;
	let acquisitionWaitExpiredSignature: string | null = null;
	let acquisitionWaitTimer: ReturnType<typeof setTimeout> | null = null;
	let outputFrame: number | ReturnType<typeof setTimeout> | null = null;
	const stores = new SvelteMap<TerminalId, TerminalOutputStore>();
	const histories = new SvelteMap<TerminalId, string[]>();
	const streams = new SvelteMap<TerminalId, ActiveStream>();
	const androidShellCreations = new SvelteSet<string>();
	const autoSessions = new TerminalAutoSessionCoordinator({
		createGlobal: createGlobalTerminalSession,
		createDevice: createDeviceTerminalSession,
		refresh: listTerminalSessions,
		onSnapshot: reconcile,
		onCreated: (id, target, createdAtSelectionEpoch) => {
			if (workspaceTarget === target && selectionEpoch === createdAtSelectionEpoch)
				selectedSessionId = id;
		},
		getSelectionEpoch: () => selectionEpoch,
		onNotice: (message) => (autoNotice = message),
		onDeviceCreationNotice: (visible) => (autoDeviceCreationNotice = visible)
	});

	function sessionStore(id: TerminalId): TerminalOutputStore | null {
		return stores.get(id) ?? null;
	}

	function isCurrentStream(stream: ActiveStream): boolean {
		return (
			!disposed &&
			!stream.settled &&
			consumerId === stream.consumerId &&
			streams.get(stream.executionId) === stream
		);
	}

	function provisionSessionStore(id: TerminalId): TerminalOutputStore {
		let store = stores.get(id);
		if (!store) {
			store = new TerminalOutputStore();
			stores.set(id, store);
		}
		return store;
	}

	function bumpOutputRevision() {
		if (outputFrame !== null) return;
		const flush = () => {
			outputFrame = null;
			outputRevision++;
		};
		if (typeof requestAnimationFrame === 'function') outputFrame = requestAnimationFrame(flush);
		else outputFrame = setTimeout(flush, 16);
	}

	function settleStream(
		executionId: TerminalId,
		sessionId: TerminalId,
		message?: TerminalOutputEnvelope['message']
	) {
		const stream = streams.get(executionId);
		if (!stream) return;
		stream.settled = true;
		stream.channel.onmessage = () => {};
		if (message?.kind === 'finished' && !stream.interactive) {
			const store = stores.get(sessionId);
			store?.finishExecution(executionId);
			store?.appendStatus(
				formatTerminalCompletion(
					message.outcome,
					message.cleanup,
					message.delivery,
					snapshot.sessions.find((session) => session.id === sessionId)?.deviceBinding?.status
				)
			);
			bumpOutputRevision();
		}
		streams.delete(executionId);
	}

	function reconcile(next: TerminalMetadataSnapshot) {
		if (!isTerminalMetadataSnapshot(next)) return;
		if (!isNewerTerminalRevision(snapshot.revision, next.revision)) return;
		// Create presentation stores before publishing metadata to Svelte rendering.
		for (const session of next.sessions) {
			if (!isInteractiveSession(session.kind)) provisionSessionStore(session.id);
		}
		snapshot = next;
		const live = new Set(next.sessions.map((session) => session.id));
		for (const session of next.sessions) {
			const execution = session.latestExecution;
			if (
				execution &&
				execution.cleanup !== 'running' &&
				execution.cleanup !== 'cancellationRequested' &&
				execution.cleanup !== 'unresolved' &&
				execution.delivery.state !== 'pending'
			) {
				const stream = streams.get(execution.id);
				if (stream) {
					stream.channel.onmessage = () => {};
					stream.settled = true;
					if (!stream.interactive) {
						stores.get(session.id)?.finishExecution(execution.id);
						stores
							.get(session.id)
							?.appendStatus(
								formatTerminalCompletion(
									execution.outcome,
									execution.cleanup,
									execution.delivery,
									session.deviceBinding?.status
								)
							);
					}
					streams.delete(execution.id);
					bumpOutputRevision();
				}
			}
		}
		for (const [executionId, stream] of streams) {
			const session = next.sessions.find((item) => item.id === stream.sessionId);
			if (session?.latestExecution?.id === executionId) continue;
			stream.channel.onmessage = () => {};
			stream.settled = true;
			if (!stream.interactive && session)
				stores.get(stream.sessionId)?.finishExecution(executionId);
			streams.delete(executionId);
			bumpOutputRevision();
		}
		for (const id of stores.keys()) {
			if (!live.has(id)) {
				stores.get(id)?.dispose();
				stores.delete(id);
				histories.delete(id);
			}
		}
		if (selectedSessionId && !live.has(selectedSessionId)) {
			selectedSessionId = next.sessions.at(-1)?.id ?? null;
		}
		if (metadataReady) void autoSessions.reconcile(next.sessions, undefined, workspaceTarget);
	}

	function renewLoop(token: number, id: string, leaseMs: number) {
		if (disposed || generation !== token || consumerId !== id) return;
		const delay = Math.max(1_000, Math.min(RENEW_INTERVAL_MS, Math.floor(leaseMs / 3)));
		renewalTimer = setTimeout(() => {
			renewalTimer = null;
			void (async () => {
				if (disposed || generation !== token || consumerId !== id) return;
				try {
					await renewTerminalConsumer(id);
					if (generation !== token || consumerId !== id || disposed) return;
					leaseDeadline = Date.now() + leaseMs;
					available = true;
					error = null;
					renewLoop(token, id, leaseMs);
				} catch (cause) {
					if (generation !== token || consumerId !== id || disposed) return;
					const message = formatTerminalError(cause);
					if (message.includes('expired')) {
						available = false;
						consumerId = null;
						error = message;
						return;
					}
					if (Date.now() >= leaseDeadline) {
						available = false;
						consumerId = null;
						error = 'Terminal consumer lease expired. Reconnect to continue.';
						return;
					}
					error = message;
					renewLoop(token, id, Math.max(1_000, leaseDeadline - Date.now()));
				}
			})();
		}, delay);
	}

	async function establishConsumer(token: number) {
		const lease = await openTerminalConsumer();
		if (
			typeof lease.consumerId !== 'string' ||
			lease.consumerId.length === 0 ||
			!Number.isSafeInteger(lease.leaseMs) ||
			lease.leaseMs < 1_000
		) {
			if (typeof lease.consumerId === 'string' && lease.consumerId.length > 0) {
				await releaseTerminalConsumer(lease.consumerId).catch(() => {});
			}
			throw new Error('The terminal consumer lease response was invalid.');
		}
		if (disposed || generation !== token) {
			await releaseTerminalConsumer(lease.consumerId).catch(() => {});
			return;
		}
		consumerId = lease.consumerId;
		leaseDeadline = Date.now() + lease.leaseMs;
		available = true;
		error = null;
		renewLoop(token, lease.consumerId, lease.leaseMs);
	}

	async function initialize() {
		if (disposed || initialized) return;
		if (initPromise) return initPromise;
		initializing = true;
		const token = generation;
		initPromise = (async () => {
			try {
				// Subscribe before snapshot so revision reconciliation can retain newer events.
				if (!unlisten) {
					const listener = await listenToTerminalMetadata((next) => {
						if (!disposed) reconcile(next);
					});
					if (disposed || generation !== token) {
						listener();
						return;
					}
					unlisten = listener;
				}
				const initial = await listTerminalSessions();
				if (disposed || generation !== token) return;
				reconcile(initial);
				metadataReady = true;
				await autoSessions.reconcile(
					snapshot.sessions,
					latestCandidates,
					workspaceTarget,
					latestExplicitBinding
				);
				await establishConsumer(token);
				if (disposed || generation !== token) return;
				initialized = true;
			} catch (cause) {
				if (generation === token && !disposed) error = formatTerminalError(cause);
			} finally {
				if (generation === token) initializing = false;
				initPromise = null;
			}
		})();
		return initPromise;
	}

	async function recoverConsumer() {
		if (disposed || initializing) return;
		initializing = true;
		const token = ++generation;
		if (renewalTimer) clearTimeout(renewalTimer);
		renewalTimer = null;
		for (const stream of streams.values()) {
			stream.channel.onmessage = () => {};
			stream.settled = true;
			const store = stores.get(stream.sessionId);
			store?.finishExecution(stream.executionId);
			store?.appendStatus(
				'Consumer changed; this output stream was detached and will not be replayed.'
			);
		}
		if (streams.size > 0) bumpOutputRevision();
		streams.clear();
		consumerId = null;
		available = false;
		try {
			await establishConsumer(token);
			autoSessions.retry();
			const next = await listTerminalSessions();
			if (generation === token && !disposed) {
				reconcile(next);
				metadataReady = true;
				await autoSessions.reconcile(
					snapshot.sessions,
					latestCandidates,
					workspaceTarget,
					latestExplicitBinding
				);
			}
			if (generation === token && !disposed) initialized = true;
		} catch (cause) {
			if (generation === token && !disposed) error = formatTerminalError(cause);
		} finally {
			if (generation === token) initializing = false;
		}
	}

	async function dispose() {
		if (disposed) return;
		disposed = true;
		const oldId = consumerId;
		consumerId = null;
		generation++;
		available = false;
		if (renewalTimer) clearTimeout(renewalTimer);
		renewalTimer = null;
		if (acquisitionWaitTimer) clearTimeout(acquisitionWaitTimer);
		acquisitionWaitTimer = null;
		acquisitionWaitSignature = null;
		acquisitionWaitExpiredSignature = null;
		unlisten?.();
		unlisten = null;
		for (const stream of streams.values()) {
			stream.channel.onmessage = () => {};
			void cancelTerminalExecution(stream.consumerId, stream.sessionId, stream.executionId).catch(
				() => {}
			);
		}
		streams.clear();
		for (const store of stores.values()) store.dispose();
		stores.clear();
		histories.clear();
		if (outputFrame !== null) {
			if (typeof cancelAnimationFrame === 'function' && typeof outputFrame === 'number')
				cancelAnimationFrame(outputFrame);
			else clearTimeout(outputFrame as ReturnType<typeof setTimeout>);
			outputFrame = null;
		}
		if (oldId) await releaseTerminalConsumer(oldId).catch(() => {});
	}

	async function createGlobalSession() {
		const id = await createGlobalTerminalSession();
		const next = await listTerminalSessions();
		reconcile(next);
		selectedSessionId = id;
		return id;
	}

	async function createDeviceSession(serial: string, transportId: number) {
		const id = await createDeviceTerminalSession(serial, transportId);
		const next = await listTerminalSessions();
		reconcile(next);
		selectedSessionId = id;
		return id;
	}

	async function createAndroidShellSession(serial: string, transportId: number) {
		if (!consumerId || !available) throw new Error('Terminal consumer is unavailable.');
		const key = `${serial}\u0000${transportId}`;
		const duplicate =
			androidShellCreations.has(key) ||
			snapshot.sessions.some(
				(item) =>
					item.kind === 'interactiveAndroidShell' &&
					item.deviceBinding?.serial === serial &&
					item.deviceBinding.transportId === transportId &&
					item.deviceBinding.status.state !== 'invalidated'
			);
		if (duplicate) throw new Error('An Android shell is already open for this exact transport.');
		androidShellCreations.add(key);
		const owner = consumerId;
		const token = generation;
		const selectionAtStart = selectionEpoch;
		const channel = createTerminalOutputChannel(() => {});
		let stream: ActiveStream | null = null;
		let subscription: Awaited<ReturnType<typeof createAndroidShellTerminalSession>> | null = null;
		try {
			subscription = await createAndroidShellTerminalSession(
				{ consumerId: owner, serial, transportId, rows: 24, columns: 80 },
				channel
			);
			if (
				token !== generation ||
				owner !== consumerId ||
				subscription.consumerId !== owner ||
				!/^[1-9]\d*$/.test(subscription.sessionId) ||
				!/^[1-9]\d*$/.test(subscription.executionId) ||
				!/^\d+$/.test(subscription.firstSequence)
			)
				throw new Error('The Android shell subscription did not match its consumer.');
			reconcile(await listTerminalSessions());
			const session = snapshot.sessions.find((item) => item.id === subscription!.sessionId);
			if (
				!session ||
				session.kind !== 'interactiveAndroidShell' ||
				session.deviceBinding?.serial !== serial ||
				session.deviceBinding.transportId !== transportId
			)
				throw new Error('The Android shell was not registered for the selected transport.');
			if (selectionEpoch === selectionAtStart) selectedSessionId = session.id;
			stream = {
				consumerId: owner,
				sessionId: subscription.sessionId,
				executionId: subscription.executionId,
				expectedSequence: subscription.firstSequence,
				channel,
				settled: false,
				interactive: true,
				processing: Promise.resolve()
			};
			streams.set(stream.executionId, stream);
			attachStreamChannel(stream, null);
			const renderer = await activateAfterRendererReady(
				() => waitForInteractiveRenderer(stream!.sessionId, 3_500),
				async () => {
					if (token !== generation || stream!.settled || consumerId !== owner)
						throw new Error('Terminal consumer changed during Android shell creation.');
					await activateTerminalOutput(owner, stream!.sessionId, stream!.executionId);
				}
			);
			if (selectionEpoch === selectionAtStart) selectedSessionId = stream.sessionId;
			renderer.focus();
			return stream.sessionId;
		} catch (cause) {
			channel.onmessage = () => {};
			if (stream) {
				stream.settled = true;
				streams.delete(stream.executionId);
			}
			const sessionId = stream?.sessionId ?? subscription?.sessionId;
			const executionId = stream?.executionId ?? subscription?.executionId;
			if (sessionId && executionId)
				await cancelTerminalExecution(owner, sessionId, executionId).catch(() => {});
			if (sessionId) await closeTerminalSession(owner, sessionId).catch(() => {});
			throw cause;
		} finally {
			androidShellCreations.delete(key);
		}
	}

	async function startExecution(
		sessionId: TerminalId,
		command: string,
		devicePromptIdentity?: string
	) {
		const session = snapshot.sessions.find((item) => item.id === sessionId);
		if (!session || !consumerId || !available) throw new Error('Terminal is unavailable');
		if (isInteractiveSession(session.kind)) {
			throw new Error('Interactive shell input is not available in the managed console.');
		}
		if (
			session.lifecycle !== 'idle' ||
			(session.latestExecution &&
				!isExecutionSettled(session.latestExecution.cleanup, session.latestExecution.delivery))
		) {
			throw new Error('This console is still finishing its previous execution.');
		}
		const store = provisionSessionStore(sessionId);
		store.appendPrompt(
			formatManagedCommandPrompt(
				command,
				session.kind === 'deviceAdbConsole'
					? (devicePromptIdentity ?? session.deviceBinding?.serial)
					: null
			)
		);
		const history = histories.get(sessionId) ?? [];
		histories.set(sessionId, appendTerminalHistory(history, command));
		bumpOutputRevision();
		if (new TextEncoder().encode(command).byteLength > 128) {
			throw new Error(JSON.stringify({ kind: 'invalidCommand', details: { kind: 'tooLong' } }));
		}
		const token = generation;
		let stream: ActiveStream | null = null;
		const channel = createTerminalOutputChannel((raw) => {
			if (
				!stream ||
				stream.settled ||
				streams.get(stream.executionId) !== stream ||
				token !== generation
			)
				return;
			stream.processing = stream.processing
				.then(() => consumeOutput(stream!, store, raw))
				.catch((cause) => failStream(stream!, formatTerminalError(cause)));
		});
		try {
			const subscription = await startTerminalExecution(
				{ consumerId, sessionId, command },
				channel
			);
			if (
				token !== generation ||
				subscription.consumerId !== consumerId ||
				subscription.sessionId !== sessionId ||
				!/^[1-9]\d*$/.test(subscription.executionId) ||
				subscription.firstSequence !== '0'
			) {
				channel.onmessage = () => {};
				throw new Error('The execution subscription did not match this terminal consumer.');
			}
			stream = {
				consumerId,
				sessionId,
				executionId: subscription.executionId,
				expectedSequence: subscription.firstSequence,
				channel,
				settled: false,
				interactive: false,
				processing: Promise.resolve()
			};
			streams.set(subscription.executionId, stream);
			await activateTerminalOutput(consumerId, sessionId, subscription.executionId);
			reconcile(await listTerminalSessions());
		} catch (cause) {
			channel.onmessage = () => {};
			if (stream) {
				stream.settled = true;
				streams.delete(stream.executionId);
				await cancelTerminalExecution(
					stream.consumerId,
					stream.sessionId,
					stream.executionId
				).catch(() => {});
			}
			throw cause;
		}
	}

	async function consumeOutput(
		stream: ActiveStream,
		store: TerminalOutputStore | null,
		raw: TerminalOutputEnvelope
	) {
		if (stream.settled || streams.get(stream.executionId) !== stream) return;
		if (
			!isTerminalOutputEnvelope(raw) ||
			raw.consumerId !== stream.consumerId ||
			raw.sessionId !== stream.sessionId ||
			raw.executionId !== stream.executionId ||
			raw.sequence !== stream.expectedSequence
		)
			throw new Error('The output stream returned an invalid or out-of-order message.');
		if (raw.message.kind === 'finished') {
			settleStream(stream.executionId, stream.sessionId, raw.message);
			return;
		}
		const session = snapshot.sessions.find((item) => item.id === stream.sessionId);
		if (stream.interactive) {
			if (raw.message.channel !== 'terminal' || !session || !isInteractiveSession(session.kind)) {
				throw new Error('The interactive output channel did not match its local session.');
			}
			const renderer = getInteractiveRenderer(stream.sessionId);
			if (!renderer) throw new Error('The interactive terminal renderer is unavailable.');
			const bytes = Uint8Array.from(raw.message.bytes);
			let timer: ReturnType<typeof setTimeout> | undefined;
			await writeThenAcknowledge(
				bytes,
				() =>
					Promise.race([
						renderer.write(bytes),
						new Promise<never>((_, reject) => {
							timer = setTimeout(
								() =>
									reject(
										new Error(
											'Terminal renderer processing stalled; execution cancellation was requested.'
										)
									),
								INTERACTIVE_RENDERER_CALLBACK_TIMEOUT_MS
							);
						})
					]).finally(() => {
						if (timer) clearTimeout(timer);
					}),
				() =>
					isCurrentStream(stream)
						? acknowledgeTerminalOutput({
								consumerId: stream.consumerId,
								sessionId: stream.sessionId,
								executionId: stream.executionId,
								sequence: raw.sequence
							})
						: Promise.resolve()
			);
		} else {
			if (raw.message.channel === 'terminal' || (session && isInteractiveSession(session.kind))) {
				throw new Error('An interactive output message was routed to a managed console.');
			}
			if (!store) throw new Error('The managed output store is unavailable.');
			const accepted = store.appendBytes(
				stream.executionId,
				raw.message.channel,
				Uint8Array.from(raw.message.bytes)
			);
			if (!accepted) throw new Error('Output could not be retained safely.');
			bumpOutputRevision();
		}
		if (stream.settled) return;
		stream.expectedSequence = incrementDecimalString(stream.expectedSequence);
		if (!stream.interactive) {
			await acknowledgeTerminalOutput({
				consumerId: stream.consumerId,
				sessionId: stream.sessionId,
				executionId: stream.executionId,
				sequence: raw.sequence
			});
		}
	}

	function attachStreamChannel(stream: ActiveStream, store: TerminalOutputStore | null) {
		stream.channel.onmessage = (raw) => {
			if (stream.settled || streams.get(stream.executionId) !== stream) return;
			stream.processing = stream.processing
				.then(() => consumeOutput(stream, store, raw))
				.catch((cause) => failStream(stream, formatTerminalError(cause)));
		};
	}

	function failStream(stream: ActiveStream, message: string) {
		if (stream.settled) return;
		stream.settled = true;
		stream.channel.onmessage = () => {};
		error = message;
		void cancelTerminalExecution(stream.consumerId, stream.sessionId, stream.executionId).catch(
			() => {}
		);
	}

	async function localShellAvailability() {
		return getLocalShellAvailability();
	}

	async function createLocalShellSession() {
		if (!consumerId || !available) throw new Error('Terminal consumer is unavailable.');
		const owner = consumerId;
		const token = generation;
		const selectionAtStart = selectionEpoch;
		const channel = createTerminalOutputChannel(() => {});
		let stream: ActiveStream | null = null;
		let subscription: Awaited<ReturnType<typeof createLocalTerminalSession>> | null = null;
		try {
			subscription = await createLocalTerminalSession(
				{ consumerId: owner, rows: 24, columns: 80 },
				channel
			);
			if (
				token !== generation ||
				owner !== consumerId ||
				subscription.consumerId !== owner ||
				!/^[1-9]\d*$/.test(subscription.sessionId) ||
				!/^[1-9]\d*$/.test(subscription.executionId) ||
				!/^\d+$/.test(subscription.firstSequence)
			)
				throw new Error('The local shell subscription did not match its consumer.');
			reconcile(await listTerminalSessions());
			const session = snapshot.sessions.find((item) => item.id === subscription!.sessionId);
			if (!session || session.kind !== 'localInteractiveShell')
				throw new Error('The local shell session was not registered in terminal metadata.');
			if (selectionEpoch === selectionAtStart) selectedSessionId = session.id;
			stream = {
				consumerId: owner,
				sessionId: subscription.sessionId,
				executionId: subscription.executionId,
				expectedSequence: subscription.firstSequence,
				channel,
				settled: false,
				interactive: true,
				processing: Promise.resolve()
			};
			streams.set(stream.executionId, stream);
			attachStreamChannel(stream, null);
			const renderer = await activateAfterRendererReady(
				() => waitForInteractiveRenderer(stream!.sessionId, 3_500),
				async () => {
					if (token !== generation || stream!.settled || consumerId !== owner)
						throw new Error('Terminal consumer changed during local shell creation.');
					await activateTerminalOutput(owner, stream!.sessionId, stream!.executionId);
				}
			);
			if (selectionEpoch === selectionAtStart) selectedSessionId = stream.sessionId;
			renderer.focus();
			return stream.sessionId;
		} catch (cause) {
			channel.onmessage = () => {};
			if (stream) {
				stream.settled = true;
				streams.delete(stream.executionId);
				await cancelTerminalExecution(owner, stream.sessionId, stream.executionId).catch(() => {});
				await closeTerminalSession(owner, stream.sessionId).catch(() => {});
			} else if (
				subscription &&
				/^\d+$/.test(subscription.sessionId) &&
				/^\d+$/.test(subscription.executionId)
			) {
				await cancelTerminalExecution(
					owner,
					subscription.sessionId,
					subscription.executionId
				).catch(() => {});
				await closeTerminalSession(owner, subscription.sessionId).catch(() => {});
			}
			throw cause;
		}
	}

	async function sendInteractiveInput(
		sessionId: TerminalId,
		executionId: TerminalId,
		bytes: Uint8Array
	) {
		const session = snapshot.sessions.find((item) => item.id === sessionId);
		if (
			!consumerId ||
			!available ||
			!session ||
			!isInteractiveSession(session.kind) ||
			session.latestExecution?.id !== executionId ||
			session.latestExecution.cleanup !== 'running'
		)
			throw new Error('The interactive shell is no longer accepting input.');
		return writeTerminalInput({
			consumerId,
			sessionId,
			executionId,
			bytes: Array.from(bytes)
		});
	}

	async function resizeInteractive(
		sessionId: TerminalId,
		executionId: TerminalId,
		rows: number,
		columns: number
	) {
		const session = snapshot.sessions.find((item) => item.id === sessionId);
		if (
			!consumerId ||
			!available ||
			!session ||
			!isInteractiveSession(session.kind) ||
			session.latestExecution?.id !== executionId ||
			session.latestExecution.cleanup !== 'running'
		)
			throw new Error('The interactive shell can no longer be resized.');
		return resizeTerminal({ consumerId, sessionId, executionId, rows, columns });
	}

	async function cancelExecution(session: TerminalSessionSnapshot) {
		const execution = session.latestExecution;
		if (!consumerId || !execution) return;
		await cancelTerminalExecution(consumerId, session.id, execution.id);
		reconcile(await listTerminalSessions());
	}

	async function closeSession(session: TerminalSessionSnapshot) {
		if (!consumerId) throw new Error('Reconnect the terminal consumer before closing sessions.');
		autoSessions.manuallyClosed(session);
		try {
			const result = await closeTerminalSession(consumerId, session.id);
			if (result === 'cleanupUnresolved') {
				autoSessions.undoManualClose(session);
				return result;
			}
			reconcile(await listTerminalSessions());
			return result;
		} catch (cause) {
			autoSessions.undoManualClose(session);
			throw cause;
		}
	}

	function selectSession(id: TerminalId) {
		if (snapshot.sessions.some((session) => session.id === id)) {
			selectionEpoch++;
			selectedSessionId = id;
		}
	}

	function currentDeviceCandidates(
		devices: TrackerSnapshot,
		entries: readonly DevicePresentation[],
		authoritativeReady: boolean
	): AutoDeviceCandidate[] {
		if (!authoritativeReady || !devices.initialized || devices.status !== 'running') return [];
		const candidates: AutoDeviceCandidate[] = [];
		for (const entry of entries) {
			const members = entry.kind === 'group' ? entry.members : [entry.member];
			for (const member of members) {
				const device: AdbDevice = member.device;
				if (
					device.state !== 'device' ||
					device.transportId === null ||
					device.transportId <= 0 ||
					device.serial.length === 0 ||
					!member.continuityId ||
					!isOpaqueContinuityId(member.continuityId) ||
					devices.devices.filter((candidate) => candidate.serial === device.serial).length !== 1 ||
					devices.devices.filter((candidate) => candidate.transportId === device.transportId)
						.length !== 1
				) {
					continue;
				}
				const continuity = devices.deviceContinuity.filter(
					(item) => item.serial === device.serial && item.transportId === device.transportId
				);
				if (continuity.length !== 1 || continuity[0].continuityId !== member.continuityId) continue;
				const connectionLabel = getDeviceConnectionLabel(device);
				candidates.push({
					serial: device.serial,
					transportId: device.transportId,
					entryKey: entry.key,
					groupKey: entry.kind === 'group' ? entry.key : null,
					continuityId: member.continuityId,
					connectionLabel,
					correlatable: connectionLabel === 'TCP/IP' || connectionLabel === 'Wireless TLS'
				});
			}
		}
		return candidates;
	}

	function clearAcquisitionWait() {
		if (acquisitionWaitTimer) clearTimeout(acquisitionWaitTimer);
		acquisitionWaitTimer = null;
		acquisitionWaitSignature = null;
	}

	function candidatesAllowedDuringAcquisition(): AutoDeviceCandidate[] {
		const signature = latestAcquisitionSignature;
		const pending =
			signature !== null &&
			latestAcquisitionSettlement.signature === signature &&
			latestAcquisitionSettlement.state === 'pending';
		if (!pending) {
			clearAcquisitionWait();
			return allCurrentCandidates;
		}
		if (acquisitionWaitExpiredSignature === signature) return allCurrentCandidates;
		if (acquisitionWaitSignature !== signature) {
			clearAcquisitionWait();
			acquisitionWaitSignature = signature;
			acquisitionWaitTimer = setTimeout(() => {
				acquisitionWaitTimer = null;
				if (acquisitionWaitSignature !== signature) return;
				acquisitionWaitExpiredSignature = signature;
				latestCandidates = allCurrentCandidates;
				if (metadataReady) {
					void autoSessions.reconcile(
						snapshot.sessions,
						latestCandidates,
						workspaceTarget,
						latestExplicitBinding
					);
				}
			}, ASSOCIATION_STARTUP_OBSERVATION_MS);
		}
		return allCurrentCandidates.filter(
			(candidate) =>
				!candidate.correlatable ||
				(candidate.serial === latestExplicitBinding?.serial &&
					candidate.transportId === latestExplicitBinding.transportId)
		);
	}

	function updateAutomaticSessions(
		devices: TrackerSnapshot,
		authoritativeReady: boolean,
		entries: readonly DevicePresentation[] = [],
		acquisitionSignature: string | null = null,
		settlement: AutomaticAcquisitionSettlement = latestAcquisitionSettlement,
		selectedIdentity: DeviceSelectionIdentity | null = null,
		activeView = 'devices'
	) {
		allCurrentCandidates = currentDeviceCandidates(devices, entries, authoritativeReady);
		latestAcquisitionSignature = acquisitionSignature;
		latestAcquisitionSettlement = settlement;
		latestExplicitBinding =
			activeView === 'devices' &&
			selectedIdentity &&
			!allCurrentCandidates.every(
				(candidate) =>
					candidate.serial !== selectedIdentity.serial ||
					candidate.transportId !== selectedIdentity.transportId ||
					candidate.continuityId !== selectedIdentity.continuityId
			)
				? { serial: selectedIdentity.serial, transportId: selectedIdentity.transportId! }
				: null;
		latestCandidates = candidatesAllowedDuringAcquisition();
		if (metadataReady)
			void autoSessions.reconcile(
				snapshot.sessions,
				latestCandidates,
				workspaceTarget,
				latestExplicitBinding
			);
	}

	async function openDeviceTransport(serial: string, transportId: number) {
		const candidate = allCurrentCandidates.find(
			(item) => item.serial === serial && item.transportId === transportId
		);
		if (!candidate) throw new Error('Select a currently available device transport.');
		const target = `device:${serial}:${transportId}`;
		const id = await autoSessions.ensureExplicitDevice(candidate, target);
		if (!id) throw new Error('The terminal for this transport could not be created.');
		if (id) selectSession(id);
		return id;
	}

	function syncWorkspaceSelection(view: string, serial: string | null, transportId: number | null) {
		const target =
			view === 'devices' && serial && transportId !== null
				? `device:${serial}:${transportId}`
				: 'global';
		const viewChanged = workspaceView !== view;
		if (workspaceTarget === target && !viewChanged) return;
		if (selectedSessionId !== null) selectionEpoch++;
		workspaceView = view;
		workspaceTarget = target;
		const session =
			target === 'global'
				? autoSessions.defaultGlobalSession(snapshot.sessions)
				: autoSessions.deviceSession(snapshot.sessions, serial!, transportId!);
		if (session) selectedSessionId = session.id;
		const explicitBinding = target.startsWith('device:')
			? latestExplicitBinding?.serial === serial &&
				latestExplicitBinding.transportId === transportId
				? latestExplicitBinding
				: allCurrentCandidates.some(
							(candidate) => candidate.serial === serial && candidate.transportId === transportId
					  )
					? { serial: serial!, transportId: transportId! }
					: null
			: null;
		void autoSessions.reconcile(snapshot.sessions, latestCandidates, target, explicitBinding);
	}

	function clearOutput(id: TerminalId) {
		stores.get(id)?.clear();
		bumpOutputRevision();
	}

	function getHistory(id: TerminalId): readonly string[] {
		return histories.get(id) ?? [];
	}

	return {
		get initialized() {
			return initialized;
		},
		get initializing() {
			return initializing;
		},
		get available() {
			return available;
		},
		get consumerId() {
			return consumerId;
		},
		get sessions() {
			return snapshot.sessions;
		},
		get revision() {
			return snapshot.revision;
		},
		get selectedSessionId() {
			return selectedSessionId;
		},
		get selectedSession() {
			return snapshot.sessions.find((session) => session.id === selectedSessionId) ?? null;
		},
		get error() {
			return error;
		},
		get autoNotice() {
			return autoNotice;
		},
		get autoDeviceCreationNotice() {
			return autoDeviceCreationNotice;
		},
		get outputRevision() {
			return outputRevision;
		},
		get streams() {
			return streams;
		},
		initialize,
		recoverConsumer,
		dispose,
		createGlobalSession,
		createDeviceSession,
		localShellAvailability,
		createLocalShellSession,
		createAndroidShellSession,
		sendInteractiveInput,
		resizeInteractive,
		startExecution,
		cancelExecution,
		closeSession,
		selectSession,
		updateAutomaticSessions,
		openDeviceTransport,
		syncWorkspaceSelection,
		clearOutput,
		getOutputStore: sessionStore,
		getHistory,
		appendStatus(id: TerminalId, text: string) {
			provisionSessionStore(id).appendStatus(text);
			bumpOutputRevision();
		}
	};
}

export const terminalState = createTerminalState();
