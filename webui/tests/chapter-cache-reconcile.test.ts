import assert from 'node:assert/strict';
import test from 'node:test';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { MemoryRouter } from 'react-router-dom';
import { QueryClient, QueryClientProvider, QueryObserver } from '@tanstack/react-query';
import { fileURLToPath } from 'node:url';
import { createServer } from 'vite';

function installMockEventSource(t) {
	const original = Object.getOwnPropertyDescriptor(globalThis, 'EventSource');
	const instances = [];
	class MockEventSource {
		constructor(url) {
			this.url = url;
			this.listeners = new Map();
			this.closed = false;
			this.onopen = null;
			this.onerror = null;
			instances.push(this);
		}
		addEventListener(name, handler) {
			let handlers = this.listeners.get(name);
			if (!handlers) this.listeners.set(name, (handlers = new Set()));
			handlers.add(handler);
		}
		close() { this.closed = true; }
		emit(name, data) {
			for (const handler of this.listeners.get(name) ?? []) handler({ data: JSON.stringify(data) });
		}
	}
	globalThis.EventSource = MockEventSource;
	t.after(() => {
		if (original) Object.defineProperty(globalThis, 'EventSource', original);
		else delete globalThis.EventSource;
	});
	return instances;
}

async function makeVite() {
	return createServer({
		root: fileURLToPath(new URL('../', import.meta.url)),
		configFile: false,
		logLevel: 'silent',
		appType: 'custom',
		server: { middlewareMode: true }
	});
}

async function until(predicate) {
	for (let attempt = 0; attempt < 1000; attempt++) {
		if (predicate()) return;
		await new Promise((resolve) => setImmediate(resolve));
	}
	assert.fail('timed out waiting for query refetch');
}

const runningStatus = {
	status: 'running',
	generation: 1,
	total: 10,
	processed: 4,
	startedAt: 1_700_000_000,
	finishedAt: null,
	durationMs: null,
	error: null,
	result: null,
	cancelRequested: false
};

test('reconcile helpers derive display status, progress, elapsed and queue activity', async () => {
	const vite = await makeVite();
	try {
		const helpers = await vite.ssrLoadModule('/src/pages/settings/chapterCacheReconcileModel.ts');
		assert.equal(helpers.reconcileDisplayStatus(undefined), 'idle');
		assert.equal(helpers.reconcileDisplayStatus(runningStatus), 'running');
		assert.equal(
			helpers.reconcileDisplayStatus({ ...runningStatus, cancelRequested: true }),
			'cancelling'
		);
		assert.equal(helpers.isReconcileRunning(runningStatus), true);
		assert.equal(helpers.isReconcileTerminal(runningStatus), false);
		assert.equal(helpers.isReconcileTerminal({ ...runningStatus, status: 'completed' }), true);
		assert.equal(helpers.reconcileProgressRatio({ ...runningStatus, total: 0 }), null);
		assert.equal(helpers.reconcileProgressRatio(runningStatus), 0.4);
		assert.equal(helpers.reconcileProgressRatio({ ...runningStatus, processed: 20 }), 1);
		assert.equal(helpers.reconcileElapsedMs(runningStatus, 1_700_000_005_000), 5000);
		assert.equal(
			helpers.reconcileElapsedMs(
				{ ...runningStatus, status: 'completed', durationMs: 12_345 },
				0
			),
			12_345
		);
		assert.equal(
			helpers.queueSummaryActive({ running: false, queued: 0, downloading: 0, paused: 0 }),
			false
		);
		assert.equal(
			helpers.queueSummaryActive({ running: false, queued: 0, downloading: 1, paused: 0 }),
			true
		);
		assert.equal(
			helpers.queueSummaryActive({ running: false, queued: 0, downloading: 0, paused: 2 }),
			true
		);
	} finally {
		await vite.close();
	}
});

