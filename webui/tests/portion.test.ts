import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import {
	PORTION_STEP,
	growPortion,
	portionLimit,
	portionRows,
	rememberPortion
} from '../src/lib/portion.ts';

test('portion rows: 214 with limit 50 give 50 and more, 50 give all and no more, 0 give none', () => {
	const many = Array.from({ length: 214 }, (_, i) => i + 1);
	const first = portionRows(many, 50);
	assert.equal(first.rows.length, 50);
	assert.deepEqual(first.rows, many.slice(0, 50));
	assert.equal(first.more, true);

	const exact = portionRows(Array.from({ length: 50 }, (_, i) => i + 1), 50);
	assert.equal(exact.rows.length, 50);
	assert.equal(exact.more, false);

	const empty = portionRows([], 50);
	assert.deepEqual(empty.rows, []);
	assert.equal(empty.more, false);
});

test('portion limit remembers by location key, resets on a reset key change, and a new location starts at 50', () => {
	const memory = new Map();
	assert.equal(PORTION_STEP, 50);
	assert.equal(portionLimit(memory, 'loc-a', 'manga', 'sort-asc'), 50);

	assert.equal(growPortion(memory, 'loc-a', 'manga', 'sort-asc'), 100);
	assert.equal(growPortion(memory, 'loc-a', 'manga', 'sort-asc'), 150);
	assert.equal(portionLimit(memory, 'loc-a', 'manga', 'sort-asc'), 150);

	assert.equal(portionLimit(memory, 'loc-a', 'manga', 'sort-desc'), 50);
	assert.equal(portionLimit(memory, 'loc-a', 'browse', 'sort-asc'), 50);
	assert.equal(portionLimit(memory, 'loc-b', 'manga', 'sort-asc'), 50);

	rememberPortion(memory, 'loc-b', 'manga', 'sort-asc', 200);
	assert.equal(portionLimit(memory, 'loc-b', 'manga', 'sort-asc'), 200);
	assert.equal(portionLimit(memory, 'loc-a', 'manga', 'sort-asc'), 150);
});

test('usePortion keys its memory by the router location key and a module map', () => {
	const source = readFileSync(new URL('../src/lib/portion.ts', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
	assert.match(source, /const portionMemory = new Map</);
	assert.match(source, /useLocation\(\)/);
	assert.match(source, /export function usePortion\(name: string, resetKey: string\)/);
	assert.match(source, /portionLimit\(portionMemory, locationKey, name, resetKey\)/);
	assert.match(source, /growPortion\(portionMemory, locationKey, name, resetKey\)/);
});

test('browse draws the All source list in portions with a constant reset key', () => {
	const source = readFileSync(new URL('../src/pages/BrowsePage.tsx', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
	assert.match(source, /usePortion\('browse-sources', BROWSE_ALL_RESET_KEY\)/);
	assert.match(source, /portionRows\(all, portion\.limit\)/);
	assert.match(source, /allPortion\.rows\.map\(\(s\) => \(/);
});
