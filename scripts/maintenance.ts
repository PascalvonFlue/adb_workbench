import { lstatSync, readdirSync, rmSync } from 'node:fs';
import { dirname, isAbsolute, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

export const CLEANUP_TARGETS = [
	'src-tauri/target',
	'.svelte-kit',
	'build',
	'node_modules/.vite',
	'node_modules/.vitest-cache',
	'scripts/__pycache__'
] as const;

export type TargetState = 'present' | 'missing' | 'unsafe' | 'failed' | 'removed';

export interface TargetResult {
	path: string;
	state: TargetState;
	bytes: number | null;
	detail?: string;
}

export interface MaintenanceResult {
	mode: 'status' | 'clean';
	targets: TargetResult[];
	totalBytes: number;
	cargoTargetDir: string | null;
	failed: boolean;
}

export interface MaintenanceOptions {
	cargoTargetDir?: string | null;
	removeDirectory?: (path: string) => void;
}

const scriptPath = fileURLToPath(import.meta.url);
export const REPOSITORY_ROOT = resolve(dirname(scriptPath), '..');

function isWithinRoot(root: string, target: string): boolean {
	const relativePath = relative(root, target);
	return (
		relativePath !== '' &&
		relativePath !== '..' &&
		!relativePath.startsWith(`..${sep}`) &&
		!isAbsolute(relativePath)
	);
}

function inspectPath(root: string, targetPath: string): TargetResult {
	const absoluteRoot = resolve(root);
	const target = resolve(absoluteRoot, targetPath);
	if (!isWithinRoot(absoluteRoot, target)) {
		return {
			path: targetPath,
			state: 'unsafe',
			bytes: null,
			detail: 'path escapes repository root'
		};
	}

	try {
		const rootInfo = lstatSync(absoluteRoot);
		if (rootInfo.isSymbolicLink() || !rootInfo.isDirectory()) {
			return {
				path: targetPath,
				state: 'unsafe',
				bytes: null,
				detail: 'repository root is not a real directory'
			};
		}
	} catch (error) {
		return { path: targetPath, state: 'failed', bytes: null, detail: errorMessage(error) };
	}

	const relativePath = relative(absoluteRoot, target);
	const components = relativePath.split(sep);
	let current = absoluteRoot;
	for (const [index, component] of components.entries()) {
		current = resolve(current, component);
		try {
			const info = lstatSync(current);
			if (info.isSymbolicLink()) {
				return {
					path: targetPath,
					state: 'unsafe',
					bytes: null,
					detail: 'path contains a symbolic link or junction'
				};
			}
			if (index < components.length - 1 && !info.isDirectory()) {
				return {
					path: targetPath,
					state: 'unsafe',
					bytes: null,
					detail: 'intermediate path is not a directory'
				};
			}
			if (index === components.length - 1 && !info.isDirectory()) {
				return {
					path: targetPath,
					state: 'unsafe',
					bytes: null,
					detail: 'target is not a directory'
				};
			}
		} catch (error) {
			if (isMissingPath(error)) {
				return { path: targetPath, state: 'missing', bytes: 0 };
			}
			return { path: targetPath, state: 'failed', bytes: null, detail: errorMessage(error) };
		}
	}

	try {
		return { path: targetPath, state: 'present', bytes: directorySize(target) };
	} catch (error) {
		return { path: targetPath, state: 'failed', bytes: null, detail: errorMessage(error) };
	}
}

function directorySize(directory: string): number {
	let total = 0;
	for (const entry of readdirSync(directory)) {
		const entryPath = resolve(directory, entry);
		const info = lstatSync(entryPath);
		if (info.isDirectory() && !info.isSymbolicLink()) {
			total += directorySize(entryPath);
		} else {
			// lstat counts the link itself without resolving its destination.
			total += info.size;
		}
	}
	return total;
}

function isMissingPath(error: unknown): boolean {
	return typeof error === 'object' && error !== null && 'code' in error && error.code === 'ENOENT';
}

function errorMessage(error: unknown): string {
	return error instanceof Error ? error.message : String(error);
}

export function runMaintenance(
	mode: MaintenanceResult['mode'],
	root = REPOSITORY_ROOT,
	options: MaintenanceOptions = {}
): MaintenanceResult {
	const cargoTargetDir =
		options.cargoTargetDir === undefined
			? process.env.CARGO_TARGET_DIR?.trim() || null
			: options.cargoTargetDir;
	const targets = CLEANUP_TARGETS.map((targetPath): TargetResult => {
		const inspected = inspectPath(root, targetPath);
		if (mode === 'status' || inspected.state !== 'present') return inspected;

		try {
			const absolutePath = resolve(root, targetPath);
			if (options.removeDirectory) options.removeDirectory(absolutePath);
			else rmSync(absolutePath, { recursive: true, force: false });
			return { ...inspected, state: 'removed' };
		} catch (error) {
			return { ...inspected, state: 'failed', detail: errorMessage(error) };
		}
	});

	const totalBytes = targets.reduce(
		(total, target) =>
			total + (mode === 'clean' && target.state !== 'removed' ? 0 : (target.bytes ?? 0)),
		0
	);
	const failed = targets.some((target) => target.state === 'unsafe' || target.state === 'failed');
	return { mode, targets, totalBytes, cargoTargetDir, failed };
}

export function formatBytes(bytes: number): string {
	if (bytes < 1024) return `${bytes} B`;
	const units = ['KiB', 'MiB', 'GiB', 'TiB'];
	let value = bytes;
	let unit = -1;
	do {
		value /= 1024;
		unit++;
	} while (value >= 1024 && unit < units.length - 1);
	return `${value.toFixed(1)} ${units[unit]}`;
}

function printResult(result: MaintenanceResult): void {
	if (result.mode === 'clean') {
		console.warn('Warning: stop development servers, builds, and tests before cleaning.');
	}
	for (const target of result.targets) {
		const size = target.bytes === null ? '' : ` (${formatBytes(target.bytes)})`;
		const detail = target.detail ? ` — ${target.detail}` : '';
		console.log(`${target.path}: ${target.state}${size}${detail}`);
	}
	if (result.cargoTargetDir) {
		console.log(
			`CARGO_TARGET_DIR override configured: ${result.cargoTargetDir} (not inspected or cleaned)`
		);
	}
	const totalLabel =
		result.mode === 'clean' ? 'Estimated space reclaimed' : 'Total cleanup candidates';
	console.log(`${totalLabel}: ${formatBytes(result.totalBytes)}`);
}

export function runCommand(
	args: string[],
	root = REPOSITORY_ROOT,
	options: MaintenanceOptions = {}
): number {
	const mode = args[0];
	if (args.length !== 1 || (mode !== 'status' && mode !== 'clean')) {
		console.error('Usage: node --experimental-strip-types scripts/maintenance.ts <status|clean>');
		return 2;
	}
	const result = runMaintenance(mode, root, options);
	printResult(result);
	return result.failed ? 1 : 0;
}

if (resolve(process.argv[1] ?? '') === scriptPath) {
	process.exitCode = runCommand(process.argv.slice(2));
}
