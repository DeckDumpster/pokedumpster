// @ts-nocheck
// The TCGplayer Mass Entry URL that opens with the list already filled in.
export const MASS_ENTRY_PRODUCT_LINE = 'Pokemon';
const BASE = 'https://www.tcgplayer.com';
const PATH = '/massentry';
const SEP = '%7C%7C';
/** TCGplayer's edge answers a CloudFront 414 above this many bytes of path + query (measured after encoding). */
export const MAX_PATH_AND_QUERY = 8192;

/** encodeURIComponent plus `'` -> %27: the browser writes `'` that way in an https query, so counting it bare undercounts by 2 bytes. */
const encode = (line) => encodeURIComponent(line).replace(/'/g, '%27');

const prefix = () => `${PATH}?productline=${MASS_ENTRY_PRODUCT_LINE}&c=`;

/** @param {string[]} lines Mass Entry lines, in order. One URL; may exceed the limit. */
export function massEntryUrl(lines) {
	return BASE + prefix() + lines.map(encode).join(SEP);
}

/**
 * The lines split, in order, into as few URLs as fit TCGplayer's limit.
 * A single line that cannot fit alone throws rather than producing a link that errors.
 * @param {string[]} lines
 * @returns {string[]}
 */
export function massEntryUrls(lines) {
	const room = MAX_PATH_AND_QUERY - prefix().length;
	const chunks = [];
	let cur = [];
	let len = 0;
	for (const line of lines) {
		const enc = encode(line);
		if (enc.length > room) throw new Error(`Mass Entry line too long for a link: ${line}`);
		const add = cur.length ? SEP.length + enc.length : enc.length;
		if (cur.length && len + add > room) {
			chunks.push(cur);
			cur = [];
			len = 0;
		}
		len += cur.length ? SEP.length + enc.length : enc.length;
		cur.push(line);
	}
	if (cur.length) chunks.push(cur);
	return chunks.map(massEntryUrl);
}
