import assert from 'node:assert/strict';
import test from 'node:test';
import { QueryClient, QueryObserver } from '@tanstack/react-query';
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
		close() {
			this.closed = true;
		}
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

function chapter(id) {
	return {
		id,
		key: String(id),
		title: null,
		chapter_number: id,
		volume_number: null,
		date_uploaded: null,
		scanlators: null,
		url: null,
		language: null,
		thumbnail: null,
		locked: false,
		pageCount: 10,
		lastPageRead: 0,
		isRead: false,
		isBookmarked: false,
		lastReadAt: null,
		isDownloaded: false,
		hasFinishedDownload: false
	};
}

test('finished marks the cached manga chapter list without requesting chapters', async (t) => {
	const instances = installMockEventSource(t);
	const vite = await makeVite();
	const qc = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 30_000 } } });
	const observers = [];
	let unsubscribe;
	let stop;
	try {
		const { subscribeChapterCacheEvents, qk } = await vite.ssrLoadModule('/src/api/hooks.ts');
		const { sse } = await vite.ssrLoadModule('/src/api/sse.ts');
		const firstKey = qk.chapters(1);
		const secondKey = qk.chapters(2);
		const first = [chapter(7), chapter(8)];
		const second = [chapter(9)];
		qc.setQueryData(firstKey, first);
		qc.setQueryData(secondKey, second);
		let chapterRequests = 0;
		for (const key of [firstKey, secondKey]) {
			const observer = new QueryObserver(qc, {
				queryKey: key,
				queryFn: async () => {
					chapterRequests += 1;
					return [];
				},
				staleTime: 30_000
			});
			observers.push(observer.subscribe(() => {}));
		}
		sse.start();
		stop = () => sse.stop();
		unsubscribe = subscribeChapterCacheEvents(qc);
		const source = instances[0];
		assert.ok(source);

		source.emit('download', { type: 'finished', chapterId: 7, downloaded: 10, total: 10 });
		await new Promise((resolve) => setImmediate(resolve));

		const updated = qc.getQueryData(firstKey);
		assert.ok(updated);
		assert.notEqual(updated, first);
		assert.equal(updated[0].isDownloaded, true);
		assert.equal(updated[0].hasFinishedDownload, true);
		assert.equal(updated[1].isDownloaded, false);
		assert.equal(qc.getQueryData(secondKey), second);
		assert.equal(chapterRequests, 0);
	} finally {
		unsubscribe?.();
		stop?.();
		for (const unsubscribeObserver of observers) unsubscribeObserver();
		qc.clear();
		await vite.close();
	}
});

test('finished keeps a saved reading position and marks the chapter downloaded', async (t) => {
	const instances = installMockEventSource(t);
	const vite = await makeVite();
	const qc = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 30_000 } } });
	let unsubscribe;
	let stop;
	try {
		const { subscribeChapterCacheEvents, qk } = await vite.ssrLoadModule('/src/api/hooks.ts');
		const { sse } = await vite.ssrLoadModule('/src/api/sse.ts');
		const key = qk.chapters(1);
		qc.setQueryData(key, [chapter(7), chapter(8)]);
		sse.start();
		stop = () => sse.stop();
		unsubscribe = subscribeChapterCacheEvents(qc);
		const source = instances[0];
		assert.ok(source);

		qc.setQueryData(key, (old) =>
			old?.map((item) => (item.id === 7 ? { ...item, lastPageRead: 4, isRead: true } : item))
		);
		source.emit('download', { type: 'finished', chapterId: 7, downloaded: 10, total: 10 });

		const updated = qc.getQueryData(key);
		assert.ok(updated);
		assert.equal(updated[0].lastPageRead, 4);
		assert.equal(updated[0].isRead, true);
		assert.equal(updated[0].isDownloaded, true);
		assert.equal(updated[0].hasFinishedDownload, true);
		assert.equal(updated[1].lastPageRead, 0);
		assert.equal(updated[1].isDownloaded, false);
	} finally {
		unsubscribe?.();
		stop?.();
		qc.clear();
		await vite.close();
	}
});

test('progress and non-numeric chapter ids leave cached chapter lists unchanged', async (t) => {
	const instances = installMockEventSource(t);
	const vite = await makeVite();
	const qc = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 30_000 } } });
	let unsubscribe;
	let stop;
	try {
		const { subscribeChapterCacheEvents, qk } = await vite.ssrLoadModule('/src/api/hooks.ts');
		const { sse } = await vite.ssrLoadModule('/src/api/sse.ts');
		const key = qk.chapters(1);
		const original = [chapter(7)];
		qc.setQueryData(key, original);
		sse.start();
		stop = () => sse.stop();
		unsubscribe = subscribeChapterCacheEvents(qc);
		const source = instances[0];
		assert.ok(source);

		source.emit('download', { type: 'progress', chapterId: 7, downloaded: 5, total: 10 });
		await new Promise((resolve) => setImmediate(resolve));
		assert.equal(qc.getQueryData(key), original);
		assert.equal(qc.getQueryData(key)[0].isDownloaded, false);

		source.emit('download', { type: 'finished', chapterId: '7', downloaded: 10, total: 10 });
		await new Promise((resolve) => setImmediate(resolve));
		assert.equal(qc.getQueryData(key), original);
		assert.equal(qc.getQueryData(key)[0].isDownloaded, false);
	} finally {
		unsubscribe?.();
		stop?.();
		qc.clear();
		await vite.close();
	}
});
