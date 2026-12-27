import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const page = readFileSync(new URL('../src/pages/MangaDetailPage.tsx', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const row = readFileSync(new URL('../src/pages/manga/ChapterRow.tsx', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

test('select all and mark all below act on the whole visible list while only a portion is drawn', () => {
	const toggle = page.match(/function toggleAll\(\) \{[\s\S]*?\n\t\}/)?.[0];
	assert.ok(toggle);
	assert.match(toggle, /new Set\(visible\.filter\(\(c\) => c\.id > 0\)\.map\(\(c\) => c\.id\)\)/);
	assert.doesNotMatch(toggle, /drawn|portion/);

	const mark = page.match(/function markPrevious\(c: ChapterWithDownload, isRead: boolean\) \{[\s\S]*?\n\t\}/)?.[0];
	assert.ok(mark);
	assert.match(mark, /visible\.findIndex\(\(x\) => x\.id === c\.id\)/);
	assert.match(mark, /visible\s*\.slice\(idx \+ 1\)/);
	assert.doesNotMatch(mark, /drawn|portion/);

	// The last row of the whole list, not the last drawn one
	assert.match(page, /isLast=\{c === visible\[visible\.length - 1\]\}/);
	assert.match(page, /\{drawn\.rows\.map\(\(c\) => \(/);
});

test('chapter rows are memoized with stable chapter-taking callbacks and isLast hides mark-previous', () => {
	assert.match(row, /export const ChapterRow = memo\(function ChapterRow\(/);
	assert.match(row, /onActivate: \(chapter: ChapterWithDownload\) => void;/);
	assert.match(row, /onMarkPreviousRead\?: \(chapter: ChapterWithDownload\) => void;/);
	assert.match(row, /isLast/);
	assert.match(row, /!isLast && onMarkPreviousRead/);
	assert.match(row, /!isLast && onMarkPreviousUnread/);

	const ref = page.match(/const handlersRef = useRef<[^>]+>\(null\);/)?.[0];
	assert.ok(ref);
	assert.match(page, /handlersRef\.current = \{/);
	for (const name of [
		'onActivate',
		'onDownload',
		'onToggleBookmark',
		'onMarkRead',
		'onMarkUnread',
		'onMarkPreviousRead',
		'onMarkPreviousUnread',
		'onRemoveDownload'
	]) {
		assert.match(page, new RegExp(`const ${name} = useCallback\\(`));
		assert.match(page, new RegExp(`${name}=\\{${name}\\}`));
	}
});

test('manga detail draws chapters in portions, fetches only this manga downloads and gates source filters', () => {
	assert.match(page, /const resetKey = useMemo\(/);
	assert.match(page, /\[mangaId, prefs, search\]/);
	assert.match(page, /const portion = usePortion\('manga-chapters', resetKey\);/);
	assert.match(page, /const drawn = useMemo\(\(\) => portionRows\(visible, portion\.limit\), \[visible, portion\.limit\]\);/);
	assert.match(page, /<InfiniteList\s+key=\{resetKey\}\s+hasNextPage=\{drawn\.more\}\s+isFetching=\{false\}\s+endText=""\s+onLoadMore=\{portion\.more\}/);
	assert.match(page, /api<Download\[\]>\(`\/downloads\?mangaId=\$\{mangaId\}`\)/);
	assert.match(page, /useSourceFilters\(manga\?\.sourceId \?\? 0, manga !== null && !isLocal\)/);
});
