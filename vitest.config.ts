import { mergeConfig, defineConfig } from 'vitest/config';
import viteConfig from './vite.config.ts';

export default mergeConfig(
	viteConfig,
	defineConfig({
		resolve: {
			// Svelte's DOM mount APIs must resolve to the client implementation in tests.
			conditions: ['browser']
		},
		test: {
			include: ['src/**/*.test.ts'],
			environment: 'node',
			setupFiles: ['./src/tests/frontend/setup.ts'],
			testTimeout: 5_000,
			hookTimeout: 5_000,
			fileParallelism: false
		}
	})
);
