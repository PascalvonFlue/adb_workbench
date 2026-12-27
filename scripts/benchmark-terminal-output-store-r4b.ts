import { performance } from 'node:perf_hooks';
import { TerminalOutputStore } from '../src/lib/state/terminalOutputStore.ts';

const encoder = new TextEncoder();
const warmups = 2;
const samples = 7;

function populatedStore(lines = 5_000): TerminalOutputStore {
	const store = new TerminalOutputStore();
	for (let index = 0; index < lines; index++) {
		store.appendBytes('seed', 'stdout', encoder.encode(`line-${index}\n`));
	}
	store.getRenderSnapshot();
	return store;
}

function measure(name: string, prepare: () => () => void) {
	for (let index = 0; index < warmups; index++) prepare()();
	const elapsed: number[] = [];
	const heapDelta: number[] = [];
	const rssDelta: number[] = [];
	for (let index = 0; index < samples; index++) {
		const run = prepare();
		const before = process.memoryUsage();
		const started = performance.now();
		run();
		elapsed.push(performance.now() - started);
		const after = process.memoryUsage();
		heapDelta.push(after.heapUsed - before.heapUsed);
		rssDelta.push(after.rss - before.rss);
	}
	const ordered = [...elapsed].sort((left, right) => left - right);
	return {
		name,
		warmups,
		samples,
		medianMs: Number(ordered[Math.floor(samples / 2)].toFixed(3)),
		minMs: Number(ordered[0].toFixed(3)),
		maxMs: Number(ordered.at(-1)!.toFixed(3)),
		p90Ms: Number(ordered[Math.ceil(samples * 0.9) - 1].toFixed(3)),
		medianHeapDeltaBytes: Math.round([...heapDelta].sort((a, b) => a - b)[3]),
		medianRssDeltaBytes: Math.round([...rssDelta].sort((a, b) => a - b)[3])
	};
}

const smallCommand = measure('small command result, 40 lines', () => {
	const store = new TerminalOutputStore();
	return () => {
		for (let index = 0; index < 40; index++) {
			store.appendBytes('small', 'stdout', encoder.encode(`result-${index}\n`));
		}
		store.finishExecution('small');
		store.dispose();
	};
});

const sustainedLines = measure('sustained line output, 1,000 lines on full scrollback', () => {
	const store = populatedStore();
	return () => {
		for (let index = 0; index < 1_000; index++) {
			store.appendBytes(
				'lines',
				index % 2 ? 'stdout' : 'stderr',
				encoder.encode(`record-${index}\n`)
			);
		}
		store.getStats();
		store.dispose();
	};
});

const largePartial = measure('large partial line, 2 MiB cumulative UTF-8 input', () => {
	const store = populatedStore();
	const chunk = encoder.encode('P'.repeat(16_384));
	return () => {
		for (let index = 0; index < 128; index++) store.appendBytes('partial', 'stdout', chunk);
		store.getStats();
		store.dispose();
	};
});

const splitUtf8 = measure('split UTF-8 sequences, 10,000 emoji across byte boundaries', () => {
	const store = new TerminalOutputStore();
	const bytes = encoder.encode('🛰️'.repeat(10_000));
	return () => {
		for (let offset = 0; offset < bytes.length; offset += 1) {
			store.appendBytes('utf8', 'stdout', bytes.subarray(offset, offset + 1));
		}
		store.finishExecution('utf8');
		store.getStats();
		store.dispose();
	};
});

const snapshotReuse = measure('100 unchanged snapshots at full scrollback', () => {
	const store = populatedStore();
	store.getRenderSnapshot();
	return () => {
		let snapshot = store.getRenderSnapshot();
		for (let index = 0; index < 100; index++) {
			const next = store.getRenderSnapshot();
			if (next !== snapshot) throw new Error('unchanged snapshot identity changed');
			snapshot = next;
		}
		store.dispose();
	};
});

const repeatedEviction = measure('10,000 appended lines with repeated scrollback eviction', () => {
	const store = populatedStore();
	return () => {
		for (let index = 0; index < 10_000; index++) {
			store.appendBytes('evict', 'stdout', encoder.encode(`evict-${index}\n`));
		}
		store.getStats();
		store.dispose();
	};
});

const clearAppend = measure('clear then append 1,000 lines, ten repetitions', () => {
	const store = populatedStore();
	return () => {
		for (let pass = 0; pass < 10; pass++) {
			store.clear();
			for (let index = 0; index < 1_000; index++) {
				store.appendBytes('clear', 'stderr', encoder.encode(`pass-${pass}-${index}\n`));
			}
			store.getRenderSnapshot();
		}
		store.dispose();
	};
});

const hiddenStores = measure('16 stores, hidden updates and active session switching', () => {
	const stores = Array.from({ length: 16 }, () => populatedStore(128));
	return () => {
		for (let index = 0; index < 1_000; index++) {
			stores[index % stores.length].appendBytes(
				'hidden',
				'stdout',
				encoder.encode(`update-${index}\n`)
			);
			stores[0].getRenderSnapshot();
		}
		for (const store of stores) store.dispose();
	};
});

console.log(
	JSON.stringify(
		{
			method:
				'Opt-in Node benchmark of the production TerminalOutputStore; excludes Svelte, xterm, browser and WebView work',
			runtime: process.version,
			memoryNote:
				'Heap and RSS deltas are single-process observations without forced GC; they are noisy and are not retained-memory estimates.',
			workloads: [
				smallCommand,
				sustainedLines,
				largePartial,
				splitUtf8,
				snapshotReuse,
				repeatedEviction,
				clearAppend,
				hiddenStores
			]
		},
		null,
		2
	)
);
