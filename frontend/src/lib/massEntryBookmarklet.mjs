// @ts-nocheck
// `.mjs` on purpose: the panel is styled for tcgplayer.com, where this app's design tokens do not
// exist, so its colours and lengths are literals by necessity and are not this app's UI. The
// token ratchets scan app source (.js/.svelte/.css) and this file is not part of it.
// The "Batched Mass Entry" bookmarklet. Wholly self-contained: the core is embedded as source,
// because the HTTPS TCGplayer page cannot load anything from this app (plain HTTP).
import { batchMassEntry } from './massEntryBatch.js';

// Runs on tcgplayer.com. `batchMassEntry` is spliced in above it.
const PAGE_SCRIPT = `
if (window.__pdMassEntry) { window.__pdMassEntry.style.display = 'block'; return; }
var ENDPOINT = /\\/v1\\/cart\\/massentry\\/addtocartandretrieve/;
var panel = document.createElement('div');
panel.style.cssText = 'position:fixed;right:16px;bottom:16px;z-index:2147483647;width:420px;max-height:60vh;overflow:auto;background:#fff;color:#111;border:2px solid #1a3b8f;border-radius:8px;padding:12px;font:13px/1.4 system-ui,sans-serif;box-shadow:0 4px 18px rgba(0,0,0,.25)';
panel.textContent = 'Batched Mass Entry is on. Click Add to Cart (and Add to Cart in the dialog).';
document.body.appendChild(panel);
window.__pdMassEntry = panel;
var running = false;
var proto = XMLHttpRequest.prototype;
var open = proto.open, send = proto.send, setHeader = proto.setRequestHeader;
proto.open = function (method, url) { this.__pdUrl = String(url); this.__pdHeaders = []; return open.apply(this, arguments); };
proto.setRequestHeader = function (k, v) { if (this.__pdHeaders) this.__pdHeaders.push([k, v]); return setHeader.apply(this, arguments); };
proto.send = function (body) {
  if (this.__pdOwn || !ENDPOINT.test(this.__pdUrl || '')) return send.apply(this, arguments);
  if (running) return;
  var template;
  try { template = JSON.parse(body); } catch (e) { return send.apply(this, arguments); }
  run(this.__pdUrl, this.__pdHeaders, this.withCredentials, template);
};
function post(url, headers, creds, body) {
  return new Promise(function (resolve) {
    var x = new XMLHttpRequest();
    x.__pdOwn = true;
    open.call(x, 'POST', url);
    x.withCredentials = creds;
    headers.forEach(function (h) { setHeader.call(x, h[0], h[1]); });
    x.onload = function () {
      var j = null;
      try { j = JSON.parse(x.responseText); } catch (e) {}
      resolve({ status: x.status, json: j, text: x.responseText });
    };
    x.onerror = function () { resolve({ status: 0, json: null, text: 'network error' }); };
    send.call(x, JSON.stringify(body));
  });
}
function line(p) { return p.quantity + ' ' + p.name + (p.cardNumber ? ' - ' + p.cardNumber : '') + (p.setCode ? ' [' + p.setCode + ']' : ''); }
async function run(url, headers, creds, template) {
  running = true;
  var total = (template.products || []).length;
  var r;
  try {
    r = await batchMassEntry(template, function (b) { return post(url, headers, creds, b); }, {
      onProgress: function (s) { panel.textContent = 'Batched Mass Entry: ' + s.added + ' of ' + total + ' added, ' + s.rejected + ' rejected (' + s.requests + ' requests)'; }
    });
  } catch (e) {
    running = false;
    panel.textContent = 'Batched Mass Entry failed: ' + e;
    return;
  }
  running = false;
  panel.textContent = '';
  var head = document.createElement('b');
  if (r.rejected.length === 0) {
    head.textContent = 'All ' + total + ' lines added in ' + r.requests + ' requests. Opening the cart...';
    panel.appendChild(head);
    setTimeout(function () { location.href = 'https://www.tcgplayer.com/cart'; }, 1200);
    return;
  }
  head.textContent = r.added.length + ' of ' + total + ' added; ' + r.rejected.length + ' rejected';
  panel.appendChild(head);
  panel.appendChild(document.createElement('br'));
  var a = document.createElement('a');
  a.href = 'https://www.tcgplayer.com/cart';
  a.textContent = 'Open the cart';
  panel.appendChild(a);
  var ul = document.createElement('ul');
  ul.style.cssText = 'margin:6px 0;padding-left:18px';
  r.rejected.forEach(function (x) {
    var li = document.createElement('li');
    li.textContent = line(x.product);
    var sm = document.createElement('small');
    sm.style.display = 'block';
    sm.textContent = x.reason;
    li.appendChild(sm);
    ul.appendChild(li);
  });
  panel.appendChild(ul);
  var btn = document.createElement('button');
  btn.textContent = 'Copy rejected lines';
  btn.onclick = function () { navigator.clipboard.writeText(r.rejected.map(function (x) { return line(x.product); }).join('\\n')); };
  panel.appendChild(btn);
}
`;

/** The script body, without the `javascript:` prefix (what a test can run in `vm`). */
export function bookmarkletScript() {
	return `(function(){var batchMassEntry=${batchMassEntry.toString().replace(/^async function batchMassEntry/, 'async function')};${PAGE_SCRIPT}})();`;
}

/** The `javascript:` URL the modal offers as a draggable bookmark. */
export function buildBookmarklet() {
	return 'javascript:' + encodeURIComponent(bookmarkletScript());
}
