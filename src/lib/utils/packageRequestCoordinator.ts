import type { PackageOperationResponse } from '#lib/types/adb.types.ts';
import type { PackageIpcRequest } from '#lib/utils/adb.utils.ts';

export type PackageRequestOwner = object;
type Request = PackageIpcRequest<unknown>;

let queue: Promise<void> = Promise.resolve();
let active: { owner: PackageRequestOwner; request: Request } | null = null;

/** Serialize this backend's single package slot across component teardown/recreation. */
export async function runPackageRequest<T>(
	owner: PackageRequestOwner,
	create: () => PackageIpcRequest<T>,
	canStart: () => boolean
): Promise<PackageOperationResponse<T> | null> {
	const previous = queue;
	let release!: () => void;
	queue = new Promise<void>((resolve) => (release = resolve));
	await previous;
	try {
		if (!canStart()) return null;
		const request = create();
		active = { owner, request };
		try {
			return await request.promise;
		} finally {
			if (active?.request === request) active = null;
		}
	} finally {
		release();
	}
}

/** Cancel and settle only the request owned by the component being invalidated. */
export async function cancelPackageRequests(owner: PackageRequestOwner): Promise<void> {
	const current = active;
	if (!current || current.owner !== owner) return;
	try {
		await current.request.cancel();
	} catch {
		// The operation promise remains the source of truth and will settle on response or backend timeout.
	}
	try {
		await current.request.promise;
	} catch {
		// Invocation failures are intentionally consumed during teardown.
	}
}
