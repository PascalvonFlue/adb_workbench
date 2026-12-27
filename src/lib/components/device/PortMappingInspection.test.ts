// @vitest-environment jsdom
import { fireEvent, render, screen, waitFor, within } from '@testing-library/svelte';
import { afterEach, expect, test } from 'vitest';
import PortMappingInspection from './PortMappingInspection.svelte';
import { deviceState } from '#lib/state/devices.state.svelte.ts';
import { serverState } from '#lib/state/adbServer.state.svelte.ts';
import { deferred, mockTauriIpc } from '../../../tests/frontend/tauriIpcMock.ts';
import type {
	AdbDevice,
	AdbServerSnapshot,
	MappingOperationResult,
	PortMappingSnapshot,
	TrackerSnapshot
} from '#lib/types/adb.types.ts';

const device: AdbDevice = {
	serial: '192.0.2.30:45678',
	state: 'device',
	product: 'test',
	model: 'QA phone',
	device: null,
	transportId: 31,
	usb: null
};
const server: AdbServerSnapshot = {
	revision: 4,
	continuityId: 'mapping-server',
	lifecycle: 'running',
	status: {
		status: 'reachable',
		endpoint: '127.0.0.1:5037',
		serverProtocolVersion: 41,
		discoverySupported: true,
		error: null,
		checkedRuntimeProtocolVersion: '1.0.41',
		compatibilityVerified: true,
		compatibilityMismatch: false
	},
	reason: null,
	lastFailure: null
};
const tracker: TrackerSnapshot = {
	revision: 8,
	continuityId: 'mapping-tracker',
	serverContinuityId: server.continuityId,
	serverEndpoint: server.status!.endpoint,
	deviceContinuity: [
		{ serial: device.serial, transportId: device.transportId!, continuityId: 'mapping-member' }
	],
	status: 'running',
	devices: [device],
	initialized: true,
	error: null,
	retryInMs: null
};

function mappingSnapshot(direction: 'forward' | 'reverse'): PortMappingSnapshot {
	const forward = direction === 'forward';
	return {
		direction,
		availability: 'available',
		mappings: [
			{
				id: `${direction}-existing`,
				direction,
				deviceSerial: device.serial,
				transportId: device.transportId,
				source: {
					raw: forward ? 'tcp:8123' : 'tcp:9001',
					endpointType: 'tcp',
					tcpPort: forward ? 8123 : 9001
				},
				destination: {
					raw: forward ? 'tcp:80' : 'tcp:3000',
					endpointType: 'tcp',
					tcpPort: forward ? 80 : 3000
				}
			}
		],
		skippedRows: 0
	};
}

afterEach(() => {
	deviceState.dispose();
	serverState.dispose();
});

