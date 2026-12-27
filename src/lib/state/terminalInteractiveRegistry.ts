export interface InteractiveRendererPort {
	write(bytes: Uint8Array): Promise<void>;
	focus(): void;
}

const renderers = new Map<string, InteractiveRendererPort>();
const waiters = new Map<string, Set<(renderer: InteractiveRendererPort | null) => void>>();

export function registerInteractiveRenderer(
	sessionId: string,
	renderer: InteractiveRendererPort
): () => void {
	renderers.set(sessionId, renderer);
	for (const resolve of waiters.get(sessionId) ?? []) resolve(renderer);
	waiters.delete(sessionId);
	return () => {
		if (renderers.get(sessionId) === renderer) renderers.delete(sessionId);
	};
}

export function getInteractiveRenderer(sessionId: string): InteractiveRendererPort | null {
	return renderers.get(sessionId) ?? null;
}

export function waitForInteractiveRenderer(
	sessionId: string,
	timeoutMs: number,
	signal?: AbortSignal
): Promise<InteractiveRendererPort> {
	const present = renderers.get(sessionId);
	if (present) return Promise.resolve(present);
	return new Promise((resolve, reject) => {
		if (signal?.aborted) return reject(new Error('Renderer registration was cancelled.'));
		let entries = waiters.get(sessionId);
		if (!entries) waiters.set(sessionId, (entries = new Set()));
		let finished = false;
		const cleanup = () => {
			clearTimeout(timer);
			signal?.removeEventListener('abort', onAbort);
			entries?.delete(onReady);
			if (entries?.size === 0) waiters.delete(sessionId);
		};
		const finish = (renderer: InteractiveRendererPort | null) => {
			if (finished) return;
			finished = true;
			cleanup();
			if (renderer) resolve(renderer);
			else reject(new Error('The interactive terminal renderer did not initialize.'));
		};
		const onReady = (renderer: InteractiveRendererPort | null) => finish(renderer);
		const onAbort = () => finish(null);
		const timer = setTimeout(() => finish(null), timeoutMs);
		entries.add(onReady);
		signal?.addEventListener('abort', onAbort, { once: true });
	});
}
