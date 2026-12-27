export type ToastSeverity = 'success' | 'info' | 'warning' | 'error';

export const toastMessages = {
	RUNTIME: {
		ADB_RUNTIME_SELECTION_SUCCESS: { severity: 'success', title: 'ADB runtime selected' },
		ADB_RUNTIME_REFRESH_FAILED: {
			severity: 'error',
			title: 'Could not refresh ADB runtime',
			description: (params: { reason: string }) => params.reason
		},
		ADB_EXECUTABLE_PICKER_FAILED: {
			severity: 'error',
			title: 'Executable picker failed',
			description: (params: { reason: string }) => params.reason
		}
	},
	INSTALLER: {
		MANAGED_INSTALLATION_SUCCESS: { severity: 'success', title: 'Platform Tools installed' },
		MANAGED_INSTALLATION_CANCELLED: {
			severity: 'info',
			title: 'Platform Tools installation cancelled'
		}
	},
	SERVER: {
		ADB_SERVER_START_SUCCESS: { severity: 'success', title: 'ADB server started' },
		ADB_SERVER_STOP_SUCCESS: { severity: 'success', title: 'ADB server stopped' },
		ADB_SERVER_RESTART_SUCCESS: { severity: 'success', title: 'ADB server restarted' },
		ADB_SERVER_OPERATION_FAILED: {
			severity: 'error',
			title: 'ADB server operation failed',
			description: (params: { reason: string }) => params.reason
		},
		ADB_SERVER_REFRESH_FAILED: {
			severity: 'error',
			title: 'Could not refresh ADB server status',
			description: (params: { reason: string }) => params.reason
		}
	},
	CONNECTIVITY: {
		DEVICE_CONNECT_FAILED: {
			severity: 'error',
			title: 'Could not connect to device',
			description: (params: { reason: string }) => params.reason
		},
		DEVICE_CONNECT_UNSUPPORTED: { severity: 'info', title: 'Connection service is unsupported' },
		DEVICE_DISCONNECT_SUCCESS: { severity: 'success', title: 'Device disconnected' },
		DEVICE_DISCONNECT_FAILED: {
			severity: 'error',
			title: 'Could not disconnect device',
			description: (params: { reason: string }) => params.reason
		},
		WIRELESS_PAIR_SUCCESS: { severity: 'success', title: 'Wireless pairing completed' },
		WIRELESS_PAIR_FAILED: {
			severity: 'error',
			title: 'Wireless pairing failed',
			description: (params: { reason: string }) => params.reason
		},
		WIRELESS_PAIR_UNSUPPORTED: { severity: 'info', title: 'Wireless pairing is unsupported' },
		MDNS_REFRESH_FAILED: {
			severity: 'error',
			title: 'Could not refresh nearby services',
			description: (params: { reason: string }) => params.reason
		}
	},
	MAPPINGS: {
		MAPPING_CREATE_SUCCESS: { severity: 'success', title: 'Port mapping created' },
		MAPPING_REMOVE_SUCCESS: { severity: 'success', title: 'Port mapping removed' },
		MAPPING_OPERATION_FAILED: {
			severity: 'error',
			title: 'Port mapping operation failed',
			description: (params: { reason: string }) => params.reason
		}
	}
} as const;

export type ToastMessageKey = {
	[Domain in keyof typeof toastMessages]: keyof (typeof toastMessages)[Domain];
}[keyof typeof toastMessages];

type Catalog = typeof toastMessages;
type DefinitionFor<K extends ToastMessageKey> = {
	[Domain in keyof Catalog]: K extends keyof Catalog[Domain] ? Catalog[Domain][K] : never;
}[keyof Catalog];
export type ToastParams<K extends ToastMessageKey> =
	DefinitionFor<K> extends { description: (params: infer P) => string } ? P : undefined;

type CatalogEntry = {
	severity: ToastSeverity;
	title: string;
	description?: (params: never) => string;
	duration?: number;
};
export function resolveToast<K extends ToastMessageKey>(key: K, params: ToastParams<K>) {
	const entries = Object.values(toastMessages).flatMap((domain) => Object.entries(domain)) as [
		string,
		CatalogEntry
	][];
	const definition = entries.find(([candidate]) => candidate === key)?.[1];
	if (!definition) throw new Error(`Unknown application toast message: ${key}`);
	const description =
		'description' in definition && typeof definition.description === 'function'
			? definition.description(params as never)
			: undefined;
	return { ...definition, description };
}
