import type { AdbRuntimeReadiness } from '#lib/types/adb.types.ts';

export type RuntimeWorkflowContext = 'initial' | 'recovery' | 'change';
export type RuntimeWorkflowAction = 'installManaged' | 'selectManaged';

export function automaticRuntimeContext(readiness: AdbRuntimeReadiness): RuntimeWorkflowContext {
	return readiness === 'noRuntimeFound' ? 'initial' : 'recovery';
}

export function mayOpenRuntimeWorkflow(currentlyOpen: boolean): boolean {
	return !currentlyOpen;
}

export function shouldMarkLimitedMode(
	context: RuntimeWorkflowContext,
	runtimeAvailable: boolean
): boolean {
	return context !== 'change' && !runtimeAvailable;
}

export function mayActivateRuntime(candidateValid: boolean, userConfirmed: boolean): boolean {
	return candidateValid && userConfirmed;
}

export function runtimeSnapshotIsNewer(
	currentRevision: number | null,
	incomingRevision: number
): boolean {
	return currentRevision === null || incomingRevision > currentRevision;
}

export function managedRuntimeDescription(
	installed: boolean,
	selectedSource: string,
	validation: string | null
): string {
	if (!installed) return 'Not available';
	if (selectedSource === 'managed') return validation ?? 'Not checked';
	return 'Available; not selected or validated';
}

export interface ManagedInstallPresentation {
	label: string;
	status: 'installed' | 'installing' | 'available' | 'conflict' | 'failed' | 'unavailable';
}

export function managedInstallPresentation(
	destinationPresent: boolean,
	candidateAvailable: boolean,
	validation: 'valid' | 'invalid' | 'unknown',
	inProgress: boolean,
	failed: boolean,
	offerAvailable: boolean,
	destinationConflict: boolean,
	version: string | null
): ManagedInstallPresentation {
	if (inProgress) return { label: 'Installation in progress', status: 'installing' };
	if (failed) return { label: 'Installation failed', status: 'failed' };
	if (destinationPresent) {
		if (!candidateAvailable)
			return { label: 'Destination conflict · existing files preserved', status: 'conflict' };
		if (validation === 'valid')
			return {
				label: `Installed · valid${version ? ` (${version})` : ''}`,
				status: 'installed'
			};
		if (validation === 'invalid') return { label: 'Installed · invalid', status: 'installed' };
		return { label: 'Installed · validation required', status: 'installed' };
	}
	if (offerAvailable)
		return { label: `Available${version ? ` · ${version}` : ''}`, status: 'available' };
	if (destinationConflict)
		return { label: 'Destination conflict · existing files preserved', status: 'conflict' };
	return { label: 'Unavailable', status: 'unavailable' };
}

export function recommendBuiltInRuntime(
	systemValid: boolean,
	managedValid: boolean,
	preferredSource: 'system' | 'managed' | 'custom' | null = null,
	preferredCustomValid = false
): 'system' | 'managed' | 'custom' | null {
	if (preferredSource === 'custom' && preferredCustomValid) return 'custom';
	if (preferredSource === 'managed' && managedValid) return 'managed';
	if (preferredSource === 'system' && systemValid) return 'system';
	if (systemValid) return 'system';
	if (managedValid) return 'managed';
	return null;
}
