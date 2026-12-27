import type { TerminalId, TerminalSessionSnapshot } from '#lib/types/terminal.types.ts';

export interface AutoDeviceCandidate {
	serial: string;
	transportId: number;
	entryKey?: string;
	groupKey?: string | null;
	continuityId?: string | null;
	connectionLabel?: string;
	correlatable?: boolean;
}

interface AutoSessionServices {
	createGlobal: () => Promise<TerminalId>;
	createDevice: (serial: string, transportId: number) => Promise<TerminalId>;
	refresh: () => Promise<{ revision: string; sessions: TerminalSessionSnapshot[] }>;
	onSnapshot: (snapshot: { revision: string; sessions: TerminalSessionSnapshot[] }) => void;
	onCreated: (id: TerminalId, workspaceTarget: string, selectionEpoch: number) => void;
	getSelectionEpoch?: () => number;
	onNotice: (message: string | null) => void;
	onDeviceCreationNotice: (visible: boolean) => void;
}

const SESSION_LIMIT = 16;

/** Coordinates designated sessions; metadata remains the sole session authority. */
export class TerminalAutoSessionCoordinator {
	private readonly pending = new Map<string, Promise<void>>();
	private readonly designated = new Map<TerminalId, string>();
	private readonly suppressedDevices = new Set<string>();
	private readonly failedDevices = new Set<string>();
	private readonly candidateEpochs = new Map<string, number>();
	private nextCandidateEpoch = 0;
	private candidates: AutoDeviceCandidate[] = [];
	private defaultSuppressed = false;
	private defaultFailed = false;
	private defaultId: TerminalId | null = null;
	private capacityBlockedAt: number | null = null;
	private capacityNoticeVisible = false;
	private lastSessions: TerminalSessionSnapshot[] = [];
	private lastTarget = 'global';
	private readonly services: AutoSessionServices;

	constructor(services: AutoSessionServices) {
		this.services = services;
	}

	async reconcile(
		sessions: TerminalSessionSnapshot[],
		candidates?: readonly AutoDeviceCandidate[],
		workspaceTarget = this.lastTarget,
		explicitBinding: Pick<AutoDeviceCandidate, 'serial' | 'transportId'> | null = null
	): Promise<void> {
		this.lastSessions = sessions;
		this.lastTarget = workspaceTarget;
		if (candidates !== undefined) {
			const previous = new Set(this.candidates.map(bindingKey));
			this.candidates = [...candidates];
			const active = new Set(this.candidates.map(bindingKey));
			for (const key of active)
				if (!previous.has(key)) this.candidateEpochs.set(key, ++this.nextCandidateEpoch);
			for (const key of previous) {
				if (!active.has(key)) {
					if (this.pending.has(key)) this.candidateEpochs.set(key, ++this.nextCandidateEpoch);
					else this.candidateEpochs.delete(key);
				}
			}
			for (const key of this.suppressedDevices)
				if (!active.has(key)) this.suppressedDevices.delete(key);
			for (const key of this.failedDevices) if (!active.has(key)) this.failedDevices.delete(key);
			this.publishDeviceCreationNotice();
		}
		if (this.capacityBlockedAt !== null && sessions.length < this.capacityBlockedAt) {
			this.capacityBlockedAt = null;
			if (this.capacityNoticeVisible) this.services.onNotice(null);
			this.capacityNoticeVisible = false;
		}

		const existingDefault = sessions
			.filter((session) => session.kind === 'globalAdbConsole' && session.lifecycle !== 'closing')
			.sort((a, b) => compareDecimal(a.id, b.id))[0];
		if (existingDefault) this.defaultId = existingDefault.id;
		else if (this.defaultId && !sessions.some((session) => session.id === this.defaultId))
			this.defaultId = null;

		const tasks: Promise<void>[] = [];
		if (!this.defaultSuppressed && !this.defaultFailed && !existingDefault && !this.defaultId)
			tasks.push(this.ensureGlobal());

		const automaticTargets = this.chooseAutomaticTargets(sessions, explicitBinding);
		for (const candidate of automaticTargets) {
			const key = bindingKey(candidate);
			if (this.suppressedDevices.has(key)) continue;
			const reusable = sessions.find(
				(session) =>
					session.deviceBinding?.serial === candidate.serial &&
					session.deviceBinding.transportId === candidate.transportId &&
					session.deviceBinding.status.state !== 'invalidated'
			);
			if (reusable) {
				this.designated.set(reusable.id, key);
				if (this.failedDevices.delete(key)) this.publishDeviceCreationNotice();
			}
			if (reusable || this.pending.has(key)) continue;
			if (this.failedDevices.has(key)) continue;
			tasks.push(this.ensureDevice(candidate, key));
		}
		await Promise.all(tasks);
	}

