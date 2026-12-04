// @ts-nocheck
// TCGplayer Mass Entry is all-or-nothing: one unmatched line fails the whole Add to Cart.
// This core resends the page's own request body in batches, drops the lines TCGplayer names
// as rejected, and halves a failing batch that names no line, so every line is either added
// or rejected with TCGplayer's reason.
//
// It is ONE self-contained function (helpers nested, no imports) because the bookmarklet
// embeds it by `Function.prototype.toString`; see massEntryBookmarklet.js.

/**
 * @param {Record<string, any>} template the page's request body; only `products` and `cartKey` are touched
 * @param {(body: object) => Promise<{status: number, json: any, text: string}>} post
 * @param {{ batchSize?: number, onProgress?: (s: {added: number, rejected: number, requests: number}) => void }} [opts]
 * @returns {Promise<{added: any[], rejected: {product: any, reason: string}[], requests: number}>}
 */
export async function batchMassEntry(template, post, opts) {
	const size = (opts && opts.batchSize) || 25;
	const progress = (opts && opts.onProgress) || (() => {});
	const all = template.products || [];
	const added = [];
	const rejected = [];
	let requests = 0;
	let cartKey = template.cartKey;

	// How TCGplayer echoes a line in `inputErrors[].entry`. The page echoes the line it was given, which is our `mass_entry_line` (`1 Name - 25 [SET]`).
	// Two shapes are accepted, ours (`1 Name - 25 [SET]`) and the bare one (`1 Name [SET] 25`);
	// anything else names no line and falls back to halving, which still rejects it, with the code.
	const entryTexts = (p) => {
		const head = `${p.quantity} ${p.name}`;
		const set = p.setCode ? ` [${p.setCode}]` : '';
		const num = p.cardNumber ? String(p.cardNumber) : '';
		return [head + (num ? ` - ${num}` : '') + set, head + set + (num ? ` ${num}` : '')];
	};

	async function add(batch) {
		if (batch.length === 0) return;
		requests++;
		const r = await post({ ...template, products: batch, cartKey });
		const res = r.json && r.json.results && r.json.results[0];
		if (res && res.success) {
			if (res.cartKey) cartKey = res.cartKey;
			added.push(...batch);
			progress({ added: added.length, rejected: rejected.length, requests });
			return;
		}
		const errs = (res && res.errors) || [];
		const bad = new Map();
		for (const ie of errs.flatMap((e) => e.inputErrors || [])) {
			const entry = String(ie.entry || '').trim();
			const p = batch.find((q) => !bad.has(q) && entryTexts(q).includes(entry));
			if (p) bad.set(p, `${ie.errorType || 'error'}: ${String(ie.error || '').trim()}`);
		}
		if (bad.size > 0) {
			for (const [product, reason] of bad) rejected.push({ product, reason });
			progress({ added: added.length, rejected: rejected.length, requests });
			await add(batch.filter((q) => !bad.has(q)));
			return;
		}
		if (batch.length === 1) {
			const coded = errs.map((e) => [e.code, e.message].filter(Boolean).join(' ')).filter(Boolean).join('; ');
			const reason = coded || `HTTP ${r.status}: ${String(r.text || '').slice(0, 200)}`;
			rejected.push({ product: batch[0], reason });
			progress({ added: added.length, rejected: rejected.length, requests });
			return;
		}
		const mid = Math.ceil(batch.length / 2);
		await add(batch.slice(0, mid));
		await add(batch.slice(mid));
	}

	for (let i = 0; i < all.length; i += size) await add(all.slice(i, i + size));
	return { added, rejected, requests };
}
