import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import test, { after, before } from 'node:test';
import { createServer } from 'vite';
import type { ViteDevServer } from 'vite';
import { installFakeDom } from './fakeDom.ts';

installFakeDom();
const React = await import('react');
const { createRoot } = await import('react-dom/client');
const { createElement, Profiler, useState } = React;

let vite: ViteDevServer;
let SettingsLayout: (props: {
	current: string;
	onSelect: (key: string) => void;
	panels: Record<string, unknown>;
}) => unknown;
let SETTINGS_GROUPS: ReadonlyArray<readonly [string, string]>;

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

function panels() {
	return Object.fromEntries(
		SETTINGS_GROUPS.map(([key]) => [key, createElement('span', { 'data-panel-content': key }, `${key}-content`)])
	);
}

function mountLayout(profiler?: { onRender: () => void }) {
	const container = document.createElement('div');
	document.body.appendChild(container);
	const root = createRoot(container);
	const layoutPanels = panels();
	function Harness() {
		const [current, setCurrent] = useState('general');
		const layout = createElement(SettingsLayout, {
			current,
			onSelect: (key: string) => setCurrent(key),
			panels: layoutPanels
		});
		return profiler ? createElement(Profiler, { id: 'settings', onRender: profiler.onRender }, layout) : layout;
	}
	root.render(createElement(Harness));
	return {
		container,
		unmount() {
			root.unmount();
			container.remove();
		}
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
	const layout = await vite.ssrLoadModule('/src/pages/settings/SettingsLayout.tsx');
	SettingsLayout = layout.SettingsLayout;
	SETTINGS_GROUPS = layout.SETTINGS_GROUPS;
});

after(async () => {
	await vite.close();
});

test('settings keeps only the opened sections mounted and retains earlier ones', async (context) => {
	const view = mountLayout();
	context.after(view.unmount);
	await waitFor(() => assert.equal(view.container.querySelectorAll('[data-settings-panel]').length, 7));

	for (const wrapper of view.container.querySelectorAll('[data-settings-panel]')) {
		const key = wrapper.getAttribute('data-settings-panel');
		if (key === 'general') {
			assert.equal(wrapper.hidden, false);
			assert.equal(wrapper.textContent, 'general-content');
		} else {
			assert.equal(wrapper.hidden, true);
			assert.equal(wrapper.textContent, '');
		}
	}
	const generalContent = view.container.querySelector('[data-panel-content="general"]');
	assert.ok(generalContent);

	const downloadsButton = view.container.querySelector('button[data-settings-group="downloads"]');
	assert.ok(downloadsButton);
	downloadsButton.dispatchEvent(new Event('click', { bubbles: true }));
	await waitFor(() =>
		assert.equal(view.container.querySelector('[data-settings-panel="downloads"]').textContent, 'downloads-content')
	);

	const generalPanel = view.container.querySelector('[data-settings-panel="general"]');
	const downloadsPanel = view.container.querySelector('[data-settings-panel="downloads"]');
	assert.equal(generalPanel.hidden, true);
	assert.equal(generalPanel.textContent, 'general-content');
	assert.equal(generalPanel.contains(generalContent), true);
	assert.equal(downloadsPanel.hidden, false);
	assert.equal(downloadsPanel.textContent, 'downloads-content');
	for (const key of ['reader', 'library', 'trackers', 'backups', 'system']) {
		const wrapper = view.container.querySelector(`[data-settings-panel="${key}"]`);
		assert.equal(wrapper.hidden, true);
		assert.equal(wrapper.textContent, '');
	}
});

test('clicking a section renders its content in the first commit without an empty frame', async (context) => {
	const snapshots: Array<{ downloadsHidden: boolean; downloadsText: string; generalHidden: boolean; generalText: string }> = [];
	let recording = false;
	const view = mountLayout({
		onRender: () => {
			if (!recording) return;
			const downloads = document.querySelector('[data-settings-panel="downloads"]');
			const general = document.querySelector('[data-settings-panel="general"]');
			snapshots.push({
				downloadsHidden: downloads?.hidden ?? true,
				downloadsText: downloads?.textContent ?? '',
				generalHidden: general?.hidden ?? false,
				generalText: general?.textContent ?? ''
			});
		}
	});
	context.after(view.unmount);
	await waitFor(() => assert.equal(view.container.querySelectorAll('[data-settings-panel]').length, 7));
	assert.equal(view.container.querySelector('[data-settings-panel="downloads"]').textContent, '');

	recording = true;
	const downloadsButton = view.container.querySelector('button[data-settings-group="downloads"]');
	assert.ok(downloadsButton);
	downloadsButton.dispatchEvent(new Event('click', { bubbles: true }));
	await waitFor(() => {
		assert.ok(snapshots.length > 0);
		assert.equal(snapshots[snapshots.length - 1].downloadsText, 'downloads-content');
	});
	assert.deepEqual(snapshots[0], {
		downloadsHidden: false,
		downloadsText: 'downloads-content',
		generalHidden: true,
		generalText: 'general-content'
	});
});
