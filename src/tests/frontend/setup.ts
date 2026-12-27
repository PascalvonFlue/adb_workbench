import { afterEach } from 'vitest';
import { clearMocks } from '@tauri-apps/api/mocks';
import { assertTauriIpcMocksClean } from './tauriIpcMock.ts';

afterEach(async () => {
	const cleanupErrors: unknown[] = [];
	const attempt = (action: () => void) => {
		try {
			action();
		} catch (error) {
			cleanupErrors.push(error);
		}
	};

	if (typeof document !== 'undefined') {
		try {
			const { cleanup } = await import('@testing-library/svelte');
			attempt(cleanup);
		} catch (error) {
			cleanupErrors.push(error);
		}
	}
	attempt(assertTauriIpcMocksClean);
	if (typeof window !== 'undefined') attempt(clearMocks);
	if (cleanupErrors.length) {
		throw new AggregateError(
			cleanupErrors,
			'Frontend test cleanup failed; all cleanup stages ran.'
		);
	}
});
