import { createToaster } from '@skeletonlabs/skeleton-svelte';
import { resolveToast, type ToastMessageKey, type ToastParams } from './toastMessages.ts';
import { toastDuration } from './toastPolicy.ts';

export const appToaster = createToaster({ placement: 'top', offsets: '16px', max: 5 });

type ToastOptions = { duration?: number };
type ToastArguments<K extends ToastMessageKey> =
	ToastParams<K> extends undefined
		? [options?: ToastOptions]
		: [params: ToastParams<K>, options?: ToastOptions];

export function showAppToast<K extends ToastMessageKey>(key: K, ...args: ToastArguments<K>) {
	const [params, overrides] = args as [ToastParams<K>?, ToastOptions?];
	const message = resolveToast(key, params as ToastParams<K>);
	const toastOptions = {
		title: message.title,
		description: message.description,
		duration: toastDuration(message.severity, message.duration, overrides?.duration),
		closable: true
	};
	switch (message.severity) {
		case 'success':
			appToaster.success(toastOptions);
			break;
		case 'info':
			appToaster.info(toastOptions);
			break;
		case 'warning':
			appToaster.warning(toastOptions);
			break;
		case 'error':
			appToaster.error(toastOptions);
			break;
	}
}