	private chooseAutomaticTargets(
		sessions: TerminalSessionSnapshot[],
		explicitBinding: Pick<AutoDeviceCandidate, 'serial' | 'transportId'> | null
	): AutoDeviceCandidate[] {
		const targets = this.candidates.filter((candidate) => !candidate.groupKey);
		const groups = new Map<string, AutoDeviceCandidate[]>();
		for (const candidate of this.candidates) {
			if (!candidate.groupKey) continue;
			const group = groups.get(candidate.groupKey) ?? [];
			group.push(candidate);
			groups.set(candidate.groupKey, group);
		}
		for (const members of groups.values()) {
			const explicitlySelected = explicitBinding
				? members.find(
						(member) =>
							member.serial === explicitBinding.serial &&
							member.transportId === explicitBinding.transportId
					)
				: undefined;
			if (explicitlySelected) {
				targets.push(explicitlySelected);
				continue;
			}
			if (members.some((member) => this.suppressedDevices.has(bindingKey(member)))) continue;
			const existing = members.filter((candidate) =>
				sessions.some(
					(session) =>
						session.deviceBinding?.serial === candidate.serial &&
						session.deviceBinding.transportId === candidate.transportId &&
						session.deviceBinding.status.state !== 'invalidated'
				)
			);
			if (existing.length) {
				for (const candidate of existing) {
					const session = sessions.find(
						(item) =>
							item.deviceBinding?.serial === candidate.serial &&
							item.deviceBinding.transportId === candidate.transportId &&
							item.deviceBinding.status.state !== 'invalidated'
					);
					if (session) this.designated.set(session.id, bindingKey(candidate));
				}
				continue;
			}
			const preferred = [...members].sort((left, right) => {
				const leftTls = left.connectionLabel === 'Wireless TLS' ? 0 : 1;
				const rightTls = right.connectionLabel === 'Wireless TLS' ? 0 : 1;
				return (
					leftTls - rightTls ||
					left.serial.localeCompare(right.serial) ||
					left.transportId - right.transportId
				);
			})[0];
			if (preferred) targets.push(preferred);
		}
		return targets;
	}

	async ensureExplicitDevice(
		candidate: AutoDeviceCandidate,
		workspaceTarget: string
	): Promise<TerminalId | null> {
		const key = bindingKey(candidate);
		const existing = this.lastSessions.find(
			(session) =>
				session.deviceBinding?.serial === candidate.serial &&
				session.deviceBinding.transportId === candidate.transportId &&
				session.deviceBinding.status.state !== 'invalidated'
		);
		if (existing) {
			this.services.onCreated(
				existing.id,
				workspaceTarget,
				this.services.getSelectionEpoch?.() ?? 0
			);
			return existing.id;
		}
		this.suppressedDevices.delete(key);
		this.failedDevices.delete(key);
		const pending = this.pending.get(key);
		if (pending) await pending;
		else await this.ensureDevice(candidate, key);
		const session = this.lastSessions.find(
			(item) =>
				item.deviceBinding?.serial === candidate.serial &&
				item.deviceBinding.transportId === candidate.transportId &&
				item.deviceBinding.status.state !== 'invalidated'
		);
		if (session)
			this.services.onCreated(
				session.id,
				workspaceTarget,
				this.services.getSelectionEpoch?.() ?? 0
			);
		return session?.id ?? null;
	}

	defaultGlobalSession(sessions: TerminalSessionSnapshot[]): TerminalSessionSnapshot | null {
		if (this.defaultId) return sessions.find((session) => session.id === this.defaultId) ?? null;
		return (
			sessions.find(
				(session) => session.kind === 'globalAdbConsole' && session.lifecycle !== 'closing'
			) ?? null
		);
	}

	deviceSession(
		sessions: TerminalSessionSnapshot[],
		serial: string,
		transportId: number
	): TerminalSessionSnapshot | null {
		return (
			sessions.find(
				(session) =>
					session.deviceBinding?.serial === serial &&
					session.deviceBinding.transportId === transportId &&
					session.deviceBinding.status.state !== 'invalidated'
			) ?? null
		);
	}

	manuallyClosed(session: TerminalSessionSnapshot): void {
		if (session.id === this.defaultId) {
			this.defaultSuppressed = true;
			this.defaultId = null;
		}
		const key = this.designated.get(session.id);
		if (key && this.candidates.some((candidate) => bindingKey(candidate) === key)) {
			this.suppressedDevices.add(key);
		}
	}

	retry(): void {
		this.defaultFailed = false;
		this.capacityBlockedAt = null;
		this.failedDevices.clear();
		this.publishDeviceCreationNotice();
	}

