import type { TerminalOutputChannel } from '#lib/types/terminal.types.ts';

export const TERMINAL_MAX_RETAINED_LINES = 5_000;
export const TERMINAL_MAX_RETAINED_TEXT_BYTES = 2 * 1024 * 1024;
export const TERMINAL_MAX_RETAINED_SEGMENTS = 8_192;
export const TERMINAL_MAX_LINE_CHARS = 16_384;
const MAX_SEGMENT_CHARS = 4_096;
const MAX_SEGMENTS_PER_LINE = 64;

export type StoredOutputChannel = TerminalOutputChannel | 'prompt' | 'status';

export interface TerminalTextSegment {
	readonly channel: StoredOutputChannel;
	readonly text: string;
}

export interface TerminalOutputLine {
	readonly id: number;
	readonly segments: readonly TerminalTextSegment[];
	readonly continuation: boolean;
}

interface MutableLine {
	id: number;
	segments: TerminalTextSegment[];
	characters: number;
	bytes: number;
	continuation: boolean;
	renderSnapshot?: TerminalOutputLine;
}

interface StoreStats {
	lines: number;
	textBytes: number;
	segments: number;
}

/**
 * Non-reactive, per-session scrollback. Text-byte accounting uses UTF-8 bytes after
 * sanitization. Allocator/string/array/object overhead is additional heap memory.
 */
export class TerminalOutputStore {
	private readonly encoder = new TextEncoder();
	private readonly decoders = new Map<string, Map<TerminalOutputChannel, TextDecoder>>();
	private lines: Array<MutableLine | undefined> = [];
	private lineHead = 0;
	private current!: MutableLine;
	private nextLineId = 1;
	private retainedTextBytes = 0;
	private retainedSegments = 0;
	private renderSnapshot: readonly TerminalOutputLine[] | undefined;
	private renderSnapshotDirty = true;
	private disposed = false;

	constructor() {
		this.startLine(false);
	}

	getLines(): readonly TerminalOutputLine[] {
		return this.getRenderSnapshot();
	}

	/**
	 * Returns a revision snapshot for Svelte rendering. Changed lines receive a new immutable view;
	 * unchanged lines reuse their view and segment records. The outer array is rebuilt only after a
	 * store mutation. Text strings are shared; this is not a second retained output buffer.
	 */
	getRenderSnapshot(): readonly TerminalOutputLine[] {
		if (!this.renderSnapshotDirty && this.renderSnapshot) return this.renderSnapshot;
		const snapshot: TerminalOutputLine[] = [];
		for (let index = this.lineHead; index < this.lines.length; index++) {
			const line = this.lines[index];
			if (!line) continue;
			line.renderSnapshot ??= {
				id: line.id,
				continuation: line.continuation,
				segments: line.segments.slice()
			};
			snapshot.push(line.renderSnapshot);
		}
		this.renderSnapshot = snapshot;
		this.renderSnapshotDirty = false;
		return snapshot;
	}

	getStats(): StoreStats {
		let lines = 0;
		for (let index = this.lineHead; index < this.lines.length; index++) {
			if (this.lines[index]?.segments.length) lines++;
		}
		return {
			lines,
			textBytes: this.retainedTextBytes,
			segments: this.retainedSegments
		};
	}

	appendBytes(executionId: string, channel: TerminalOutputChannel, bytes: Uint8Array): boolean {
		if (this.disposed) return false;
		let byChannel = this.decoders.get(executionId);
		if (!byChannel) {
			byChannel = new Map();
			this.decoders.set(executionId, byChannel);
		}
		let decoder = byChannel.get(channel);
		if (!decoder) {
			decoder = new TextDecoder('utf-8', { fatal: false });
			byChannel.set(channel, decoder);
		}
		const decoded = decoder.decode(bytes, { stream: true });
		return this.appendText(channel, sanitizeTerminalText(decoded));
	}

	finishExecution(executionId: string): boolean {
		const byChannel = this.decoders.get(executionId);
		if (!byChannel) return !this.disposed;
		let accepted = true;
		for (const [channel, decoder] of byChannel) {
			const tail = decoder.decode();
			if (tail && !this.appendText(channel, sanitizeTerminalText(tail))) accepted = false;
		}
		this.decoders.delete(executionId);
		return accepted && !this.disposed;
	}

