import type {
	AdbRuntimeReadiness,
	InstallerLicenseReference,
	InstallerStage
} from '#lib/types/adb.types.ts';

export function shouldOfferRuntimeSetup(
	readiness: AdbRuntimeReadiness,
	snapshotReceived: boolean
): boolean {
	return (
		snapshotReceived &&
		[
			'noRuntimeFound',
			'selectedRuntimeMissing',
			'selectedRuntimeInvalid',
			'recoveryRequired'
		].includes(readiness)
	);
}

export function shouldAutoOpenRuntimeSetup(
	readiness: AdbRuntimeReadiness,
	snapshotReceived: boolean,
	skippedThisSession: boolean,
	dismissedThisSession: boolean
): boolean {
	return (
		!skippedThisSession &&
		!dismissedThisSession &&
		shouldOfferRuntimeSetup(readiness, snapshotReceived)
	);
}

export function installerCanCancel(stage: InstallerStage): boolean {
	return ['preparing', 'downloading', 'verifying', 'extracting', 'validating'].includes(stage);
}

export function downloadProgress(downloaded: number, total: number | null): number | null {
	return total && total > 0 ? Math.min(100, Math.max(0, (downloaded / total) * 100)) : null;
}

export function licenseAcceptanceMatches(
	acceptedArtifact: boolean,
	acceptedCurrentTerms: boolean,
	acceptedKey: string,
	currentKey: string,
	license: InstallerLicenseReference | null
): boolean {
	return (
		!!license &&
		!!currentKey &&
		acceptedKey === currentKey &&
		acceptedArtifact &&
		acceptedCurrentTerms
	);
}

export function setupMayDismiss(installActive: boolean, committing: boolean): boolean {
	return !installActive && !committing;
}

export function installationMayStart(
	offerAvailable: boolean,
	licenseAccepted: boolean,
	currentTermsAccepted: boolean,
	active: boolean
): boolean {
	return offerAvailable && licenseAccepted && currentTermsAccepted && !active;
}

export function installCompletionMayAutoActivate(): false {
	return false;
}