test('production mapping inspection preserves exact identity and mutation result semantics', async () => {
	const calls: Array<{ command: string; serial: string; transportId: number }> = [];
	const mutations: Array<{ command: string; args: Record<string, unknown> }> = [];
	const forwardCreatePending = deferred<MappingOperationResult>();
	let forwardCreateCount = 0;
	let forwardRemoveCount = 0;
	let reverseRemoveCount = 0;
	const ipc = mockTauriIpc({
		adb_server_snapshot: () => server,
		adb_tracker_listen: () => () => undefined,
		adb_tracker_snapshot: () => tracker,
		adb_server_listen: () => () => undefined,
		adb_list_forward_mappings: (raw) => {
			const args = raw as { serial: string; transportId: number };
			calls.push({ command: 'forward-list', ...args });
			return mappingSnapshot('forward');
		},
		adb_list_reverse_mappings: (raw) => {
			calls.push({ command: 'reverse-list', ...(raw as { serial: string; transportId: number }) });
			return mappingSnapshot('reverse');
		},
		adb_create_forward_mapping: (raw) => {
			mutations.push({ command: 'forward-create', args: raw as Record<string, unknown> });
			forwardCreateCount++;
			if (forwardCreateCount === 1)
				return { outcome: 'conflict', direction: 'forward', message: 'source is already owned' };
			if (forwardCreateCount === 2) return forwardCreatePending.promise;
			return { outcome: 'failed', direction: 'forward', message: 'synthetic rejection' };
		},
		adb_create_reverse_mapping: (raw) => {
			mutations.push({ command: 'reverse-create', args: raw as Record<string, unknown> });
			return { outcome: 'unconfirmed', direction: 'reverse', message: 'refresh before retry' };
		},
		adb_remove_forward_mapping: (raw) => {
			mutations.push({ command: 'forward-remove', args: raw as Record<string, unknown> });
			forwardRemoveCount++;
			return { outcome: 'removed', direction: 'forward', message: 'removed' };
		},
		adb_remove_reverse_mapping: (raw) => {
			mutations.push({ command: 'reverse-remove', args: raw as Record<string, unknown> });
			reverseRemoveCount++;
			return { outcome: 'removed', direction: 'reverse', message: 'removed' };
		}
	});

	try {
		await Promise.all([deviceState.initialize(), serverState.initialize()]);
		const view = render(PortMappingInspection, { props: { device, active: true } });
		const forwardSection = view.container.querySelector('#forward-heading')!.closest('section')!;
		const reverseSection = view.container.querySelector('#reverse-heading')!.closest('section')!;
		await waitFor(() => expect(calls).toHaveLength(2));
		expect(calls).toEqual([
			{ command: 'forward-list', serial: device.serial, transportId: 31 },
			{ command: 'reverse-list', serial: device.serial, transportId: 31 }
		]);

		await fireEvent.click(within(forwardSection).getByRole('button', { name: 'Add' }));
		let dialog = screen.getByRole('dialog');
		await fireEvent.input(within(dialog).getByLabelText('Host port'), {
			target: { value: '8124' }
		});
		await fireEvent.input(within(dialog).getByLabelText('Device port'), {
			target: { value: '81' }
		});
		await fireEvent.click(within(dialog).getByRole('button', { name: 'Create' }));
		expect((await screen.findByRole('alert')).textContent).toContain('source is already owned');
		expect(calls).toHaveLength(2); // A conflict cannot silently replace or trigger a success refresh.
		expect(mutations[0]).toEqual({
			command: 'forward-create',
			args: { serial: device.serial, transportId: 31, hostPort: '8124', devicePort: '81' }
		});

		dialog = screen.getByRole('dialog');
		await fireEvent.input(within(dialog).getByLabelText('Host port'), {
			target: { value: '8125' }
		});
		await fireEvent.click(within(dialog).getByRole('button', { name: 'Create' }));
		await screen.findAllByText('Request in progress; it cannot be cancelled.');
		expect(within(dialog).getByRole('button', { name: 'Creating…' }).hasAttribute('disabled')).toBe(
			true
		);
		forwardCreatePending.resolve({ outcome: 'created', direction: 'forward', message: 'created' });
		await waitFor(() => expect(calls).toHaveLength(3));
		expect(calls[2]).toEqual({ command: 'forward-list', serial: device.serial, transportId: 31 });

		await fireEvent.click(within(reverseSection).getByRole('button', { name: 'Add' }));
		dialog = screen.getByRole('dialog');
		await fireEvent.input(within(dialog).getByLabelText('Device port'), {
			target: { value: '9100' }
		});
		await fireEvent.input(within(dialog).getByLabelText('Host port'), {
			target: { value: '3100' }
		});
		await fireEvent.click(within(dialog).getByRole('button', { name: 'Create' }));
		await screen.findByText(
			'Reverse mapping outcome is unconfirmed. Refresh the mapping list before retrying.'
		);
		await waitFor(() => expect(calls).toHaveLength(4));
		expect(calls[3]).toEqual({ command: 'reverse-list', serial: device.serial, transportId: 31 });
		expect(mutations[2]).toEqual({
			command: 'reverse-create',
			args: { serial: device.serial, transportId: 31, devicePort: '9100', hostPort: '3100' }
		});

		await fireEvent.click(
			screen.getByRole('button', {
				name: `Remove forward mapping tcp:8123 → tcp:80 for ${device.serial}`
			})
		);
		await fireEvent.click(screen.getByRole('button', { name: 'Remove' }));
		await waitFor(() => expect(forwardRemoveCount).toBe(1));
		await waitFor(() => expect(calls).toHaveLength(5));
		expect(mutations[3]).toEqual({
			command: 'forward-remove',
			args: { serial: device.serial, transportId: 31, mappingId: 'forward-existing' }
		});

		await fireEvent.click(
			screen.getByRole('button', {
				name: `Remove reverse mapping tcp:9001 → tcp:3000 for ${device.serial}`
			})
		);
		await fireEvent.click(screen.getByRole('button', { name: 'Remove' }));
		await waitFor(() => expect(reverseRemoveCount).toBe(1));
		await waitFor(() => expect(calls).toHaveLength(6));
		expect(mutations[4]).toEqual({
			command: 'reverse-remove',
			args: { serial: device.serial, transportId: 31, mappingId: 'reverse-existing' }
		});

		await fireEvent.click(within(forwardSection).getByRole('button', { name: 'Add' }));
		dialog = screen.getByRole('dialog');
		await fireEvent.input(within(dialog).getByLabelText('Host port'), {
			target: { value: '8126' }
		});
		await fireEvent.input(within(dialog).getByLabelText('Device port'), {
			target: { value: '82' }
		});
		await fireEvent.click(within(dialog).getByRole('button', { name: 'Create' }));
		await waitFor(() => expect(forwardCreateCount).toBe(3));
		expect(calls).toHaveLength(6); // A failed result is not shown as success and does not claim a mutation refresh.
		ipc.assertNoUnexpected();
	} finally {
		deviceState.dispose();
		serverState.dispose();
	}
});
