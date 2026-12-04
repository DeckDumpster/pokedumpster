// @ts-nocheck
import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';
import { batchMassEntry } from '../src/lib/massEntryBatch.js';
import { buildBookmarklet, bookmarkletScript } from '../src/lib/massEntryBookmarklet.mjs';

const product = (i, over = {}) => ({
	quantity: 1, name: `Card ${i}`, setCode: 'PBL', cardNumber: String(i), ...over
});
const template = (products, over = {}) => ({
	products, selectedProductLineId: 3, selectedPrintings: ['Normal', 'Holofoil'],
	selectedConditions: ['Near Mint'], shippingCountry: 'US', cartKey: 'k0', ...over
});
const ok = (cartKey) => ({ status: 200, text: '', json: { errors: [], results: [{ success: true, cartKey, addedListings: [], errors: [] }] } });
const fail = (inputErrors, code = 'CAPI-9') => ({
	status: 200, text: '',
	json: { errors: [], results: [{ success: false, cartKey: null, addedListings: [], errors: [{ code, message: null, inputErrors }] }] }
});
const recorder = (answer) => {
	const posts = [];
	return { posts, post: async (body) => { posts.push(body); return answer(body, posts.length); } };
};

test('lines TCGplayer names as InvalidProduct are rejected and the rest resent', async () => {
	const ps = [product(1), product(2), product(3)];
	const { posts, post } = recorder((_b, n) =>
		n === 1
			? fail([
					{ errorType: 'InvalidProduct', error: 'Card 1 [PBL] ', entry: '1 Card 1 - 1 [PBL]' },
					{ errorType: 'InvalidProduct', error: 'Card 2 [PBL] ', entry: '1 Card 2 - 2 [PBL] ' }
				])
			: ok());
	const r = await batchMassEntry(template(ps), post);
	assert.equal(r.added.length, 1);
	assert.equal(r.rejected.length, 2);
	assert.ok(r.rejected.every((x) => x.reason.includes('InvalidProduct')));
	assert.deepEqual(posts[1].products, [ps[2]]);
});

test('an unnamed failure is halved down to the one bad line', async () => {
	const ps = Array.from({ length: 60 }, (_, i) => product(i + 1));
	const { posts, post } = recorder((b) =>
		b.products.some((p) => p.cardNumber === '37') ? fail([]) : ok());
	const r = await batchMassEntry(template(ps), post);
	assert.equal(r.added.length, 59);
	assert.equal(r.rejected.length, 1);
	assert.equal(r.rejected[0].product.cardNumber, '37');
	assert.match(r.rejected[0].reason, /CAPI-9/);
	assert.ok(posts.every((b) => b.products.length <= 25));
});

test('188 matchable products take 8 posts', async () => {
	const ps = Array.from({ length: 188 }, (_, i) => product(i + 1));
	const { posts, post } = recorder(() => ok());
	const r = await batchMassEntry(template(ps), post);
	assert.equal(posts.length, 8);
	assert.equal(r.requests, 8);
	assert.equal(r.rejected.length, 0);
	assert.equal(r.added.length, 188);
});

test('two printings of one name are told apart by card number', async () => {
	const a = product(1, { name: 'Pikachu', cardNumber: '25' });
	const b = product(2, { name: 'Pikachu', cardNumber: '160' });
	const { post } = recorder((body) =>
		body.products.includes(b)
			? fail([{ errorType: 'InvalidProduct', error: 'x', entry: '1 Pikachu - 160 [PBL]' }])
			: ok());
	const r = await batchMassEntry(template([a, b]), post);
	assert.deepEqual(r.rejected.map((x) => x.product), [b]);
	assert.deepEqual(r.added, [a]);
});

test('a new cartKey is carried and the page choices are never altered', async () => {
	const ps = Array.from({ length: 60 }, (_, i) => product(i + 1));
	const t = template(ps);
	const { posts, post } = recorder((_b, n) => ok(`cart-${n}`));
	await batchMassEntry(t, post);
	assert.equal(posts[0].cartKey, 'k0');
	posts.slice(1).forEach((b, i) => assert.equal(b.cartKey, `cart-${i + 1}`));
	for (const b of posts) {
		assert.equal(b.selectedProductLineId, 3);
		assert.deepEqual(b.selectedPrintings, ['Normal', 'Holofoil']);
		assert.deepEqual(b.selectedConditions, ['Near Mint']);
		assert.equal(b.shippingCountry, 'US');
	}
});

