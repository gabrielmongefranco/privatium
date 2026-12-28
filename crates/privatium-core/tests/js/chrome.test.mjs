// Project:  Privatium™  |  File: crates/privatium-core/tests/js/chrome.test.mjs
// Authors:  Gabriel Mongefranco (@gabrielmongefranco)
// Created:  2026-10-04  |  Modified: 2026-12-28
// Summary:  chrome.js against spec/app-contract.md §5.2 and spec/lua-api.md §4.1, under
//           `node --test`: the footer's status slot is written once per connection change
//           and never on load, the outbox count is reported as it changes, pv.status()
//           and the pv:status event write task wording, a page without the slot is left
//           alone, an out-of-band swap into a marked region that changes nothing is
//           skipped while every other swap goes ahead, and a copy button appears only
//           where the browser can copy. See main README.md for full license information.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { page, downNode } from './harness.mjs';

/** A document with the frame's status slot, counting every write to it. */
function framed() {
  const doc = new EventTarget();
  const writes = [];
  const slot = { get textContent() { return writes.at(-1) ?? ''; }, set textContent(text) { writes.push(text); } };
  doc.getElementById = id => (id === 'pv-status' ? slot : null);
  const win = new EventTarget();
  win.navigator = { onLine: true };
  return { doc, win, writes, slot };
}

test('test_spec_5_2_pv_status_writes_the_slot_and_connection_changes_announce_once', async () => {
  const { install, OFFLINE, CONNECTED, SENT, waitingWords, say } = await import('../../assets/shell/chrome.js');
  const { doc, win, writes } = framed();
  install(doc, win);
  assert.deepEqual(writes, [], 'nothing is said on load');

  // The browser and pv.js both report the same loss; it is said once.
  win.dispatchEvent(new Event('offline'));
  doc.dispatchEvent(new CustomEvent('pv:offline'));
  assert.deepEqual(writes, [OFFLINE]);
  // Changes queued while offline do not replace the offline text.
  doc.dispatchEvent(new CustomEvent('pv:outbox', { detail: { waiting: 2 } }));
  assert.deepEqual(writes, [OFFLINE]);
  // Back, with two waiting: the count, then the drain, then nothing more for a repeat.
  doc.dispatchEvent(new CustomEvent('pv:online'));
  win.dispatchEvent(new Event('online'));
  assert.deepEqual(writes, [OFFLINE, waitingWords(2)]);
  doc.dispatchEvent(new CustomEvent('pv:outbox', { detail: { waiting: 2 } }));
  doc.dispatchEvent(new CustomEvent('pv:outbox', { detail: { waiting: 1 } }));
  doc.dispatchEvent(new CustomEvent('pv:outbox', { detail: { waiting: 0 } }));
  assert.deepEqual(writes, [OFFLINE, waitingWords(2), '1 change waiting to send.', SENT]);
  // A loss with nothing queued comes back as plain reconnection.
  doc.dispatchEvent(new CustomEvent('pv:offline'));
  doc.dispatchEvent(new CustomEvent('pv:online'));
  assert.deepEqual(writes.slice(-2), [OFFLINE, CONNECTED]);
  // Task wording from the app, by event and by the helper.
  doc.dispatchEvent(new CustomEvent('pv:status', { detail: { text: 'Saved.' } }));
  assert.equal(writes.at(-1), 'Saved.');
  assert.equal(say('Three items added.', doc), true);
  assert.equal(writes.at(-1), 'Three items added.');
  for (const text of writes) assert.doesNotMatch(text, /fetch|xhr|socket|\d{3}\b/, 'no technical detail');

  // pv.js writes the same slot through pv.status(), and its outbox reaches the slot
  // through the document without chrome.js importing it.
  globalThis.document = doc;
  try {
    const p = await page({ respond: downNode(), online: false });
    p.pv.status('Counting…');
    assert.equal(writes.at(-1), 'Counting…');
    await p.pv.put('stroke', '01K4B0000000000000000000A1', { points: [] });
    assert.equal(p.pv.waiting, 1);
    assert.equal(writes.at(-1), '1 change waiting to send.');
  } finally { delete globalThis.document; }

  // A page that declined the chrome has no slot and nothing to say.
  const bare = new EventTarget(); bare.getElementById = () => null;
  assert.equal(say('anything', bare), false);
  const quiet = install(bare, new EventTarget());
  quiet.offline(); quiet.online();
  assert.equal(quiet.state.offline, false);
});

test('spec/lua-api.md §4.1: a page that loads while the browser is offline shows the state at once', async () => {
  const { install, OFFLINE } = await import('../../assets/shell/chrome.js?offline');
  const { doc, win, writes } = framed();
  win.navigator.onLine = false;
  install(doc, win);
  assert.deepEqual(writes, [OFFLINE]);
  win.dispatchEvent(new Event('offline'));
  assert.deepEqual(writes, [OFFLINE], 'the same state is not said twice');
});

/**
 * A document that takes a fragment as htmx hands it to `htmx:oobBeforeSwap`: `html` is
 * the fragment's markup, and `element` the one element it holds when it is a whole
 * replacement for the target, with that element's own id and content.
 */
function swapDocument() {
  const doc = new EventTarget();
  doc.createElement = () => ({
    append(fragment) { this.fragment = fragment; },
    get childElementCount() { return this.fragment.element ? 1 : 0; },
    get firstElementChild() { return this.fragment.element ?? null; },
    get innerHTML() { return this.fragment.html; },
  });
  return doc;
}

/** Fire `htmx:oobBeforeSwap` for `target` and `fragment`; returns whether htmx would swap. */
function oobSwap(doc, target, fragment) {
  const detail = { shouldSwap: true, target, fragment: { ...fragment, cloneNode() { return this; } } };
  doc.dispatchEvent(new CustomEvent('htmx:oobBeforeSwap', { detail }));
  return detail.shouldSwap;
}