	appendPrompt(text: string): boolean {
		return this.appendLocal('prompt', text);
	}

	appendStatus(text: string): boolean {
		return this.appendLocal('status', text);
	}

	clear(): void {
		if (this.disposed) return;
		this.lines.length = 0;
		this.lineHead = 0;
		this.retainedTextBytes = 0;
		this.retainedSegments = 0;
		this.invalidateRenderSnapshot();
		this.current = undefined!;
		this.startLine(false);
		// Keep decoders: a UTF-8 code point split across the clear remains decodable.
	}

	dispose(): void {
		this.disposed = true;
		this.decoders.clear();
		this.lines.length = 0;
		this.lineHead = 0;
		this.retainedTextBytes = 0;
		this.retainedSegments = 0;
		this.invalidateRenderSnapshot();
		this.current = undefined!;
	}

	private appendLocal(channel: 'prompt' | 'status', text: string): boolean {
		if (this.disposed) return false;
		if (this.current.segments.length > 0) this.startLine(false);
		const accepted = this.appendText(channel, sanitizeTerminalText(text));
		this.startLine(false);
		return accepted;
	}

	private appendText(channel: StoredOutputChannel, text: string): boolean {
		if (this.disposed) return false;
		let start = 0;
		for (let index = 0; index <= text.length; index++) {
			if (index !== text.length && text.charCodeAt(index) !== 10) continue;
			if (!this.appendLineText(channel, text.slice(start, index))) return false;
			if (index < text.length) this.startLine(false);
			start = index + 1;
		}
		return true;
	}

	private appendLineText(channel: StoredOutputChannel, text: string): boolean {
		let offset = 0;
		while (offset < text.length) {
			if (
				this.current.characters >= TERMINAL_MAX_LINE_CHARS ||
				(this.current.segments.length >= MAX_SEGMENTS_PER_LINE &&
					this.current.segments[this.current.segments.length - 1]?.channel !== channel)
			) {
				this.startLine(true);
			}
			const lineSpace = TERMINAL_MAX_LINE_CHARS - this.current.characters;
			const segmentSpace =
				MAX_SEGMENT_CHARS -
				(this.current.segments.at(-1)?.channel === channel
					? this.current.segments.at(-1)!.text.length
					: 0);
			const length = safeSliceLength(text, offset, Math.min(lineSpace, segmentSpace));
			if (length <= 0) {
				this.startLine(true);
				continue;
			}
			const piece = text.slice(offset, offset + length);
			if (!this.appendSegment(channel, piece)) return false;
			offset += length;
		}
		return true;
	}

	private appendSegment(channel: StoredOutputChannel, text: string): boolean {
		const byteLength = this.encoder.encode(text).byteLength;
		this.makeByteRoom(byteLength);
		let previous = this.current.segments.at(-1);
		if (previous?.channel === channel && previous.text.length + text.length <= MAX_SEGMENT_CHARS) {
			const combined = { channel, text: previous.text + text };
			this.current.segments[this.current.segments.length - 1] = combined;
			this.current.characters += text.length;
			this.current.bytes += byteLength;
			this.retainedTextBytes += byteLength;
			this.current.renderSnapshot = undefined;
			this.invalidateRenderSnapshot();
			return this.retainedTextBytes <= TERMINAL_MAX_RETAINED_TEXT_BYTES;
		}

		if (this.current.segments.length >= MAX_SEGMENTS_PER_LINE) this.startLine(true);
		this.makeSegmentRoom();
		previous = this.current.segments.at(-1);
		if (previous?.channel === channel && previous.text.length + text.length <= MAX_SEGMENT_CHARS) {
			this.current.segments[this.current.segments.length - 1] = {
				channel,
				text: previous.text + text
			};
		} else {
			this.current.segments.push({ channel, text });
			this.retainedSegments++;
		}
		this.current.characters += text.length;
		this.current.bytes += byteLength;
		this.retainedTextBytes += byteLength;
		this.current.renderSnapshot = undefined;
		this.invalidateRenderSnapshot();
		return this.retainedTextBytes <= TERMINAL_MAX_RETAINED_TEXT_BYTES;
	}