test('a single product answered with a non-JSON HTTP 500 is rejected with the status and body', async () => {
	const { post } = recorder(() => ({ status: 500, json: null, text: '<html>boom</html>' }));
	const r = await batchMassEntry(template([product(1)]), post);
	assert.equal(r.rejected.length, 1);
	assert.match(r.rejected[0].reason, /^HTTP 500: /);
	assert.ok(r.rejected[0].reason.includes('boom'));
});

test('the bookmarklet is a javascript: URL whose script compiles and installs itself', () => {
	const url = buildBookmarklet();
	assert.ok(url.startsWith('javascript:'));
	const src = decodeURIComponent(url.slice('javascript:'.length));
	assert.equal(src, bookmarkletScript());
	new vm.Script(src);
	const el = () => ({ style: {}, appendChild() {} });
	function XMLHttpRequest() {}
	XMLHttpRequest.prototype = { open() {}, send() {}, setRequestHeader() {} };
	const ctx = { window: {}, XMLHttpRequest, document: { createElement: el, body: el() } };
	ctx.window = ctx;
	vm.runInNewContext(src, ctx);
	assert.ok(ctx.__pdMassEntry);
	assert.notEqual(XMLHttpRequest.prototype.send, undefined);
});

test('the modal offers the bookmarklet the builder makes', async () => {
	const { readFileSync } = await import('node:fs');
	const src = readFileSync(new URL('../src/lib/components/TcgExportModal.svelte', import.meta.url), 'utf8');
	assert.match(src, /buildBookmarklet\(\)/);
	assert.match(src, /href=\{bookmarklet\}/);
});

test('the bookmarklet holds the page request, posts batches with its headers, and reports in the panel', async () => {
	const posts = [];
	const nodes = [];
	const el = (tag) => {
		const n = { tag, style: {}, children: [], textContent: '', appendChild(c) { this.children.push(c); } };
		nodes.push(n);
		return n;
	};
	const sent = [];
	function XMLHttpRequest() { this.headers = []; }
	XMLHttpRequest.prototype = {
		open(m, u) { this.url = u; },
		setRequestHeader(k, v) { this.headers.push([k, v]); },
		send(body) {
			const b = JSON.parse(body);
			sent.push({ x: this, body: b });
			const bad = b.products.some((p) => p.name === 'Fake');
			this.responseText = JSON.stringify(
				bad
					? { results: [{ success: false, errors: [{ code: 'CAPI-9', inputErrors: [{ errorType: 'InvalidProduct', error: 'Fake [PBL]', entry: '1 Fake [PBL]' }] }] }] }
					: { results: [{ success: true, cartKey: 'k1' }] }
			);
			this.status = 200;
			Promise.resolve().then(() => this.onload());
		}
	};
	const ctx = { XMLHttpRequest, document: { createElement: el, body: el('body') }, location: {}, setTimeout() {} };
	ctx.window = ctx;
	vm.runInNewContext(bookmarkletScript(), ctx);
	const page = new XMLHttpRequest();
	page.open('POST', 'https://mpgateway.tcgplayer.com/v1/cart/massentry/addtocartandretrieve?mpfev=5800');
	page.setRequestHeader('x-t', 'abc');
	page.withCredentials = true;
	const body = template([{ quantity: 1, name: 'Real', setCode: 'PBL' }, { quantity: 1, name: 'Fake', setCode: 'PBL' }]);
	page.send(JSON.stringify(body));
	assert.ok(sent.every((s) => s.x !== page), 'the page request is held, not sent');
	for (let i = 0; i < 50; i++) await Promise.resolve();
	assert.ok(sent.length >= 2);
	for (const s of sent) {
		assert.notEqual(s.x, page);
		assert.deepEqual(s.x.headers, [['x-t', 'abc']]);
		assert.equal(s.x.withCredentials, true);
	}
	const text = nodes.filter((n) => n.textContent).map((n) => n.textContent).join('|');
	assert.match(text, /1 of 2 added; 1 rejected/);
	assert.match(text, /InvalidProduct/);
	assert.ok(nodes.some((n) => n.tag === 'a' && n.href === 'https://www.tcgplayer.com/cart'));
	assert.ok(nodes.some((n) => n.tag === 'button'));
});
