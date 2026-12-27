import { open, type OpenDialogOptions } from '@tauri-apps/plugin-dialog';

export type PickerHost = 'windows' | 'linux' | 'other';
export type ExecutablePickerOutcome =
	| { kind: 'selected'; path: string }
	| { kind: 'cancelled' }
	| { kind: 'busy' }
	| { kind: 'stale' }
	| { kind: 'failed'; message: string };

export type SingleFileDialogOptions = OpenDialogOptions & {
	directory: false;
	multiple: false;
};
export type SingleFileDialog = (options: SingleFileDialogOptions) => Promise<string | null>;

function currentHost(): PickerHost {
	return navigator.platform.toLowerCase().startsWith('win') ? 'windows' : 'linux';
}

function tauriSingleFileDialog(options: SingleFileDialogOptions): Promise<string | null> {
	return open(options);
}

export function executableDialogOptions(host: PickerHost): SingleFileDialogOptions {
	const options: SingleFileDialogOptions = {
		title: 'Select an ADB executable',
		directory: false,
		multiple: false
	};
	if (host === 'windows') {
		options.filters = [{ name: 'Windows executable', extensions: ['exe'] }];
	}
	return options;
}

/** Reusable single-file picker. It only returns a path; it never validates or executes it. */
export function createAdbExecutablePicker(
	dialog: SingleFileDialog = tauriSingleFileDialog,
	host: PickerHost = currentHost()
) {
	let busy = false;
	let generation = 0;

	return {
		get busy() {
			return busy;
		},
		invalidate() {
			generation++;
			busy = false;
		},
		async pick(): Promise<ExecutablePickerOutcome> {
			if (busy) return { kind: 'busy' };
			busy = true;
			const requestGeneration = generation;
			try {
				const path = await dialog(executableDialogOptions(host));
				if (requestGeneration !== generation) return { kind: 'stale' };
				return path === null ? { kind: 'cancelled' } : { kind: 'selected', path };
			} catch {
				if (requestGeneration !== generation) return { kind: 'stale' };
				return {
					kind: 'failed',
					message: 'The native file picker failed. Enter the executable path manually.'
				};
			} finally {
				if (requestGeneration === generation) busy = false;
			}
		}
	};
}

export function candidatePathChanged(previous: string, next: string): boolean {
	return previous !== next;
}

export function pickerResultIsCurrent(
	requestGeneration: number,
	currentGeneration: number,
	wizardOpen: boolean,
	isCustomPathStage: boolean
): boolean {
	return requestGeneration === currentGeneration && wizardOpen && isCustomPathStage;
}

export function validationResultIsCurrent(
	requestGeneration: number,
	currentGeneration: number
): boolean {
	return requestGeneration === currentGeneration;
}
