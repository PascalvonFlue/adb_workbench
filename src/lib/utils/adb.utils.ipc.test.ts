// @vitest-environment jsdom
import { emit } from '@tauri-apps/api/event';
import { expect, test, vi } from 'vitest';
import type {
	AdbRuntimeSnapshot,
	AdbRuntimeValidation,
	ConnectivityResult,
	MappingInvalidationEvent,
	PackageDeviceIdentity,
	PackageDetailResponse,
	PackageListResponse
} from '#lib/types/adb.types.ts';
import { connectivityState } from '#lib/state/connectivity.state.svelte.ts';
import {
	getAdbRuntimeSnapshot,
	inspectDevicePackage,
	listDevicePackages,
	listenPortMappingInvalidation,
	refreshAdbRuntime,
	validateCustomAdbRuntime
} from '#lib/utils/adb.utils.ts';
import { deferred, mockTauriIpc } from '../../tests/frontend/tauriIpcMock.ts';

const runtime: AdbRuntimeSnapshot = {
	revision: 7,
	source: 'managed',
	path: '/fixture/adb',
	available: true,
	validation: 'valid',
	version: '37.0.3',
	protocolVersion: '1.0.41',
	failure: null,
	managedCandidateAvailable: true,
	managedInstallationPresent: true,
	recoveryRequired: false,
	readiness: 'available'
};

test('typed wrappers invoke the expected command and arguments', async () => {
	const validate = vi.fn((args) => {
		expect(args).toEqual({ path: '/fixture/adb' });
		return {
			source: 'custom',
			valid: true,
			path: '/fixture/adb',
			version: '37.0.3',
			protocolVersion: '1.0.41',
			failure: null
		} satisfies AdbRuntimeValidation;
	});
	const ipc = mockTauriIpc({ adb_runtime_validate_custom: validate });

	await expect(validateCustomAdbRuntime('/fixture/adb')).resolves.toEqual({
		source: 'custom',
		valid: true,
		path: '/fixture/adb',
		version: '37.0.3',
		protocolVersion: '1.0.41',
		failure: null
	});
	expect(validate).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('delivers a deferred typed result only after its response is released', async () => {
	const response = deferred<AdbRuntimeSnapshot>();
	const ipc = mockTauriIpc({
		adb_runtime_snapshot: () => response.promise
	});
	let settled = false;
	const pending = getAdbRuntimeSnapshot().then((value) => {
		settled = true;
		return value;
	});

	expect(settled).toBe(false);
	response.resolve(runtime);
	await expect(pending).resolves.toEqual(runtime);
	expect(settled).toBe(true);
	ipc.assertNoUnexpected();
});

test('propagates rejected invocations and records unexpected commands', async () => {
	const ipc = mockTauriIpc({
		adb_runtime_refresh: () => Promise.reject(new Error('synthetic backend rejection'))
	});
	await expect(refreshAdbRuntime()).rejects.toThrow('synthetic backend rejection');

	const { invoke } = await import('@tauri-apps/api/core');
	await expect(invoke('toString')).rejects.toThrow('Unexpected Tauri IPC command: toString');
	expect(ipc.unexpectedCommands).toEqual(['toString']);
	ipc.expectUnexpected(['toString']);
	ipc.assertNoUnexpected();
});

test('delivers events and prevents callbacks after unsubscription', async () => {
	const ipc = mockTauriIpc({});
	const handler = vi.fn<(event: MappingInvalidationEvent) => void>();
	const unlisten = await listenPortMappingInvalidation(handler);
	const invalidation: MappingInvalidationEvent = {
		serial: 'fixture-serial',
		transportId: 42,
		direction: 'forward'
	};

	await emit('adb://port-mapping-invalidated', invalidation);
	expect(handler).toHaveBeenCalledTimes(1);
	expect(handler.mock.calls[0][0]).toEqual(invalidation);
	unlisten();
	await emit('adb://port-mapping-invalidated', invalidation);
	expect(handler).toHaveBeenCalledTimes(1);
	ipc.assertNoUnexpected();
});

test('clears mock state between tests', async () => {
	const ipc = mockTauriIpc({ adb_runtime_snapshot: () => runtime });
	await expect(getAdbRuntimeSnapshot()).resolves.toEqual(runtime);
	ipc.assertNoUnexpected();
});

test('package wrappers preserve continuity identity and expose explicit cancellation', async () => {
	const randomUuid = vi.spyOn(crypto, 'randomUUID');
	randomUuid
		.mockReturnValueOnce('00000000-0000-4000-8000-000000000001')
		.mockReturnValueOnce('00000000-0000-4000-8000-000000000002');
	const device: PackageDeviceIdentity = {
		serial: 'SYNTHETIC_PACKAGE_DEVICE',
		transportId: 37,
		trackerContinuityId: '9',
		serverContinuityId: '4',
		deviceContinuityId: '12'
	};
	const list: PackageListResponse = {
		device,
		packages: [
			{
				packageId: 'android',
				userId: 0,
				versionCode: '18446744073709551615',
				sourcePath: null,
				classification: 'unknown',
				enabledState: 'disabled'
			}
		]
	};
	const detail: PackageDetailResponse = {
		device,
		detail: {
			packageId: 'android',
			userId: 0,
			availability: 'unavailable',
			apkPaths: [],
			versionName: null
		}
	};
	const ipc = mockTauriIpc({
		adb_package_list: (args) => {
			expect(args).toEqual({
				requestId: '00000000-0000-4000-8000-000000000001',
				device
			});
			return { status: 'success', data: list };
		},
		adb_package_detail: (args) => {
			expect(args).toEqual({
				requestId: '00000000-0000-4000-8000-000000000002',
				device,
				packageId: 'android'
			});
			return { status: 'success', data: detail };
		},
		adb_package_cancel: (args) => {
			expect(args).toEqual({ requestId: '00000000-0000-4000-8000-000000000001' });
			return true;
		}
	});

	const listRequest = listDevicePackages(device);
	await expect(listRequest.promise).resolves.toEqual({ status: 'success', data: list });
	await expect(listRequest.cancel()).resolves.toBe(true);
	const detailRequest = inspectDevicePackage(device, 'android');
	await expect(detailRequest.promise).resolves.toEqual({ status: 'success', data: detail });
	expect(listRequest.requestId).toBe('00000000-0000-4000-8000-000000000001');
	expect(detailRequest.requestId).toBe('00000000-0000-4000-8000-000000000002');
	ipc.assertNoUnexpected();
	randomUuid.mockRestore();
});

test('integrates the production rune state with a typed mocked IPC response', async () => {
	const connected: ConnectivityResult = {
		outcome: 'connected',
		target: '192.0.2.40:5555',
		message: 'Synthetic connection accepted.'
	};
	const ipc = mockTauriIpc({
		adb_connect_device: (args) => {
			expect(args).toEqual({ host: '192.0.2.40', port: '5555' });
			return connected;
		}
	});

	await expect(connectivityState.connect('192.0.2.40', '5555')).resolves.toEqual(connected);
	expect(connectivityState.result).toEqual(connected);
	expect(connectivityState.busy).toBe(false);
	ipc.assertNoUnexpected();
});
