import assert from 'node:assert/strict';
import { TerminalAutoSessionCoordinator } from '../src/lib/state/terminalAutoSessions.ts';
import type { TerminalId, TerminalSessionSnapshot } from '../src/lib/types/terminal.types.ts';

function globalSession(id: string): TerminalSessionSnapshot {
	return {
		id,
		kind: 'globalAdbConsole',
		lifecycle: 'idle',
		latestExecution: null,
		deviceBinding: null
	};
}

function deviceSession(id: string, serial: string, transportId: number): TerminalSessionSnapshot {
	return {
		id,
		kind: 'deviceAdbConsole',
		lifecycle: 'idle',
		latestExecution: null,
		deviceBinding: { serial, transportId, status: { state: 'valid' } }
	};
}

function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (reason?: unknown) => void;
	const promise = new Promise<T>((done, fail) => {
		resolve = done;
		reject = fail;
	});
	return { promise, resolve, reject };
}

async function main() {
	let serial = 1;
	let sessions: TerminalSessionSnapshot[] = [];
	let globalCreates = 0;
	let deviceCreates = 0;
	let noticeCount = 0;
	let deviceWarning = false;
	const selected: Array<{ id: string; target: string }> = [];
	let pendingGlobal: ReturnType<typeof deferred<TerminalId>> | null = null;
	const pendingDevices = new Map<string, ReturnType<typeof deferred<TerminalId>>>();
	const manager = new TerminalAutoSessionCoordinator({
		createGlobal: async () => {
			globalCreates++;
			if (pendingGlobal) return pendingGlobal.promise;
			const id = String(serial++);
			sessions = [...sessions, globalSession(id)];
			return id;
		},
		createDevice: async (deviceSerial, transportId) => {
			deviceCreates++;
			const key = `${deviceSerial}:${transportId}`;
			const pending = pendingDevices.get(key);
			if (pending) return pending.promise;
			const id = String(serial++);
			sessions = [...sessions, deviceSession(id, deviceSerial, transportId)];
			return id;
		},
		refresh: () => Promise.resolve({ revision: String(serial++), sessions }),
		onSnapshot: (next) => (sessions = next.sessions),
		onCreated: (id, target) => selected.push({ id, target }),
		onNotice: (message) => {
			if (message) noticeCount++;
		},
		onDeviceCreationNotice: (visible) => (deviceWarning = visible)
	});

	// Concurrent initialization and metadata events reserve only one default global session.
	pendingGlobal = deferred<TerminalId>();
	const initialA = manager.reconcile([], undefined, 'global');
	const initialB = manager.reconcile([], undefined, 'global');
	assert.equal(globalCreates, 1);
	// A metadata event can reveal the newly created ID before the command response arrives.
	sessions = [globalSession('10')];
	await manager.reconcile(sessions, undefined, 'global');
	pendingGlobal.resolve('10');
	await Promise.all([initialA, initialB]);
	assert.equal(globalCreates, 1);
	assert.deepEqual(manager.defaultGlobalSession(sessions)?.id, '10');

	// Two eligible devices each get a session; repeated state snapshots are idempotent.
	const devices = [
		{ serial: 'alpha', transportId: 21 },
		{ serial: 'beta', transportId: 22 }
	];
	await manager.reconcile(sessions, devices, 'global');
	const countAfterCreate = deviceCreates;
	await manager.reconcile(sessions, devices, 'global');
	assert.equal(deviceCreates, countAfterCreate);
	assert.equal(sessions.filter((item) => item.kind === 'deviceAdbConsole').length, 2);
	assert.equal(deviceWarning, false);

	// A device disappearing while its request is pending cannot steal later workspace selection.
	const pending = deferred<TerminalId>();
	pendingDevices.set('gamma:23', pending);
	const createGamma = manager.reconcile(
		sessions,
		[...devices, { serial: 'gamma', transportId: 23 }],
		'device:gamma:23'
	);
	await manager.reconcile(sessions, devices, 'global');
	pending.resolve('30');
	sessions = [...sessions, deviceSession('30', 'gamma', 23)];
	await createGamma;
	assert.equal(
		selected.some((item) => item.id === '30'),
		false
	);

	// A new transport is a new immutable binding and receives a new session.
	await manager.reconcile(sessions, [...devices, { serial: 'gamma', transportId: 24 }], 'global');
	assert.ok(
		sessions.some(
			(item) => item.deviceBinding?.serial === 'gamma' && item.deviceBinding.transportId === 24
		)
	);

	// Designated manual closure suppresses recreation until the binding leaves eligibility.
	const alpha = sessions.find((item) => item.deviceBinding?.serial === 'alpha')!;
	manager.manuallyClosed(alpha);
	sessions = sessions.filter((item) => item.id !== alpha.id);
	const beforeSuppressed = deviceCreates;
	await manager.reconcile(sessions, devices, 'global');
	assert.equal(deviceCreates, beforeSuppressed);
	await manager.reconcile(
		sessions,
		devices.filter((item) => item.serial !== 'alpha'),
		'global'
	);
	await manager.reconcile(sessions, devices, 'global');
	assert.equal(deviceCreates, beforeSuppressed + 1);

	// Existing sessions are reused, while additional manual global sessions remain untouched.
	sessions = [...sessions, globalSession('5')];
	await manager.reconcile(sessions, devices, 'global');
	assert.equal(manager.defaultGlobalSession(sessions)?.id, '5');
	assert.equal(sessions.filter((item) => item.kind === 'globalAdbConsole').length, 2);
	const defaultSession = manager.defaultGlobalSession(sessions)!;
	manager.manuallyClosed(defaultSession);
	sessions = sessions.filter((item) => item.id !== defaultSession.id);
	const beforeCloseSuppression = globalCreates;
	await manager.reconcile(sessions, devices, 'global');
	assert.equal(globalCreates, beforeCloseSuppression);

	// Capacity exhaustion is visible once and does not issue repeated creation attempts.
	const full = Array.from({ length: 16 }, (_, index) => globalSession(String(index + 1)));
	const beforeFull = globalCreates;
	const noticesBeforeFull = noticeCount;
	await manager.reconcile(full, [{ serial: 'over-limit', transportId: 99 }], 'global');
	await manager.reconcile(full, [{ serial: 'over-limit', transportId: 99 }], 'global');
	assert.equal(globalCreates, beforeFull);
	assert.equal(noticeCount, noticesBeforeFull + 1);
	const recoveredCapacity = full.slice(1);
	await manager.reconcile(recoveredCapacity, [{ serial: 'over-limit', transportId: 99 }], 'global');
	assert.ok(sessions.some((item) => item.deviceBinding?.serial === 'over-limit'));

	// Failures are bound to currently eligible device identities and disappear on disconnect.
	const failure = new TerminalAutoSessionCoordinator({
		createGlobal: () => Promise.resolve('70'),
		createDevice: () => Promise.reject(new Error('synthetic create failure')),
		refresh: () => Promise.resolve({ revision: '1', sessions: [] }),
		onSnapshot: () => {},
		onCreated: () => {},
		onNotice: () => {},
		onDeviceCreationNotice: (visible) => (deviceWarning = visible)
	});
	await failure.reconcile([], [{ serial: 'lost-device', transportId: 71 }], 'global');
	assert.equal(deviceWarning, true, 'relevant failure is visible');
	await failure.reconcile(
		[deviceSession('72', 'lost-device', 71)],
		[{ serial: 'lost-device', transportId: 71 }],
		'global'
	);
	assert.equal(deviceWarning, false, 'a subsequently available session clears the failure warning');
	await failure.reconcile([], [], 'global');
	assert.equal(deviceWarning, false, 'disconnect clears obsolete warning');

	// A late rejection after the binding disappears cannot recreate the warning.
	// Reject the deferred creation and ensure its late result is handled by the coordinator.
	const failed = deferred<TerminalId>();
	const lateReject = new TerminalAutoSessionCoordinator({
		createGlobal: () => Promise.resolve('82'),
		createDevice: () => failed.promise,
		refresh: () => Promise.resolve({ revision: '1', sessions: [] }),
		onSnapshot: () => {},
		onCreated: () => {},
		onNotice: () => {},
		onDeviceCreationNotice: (visible) => (deviceWarning = visible)
	});
	const pendingLateReject = lateReject.reconcile([], [{ serial: 'gone', transportId: 83 }]);
	await lateReject.reconcile([], []);
	await lateReject.reconcile([], [{ serial: 'gone', transportId: 83 }]);
	failed.reject(new Error('late failure'));
	await pendingLateReject;
	assert.equal(deviceWarning, false, 'late failure cannot restore obsolete warning');
	console.log('Terminal initialization coordinator synthetic checks passed.');
}

await main();
