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

test('queue summary shows active or failed downloads and hides an empty queue', async () => {
	const vite = await makeVite();
	try {
		const { default: i18n } = await vite.ssrLoadModule('/src/i18n');
		await i18n.changeLanguage('en');
		const { DownloadQueueSummary } = await vite.ssrLoadModule('/src/pages/settings/DownloadQueueSummary.tsx');
		const { qk } = await vite.ssrLoadModule('/src/api/hooks.ts');
		const render = (summary) => {
			const qc = new QueryClient();
			qc.setQueryData(qk.downloadSummary, { running: false, queued: 0, downloading: 0, paused: 0, error: 0, finished: 3, ...summary });
			return renderToStaticMarkup(createElement(QueryClientProvider, { client: qc },
				createElement(MemoryRouter, null, createElement(DownloadQueueSummary))));
		};
		const active = render({ queued: 1, error: 2 });
		assert.match(active, /Queued 1 /);
		assert.match(active, /failed 2 /);
		assert.match(active, /href="\/downloads"/);
		assert.match(render({ error: 1 }), /failed 1 /);
		assert.equal(render({}), '');
	} finally {
		await vite.close();
	}
});
