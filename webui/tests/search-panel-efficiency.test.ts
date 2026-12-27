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
const { createElement, Profiler } = React;

let vite: ViteDevServer;
let SearchPanel: (props: {
	active: boolean;
	initialQuery?: string;
	onActiveChange: (active: boolean, query: string) => void;
}) => unknown;
let qk: { sources: readonly unknown[] };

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

function source(id: number, name: string) {
	return {
		id,
		key: `source-${id}`,
		name,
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
		pinOrder: null
	};
}

function trackedEntry(sourceId: number, key: string, title: string) {
	let titleReads = 0;
	const entry = {
		key,
		sourceId,
		cover: null,
		artists: null,
		authors: null,
		description: null,
		url: null,
		tags: null,
		status: 'Ongoing',
		content_rating: 'Safe',
		viewer: 'RightToLeft',
		update_strategy: 'Always',
		next_update_time: null,
		chapters: null,
		get title() {
			titleReads += 1;
			return title;
		}
	};
	return {
		entry,
		reads: () => titleReads,
		reset: () => {
			titleReads = 0;
		}
	};
}

async function mountPanel(context: { after: (fn: () => void) => void }) {
	const client = new QueryClient({
		defaultOptions: {
			queries: { staleTime: Infinity, retry: false, gcTime: Infinity },
			mutations: { retry: false, gcTime: Infinity }
		}
	});
	const alpha = trackedEntry(1, 'a1', 'Alpha One');
	const beta = trackedEntry(2, 'b1', 'Beta One');
	client.setQueryData(qk.sources, [source(2, 'Beta'), source(1, 'Alpha')]);
	client.setQueryData(['global-search', 'needle', [1, 2]], {
		sources: [
			{ sourceId: 1, entries: [alpha.entry], hasNextPage: false },
			{ sourceId: 2, entries: [beta.entry], hasNextPage: false }
		]
	});
	const stats = { commits: 0 };
	const container = document.createElement('div');
	document.body.appendChild(container);
	const root = createRoot(container);
	root.render(
		createElement(
			QueryClientProvider,
			{ client },
			createElement(
				MemoryRouter,
				null,
				createElement(
					Profiler,
					{
						id: 'search',
						onRender: () => {
							stats.commits += 1;
						}
					},
					createElement(SearchPanel, { active: true, initialQuery: 'needle', onActiveChange: () => {} })
				)
			)
		)
	);
	context.after(() => {
		root.unmount();
		container.remove();
		client.clear();
	});
	await waitFor(() => assert.equal(container.querySelectorAll('.cover-card').length, 2));
	alpha.reset();
	beta.reset();
	stats.commits = 0;
	return { container, alpha, beta, stats };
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
	const hooks = await vite.ssrLoadModule('/src/api/hooks.ts');
	qk = hooks.qk;
	const panel = await vite.ssrLoadModule('/src/pages/browse/SearchPanel.tsx');
	SearchPanel = panel.SearchPanel;
});

after(async () => {
	await vite.close();
});

test('typing in the search field skips every source section re-render', async (context) => {
	const view = await mountPanel(context);
	const input = view.container.querySelector('input');
	assert.ok(input);
	const valueSetter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(input), 'value')?.set;
	assert.ok(valueSetter);

	for (const text of ['needle2', 'needle23']) {
		const before = view.stats.commits;
		valueSetter.call(input, text);
		input.dispatchEvent(new Event('input', { bubbles: true }));
		await waitFor(() => assert.ok(view.stats.commits > before));
		assert.equal(view.alpha.reads(), 0, 'Alpha section re-rendered on input');
		assert.equal(view.beta.reads(), 0, 'Beta section re-rendered on input');
	}
});

test('a pending entry changes only its own source section', async (context) => {
	const originalFetch = globalThis.fetch;
	let registerRequests = 0;
	globalThis.fetch = async (input: unknown, init?: { method?: string }) => {
		if (String(input) === '/api/v1/manga' && init?.method === 'POST') registerRequests += 1;
		return new Promise(() => {});
	};
	context.after(() => {
		globalThis.fetch = originalFetch;
	});
	const view = await mountPanel(context);
	const cards = view.container.querySelectorAll('.cover-card');
	const alphaCard = cards.find((card) => card.textContent.includes('Alpha One'));
	assert.ok(alphaCard);
	alphaCard.dispatchEvent(new Event('click', { bubbles: true }));
	await waitFor(() => assert.equal(registerRequests, 1));
	await waitFor(() => assert.ok(view.alpha.reads() > 0));
	await new Promise((resolve) => setTimeout(resolve, 30));
	assert.equal(view.beta.reads(), 0, 'Beta section re-rendered when Alpha became pending');
});