	private startLine(continuation: boolean): void {
		if (this.current && this.current.continuation !== continuation) {
			this.current.continuation = continuation;
			this.current.renderSnapshot = undefined;
			this.invalidateRenderSnapshot();
		}
		while (this.activeLineCount() >= TERMINAL_MAX_RETAINED_LINES) this.removeOldestLine();
		this.current = {
			id: this.nextLineId++,
			segments: [],
			characters: 0,
			bytes: 0,
			continuation: false
		};
		this.lines.push(this.current);
		this.invalidateRenderSnapshot();
	}

	private makeByteRoom(required: number): void {
		if (required > TERMINAL_MAX_RETAINED_TEXT_BYTES)
			throw new RangeError('Terminal chunk exceeds store limit');
		while (this.retainedTextBytes + required > TERMINAL_MAX_RETAINED_TEXT_BYTES) {
			if (this.activeLineCount() === 1) this.startLine(true);
			this.removeOldestLine();
		}
	}

	private makeSegmentRoom(): void {
		while (this.retainedSegments >= TERMINAL_MAX_RETAINED_SEGMENTS) {
			if (this.activeLineCount() === 1) this.startLine(true);
			this.removeOldestLine();
		}
	}

	private activeLineCount(): number {
		return this.lines.length - this.lineHead;
	}

	private removeOldestLine(): void {
		const removed = this.lines[this.lineHead];
		if (!removed) return;
		this.lines[this.lineHead] = undefined;
		this.lineHead++;
		this.retainedTextBytes -= removed.bytes;
		this.retainedSegments -= removed.segments.length;
		this.invalidateRenderSnapshot();
		// Release dead line references immediately and amortize array compaction across evictions.
		if (this.lineHead > 256 && this.lineHead * 2 >= this.lines.length) {
			this.lines = this.lines.slice(this.lineHead);
			this.lineHead = 0;
		}
	}

	private invalidateRenderSnapshot(): void {
		this.renderSnapshotDirty = true;
		this.renderSnapshot = undefined;
	}
}

function safeSliceLength(text: string, start: number, maxLength: number): number {
	if (maxLength <= 0) return 0;
	let end = Math.min(start + maxLength, text.length);
	if (end < text.length) {
		const last = text.charCodeAt(end - 1);
		const next = text.charCodeAt(end);
		if (last >= 0xd800 && last <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) end--;
	}
	return end - start;
}

/** Makes terminal control and bidi characters visible; markup remains ordinary text. */
export function sanitizeTerminalText(input: string): string {
	let result = '';
	for (let index = 0; index < input.length; index++) {
		const code = input.charCodeAt(index);
		if (code === 13) {
			if (input.charCodeAt(index + 1) === 10) {
				result += '\n';
				index++;
			} else result += '␍';
		} else if (code === 27) result += '␛';
		else if (code === 9 || code === 10) result += input[index];
		else if (code < 32) result += String.fromCharCode(0x2400 + code);
		else if (code === 127) result += '␡';
		else if (code >= 0x80 && code <= 0x9f) result += unicodeLabel(code);
		else if (code === 0x2028 || code === 0x2029 || isBidiControl(code))
			result += unicodeLabel(code);
		else if (code >= 0xd800 && code <= 0xdbff) {
			const next = input.charCodeAt(index + 1);
			if (next >= 0xdc00 && next <= 0xdfff) {
				result += input[index] + input[index + 1];
				index++;
			} else result += '�';
		} else if (code >= 0xdc00 && code <= 0xdfff) result += '�';
		else result += input[index];
	}
	return result;
}

function isBidiControl(code: number): boolean {
	return (
		code === 0x061c ||
		code === 0x200e ||
		code === 0x200f ||
		(code >= 0x202a && code <= 0x202e) ||
		(code >= 0x2066 && code <= 0x2069)
	);
}

function unicodeLabel(code: number): string {
	return `⟦U+${code.toString(16).toUpperCase().padStart(4, '0')}⟧`;
}