test('reconcile merge keeps newer runs and terminal state, monotonic progress and sticky cancel', async () => {
	const vite = await makeVite();
	try {
		const model = await vite.ssrLoadModule('/src/pages/settings/chapterCacheReconcileModel.ts');
		const completed = {
			...runningStatus,
			status: 'completed',
			processed: 10,
			finishedAt: 1_700_000_010,
			durationMs: 10_000
		};
		const newerRun = {
			...runningStatus,
			generation: 2,
			startedAt: 1_700_000_100,
			total: 3,
			processed: 0
		};

		assert.equal(model.isReconcileClearBlocked(undefined), true);
		assert.equal(model.isReconcileClearBlocked(null), true);
		assert.equal(model.isReconcileClearBlocked(runningStatus), true);
		assert.equal(model.isReconcileClearBlocked({ ...runningStatus, status: 'idle' }), false);
		assert.equal(model.isReconcileClearBlocked(completed), false);

		assert.equal(model.reconcileTerminalKey(runningStatus), null);
		assert.equal(
			model.reconcileTerminalKey(completed),
			'1:completed'
		);

		// A newer generation wins even over an older terminal result.
		assert.equal(model.mergeReconcileStatus(completed, newerRun), newerRun);
		// A stale response from an older run is ignored.
		assert.equal(
			model.mergeReconcileStatus(newerRun, completed),
			newerRun
		);
		// Within one run terminal beats running in either direction.
		assert.equal(
			model.mergeReconcileStatus(runningStatus, completed).status,
			'completed'
		);
		assert.equal(
			model.mergeReconcileStatus(completed, runningStatus).status,
			'completed'
		);
		// Processed only moves forward within the same run.
		const progressed = { ...runningStatus, processed: 8 };
		assert.equal(
			model.mergeReconcileStatus(progressed, runningStatus).processed,
			8
		);
		assert.equal(
			model.mergeReconcileStatus(runningStatus, progressed).processed,
			8
		);
		// A cancel request stays sticky until the run finishes.
		const cancelling = { ...runningStatus, cancelRequested: true };
		const merged = model.mergeReconcileStatus(cancelling, progressed);
		assert.equal(merged.cancelRequested, true);
		assert.equal(merged.processed, 8);
		// A later terminal result from the same run wins.
		const failedLater = { ...runningStatus, status: 'failed', error: 'boom', finishedAt: 1_700_000_020 };
		assert.equal(model.mergeReconcileStatus(completed, failedLater).status, 'failed');
	} finally {
		await vite.close();
	}
});

test('reconcile merge and terminal key distinguish generations within the same second', async () => {
	const vite = await makeVite();
	try {
		const model = await vite.ssrLoadModule('/src/pages/settings/chapterCacheReconcileModel.ts');
		const first = {
			...runningStatus,
			generation: 1,
			status: 'completed',
			processed: 10,
			startedAt: 1_700_000_000,
			finishedAt: 1_700_000_010,
			durationMs: 10_000
		};
		const second = {
			...runningStatus,
			generation: 2,
			status: 'completed',
			processed: 3,
			startedAt: 1_700_000_000,
			finishedAt: 1_700_000_010,
			durationMs: 10_000
		};

		assert.equal(model.mergeReconcileStatus(first, second), second);
		assert.equal(model.mergeReconcileStatus(second, first), second);
		assert.equal(model.mergeReconcileStatus(second, { ...first, status: 'running' }).generation, 2);
		assert.notEqual(model.reconcileTerminalKey(first), model.reconcileTerminalKey(second));
		assert.equal(model.reconcileTerminalKey(first), '1:completed');
		assert.equal(model.reconcileTerminalKey(second), '2:completed');
	} finally {
		await vite.close();
	}
});

test('reconcile fetch invalidates chapter data once per terminal result', async (t) => {
	const vite = await makeVite();
	const qc = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 30_000 } } });
	const originalFetch = globalThis.fetch;
	const statuses = [];
	let requests = 0;
	let unsubscribeObserver;
	try {
		const { fetchChapterCacheReconcileStatus, qk } = await vite.ssrLoadModule('/src/api/hooks.ts');
		globalThis.fetch = async () =>
			({ ok: true, status: 200, json: async () => statuses.shift() });
		qc.setQueryData(['chapter', 7, 'pages'], { seeded: true });
		unsubscribeObserver = new QueryObserver(qc, {
			queryKey: ['chapter', 7, 'pages'],
			queryFn: async () => ++requests,
			staleTime: 30_000
		}).subscribe(() => {});
		const completed = {
			...runningStatus,
			status: 'completed',
			processed: 10,
			finishedAt: 1_700_000_010,
			durationMs: 10_000
		};
		statuses.push(completed);
		const fetched = await fetchChapterCacheReconcileStatus(qc);
		await until(() => requests === 1);
		assert.equal(fetched.status, 'completed');

		// Same terminal identity on the next focus/poll does not invalidate again.
		statuses.push(completed);
		await fetchChapterCacheReconcileStatus(qc);
		await new Promise((resolve) => setImmediate(resolve));
		assert.equal(requests, 1);

		// A new terminal result invalidates again.
		statuses.push({
			...completed,
			generation: completed.generation + 1,
			startedAt: completed.startedAt + 100,
			finishedAt: completed.finishedAt + 100
		});
		await fetchChapterCacheReconcileStatus(qc);
		await until(() => requests === 2);

		// Stale running poll response does not regress a newer cached progress snapshot.
		qc.setQueryData(qk.reconcile, { ...runningStatus, generation: 3, startedAt: 1_700_000_500, processed: 8 });
		statuses.push({ ...runningStatus, generation: 3, startedAt: 1_700_000_500, processed: 3 });
		const merged = await fetchChapterCacheReconcileStatus(qc);
		assert.equal(merged.processed, 8);
	} finally {
		globalThis.fetch = originalFetch;
		unsubscribeObserver?.();
		qc.clear();
		await vite.close();
	}
});

