import { mockIPC } from '@tauri-apps/api/mocks';

export type IpcArguments = unknown;
export type IpcRoute = (args: IpcArguments) => unknown;

export interface TauriIpcMock {
	readonly unexpectedCommands: readonly string[];
	expectUnexpected(commands: string[]): void;
	assertNoUnexpected(): void;
}

const activeMocks: TauriIpcMock[] = [];

export function mockTauriIpc(routes: Record<string, IpcRoute>): TauriIpcMock {
	const unexpected: string[] = [];
	const harness: TauriIpcMock = {
		get unexpectedCommands() {
			return unexpected;
		},
		expectUnexpected(commands) {
			if (JSON.stringify(unexpected) !== JSON.stringify(commands)) {
				throw new Error(
					`Expected unexpected IPC ${JSON.stringify(commands)}, received ${JSON.stringify(unexpected)}`
				);
			}
			unexpected.length = 0;
		},
		assertNoUnexpected() {
			if (unexpected.length > 0) {
				throw new Error(`Unexpected Tauri IPC commands: ${unexpected.join(', ')}`);
			}
		}
	};

	activeMocks.push(harness);
	mockIPC(
		(command, args) => {
			const route = Object.hasOwn(routes, command) ? routes[command] : undefined;
			if (!route) {
				unexpected.push(command);
				return Promise.reject(new Error(`Unexpected Tauri IPC command: ${command}`));
			}
			return route(args);
		},
		{ shouldMockEvents: true }
	);
	return harness;
}

export function assertTauriIpcMocksClean(): void {
	const mocks = activeMocks.splice(0);
	const errors: string[] = [];
	for (const harness of mocks) {
		try {
			harness.assertNoUnexpected();
		} catch (error) {
			errors.push(error instanceof Error ? error.message : String(error));
		}
	}
	if (errors.length > 0) throw new Error(errors.join('\n'));
}

export function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (reason?: unknown) => void;
	const promise = new Promise<T>((resolvePromise, rejectPromise) => {
		resolve = resolvePromise;
		reject = rejectPromise;
	});
	return { promise, resolve, reject };
}