	undoManualClose(session: TerminalSessionSnapshot): void {
		if (this.defaultSuppressed && session.kind === 'globalAdbConsole') {
			this.defaultSuppressed = false;
			this.defaultId = session.id;
		}
		const key = this.designated.get(session.id);
		if (key) this.suppressedDevices.delete(key);
	}

	private async ensureGlobal(): Promise<void> {
		if (this.pending.has('global')) return this.pending.get('global')!;
		if (this.lastSessions.length + this.pending.size >= SESSION_LIMIT) {
			this.blockForCapacity(SESSION_LIMIT);
			return;
		}
		const task = (async () => {
			const selectionEpoch = this.services.getSelectionEpoch?.() ?? 0;
			try {
				const id = await this.services.createGlobal();
				this.defaultId = id;
				await this.refreshAndPublish();
				if (this.lastTarget === 'global' && this.lastSessions.some((session) => session.id === id))
					this.services.onCreated(id, 'global', selectionEpoch);
				if (!this.capacityNoticeVisible) this.services.onNotice(null);
			} catch (error) {
				if (isCapacityError(error)) this.blockForCapacity(SESSION_LIMIT);
				else {
					this.defaultFailed = true;
					this.services.onNotice(
						'The default Global ADB console could not be created. You can retry by creating a console manually.'
					);
				}
			}
		})();
		this.pending.set('global', task);
		try {
			await task;
		} finally {
			this.pending.delete('global');
		}
	}

	private async ensureDevice(candidate: AutoDeviceCandidate, key: string): Promise<void> {
		if (this.lastSessions.length + this.pending.size >= SESSION_LIMIT) {
			this.blockForCapacity(SESSION_LIMIT);
			return;
		}
		const candidateEpoch = this.candidateEpochs.get(key);
		const task = (async () => {
			const selectionEpoch = this.services.getSelectionEpoch?.() ?? 0;
			let creationSucceeded = false;
			try {
				const id = await this.services.createDevice(candidate.serial, candidate.transportId);
				creationSucceeded = true;
				this.failedDevices.delete(key);
				this.publishDeviceCreationNotice();
				this.designated.set(id, key);
				await this.refreshAndPublish();
				const target = `device:${candidate.serial}:${candidate.transportId}`;
				const created = this.lastSessions.find((session) => session.id === id);
				if (
					this.lastTarget === target &&
					this.candidates.some((item) => bindingKey(item) === key) &&
					created?.deviceBinding?.status.state !== 'invalidated'
				)
					this.services.onCreated(id, target, selectionEpoch);
				if (!this.capacityNoticeVisible) this.services.onNotice(null);
			} catch (error) {
				if (isCapacityError(error)) this.blockForCapacity(SESSION_LIMIT);
				else if (
					!creationSucceeded &&
					this.candidateEpochs.get(key) === candidateEpoch &&
					this.candidates.some((item) => bindingKey(item) === key)
				) {
					this.failedDevices.add(key);
					this.publishDeviceCreationNotice();
				}
			}
		})();
		this.pending.set(key, task);
		try {
			await task;
		} finally {
			this.pending.delete(key);
			if (!this.candidates.some((item) => bindingKey(item) === key))
				this.candidateEpochs.delete(key);
		}
	}

	private publishDeviceCreationNotice(): void {
		this.services.onDeviceCreationNotice(
			this.candidates.some((candidate) => this.failedDevices.has(bindingKey(candidate)))
		);
	}

	private async refreshAndPublish(): Promise<void> {
		const snapshot = await this.services.refresh();
		this.lastSessions = snapshot.sessions;
		this.services.onSnapshot(snapshot);
	}

	private blockForCapacity(count: number): void {
		if (this.capacityBlockedAt === count) return;
		this.capacityBlockedAt = count;
		this.capacityNoticeVisible = true;
		this.services.onNotice(
			'Terminal session capacity (16) is full. Close a session to enable automatic terminals.'
		);
	}
}

function bindingKey(binding: AutoDeviceCandidate): string {
	return `${binding.serial}\u0000${binding.transportId}`;
}

function compareDecimal(left: string, right: string): number {
	const a = left.replace(/^0+/, '') || '0';
	const b = right.replace(/^0+/, '') || '0';
	return a.length === b.length ? a.localeCompare(b) : a.length - b.length;
}

function isCapacityError(error: unknown): boolean {
	if (typeof error === 'object' && error !== null) {
		const value = error as Record<string, unknown>;
		if (value.kind === 'sessionLimit') return true;
		return Object.values(value).some((item) => isCapacityError(item));
	}
	return (
		String(error).toLowerCase().includes('sessionlimit') ||
		String(error).toLowerCase().includes('session limit')
	);
}
