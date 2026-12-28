import {
	existsSync,
	lstatSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	rmSync,
	symlinkSync,
	writeFileSync
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
	CLEANUP_TARGETS,
	REPOSITORY_ROOT,
	formatBytes,
	runCommand,
	runMaintenance
} from '../../scripts/maintenance.ts';

const temporaryDirectories: string[] = [];

function temporaryRoot(): string {
	const root = mkdtempSync(join(tmpdir(), 'adb-workbench-maintenance-test-'));
	temporaryDirectories.push(root);
	return root;
}

function createTargetDirectories(root: string, contents = 'test-data'): number {
	let totalBytes = 0;
	for (const target of CLEANUP_TARGETS) {
		const directory = join(root, target);
		mkdirSync(directory, { recursive: true });
		const contentPath = join(directory, 'fixture.bin');
		writeFileSync(contentPath, contents);
		totalBytes += Buffer.byteLength(contents);
	}
	return totalBytes;
}

function createDirectoryLink(target: string, linkPath: string): void {
	symlinkSync(target, linkPath, process.platform === 'win32' ? 'junction' : 'dir');
}

afterEach(() => {
	vi.restoreAllMocks();
	for (const directory of temporaryDirectories.splice(0)) {
		rmSync(directory, { recursive: true, force: true });
	}
});