test('reconcile load failure keeps existing status visible with a retry warning', async () => {
	const vite = await makeVite();
	try {
		const { default: i18n } = await vite.ssrLoadModule('/src/i18n');
		await i18n.changeLanguage('en');
		const { ChapterCacheReconcile } = await vite.ssrLoadModule('/src/pages/settings/ChapterCacheReconcile.tsx');
		const { qk } = await vite.ssrLoadModule('/src/api/hooks.ts');
		const qc = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 0 } } });
		qc.setQueryData(qk.reconcile, runningStatus);
		const query = qc.getQueryCache().find({ queryKey: qk.reconcile });
		query.setState({ status: 'error', error: new Error('offline') });
		const tree = createElement(QueryClientProvider, { client: qc },
			createElement(MemoryRouter, null, createElement(ChapterCacheReconcile)));
		const markup = renderToStaticMarkup(tree);
		assert.match(markup, /data-testid="cache-reconcile-status"/);
		assert.match(markup, />Running</);
		assert.match(markup, /data-testid="cache-reconcile-progress"/);
		assert.match(markup, /settings-reconcile__warning/);
		assert.match(markup, /Could not load reconciliation status/);
		assert.match(markup, />Retry</);
		qc.clear();
	} finally {
		await vite.close();
	}
});

test('download SSE events invalidate the queue summary while progress is ignored', async (t) => {
	const instances = installMockEventSource(t);
	const vite = await makeVite();
	const qc = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 30_000 } } });
	let release;
	let unsubscribe;
	let observer;
	try {
		const { subscribeChapterCacheEvents, qk } = await vite.ssrLoadModule('/src/api/hooks.ts');
		const { acquireSseConnection } = await vite.ssrLoadModule('/src/api/sse.ts');
		let requests = 0;
		const summary = { running: false, queued: 0, downloading: 0, paused: 0, error: 0, finished: 0 };
		qc.setQueryData(qk.downloadSummary, summary);
		observer = new QueryObserver(qc, {
			queryKey: qk.downloadSummary,
			queryFn: async () => {
				requests += 1;
				return summary;
			},
			staleTime: 30_000
		}).subscribe(() => {});
		release = acquireSseConnection(true);
		unsubscribe = subscribeChapterCacheEvents(qc);
		const source = instances[0];
		assert.ok(source);
		source.onopen();
		await until(() => requests === 1);

		source.emit('download', { type: 'progress', chapterId: 7, downloaded: 1, total: 3 });
		await new Promise((resolve) => setImmediate(resolve));
		assert.equal(requests, 1);

		source.emit('download', { type: 'queued', chapterId: 7, downloaded: 0, total: 0 });
		await until(() => requests === 2);

		source.emit('download', { type: 'finished', chapterId: 7, downloaded: 3, total: 3 });
		await until(() => requests === 3);

		source.emit('running', { running: false });
		await until(() => requests === 4);
	} finally {
		unsubscribe?.();
		release?.();
		observer?.();
		qc.clear();
		await vite.close();
	}
});

test('formatDuration renders seconds, minutes and hours through locale catalogs', async () => {
	const vite = await makeVite();
	try {
		const { default: i18n } = await vite.ssrLoadModule('/src/i18n');
		const { formatDuration } = await vite.ssrLoadModule('/src/lib/format.ts');
		await i18n.changeLanguage('en');
		assert.equal(formatDuration(45_000), '45s');
		assert.equal(formatDuration(125_000), '2m 5s');
		assert.equal(formatDuration(3_661_000), '1h 1m');
		await i18n.changeLanguage('ru');
		assert.equal(formatDuration(45_000), '45 с');
		assert.equal(formatDuration(125_000), '2 мин 5 с');
		assert.equal(formatDuration(3_661_000), '1 ч 1 мин');
		await i18n.changeLanguage('zh-CN');
		assert.equal(formatDuration(45_000), '45 秒');
		assert.equal(formatDuration(125_000), '2 分 5 秒');
	} finally {
		await vite.close();
	}
});

