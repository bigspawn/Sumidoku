import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import test, { after, before } from 'node:test';
import { createServer } from 'vite';
import type { ViteDevServer } from 'vite';
import { installFakeDom } from './fakeDom.ts';

installFakeDom();
const React = await import('react');
const { createRoot } = await import('react-dom/client');
const { QueryClient, QueryClientProvider } = await import('@tanstack/react-query');
const { MemoryRouter } = await import('react-router-dom');
const { createElement } = React;

let vite: ViteDevServer;
let MigratePage: () => unknown;

async function waitFor(assertion: () => void, timeout = 1000) {
	const start = Date.now();
	for (;;) {
		try {
			assertion();
			return;
		} catch (error) {
			if (Date.now() - start > timeout) throw error;
			await new Promise((resolve) => setTimeout(resolve, 5));
		}
	}
}

function source(id: number) {
	return {
		id,
		key: `source-${id}`,
		name: `Source ${id}`,
		kind: 'aidoku',
		version: 1,
		languages: ['en'],
		contentRating: 1,
		baseUrl: null,
		breakingChangeVersion: 0,
		config: null,
		enabled: true,
		installedAt: 1,
		updatedAt: 1,
		updateVersion: null,
		missingFromRepos: false,
		hasHome: null,
		pinned: false,
		pinOrder: null,
		mangaCount: 3
	};
}

before(async () => {
	vite = await createServer({
		root: fileURLToPath(new URL('../', import.meta.url)),
		configFile: false,
		logLevel: 'silent',
		appType: 'custom',
		server: { middlewareMode: true }
	});
	const { default: i18n } = await vite.ssrLoadModule('/src/i18n');
	await i18n.changeLanguage('en');
	MigratePage = (await vite.ssrLoadModule('/src/pages/migrate/MigratePage.tsx')).default;
});

after(async () => {
	await vite.close();
});

test('migration waits for a chosen source before loading its library', async (context) => {
	const calls: Array<{ url: string; method: string }> = [];
	const originalFetch = globalThis.fetch;
	globalThis.fetch = async (input: unknown, init?: { method?: string }) => {
		const url = String(input);
		calls.push({ url, method: init?.method ?? 'GET' });
		const data = url.startsWith('/api/v1/migrate/sources')
			? [source(42)]
			: url.startsWith('/api/v1/library')
				? { entries: [], hasNextPage: false }
				: {};
		return { ok: true, status: 200, json: async () => data };
	};
	const client = new QueryClient({
		defaultOptions: {
			queries: { retry: false, gcTime: Infinity },
			mutations: { retry: false, gcTime: Infinity }
		}
	});
	const container = document.createElement('div');
	document.body.appendChild(container);
	const root = createRoot(container);
	context.after(() => {
		root.unmount();
		container.remove();
		client.clear();
		globalThis.fetch = originalFetch;
	});
	root.render(
		createElement(
			QueryClientProvider,
			{ client },
			createElement(MemoryRouter, { initialEntries: ['/migrate'] }, createElement(MigratePage))
		)
	);

	await waitFor(() => assert.equal(container.querySelectorAll('.migrate-source').length, 1));
	await new Promise((resolve) => setTimeout(resolve, 30));
	assert.deepEqual(
		calls.filter((call) => call.url.startsWith('/api/v1/library')),
		[]
	);

	const sourceButton = container.querySelector('.migrate-source');
	assert.ok(sourceButton);
	sourceButton.dispatchEvent(new Event('click', { bubbles: true }));
	await waitFor(() =>
		assert.ok(calls.some((call) => call.url.startsWith('/api/v1/library')))
	);
	assert.deepEqual(
		calls.filter((call) => call.url.startsWith('/api/v1/library')),
		[{ url: '/api/v1/library?page=1&sourceId=42', method: 'GET' }]
	);
});