test('test_a_poll_leaves_unchanged_controls_and_status_words_in_place', async () => {
  const { installQuietSwaps } = await import('../../assets/shell/chrome.js?quiet');
  const doc = swapDocument();
  installQuietSwaps(doc);
  const quiet = { hasAttribute: name => name === 'data-pv-quiet' };
  // The status region, which htmx hands over whole for an inner swap: the same words are
  // not written again.
  const region = text => `<p id="pv-pairing-status" role="status" data-pv-quiet>${text}</p>`;
  const waiting = 'Waiting for a device.', paired = 'Paired: <strong>Phone</strong>.';
  const status = { id: 'pv-pairing-status', innerHTML: waiting, outerHTML: region(waiting), ...quiet };
  const as = text => ({ html: region(text), element: { id: 'pv-pairing-status', innerHTML: text, outerHTML: region(text) } });
  assert.equal(oobSwap(doc, status, as(waiting)), false);
  assert.equal(oobSwap(doc, status, as(paired)), true);
  // The actions, swapped whole: the same button stays, so focus on it stays too.
  const wrap = inner => `<div id="pv-pairing-actions" data-pv-quiet>${inner}</div>`;
  const close = '<form><button id="pv-pairing-action">Close pairing</button></form>';
  const actions = { id: 'pv-pairing-actions', innerHTML: close, outerHTML: wrap(close), ...quiet };
  const same = { html: wrap(close), element: { id: 'pv-pairing-actions', innerHTML: close, outerHTML: wrap(close) } };
  assert.equal(oobSwap(doc, actions, same), false);
  const reopen = '<form><button id="pv-pairing-action">Open pairing again</button></form>';
  const changed = { html: wrap(reopen), element: { id: 'pv-pairing-actions', innerHTML: reopen, outerHTML: wrap(reopen) } };
  assert.equal(oobSwap(doc, actions, changed), true);
});

test('test_a_quiet_swap_skips_only_marked_regions_and_swaps_any_change_to_them', async () => {
  const { installQuietSwaps } = await import('../../assets/shell/chrome.js?marked');
  const doc = swapDocument();
  installQuietSwaps(doc);
  const marked = name => ({ hasAttribute: attribute => attribute === 'data-pv-quiet' && name !== undefined });
  // An app's own out-of-band swap is never skipped, even when it would put back the same
  // markup: an app may swap a form back in to clear what a person typed.
  const form = '<input name="item">';
  const appForm = { id: 'add-item', innerHTML: form, outerHTML: `<form id="add-item">${form}</form>`, ...marked() };
  assert.equal(oobSwap(doc, appForm, { html: `<form id="add-item">${form}</form>`,
    element: { id: 'add-item', innerHTML: form, outerHTML: `<form id="add-item">${form}</form>` } }), true);
  // A marked region whose own attributes change is swapped, although its content is the same.
  const words = 'Saved.';
  const banner = { id: 'pv-banner', innerHTML: words, ...marked('quiet'),
    outerHTML: `<p id="pv-banner" class="pv-hidden" data-pv-quiet>${words}</p>` };
  assert.equal(oobSwap(doc, banner, { html: `<p id="pv-banner" data-pv-quiet>${words}</p>`,
    element: { id: 'pv-banner', innerHTML: words, outerHTML: `<p id="pv-banner" data-pv-quiet>${words}</p>` } }), true);
  assert.equal(oobSwap(doc, banner, { html: banner.outerHTML,
    element: { id: 'pv-banner', innerHTML: words, outerHTML: banner.outerHTML } }), false);
});

/** A page with one copy button for the element `data-folder-path`, hidden as the node renders it. */
function copyPage(clipboard) {
  const { doc, win, writes } = framed();
  const source = { textContent: '/home/example/privatium/data' };
  const button = new EventTarget();
  button.hidden = true;
  button.dataset = { pvCopy: 'data-folder-path' };
  const slot = doc.getElementById;
  doc.getElementById = id => (id === 'data-folder-path' ? source : slot(id));
  doc.querySelectorAll = selector => (selector === 'button[data-pv-copy]' ? [button] : []);
  if (clipboard) win.navigator.clipboard = clipboard;
  return { doc, win, writes, button };
}

test('a copy button is shown only where the browser can copy, and says what happened', async () => {
  const { installCopy, COPIED, NOT_COPIED } = await import('../../assets/shell/chrome.js?copy');

  // No clipboard, as on a page served over plain HTTP to another device: the button
  // stays hidden, so the page offers no control that does nothing.
  const plain = copyPage(null);
  assert.equal(installCopy(plain.doc, plain.win), 0);
  assert.equal(plain.button.hidden, true);

  // With a clipboard the button appears, copies the text of the element it names, and
  // the status slot says so.
  const copied = [];
  const works = copyPage({ writeText: async text => { copied.push(text); } });
  assert.equal(installCopy(works.doc, works.win), 1);
  assert.equal(works.button.hidden, false);
  assert.deepEqual(works.writes, [], 'nothing is said before the button is pressed');
  works.button.dispatchEvent(new Event('click'));
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(copied, ['/home/example/privatium/data']);
  assert.deepEqual(works.writes, [COPIED]);

  // A browser that refuses the copy is reported in words, with what to do instead.
  const refuses = copyPage({ writeText: async () => { throw new Error('denied'); } });
  installCopy(refuses.doc, refuses.win);
  refuses.button.dispatchEvent(new Event('click'));
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(refuses.writes, [NOT_COPIED]);
  assert.match(NOT_COPIED, /Select the text/);
});
