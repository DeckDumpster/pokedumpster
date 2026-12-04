// @ts-nocheck
import test from 'node:test';
import assert from 'node:assert/strict';
import { massEntryUrl, massEntryUrls, MASS_ENTRY_PRODUCT_LINE } from '../src/lib/massEntryUrl.js';

test('lines become one encoded c= value joined by an encoded ||', () => {
	const url = massEntryUrl(['1 Mega Zeraora ex - 027/084 [PBL]', '1 Pineco [SV01]']);
	assert.equal(
		url,
		`https://www.tcgplayer.com/massentry?productline=${MASS_ENTRY_PRODUCT_LINE}&c=1%20Mega%20Zeraora%20ex%20-%20027%2F084%20%5BPBL%5D%7C%7C1%20Pineco%20%5BSV01%5D`
	);
});

test('apostrophe, ampersand and accents round-trip through c', () => {
	const lines = ['1 Boss\'s Orders & Pokémon [PAL]', '1 Pineco [SV01]'];
	const c = new URL(massEntryUrl(lines)).searchParams.get('c');
	assert.deepEqual(c.split('||'), lines);
});

// What the browser sends: Node's WHATWG serialisation, which writes ' as %27.
const sentBytes = (u) => {
	const p = new URL(u);
	return Buffer.byteLength(p.pathname + p.search);
};

test('a long list splits into in-order links that each fit 8192 bytes and together hold every line', () => {
	const lines = Array.from({ length: 575 }, (_, i) => `1 Charizard ex's #${i} - ${i}/197 [OBF]`);
	const urls = massEntryUrls(lines);
	assert.ok(urls.length > 1);
	for (const u of urls) assert.ok(sentBytes(u) <= 8192);
	const back = urls.flatMap((u) => new URL(u).searchParams.get('c').split('||'));
	assert.deepEqual(back, lines);
});

test('apostrophe-heavy names fill several parts, each within 8192 bytes as sent, in order', () => {
	const lines = Array.from({ length: 800 }, (_, i) => `1 N's Zoroark ex's Boss's Orders ${i} [PAL]`);
	const urls = massEntryUrls(lines);
	assert.ok(urls.length > 2);
	for (const u of urls) assert.ok(sentBytes(u) <= 8192, `${sentBytes(u)} bytes`);
	const back = urls.flatMap((u) => new URL(u).searchParams.get('c').split('||'));
	assert.deepEqual(back, lines);
});

test('a short list is one link and an empty list is none', () => {
	assert.equal(massEntryUrls(['1 Pineco [SV01]']).length, 1);
	assert.deepEqual(massEntryUrls([]), []);
});

test('a line too long for any link throws instead of yielding a 414', () => {
	assert.throws(() => massEntryUrls(['x'.repeat(9000)]));
});
