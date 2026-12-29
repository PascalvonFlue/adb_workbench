export const INTERACTIVE_INPUT_MAX_REQUEST = 16 * 1024;
export const INTERACTIVE_INPUT_MAX_PENDING_BYTES = 64 * 1024;
export const INTERACTIVE_INPUT_MAX_PENDING_ITEMS = 256;
export const INTERACTIVE_INPUT_RETRY_DELAYS_MS = [80, 180, 350] as const;
export const INTERACTIVE_RENDERER_CALLBACK_TIMEOUT_MS = 4_000;

export function splitInteractiveInput(bytes: Uint8Array): Uint8Array[] {
	const chunks: Uint8Array[] = [];
	for (let offset = 0; offset < bytes.byteLength; offset += INTERACTIVE_INPUT_MAX_REQUEST) {
		chunks.push(bytes.slice(offset, offset + INTERACTIVE_INPUT_MAX_REQUEST));
	}
	return chunks;
}

const interactiveTextEncoder = new TextEncoder();

/** Encodes into a fixed-size scratch buffer; oversized events are rejected without a full copy. */
export function encodeInteractiveText(input: string): Uint8Array | null {
	const scratch = new Uint8Array(INTERACTIVE_INPUT_MAX_PENDING_BYTES);
	const result = interactiveTextEncoder.encodeInto(input, scratch);
	if (result.read !== input.length) return null;
	return scratch.slice(0, result.written);
}

/** Encodes one user-entered line and its Enter carriage return within the existing pending-byte limit. */
export function encodeInteractiveLine(input: string): Uint8Array | null {
	if (input.length === 0) return null;
	for (const character of input) {
		const code = character.codePointAt(0)!;
		if (code <= 0x1f || (code >= 0x7f && code <= 0x9f) || code === 0x2028 || code === 0x2029)
			return null;
	}
	const bytes = new Uint8Array(INTERACTIVE_INPUT_MAX_PENDING_BYTES);
	const result = interactiveTextEncoder.encodeInto(
		input,
		bytes.subarray(0, INTERACTIVE_INPUT_MAX_PENDING_BYTES - 1)
	);
	if (result.read !== input.length) return null;
	bytes[result.written] = 0x0d;
	return bytes.slice(0, result.written + 1);
}

/** xterm's binary event is a Latin-1 string whose code units represent exact octets. */
export function encodeInteractiveBinary(input: string): Uint8Array | null {
	if (input.length > INTERACTIVE_INPUT_MAX_PENDING_BYTES) return null;
	return Uint8Array.from(input, (character) => character.charCodeAt(0) & 0xff);
}

export function clampTerminalSize(rows: number, columns: number) {
	return {
		rows: Math.max(1, Math.min(200, Math.floor(rows))),
		columns: Math.max(1, Math.min(240, Math.floor(columns)))
	};
}

/** Acknowledgement is gated on renderer processing, never callback receipt or write submission. */
export async function writeThenAcknowledge(
	bytes: Uint8Array,
	write: (chunk: Uint8Array) => Promise<void>,
	acknowledge: () => Promise<void>
): Promise<void> {
	await write(bytes);
	await acknowledge();
}

/** Keep output activation behind completed renderer registration; the caller owns failure cleanup. */
export async function activateAfterRendererReady<R>(
	waitForRenderer: () => Promise<R>,
	activate: () => Promise<void>
): Promise<R> {
	const renderer = await waitForRenderer();
	await activate();
	return renderer;
}

export function isInputBackpressure(error: unknown): boolean {
	let text = String(error);
	try {
		text += ` ${JSON.stringify(error)}`;
	} catch {
		// Preserve safe fallback matching for non-serializable Tauri error values.
	}
	return text.includes('inputBackpressure') || text.includes('InputBackpressure');
}

/** Bounded per-execution queue. The in-flight item remains charged until its IPC result settles. */
export class InteractiveInputQueue {
	#items: Uint8Array[] = [];
	#bytes = 0;
	#running = false;
	#closed = false;
	#blocked = false;
	#abort = new AbortController();
	#send: (bytes: Uint8Array) => Promise<unknown>;
	#onFailure: (message: string) => void;
	#retryDelays: readonly number[];

	constructor(
		send: (bytes: Uint8Array) => Promise<unknown>,
		onFailure: (message: string) => void,
		retryDelays: readonly number[] = INTERACTIVE_INPUT_RETRY_DELAYS_MS
	) {
		this.#send = send;
		this.#onFailure = onFailure;
		this.#retryDelays = retryDelays;
	}

	get pendingBytes() {
		return this.#bytes;
	}

	get pendingItems() {
		return this.#items.length;
	}

	get closed() {
		return this.#closed;
	}

	enqueue(bytes: Uint8Array): boolean {
		if (this.#closed || this.#blocked || bytes.byteLength === 0) return false;
		const itemCount = Math.ceil(bytes.byteLength / INTERACTIVE_INPUT_MAX_REQUEST);
		if (
			this.#bytes + bytes.byteLength > INTERACTIVE_INPUT_MAX_PENDING_BYTES ||
			this.#items.length + itemCount > INTERACTIVE_INPUT_MAX_PENDING_ITEMS
		) {
			this.#onFailure('Input was rejected because the local shell input queue is full.');
			return false;
		}
		const chunks = splitInteractiveInput(bytes);
		this.#bytes += bytes.byteLength;
		this.#items.push(...chunks);
		void this.#pump();
		return true;
	}

	close() {
		if (this.#closed) return;
		this.#closed = true;
		this.#abort.abort();
		this.#items = [];
		this.#bytes = 0;
	}

	async #pump() {
		if (this.#running || this.#closed || this.#blocked) return;
		this.#running = true;
		try {
			while (!this.#closed && !this.#blocked && this.#items.length) {
				const head = this.#items[0];
				let attempt = 0;
				while (!this.#closed) {
					try {
						await this.#send(head);
						if (this.#closed) return;
						this.#items.shift();
						this.#bytes -= head.byteLength;
						break;
					} catch (error) {
						if (!isInputBackpressure(error) || attempt >= this.#retryDelays.length) {
							this.#blocked = true;
							this.#onFailure(
								isInputBackpressure(error)
									? 'The shell remained under input pressure. Later input is paused to preserve byte order.'
									: 'Input delivery became uncertain. Later input is paused to avoid duplicating or reordering bytes.'
							);
							return;
						}
						const delay = this.#retryDelays[attempt++];
						await new Promise<void>((resolve) => {
							const finish = () => {
								clearTimeout(timer);
								this.#abort.signal.removeEventListener('abort', onAbort);
								resolve();
							};
							const timer = setTimeout(finish, delay);
							const onAbort = () => {
								finish();
							};
							this.#abort.signal.addEventListener('abort', onAbort, { once: true });
						});
					}
				}
			}
		} finally {
			this.#running = false;
		}
	}
}
