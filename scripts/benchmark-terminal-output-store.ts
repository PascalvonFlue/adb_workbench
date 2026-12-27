import { performance } from 'node:perf_hooks';
import { TerminalOutputStore } from '../src/lib/state/terminalOutputStore.ts';

const encoder = new TextEncoder();
const warmups = 2;
const samples = 7;

function populatedStore(session = 'bench'): TerminalOutputStore {
	const store = new TerminalOutputStore();
	for (let line = 0; line < 5_000; line++) {
		store.appendBytes(
			session,
			'stdout',
			encoder.encode(`row-${line.toString().padStart(4, '0')}\n`)
		);
	}
	return store;
}

function measure(name: string, prepare: () => () => void) {
	for (let index = 0; index < warmups; index++) prepare()();
	const times: number[] = [];
	let cpuMicros = 0;
	let heapDelta = 0;
	for (let index = 0; index < samples; index++) {
		const workload = prepare();
		const beforeHeap = process.memoryUsage().heapUsed;
		const beforeCpu = process.cpuUsage();
		const start = performance.now();
		workload();
		times.push(performance.now() - start);
		const cpu = process.cpuUsage(beforeCpu);
		cpuMicros += cpu.user + cpu.system;
		heapDelta += process.memoryUsage().heapUsed - beforeHeap;
	}
	const ordered = [...times].sort((a, b) => a - b);
	return {
		name,
		warmups,
		samples,
		medianMs: Number(ordered[Math.floor(ordered.length / 2)].toFixed(3)),
		meanMs: Number((times.reduce((sum, value) => sum + value, 0) / times.length).toFixed(3)),
		meanCpuMs: Number((cpuMicros / samples / 1_000).toFixed(3)),
		meanHeapDeltaBytes: Math.round(heapDelta / samples)
	};
}

function snapshotAllocationCounts(store: TerminalOutputStore, count: number) {
	let previous = store.getRenderSnapshot();
	let lineObjects = 0;
	let segmentObjects = 0;
	for (let sample = 0; sample < count; sample++) {
		const next = store.getRenderSnapshot();
		for (let line = 0; line < next.length; line++) {
			if (next[line] !== previous[line]) lineObjects++;
			for (let segment = 0; segment < (next[line]?.segments.length ?? 0); segment++) {
				if (next[line]?.segments[segment] !== previous[line]?.segments[segment]) segmentObjects++;
			}
		}
		previous = next;
	}
	return { calls: count, lineObjects, segmentObjects };
}

function appendSnapshotAllocationCounts(store: TerminalOutputStore, count: number) {
	let previous = store.getRenderSnapshot();
	let outerArrays = 0;
	let lineObjects = 0;
	let segmentObjects = 0;
	for (let sample = 0; sample < count; sample++) {
		store.appendBytes('visible', 'stdout', encoder.encode('x'));
		const next = store.getRenderSnapshot();
		if (next !== previous) outerArrays++;
		for (let line = 0; line < next.length; line++) {
			if (next[line] !== previous[line]) lineObjects++;
			for (let segment = 0; segment < (next[line]?.segments.length ?? 0); segment++) {
				if (next[line]?.segments[segment] !== previous[line]?.segments[segment]) segmentObjects++;
			}
		}
		previous = next;
	}
	return { calls: count, outerArrays, lineObjects, segmentObjects };
}

const snapshotStore = populatedStore('snapshot');
const snapshotCount = 100;
const emptySnapshot = measure('snapshot empty scrollback', () => {
	const store = new TerminalOutputStore();
	return () => {
		for (let index = 0; index < snapshotCount; index++) store.getRenderSnapshot();
	};
});
const partialSnapshot = measure('snapshot 128 retained lines', () => {
	const store = new TerminalOutputStore();
	for (let line = 0; line < 128; line++) {
		store.appendBytes('partial-snapshot', 'stdout', encoder.encode(`partial-${line}\n`));
	}
	return () => {
		for (let index = 0; index < snapshotCount; index++) store.getRenderSnapshot();
	};
});
const snapshotTiming = measure('snapshot at 5,000 retained lines', () => () => {
	for (let index = 0; index < snapshotCount; index++) snapshotStore.getRenderSnapshot();
});
const snapshotObjects = snapshotAllocationCounts(snapshotStore, snapshotCount);
const visibleMutationCount = 100;
const visibleSnapshot = measure('visible append plus snapshot at full scrollback', () => {
	const store = populatedStore('visible');
	return () => {
		for (let index = 0; index < visibleMutationCount; index++) {
			store.appendBytes('visible', 'stdout', encoder.encode('x'));
			store.getRenderSnapshot();
		}
	};
});
const visibleObjects = appendSnapshotAllocationCounts(
	populatedStore('visible-counts'),
	visibleMutationCount
);

const appendSmall = measure('small frequent chunks with full scrollback', () => {
	const store = populatedStore('small');
	let batch = 0;
	return () => {
		for (let index = 0; index < 1_000; index++) {
			store.appendBytes(
				'small',
				index % 2 ? 'stdout' : 'stderr',
				encoder.encode(`chunk-${batch++}\n`)
			);
		}
		store.getStats();
	};
});
const appendLarge = measure('large 16 KiB chunks with full scrollback', () => {
	const store = populatedStore('large');
	const chunk = encoder.encode(`${'L'.repeat(16_383)}\n`);
	return () => {
		for (let index = 0; index < 32; index++) store.appendBytes('large', 'stdout', chunk);
		store.getStats();
	};
});
const appendLongPartial = measure('long partial lines with full scrollback', () => {
	const store = populatedStore('partial');
	const chunk = encoder.encode('P'.repeat(4_096));
	return () => {
		for (let index = 0; index < 80; index++) store.appendBytes('partial', 'stdout', chunk);
		store.getStats();
	};
});
const appendMixed = measure('mixed channels on partial lines with full scrollback', () => {
	const store = populatedStore('mixed');
	let batch = 0;
	return () => {
		for (let index = 0; index < 500; index++) {
			store.appendBytes('mixed', 'stdout', encoder.encode(`out-${batch}|`));
			store.appendBytes('mixed', 'stderr', encoder.encode(`err-${batch++}\n`));
		}
		store.getStats();
	};
});
const multipleSessions = measure('hidden-session updates refreshing selected snapshot', () => {
	const stores = Array.from({ length: 4 }, (_, index) => populatedStore(`multi-${index}`));
	return () => {
		for (let index = 0; index < 200; index++) {
			stores[1].appendBytes('multi-1', 'stdout', encoder.encode(`hidden-${index}\n`));
			stores[0].getRenderSnapshot();
		}
		stores.forEach((store) => store.dispose());
	};
});

const retainedStore = populatedStore('stats');
const report = {
	method:
		'Node synthetic store benchmark; no component, browser, WebView, or painting work is included',
	workloadSetup:
		'5,000 synthetic rows; each measurement uses two warmups and seven samples; setup is outside append timing where applicable',
	snapshot: {
		empty: emptySnapshot,
		partial: partialSnapshot,
		full: {
			...snapshotTiming,
			iterationsPerSample: snapshotCount,
			observedNewObjects: snapshotObjects
		},
		visibleAppend: {
			...visibleSnapshot,
			iterationsPerSample: visibleMutationCount,
			observedNewObjects: visibleObjects
		}
	},
	appendAndEviction: [appendSmall, appendLarge, appendLongPartial, appendMixed, multipleSessions],
	retained: retainedStore.getStats()
};
console.log(JSON.stringify(report, null, 2));