test('reconcile SSE events update status, snapshot carries reconcile and terminal invalidates pages and stats', async (t) => {
	const instances = installMockEventSource(t);
	const vite = await makeVite();
	const qc = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 30_000 } } });
	const observers = [];
	let release;
	let unsubscribe;
	try {
		const { subscribeChapterCacheEvents, qk } = await vite.ssrLoadModule('/src/api/hooks.ts');
		const { acquireSseConnection } = await vite.ssrLoadModule('/src/api/sse.ts');
		const requests = { pages: 0, stats: 0 };
		qc.setQueryData(['chapter', 7, 'pages'], { seeded: true });
		qc.setQueryData(qk.chapterCache, { seeded: true });
		observers.push(new QueryObserver(qc, {
			queryKey: ['chapter', 7, 'pages'],
			queryFn: async () => ++requests.pages,
			staleTime: 30_000
		}).subscribe(() => {}));
		observers.push(new QueryObserver(qc, {
			queryKey: qk.chapterCache,
			queryFn: async () => ++requests.stats,
			staleTime: 30_000
		}).subscribe(() => {}));
		release = acquireSseConnection(true);
		unsubscribe = subscribeChapterCacheEvents(qc);
		const source = instances[0];
		assert.ok(source);
		source.onopen();
		await until(() => requests.pages === 1 && requests.stats === 1);

		source.emit('reconcile', runningStatus);
		await new Promise((resolve) => setImmediate(resolve));
		assert.equal(qc.getQueryData(qk.reconcile).status, 'running');
		assert.deepEqual(requests, { pages: 1, stats: 1 });

		source.emit('reconcile', { ...runningStatus, status: 'completed', processed: 10, finishedAt: 1_700_000_010, durationMs: 10_000 });
		await until(() => requests.pages === 2 && requests.stats === 2);
		assert.equal(qc.getQueryData(qk.reconcile).status, 'completed');

		// Duplicate terminal event and a stale running poll must not invalidate or overwrite again.
		source.emit('reconcile', { ...runningStatus, status: 'completed', processed: 10, finishedAt: 1_700_000_010, durationMs: 10_000 });
		source.emit('reconcile', runningStatus);
		await new Promise((resolve) => setImmediate(resolve));
		assert.equal(qc.getQueryData(qk.reconcile).status, 'completed');
		assert.deepEqual(requests, { pages: 2, stats: 2 });

		source.emit('snapshot', { type: 'snapshot', downloads: [], reconcile: { ...runningStatus, status: 'failed', error: 'boom', finishedAt: 1_700_000_020 } });
		await until(() => requests.pages === 3 && requests.stats === 3);
		assert.equal(qc.getQueryData(qk.reconcile).status, 'failed');
	} finally {
		unsubscribe?.();
		release?.();
		for (const observer of observers) observer();
		qc.clear();
		await vite.close();
	}
});

test('snapshot replaces cached reconcile regardless of generation and resets terminal invalidation', async (t) => {
	const instances = installMockEventSource(t);
	const vite = await makeVite();
	const qc = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 30_000 } } });
	const observers = [];
	let release;
	let unsubscribe;
	try {
		const { subscribeChapterCacheEvents, qk } = await vite.ssrLoadModule('/src/api/hooks.ts');
		const { acquireSseConnection } = await vite.ssrLoadModule('/src/api/sse.ts');
		const requests = { pages: 0, stats: 0 };
		qc.setQueryData(['chapter', 7, 'pages'], { seeded: true });
		qc.setQueryData(qk.chapterCache, { seeded: true });
		observers.push(new QueryObserver(qc, {
			queryKey: ['chapter', 7, 'pages'],
			queryFn: async () => ++requests.pages,
			staleTime: 30_000
		}).subscribe(() => {}));
		observers.push(new QueryObserver(qc, {
			queryKey: qk.chapterCache,
			queryFn: async () => ++requests.stats,
			staleTime: 30_000
		}).subscribe(() => {}));
		release = acquireSseConnection(true);
		unsubscribe = subscribeChapterCacheEvents(qc);
		const source = instances[0];
		assert.ok(source);
		source.onopen();
		await until(() => requests.pages === 1 && requests.stats === 1);

		const completedGeneration1 = {
			...runningStatus,
			generation: 1,
			status: 'completed',
			processed: 10,
			finishedAt: 1_700_000_010,
			durationMs: 10_000
		};
		source.emit('reconcile', completedGeneration1);
		await until(() => requests.pages === 2 && requests.stats === 2);
		assert.equal(qc.getQueryData(qk.reconcile).generation, 1);

		// The old server had advanced to generation 5 before a restart/DB restore reset it to 1.
		const runningGeneration5 = { ...runningStatus, generation: 5, startedAt: 1_700_001_000 };
		source.emit('reconcile', runningGeneration5);
		await new Promise((resolve) => setImmediate(resolve));
		assert.equal(qc.getQueryData(qk.reconcile).generation, 5);

		// The reconnect snapshot is authoritative and replaces the higher cached generation.
		source.emit('snapshot', { type: 'snapshot', downloads: [], reconcile: completedGeneration1 });
		await until(() => requests.pages === 3 && requests.stats === 3);
		assert.equal(qc.getQueryData(qk.reconcile).generation, 1);
		assert.equal(qc.getQueryData(qk.reconcile).status, 'completed');

		// The snapshot reset the terminal invalidation key, so the same post-reset terminal result invalidates again.
		source.emit('reconcile', completedGeneration1);
		await until(() => requests.pages === 4 && requests.stats === 4);
	} finally {
		unsubscribe?.();
		release?.();
		for (const observer of observers) observer();
		qc.clear();
		await vite.close();
	}
});