describe('workspace maintenance', () => {
	it('status reports candidate sizes without changing files', () => {
		const root = temporaryRoot();
		const expectedBytes = createTargetDirectories(root, 'sized-content');
		const before = CLEANUP_TARGETS.map((target) => lstatSync(join(root, target)).mtimeMs);

		const result = runMaintenance('status', root, { cargoTargetDir: null });

		expect(result.failed).toBe(false);
		expect(result.totalBytes).toBe(expectedBytes);
		expect(result.targets.map(({ state }) => state)).toEqual(CLEANUP_TARGETS.map(() => 'present'));
		expect(result.targets.map(({ bytes }) => bytes)).toEqual(
			CLEANUP_TARGETS.map(() => Buffer.byteLength('sized-content'))
		);
		expect(CLEANUP_TARGETS.map((target) => lstatSync(join(root, target)).mtimeMs)).toEqual(before);
		expect(readFileSync(join(root, '.svelte-kit', 'fixture.bin'), 'utf8')).toBe('sized-content');
	});

	it('cleans every approved target and preserves unapproved content', () => {
		const root = temporaryRoot();
		const expectedBytes = createTargetDirectories(root, 'approved');
		const preserved = [
			'node_modules/installed-package.js',
			'src-tauri/gen/schemas/desktop-schema.json',
			'reports/notes.md',
			'.artifact-review/result.json',
			'.env.local',
			'src/entry.ts',
			'package-lock.json',
			'Cargo.lock',
			'unapproved-cache/data.bin'
		];
		for (const file of preserved) {
			const path = join(root, file);
			mkdirSync(join(path, '..'), { recursive: true });
			writeFileSync(path, 'keep');
		}

		const result = runMaintenance('clean', root, { cargoTargetDir: null });

		expect(result.failed).toBe(false);
		expect(result.totalBytes).toBe(expectedBytes);
		expect(result.targets.map(({ state }) => state)).toEqual(CLEANUP_TARGETS.map(() => 'removed'));
		for (const target of CLEANUP_TARGETS) expect(existsSync(join(root, target))).toBe(false);
		for (const file of preserved) expect(readFileSync(join(root, file), 'utf8')).toBe('keep');
	});

	it('treats missing directories and repeated cleanup as successful no-ops', () => {
		const root = temporaryRoot();
		const first = runMaintenance('clean', root, { cargoTargetDir: null });
		const second = runMaintenance('clean', root, { cargoTargetDir: null });

		expect(first.failed).toBe(false);
		expect(first.targets.map(({ state }) => state)).toEqual(CLEANUP_TARGETS.map(() => 'missing'));
		expect(second.failed).toBe(false);
		expect(second.totalBytes).toBe(0);
	});

	it('refuses a target symlink or junction pointing outside the repository', () => {
		const root = temporaryRoot();
		const outside = temporaryRoot();
		writeFileSync(join(outside, 'must-survive.txt'), 'outside');
		createDirectoryLink(outside, join(root, 'build'));

		const result = runMaintenance('clean', root, { cargoTargetDir: null });

		expect(result.failed).toBe(true);
		expect(result.targets.find(({ path }) => path === 'build')?.state).toBe('unsafe');
		expect(readFileSync(join(outside, 'must-survive.txt'), 'utf8')).toBe('outside');
		expect(existsSync(join(root, 'build'))).toBe(true);
	});

	it('refuses symlinked intermediate parents', () => {
		const root = temporaryRoot();
		const outside = temporaryRoot();
		mkdirSync(join(outside, '.vite'));
		writeFileSync(join(outside, '.vite', 'must-survive.txt'), 'outside');
		createDirectoryLink(outside, join(root, 'node_modules'));

		const result = runMaintenance('clean', root, { cargoTargetDir: null });

		expect(result.failed).toBe(true);
		expect(result.targets.find(({ path }) => path === 'node_modules/.vite')?.state).toBe('unsafe');
		expect(readFileSync(join(outside, '.vite', 'must-survive.txt'), 'utf8')).toBe('outside');
	});

	it('removes links inside approved directories without following them', () => {
		const root = temporaryRoot();
		const outside = temporaryRoot();
		const build = join(root, 'build');
		mkdirSync(build);
		writeFileSync(join(outside, 'must-survive.txt'), 'outside');
		createDirectoryLink(outside, join(build, 'external-link'));
		writeFileSync(join(root, '.svelte-kit-file'), 'unapproved');

		const result = runMaintenance('clean', root, { cargoTargetDir: null });

		expect(result.failed).toBe(false);
		expect(result.targets.find(({ path }) => path === 'build')?.state).toBe('removed');
		expect(existsSync(join(outside, 'must-survive.txt'))).toBe(true);
		expect(readFileSync(join(root, '.svelte-kit-file'), 'utf8')).toBe('unapproved');
	});

	it('reports an external Cargo override without inspecting or cleaning it', () => {
		const root = temporaryRoot();
		createTargetDirectories(root);
		const externalTarget = temporaryRoot();
		writeFileSync(join(externalTarget, 'cargo-output'), 'preserve');

		const log = vi.spyOn(console, 'log').mockImplementation(() => undefined);
		const status = runMaintenance('status', root, { cargoTargetDir: externalTarget });
		expect(runCommand(['status'], root, { cargoTargetDir: externalTarget })).toBe(0);
		const clean = runMaintenance('clean', root, { cargoTargetDir: externalTarget });

		expect(status.cargoTargetDir).toBe(externalTarget);
		expect(clean.cargoTargetDir).toBe(externalTarget);
		expect(log.mock.calls.flat().join('\n')).toContain(
			`CARGO_TARGET_DIR override configured: ${externalTarget} (not inspected or cleaned)`
		);
		expect(readFileSync(join(externalTarget, 'cargo-output'), 'utf8')).toBe('preserve');
	});

	it('returns a nonzero command result for unsafe targets and failed removals', () => {
		const unsafeRoot = temporaryRoot();
		const outside = temporaryRoot();
		createDirectoryLink(outside, join(unsafeRoot, 'build'));
		vi.spyOn(console, 'warn').mockImplementation(() => undefined);
		const log = vi.spyOn(console, 'log').mockImplementation(() => undefined);
		vi.spyOn(console, 'error').mockImplementation(() => undefined);
		expect(runCommand(['clean'], unsafeRoot, { cargoTargetDir: null })).toBe(1);
		expect(log.mock.calls.flat().join('\n')).toContain('Estimated space reclaimed: 0 B');

		const failureRoot = temporaryRoot();
		const targetBytes = createTargetDirectories(failureRoot, 'failed-target');
		const failedBytes = Buffer.byteLength('failed-target');
		const reclaimed = targetBytes - failedBytes;
		const failureCode = runCommand(['clean'], failureRoot, {
			cargoTargetDir: null,
			removeDirectory: (path) => {
				if (path === join(failureRoot, 'build')) throw new Error('synthetic removal failure');
				rmSync(path, { recursive: true, force: false });
			}
		});

		expect(failureCode).toBe(1);
		expect(log.mock.calls.flat().join('\n')).toContain(
			`Estimated space reclaimed: ${formatBytes(reclaimed)}`
		);
		const result = runMaintenance('status', failureRoot, { cargoTargetDir: null });
		expect(result.targets.find(({ path }) => path === 'build')?.state).toBe('present');
		expect(reclaimed).toBe(5 * failedBytes);
	});

	it('rejects unknown command arguments without cleaning', () => {
		const root = temporaryRoot();
		createTargetDirectories(root);
		vi.spyOn(console, 'error').mockImplementation(() => undefined);

		expect(runCommand(['clean', 'unexpected'], root, { cargoTargetDir: null })).toBe(2);
		expect(existsSync(join(root, 'build', 'fixture.bin'))).toBe(true);
	});

	it('resolves the repository root from the script when launched elsewhere', () => {
		const outsideWorkingDirectory = temporaryRoot();
		expect(existsSync(join(REPOSITORY_ROOT, 'package.json'))).toBe(true);
		const log = vi.spyOn(console, 'log').mockImplementation(() => undefined);
		const previousWorkingDirectory = process.cwd();
		try {
			process.chdir(outsideWorkingDirectory);
			expect(runCommand(['status'], undefined, { cargoTargetDir: null })).toBe(0);
		} finally {
			process.chdir(previousWorkingDirectory);
		}
		expect(log.mock.calls.flat().join('\n')).toContain('src-tauri/target:');
		expect(existsSync(join(outsideWorkingDirectory, 'external-target'))).toBe(false);
	});
});