test('chapter cache reconcile renders status, progress, queue summary and hides empty queue', async () => {
	const vite = await makeVite();
	try {
		const { default: i18n } = await vite.ssrLoadModule('/src/i18n');
		await i18n.changeLanguage('en');
		const { ChapterCacheReconcile } = await vite.ssrLoadModule('/src/pages/settings/ChapterCacheReconcile.tsx');
		const { qk } = await vite.ssrLoadModule('/src/api/hooks.ts');

		const render = (reconcile, summary) => {
			const qc = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 0 } } });
			if (reconcile) qc.setQueryData(qk.reconcile, reconcile);
			if (summary) qc.setQueryData(qk.downloadSummary, summary);
			const tree = createElement(QueryClientProvider, { client: qc },
				createElement(MemoryRouter, null, createElement(ChapterCacheReconcile)));
			return renderToStaticMarkup(tree);
		};

		const activeSummary = { running: false, queued: 1, downloading: 0, paused: 0, error: 1, finished: 4 };
		const runningMarkup = render(runningStatus, activeSummary);
		assert.match(runningMarkup, /data-testid="cache-reconcile"/);
		assert.match(runningMarkup, /data-testid="cache-reconcile-status"[^>]*aria-live="polite"/);
		assert.match(runningMarkup, />Running</);
		assert.match(runningMarkup, /data-testid="cache-reconcile-progress"/);
		assert.match(runningMarkup, /aria-label="Processed 4 of 10"/);
		assert.match(runningMarkup, /Processed 4 of 10/);
		assert.match(runningMarkup, /aria-valuenow="40"/);
		assert.match(runningMarkup, /<button[^>]*disabled[^>]*data-testid="cache-reconcile-run"/);
		assert.match(runningMarkup, /data-testid="cache-reconcile-cancel"/);
		assert.match(runningMarkup, /data-testid="download-queue-summary"/);
		assert.match(runningMarkup, /href="\/downloads"/);
		assert.match(runningMarkup, /Downloads are active while cache reconciliation is running\./);

		const countingMarkup = render(
			{ ...runningStatus, total: 0, processed: 0, cancelRequested: true },
			activeSummary
		);
		assert.match(countingMarkup, /data-testid="cache-reconcile-status"[^>]*aria-live="polite"/);
		assert.match(countingMarkup, />Stopping…</);
		assert.match(countingMarkup, /Counting chapters…/);
		assert.match(countingMarkup, /progress__fill--indeterminate/);
		assert.match(countingMarkup, /<button[^>]*disabled[^>]*data-testid="cache-reconcile-cancel"/);

		const idleEmptyMarkup = render(
			{ ...runningStatus, status: 'completed', total: 10, processed: 10, finishedAt: 1_700_000_012, durationMs: 12_000 },
			{ running: false, queued: 0, downloading: 0, paused: 0, error: 0, finished: 3 }
		);
		assert.match(idleEmptyMarkup, />Completed</);
		assert.match(idleEmptyMarkup, /Last run/);
		assert.doesNotMatch(idleEmptyMarkup, /data-testid="cache-reconcile-progress"/);
		assert.doesNotMatch(idleEmptyMarkup, /data-testid="download-queue-summary"/);
	} finally {
		await vite.close();
	}
});
