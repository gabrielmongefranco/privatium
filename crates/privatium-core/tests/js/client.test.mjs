// Project:  Privatium™  |  File: crates/privatium-core/tests/js/client.test.mjs
// Authors:  Gabriel Mongefranco (@gabrielmongefranco)
// Created:  2026-09-05  |  Modified: 2026-12-28
// Summary:  Browser channel framing, streaming, cancellation and origin confinement (§8.3),
//           what the frame does with a swapped page: focus, title and menu (§8.3.1), and
//           a session opened with key handles in place of key bytes (§7.6, §8.3), and the
//           htmx SSE extension apps/animals vendors, reading its stream through the channel.
//           See main README.md for full license information.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { Transport, encode, decode, endpoint, eventSource, channel, identityRefusal } from '../../assets/shell/channel.js';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { createHash, webcrypto } from 'node:crypto';
import { Frame, derive, nodeId } from '../../assets/shell/session.js';
import { keyHolder } from '../../assets/shell/keys.js';
import { ed25519 } from '../../assets/shell/vendor/noble/curves/ed25519.js';
import { extract, expand } from '../../assets/shell/vendor/noble/hashes/hkdf.js';
import { sha256 } from '../../assets/shell/vendor/noble/hashes/sha2.js';
import { installNavigation } from '../../assets/shell/chrome.js';
import { framedPage, boosted, element as fakeElement, indexedDb } from './harness.mjs';

const utf8 = new TextEncoder();
function connection(limit) {
  globalThis.location = { href: 'http://192.0.2.1:8420/a/hello/', origin: 'http://192.0.2.1:8420', protocol: 'http:', host: '192.0.2.1:8420' };
  const key = new Uint8Array(32).fill(17);
  const incoming = new Frame(key, 1), outgoing = new Frame(key, 2);
  class Socket extends EventTarget {
    readyState = 1; sent = [];
    send(bytes) { this.sent.push(decode(incoming.open(bytes))); }
    close() { this.readyState = 3; this.dispatchEvent(new Event('close')); }
    reply(head, text = '') { this.dispatchEvent(new MessageEvent('message', { data: outgoing.seal(encode(head, utf8.encode(text))).buffer })); }
  }
  const socket = new Socket();
  const transport = new Transport(socket, { send: new Frame(key, 1), receive: new Frame(key, 2) }, limit);
  return { socket, transport };
}
const tick = () => new Promise(resolve => setTimeout(resolve, 0));

test('test_spec_8_3_browser_closes_at_id_budget_so_next_session_can_reconnect', async () => {
  const { socket, transport } = connection(1);
  const first = transport.fetch('/api/node'); await tick();
  socket.reply({ id: 1, kind: 'res', status: 204, headers: {} }); socket.reply({ id: 1, kind: 'end' });
  await first;
  await assert.rejects(transport.fetch('/api/node'));
  assert.equal(transport.closed, true);
  assert.throws(() => connection(65537));
});

test('test_spec_8_1_refusal_names_node_and_both_public_fingerprints_without_peer_text', () => {
  const record = { node: { id: 'abcdefgh', ed25519: Buffer.alloc(32, 1).toString('base64') } };
  const hello = JSON.stringify({ cert: Buffer.from(JSON.stringify({ node_pub: Buffer.alloc(32, 2).toString('base64'), detail: 'untrusted synthetic text' })).toString('base64') });
  const error = identityRefusal(record, hello);
  assert.equal(error.identity.node, 'abcdefgh');
  assert.match(error.identity.pinned, /^[0-9a-f]{64}$/);
  assert.match(error.identity.presented, /^[0-9a-f]{64}$/);
  assert.notEqual(error.identity.pinned, error.identity.presented);
  assert.ok(!JSON.stringify(error).includes('untrusted synthetic text'));
});

test('test_spec_7_6_missing_or_invalid_pairing_never_opens_a_socket', async () => {
  let opened = 0;
  globalThis.WebSocket = class { constructor() { opened++; } };
  for (const value of [null, '{}', '{"v":2}', 'invalid']) {
    globalThis.localStorage = { getItem: () => value };
    await assert.rejects(channel());
  }
  globalThis.localStorage = { getItem: () => { throw new Error('disabled'); } };
  await assert.rejects(channel()); assert.equal(opened, 0);
});

const session = JSON.parse(readFileSync(new URL('../fixtures/session-vectors.json', import.meta.url)));
const bytes = b64 => Uint8Array.from(Buffer.from(b64, 'base64'));
const b64 = value => Buffer.from(value).toString('base64');

/** A paired record for the fixture's node whose private keys are not in it (§7.6). */
function handleRecord(device, ed25519Public, x25519Public) {
  const node = JSON.parse(session.handshake.node_hello);
  return { v: 1, dev: device, ed25519: { public: b64(ed25519Public) }, x25519: { public: b64(x25519Public) }, signed_sessions: true,
    node: { id: node.id, ed25519: b64(new Uint8Array(32).fill(1)), x25519: session.handshake.node_static_public, cert: node.cert },
    cluster: { id: 'abcdefgh', pub: session.handshake.cluster_public }, paired_at: session.handshake.now };
}

/** Run `work` as a page on a secure context with an empty key store, then put the globals back. */
async function onSecureContext(work) {
  globalThis.isSecureContext = true; globalThis.indexedDB = indexedDb();
  try { return await work(globalThis.indexedDB); }
  finally { delete globalThis.isSecureContext; delete globalThis.indexedDB; }
}

test('test_spec_7_6_a_record_whose_key_handles_are_gone_is_unpaired_and_opens_no_socket', async () => {
  let opened = 0;
  globalThis.WebSocket = class { constructor() { opened++; } };
  const record = handleRecord('b3nn8t2q', new Uint8Array(32).fill(2), new Uint8Array(32).fill(3));
  globalThis.localStorage = { getItem: () => JSON.stringify(record) };
  const unpaired = error => error.unpaired === true && /not paired/.test(error.message);
  // A page with no key holder, as on plain HTTP.
  await assert.rejects(channel(), unpaired);
  await onSecureContext(async database => {
    // A key store with nothing under this device ID.
    await assert.rejects(channel(), unpaired);
    // An entry that is not two handles is no key either.
    database.stores.get('device').set(record.dev, { signing: 'synthetic', agreement: 'synthetic' });
    await assert.rejects(channel(), unpaired);
    // A key store the browser refuses may still hold the keys, so this is not "unpaired".
    database.broken = true;
    await assert.rejects(channel(), error => error.unpaired !== true && /pairing keys/.test(error.message) && /Enable site storage/.test(error.message));
  });
  assert.equal(opened, 0);
});

test('test_spec_8_3_browser_with_key_handles_signs_the_confirm_and_sends_none_once_the_socket_is_lost', async () => {
  class Socket extends EventTarget {
    static opened = [];
    readyState = 1; bufferedAmount = 0; sent = [];
    constructor() { super(); Socket.opened.push(this); setTimeout(() => this.dispatchEvent(new Event('open'))); }
    send(data) { this.sent.push(data); }
    close() { if (this.readyState === 3) return; this.readyState = 3; this.dispatchEvent(new Event('close')); }
  }
  const clock = Date.now;
  globalThis.WebSocket = Socket;
  globalThis.location = { href: 'https://space.example/a/hello/', origin: 'https://space.example', protocol: 'https:', host: 'space.example' };
  Date.now = () => Date.parse(session.handshake.now);
  try {
    await onSecureContext(async () => {
      const holder = keyHolder(), made = await holder.generate(), device = nodeId(made.ed25519);
      await holder.save(device, made);
      const record = handleRecord(device, made.ed25519, made.x25519);
      globalThis.localStorage = { getItem: () => JSON.stringify(record) };
      const helloSent = async index => { for (let turn = 0; turn < 2000 && Socket.opened[index]?.sent.length !== 1; turn++) await tick(); return Socket.opened[index]; };

      const opening = channel();
      const socket = await helloSent(0);
      socket.dispatchEvent(new MessageEvent('message', { data: session.handshake.node_hello }));
      const transport = await opening;
      assert.equal(socket.sent.length, 2);
      // The node's view: its own two secrets and the device's two public keys open the
      // confirm. The fixture node's X25519 secret comes from its synthetic node key (§8).
      const hello = JSON.parse(socket.sent[0]);
      assert.equal(hello.dev, device);
      const nodeKey = readFileSync(new URL('../fixtures/identity/node.key', import.meta.url));
      const nodeStatic = expand(sha256, extract(sha256, nodeKey), utf8.encode('privatium/x25519/v1'), 32);
      const keys = derive(nodeStatic, made.x25519, bytes(session.node_ephemeral), bytes(hello.e), record.node.id, device);
      const confirm = JSON.parse(new TextDecoder().decode(new Frame(keys.c2s, 1).open(new Uint8Array(socket.sent[1]))));
      assert.deepEqual(Object.keys(confirm), ['confirm', 'sig']);
      assert.equal(confirm.confirm, createHash('sha256').update(socket.sent[0] + session.handshake.node_hello).digest('hex'));
      assert.ok(ed25519.verify(bytes(confirm.sig), utf8.encode('pv/1 confirm ' + confirm.confirm), made.ed25519, { zip215: false }));
      transport.close();

      // The socket closes while the device is still signing: no session and no confirm.
      const second = channel(); second.catch(() => {});
      const lost = await helloSent(1);
      lost.dispatchEvent(new MessageEvent('message', { data: session.handshake.node_hello }));
      lost.close();
      await assert.rejects(second, /Encrypted channel failed/);
      await new Promise(resolve => setTimeout(resolve, 50));
      assert.equal(lost.sent.length, 1, 'nothing after the hello');
      assert.equal(Socket.opened.length, 2, 'no retry');
    });
  } finally { Date.now = clock; }
});

/** A paired record for the fixture's node that holds the device's X25519 private key as bytes. */
function bytesRecord() {
  const node = JSON.parse(session.handshake.node_hello);
  return { v: 1, dev: 'b3nn8t2q', x25519: { secret: b64(new Uint8Array(32).fill(5)) },
    node: { id: node.id, ed25519: b64(new Uint8Array(32).fill(1)), x25519: session.handshake.node_static_public, cert: node.cert },
    cluster: { id: 'abcdefgh', pub: session.handshake.cluster_public }, paired_at: session.handshake.now };
}

/** The error `channel()` rejects with when the socket ends with `ending` before the node's hello. */
async function handshakeEndedBy(ending) {
  class Socket extends EventTarget {
    readyState = 1; sent = [];
    constructor() { super(); setTimeout(() => { this.dispatchEvent(new Event('open')); this.dispatchEvent(ending); }); }
    send(data) { this.sent.push(data); }
    close() { this.readyState = 3; }
  }
  globalThis.WebSocket = Socket;
  globalThis.location = { href: 'http://192.0.2.1:8420/a/hello/', origin: 'http://192.0.2.1:8420', protocol: 'http:', host: '192.0.2.1:8420' };
  globalThis.localStorage = { getItem: () => JSON.stringify(bytesRecord()) };
  return channel().then(() => assert.fail('a refused handshake opened a session'), error => error);
}
const closed = (code, reason) => Object.assign(new Event('close'), { code, reason });
const nodeSource = readFileSync(new URL('../../src/wire/channel.rs', import.meta.url), 'utf8');

test('test_a_device_the_space_refuses_learns_that_it_has_to_pair_again', async () => {
  const reason = 'session refused; pair this device again';
  assert.ok(nodeSource.includes(`"${reason}"`), 'the node still closes a refused handshake with this reason');
  const error = await handshakeEndedBy(closed(4403, reason));
  assert.equal(error.refused, 'device');
  assert.equal(error.unpaired, undefined, 'the stored pairing is kept until the person forgets it');
  assert.match(error.message, /did not accept this device/);
  assert.match(error.message, /forget this pairing/);
});

test('test_a_space_that_serves_its_owner_alone_does_not_send_the_device_to_pair_again', async () => {
  const reason = 'this node serves its owner alone until it is re-admitted';
  assert.ok(nodeSource.includes(`"${reason}"`), 'the node still closes with this reason while it is expired or revoked');
  const error = await handshakeEndedBy(closed(4403, reason));
  assert.equal(error.refused, 'space');
  assert.match(error.message, /Pairing this device again will not help/);
});

test('test_a_refusal_never_shows_the_text_the_peer_sent', async () => {
  const error = await handshakeEndedBy(closed(4403, 'synthetic <b>peer</b> text'));
  assert.equal(error.refused, 'device');
  assert.ok(!error.message.includes('synthetic'));
  assert.ok(!JSON.stringify({ ...error }).includes('synthetic'));
});

test('test_a_handshake_that_ends_any_other_way_is_not_called_a_refusal', async () => {
  for (const ending of [closed(1006, ''), closed(1000, 'session refused; pair this device again'), new Event('error')]) {
    const error = await handshakeEndedBy(ending);
    assert.equal(error.refused, undefined);
    assert.match(error.message, /Encrypted channel failed/);
  }
});

test('test_a_space_with_too_many_connections_starting_asks_the_person_to_wait', async () => {
  assert.ok(nodeSource.includes('4429, TOO_MANY_HANDSHAKES'), 'the node still closes a socket past its bound with this code');
  const error = await handshakeEndedBy(closed(4429, 'synthetic <b>peer</b> text'));
  assert.equal(error.refused, undefined, 'the device was not turned away, so nothing offers to forget its pairing');
  assert.match(error.message, /too many connections/);
  assert.match(error.message, /Wait a moment, then reload this page/);
  assert.ok(!error.message.includes('synthetic'), 'the text the peer sent is never shown');
});

test('test_spec_8_3_browser_bounds_unread_body_and_refuses_future_frames', async () => {
  const { socket, transport } = connection();
  const promise = transport.fetch('/api/events'); await tick();
  socket.reply({ id: 1, kind: 'res', status: 200, headers: {} });
  const response = await promise;
  for (let i = 0; i < 17; i++) socket.reply({ id: 1, kind: 'chunk' }, 'x'.repeat(65536));
  assert.equal(socket.sent.at(-1).head.kind, 'cancel');
  await assert.rejects(response.text()); transport.close();
});

test('test_spec_10_4_browser_client_holds_exactly_one_endpoint', async () => {
  const { socket, transport } = connection();
  assert.equal(endpoint(), 'ws://192.0.2.1:8420/ws');
  for (const path of ['http://192.0.2.2:8420/', '//example.invalid/', 'https://192.0.2.1:8420/', 'javascript:alert(1)']) {
    await assert.rejects(transport.fetch(path), /origin/);
  }
  assert.equal(socket.sent.length, 0); transport.close();
});

test('test_spec_8_3_browser_decodes_bounded_frames_and_refuses_invalid_metadata', () => {
  for (const raw of [new Uint8Array(), new Uint8Array([255,255,255,255]), encode({ id: -1, kind: 'end' }), encode({ id: 2**53, kind: 'end' }), encode({ id: 1, kind: 'end', extra: true })]) assert.throws(() => decode(raw));
  const frame = decode(encode({ id: 1, kind: 'chunk' }, new Uint8Array([0,255])));
  assert.deepEqual(frame.payload, new Uint8Array([0,255]));
});

test('test_spec_8_3_browser_streams_interleaved_responses_and_cancels', async () => {
  const { socket, transport } = connection();
  const a = transport.fetch('/a/hello/api/events'), b = transport.fetch('/a/hello/api/node');
  await tick();
  assert.deepEqual(socket.sent.map(x => x.head.id), [1,2]);
  socket.reply({ id: 1, kind: 'res', status: 200, headers: {} });
  const response = await a, reader = response.body.getReader();
  socket.reply({ id: 1, kind: 'chunk' }, 'first');
  assert.equal(new TextDecoder().decode((await reader.read()).value), 'first');
  socket.reply({ id: 2, kind: 'res', status: 200, headers: {} });
  socket.reply({ id: 2, kind: 'chunk' }, 'second'); socket.reply({ id: 2, kind: 'end' });
  assert.equal(await (await b).text(), 'second');
  await reader.cancel();
  assert.equal(socket.sent.at(-1).head.kind, 'cancel');
  socket.reply({ id: 1, kind: 'chunk' }, 'already in flight');
  transport.close();
});

test('test_a_request_made_while_earlier_data_is_still_being_sent_is_refused_alone', async () => {
  const { socket, transport } = connection();
  const upload = transport.fetch('/a/hello/api/drawing', { method: 'POST', body: 'synthetic' });
  await tick();
  // The upload's frame has not left the browser yet.
  socket.bufferedAmount = 2 * 1048576;
  await assert.rejects(transport.fetch('/a/hello/api/node'), /was not sent[^]*try again/);
  assert.equal(transport.closed, false, 'a backlog does not end the session');
  assert.equal(socket.readyState, 1);
  assert.equal(socket.sent.length, 1, 'nothing is added to the backlog');
  // The upload is still answered once its frame has gone.
  socket.reply({ id: 1, kind: 'res', status: 204, headers: {} }); socket.reply({ id: 1, kind: 'end' });
  assert.equal((await upload).status, 204);
  socket.bufferedAmount = 0;
  const abort = new AbortController();
  const next = transport.fetch('/a/hello/api/events', { signal: abort.signal });
  await tick();
  assert.equal(socket.sent.at(-1).head.id, 2, 'the refused request used no request ID');
  // Giving up on a request while data waits to be sent tells the node and keeps the session.
  socket.bufferedAmount = 2 * 1048576;
  abort.abort();
  await assert.rejects(next);
  assert.deepEqual(socket.sent.at(-1).head, { id: 2, kind: 'cancel' });
  assert.equal(transport.closed, false);
  transport.close();
});

/** Answer request `id` with JSON, as the node's `/api/node` would. */
function answerJson(socket, id, value, status = 200) {
  socket.reply({ id, kind: 'res', status, headers: { 'content-type': 'application/json' } });
  socket.reply({ id, kind: 'chunk' }, JSON.stringify(value));
  socket.reply({ id, kind: 'end' });
}

test('test_a_request_larger_than_the_space_accepts_is_answered_413_before_it_is_sent', async () => {
  const { socket, transport } = connection();
  const upload = transport.fetch('/a/hello/api/events', { method: 'POST', body: new Uint8Array(150000) });
  await tick();
  // A body this large needs the limit: the transport asks the app's /api/node once.
  assert.deepEqual(socket.sent.map(frame => [frame.head.method, frame.head.path]), [['GET', '/a/hello/api/node']]);
  answerJson(socket, 1, { id: 'k7m2q9xf', app: 'hello', max_body: 100000 });
  const refused = await upload;
  assert.equal(refused.status, 413);
  assert.match(await refused.text(), /413 Payload Too Large/);
  assert.equal(socket.sent.length, 1, 'the body never left the browser');
  assert.equal(transport.closed, false, 'the session stays open');
  // A large body within the limit is sent, with no second question.
  const fits = transport.fetch('/a/hello/api/events', { method: 'POST', body: new Uint8Array(80000) });
  await tick();
  assert.equal(socket.sent.length, 2);
  assert.equal(socket.sent[1].head.path, '/a/hello/api/events');
  assert.equal(socket.sent[1].payload.length, 80000);
  socket.reply({ id: 2, kind: 'res', status: 204, headers: {} }); socket.reply({ id: 2, kind: 'end' });
  assert.equal((await fits).status, 204);
  // Once the limit is known, a small body over it is refused here too.
  const known = connection();
  const first = known.transport.fetch('/a/hello/api/events', { method: 'POST', body: new Uint8Array(70000) });
  await tick();
  answerJson(known.socket, 1, { id: 'k7m2q9xf', app: 'hello', max_body: 10 });
  assert.equal((await first).status, 413);
  assert.equal((await known.transport.fetch('/a/hello/api/events', { method: 'POST', body: 'more than ten bytes' })).status, 413);
  assert.equal(known.socket.sent.length, 1);
  transport.close(); known.transport.close();
});

test('test_a_small_body_is_sent_at_once_and_a_large_one_without_a_known_limit_is_left_to_the_space', async () => {
  const { socket, transport } = connection();
  // Head and body within 64 KiB always reach the node, which answers 413 itself if needed.
  const small = transport.fetch('/a/hello/api/events', { method: 'POST', body: new Uint8Array(60000) });
  await tick();
  assert.deepEqual(socket.sent.map(frame => frame.head.path), ['/a/hello/api/events']);
  socket.reply({ id: 1, kind: 'res', status: 204, headers: {} }); socket.reply({ id: 1, kind: 'end' });
  await small;
  // A framework page has no /api/node; the request goes as it is and the node decides.
  const large = transport.fetch('/settings/data', { method: 'POST', body: new Uint8Array(70000) });
  await tick();
  assert.equal(socket.sent.at(-1).head.path, '/api/node');
  answerJson(socket, 2, { error: '404 Not Found' }, 404);
  await tick();
  assert.equal(socket.sent.at(-1).head.path, '/settings/data');
  assert.equal(socket.sent.at(-1).payload.length, 70000);
  socket.reply({ id: 3, kind: 'res', status: 413, headers: {} }); socket.reply({ id: 3, kind: 'end' });
  assert.equal((await large).status, 413);
  assert.equal(transport.closed, false);
  transport.close();
});

test('test_a_limit_the_node_did_not_give_is_asked_for_again_by_the_next_large_request', async () => {
  const { socket, transport } = connection();
  // The node could not answer /api/node this time; the body goes as it is and the node decides.
  const first = transport.fetch('/a/hello/api/events', { method: 'POST', body: new Uint8Array(70000) });
  await tick();
  answerJson(socket, 1, { error: '503 Service Unavailable' }, 503);
  await tick();
  assert.equal(socket.sent.at(-1).head.path, '/a/hello/api/events');
  socket.reply({ id: 2, kind: 'res', status: 204, headers: {} }); socket.reply({ id: 2, kind: 'end' });
  assert.equal((await first).status, 204);
  // That answer named no limit, so the next large request asks again and is refused here.
  const second = transport.fetch('/a/hello/api/events', { method: 'POST', body: new Uint8Array(70000) });
  await tick();
  assert.deepEqual([socket.sent.at(-1).head.method, socket.sent.at(-1).head.path], ['GET', '/a/hello/api/node']);
  answerJson(socket, 3, { id: 'k7m2q9xf', app: 'hello', max_body: 1000 });
  assert.equal((await second).status, 413);
  assert.equal(socket.sent.length, 3, 'the second body never left the browser');
  assert.equal(transport.closed, false);
  transport.close();
});

test('test_spec_8_3_1_browser_handoff_is_metadata_and_resume_has_no_original_body', async () => {
  const { socket, transport } = connection();
  const promise = transport.fetch('/a/hello/name', { method: 'POST', body: 'synthetic', navigation: true }); await tick();
  assert.equal(socket.sent[0].head.navigation, true);
  const handoff = '01J00000000000000000000000';
  socket.reply({ id: 1, kind: 'res', status: 200, headers: {}, handoff }); socket.reply({ id: 1, kind: 'end' });
  assert.equal((await promise).handoff, handoff);
  const resumed = transport.resume(handoff); await tick();
  assert.deepEqual(socket.sent.at(-1).head, { id: 2, kind: 'resume', handoff });
  assert.equal(socket.sent.at(-1).payload.length, 0);
  socket.reply({ id: 2, kind: 'res', status: 200, headers: {} }); socket.reply({ id: 2, kind: 'end' });
  await resumed; transport.close();
});

test('test_spec_8_3_sse_parser_preserves_events_across_utf8_and_crlf_boundaries', async () => {
  let controller;
  const stream = new ReadableStream({ start(c) { controller = c; } });
  const source = eventSource('/api/stream', async () => new Response(stream, { headers: { 'content-type':'text/event-stream' } }));
  const events = []; source.addEventListener('append', e => events.push(e.data));
  await tick();
  for (const byte of utf8.encode('event: append\r\ndata: synthetic 🐙\r\ndata: second line\r\n\r\n')) controller.enqueue(new Uint8Array([byte]));
  await tick(); assert.deepEqual(events, ['synthetic 🐙\nsecond line']); source.close();
});

// The htmx SSE extension apps/animals vendors, run as the browser runs it, over the
// channel's event source. Only the few htmx internals it calls are faked.
function sseExtension() {
  const code = readFileSync(new URL('../../../../apps/animals/static/htmx-ext-sse.js', import.meta.url), 'utf8');
  const timers = [], triggered = [], events = [], errors = [];
  let extension;
  const htmx = {
    defineExtension(name, definition) { assert.equal(name, 'sse'); extension = definition; },
    trigger(elt, name, detail) { triggered.push({ elt, name, detail }); },
  };
  vm.runInContext(code, vm.createContext({ htmx, EventSource: { CLOSED: 2 }, window: { setTimeout: (fn, ms) => timers.push({ fn, ms }) } }));
  // htmx keeps an element's internal data in this property, which client.js reads.
  assert.ok(readFileSync(new URL('../../assets/shell/htmx.min.js', import.meta.url), 'utf8').includes('"htmx-internal-data"'));
  const internal = { get: elt => elt['htmx-internal-data'] };
  const api = {
    getInternalData: elt => (elt['htmx-internal-data'] ||= {}),
    getAttributeValue: (elt, name) => elt.attrs[name] ?? null,
    getClosestMatch: (elt, match) => { for (let at = elt; at; at = at.parent) if (match(at)) return at; return null; },
    getTriggerSpecs: elt => elt.attrs['hx-trigger'].split(',').map(spec => ({ trigger: spec.trim().split(' ')[0] })),
    bodyContains: () => true,
    triggerEvent: (elt, name) => { events.push(name); return true; },
    triggerErrorEvent: (elt, name) => { errors.push(name); },
  };
  extension.init(api);
  return { htmx, extension, internal, timers, triggered, events, errors };
}

/** The elements the knowledge page gives the extension, and a document that holds them. */
function panelPage() {
  const element = attrs => ({ attrs, getAttribute: name => attrs[name] ?? null });
  const section = Object.assign(element({ 'sse-connect': '/a/animals/api/stream' }), { parent: null });
  const list = Object.assign(element({ 'hx-trigger': 'sse:append, sse:resync, htmx:sseOpen from:#history' }), { parent: section });
  const listeners = {};
  const doc = {
    live: [section],
    addEventListener(name, fn) { (listeners[name] ||= []).push(fn); },
    fire(name, detail = {}) { for (const fn of listeners[name] || []) fn({ detail }); },
    querySelectorAll: () => doc.live,
  };
  return { section, list, doc };
}

test('test_spec_8_3_the_sse_extension_reads_the_stream_through_the_channel_and_reconnects_quietly', async () => {
  const { installEventSource } = await import('../../assets/shell/client.js');
  const unhandled = []; const note = reason => unhandled.push(reason);
  process.on('unhandledRejection', note);
  try {
    const sse = sseExtension();
    const { socket, transport } = connection();
    const { section, list, doc } = panelPage();
    const original = sse.htmx.createEventSource;
    installEventSource(doc, { htmx: sse.htmx }, (path, init) => transport.fetch(path, init));
    assert.equal(sse.htmx.createEventSource, original, 'nothing changes before htmx processes an element');

    // htmx processes the knowledge page's panel: the section opens the stream, the list listens to it.
    doc.fire('htmx:beforeProcessNode');
    assert.notEqual(sse.htmx.createEventSource, original);
    sse.extension.onEvent('htmx:afterProcessNode', { target: section });
    sse.extension.onEvent('htmx:afterProcessNode', { target: list });
    await tick();
    assert.deepEqual(socket.sent.map(x => [x.head.kind, x.head.path]), [['req', '/a/animals/api/stream']], 'the stream is a channel request');
    const source = sse.internal.get(section).sseEventSource;
    assert.equal(source.readyState, 0);

    socket.reply({ id: 1, kind: 'res', status: 200, headers: { 'content-type': 'text/event-stream' } });
    await tick();
    assert.equal(source.readyState, 1);
    assert.deepEqual(sse.events, ['htmx:sseOpen']);
    socket.reply({ id: 1, kind: 'chunk' }, 'event: append\ndata: {"seq":1}\n\n');
    await tick();
    assert.deepEqual(sse.triggered.map(t => [t.elt === list, t.name]), [[true, 'sse:append'], [true, 'htmx:sseMessage']]);
    assert.equal(sse.triggered[0].detail.data, '{"seq":1}');

    // The channel closes under the page. The stream ends, says it is closed, and the
    // extension schedules a reconnect; nothing reaches the page but htmx's own error event.
    transport.close();
    await tick();
    assert.equal(source.readyState, 2);
    assert.deepEqual(sse.errors, ['htmx:sseError']);
    assert.deepEqual(sse.timers.map(t => t.ms), [500]);
    // The reconnect finds the channel still closed: the same quiet failure, later again.
    sse.timers[0].fn();
    await tick(); await tick();
    assert.deepEqual(sse.errors, ['htmx:sseError', 'htmx:sseError']);
    assert.deepEqual(sse.timers.map(t => t.ms), [500, 1000]);
    assert.equal(socket.sent.length, 1, 'a closed channel sends nothing');
    assert.deepEqual(unhandled, []);
  } finally { process.off('unhandledRejection', note); }
});

test('test_spec_8_3_a_reconnect_for_a_removed_panel_opens_no_stream', async () => {
  const { installEventSource } = await import('../../assets/shell/client.js');
  const sse = sseExtension();
  const { socket, transport } = connection();
  const { section, doc } = panelPage();
  installEventSource(doc, { htmx: sse.htmx }, (path, init) => transport.fetch(path, init));
  doc.fire('htmx:beforeProcessNode');
  sse.extension.onEvent('htmx:afterProcessNode', { target: section });
  await tick();
  socket.reply({ id: 1, kind: 'res', status: 500, headers: {} }); socket.reply({ id: 1, kind: 'end' });
  await tick();
  assert.deepEqual(sse.timers.map(t => t.ms), [500], 'a failed stream schedules a reconnect');

  // A swap removes the panel, as htmx does: its internal data is cleared. The replacement
  // panel is already in the document, not yet processed, when the old timer fires.
  delete section['htmx-internal-data'];
  const again = panelPage();
  doc.live = [again.section];
  sse.timers[0].fn();
  await tick();
  assert.equal(socket.sent.length, 1, 'the removed panel sends nothing');
  assert.equal(sse.internal.get(section).sseEventSource.readyState, 2);
  assert.equal(sse.timers.length, 1, 'and schedules no further reconnect');

  // htmx processes the replacement: it gets its stream, and keeps it.
  sse.extension.onEvent('htmx:afterProcessNode', { target: again.section });
  await tick();
  assert.deepEqual(socket.sent.map(x => [x.head.id, x.head.kind]), [[1, 'req'], [2, 'req']]);
  assert.notEqual(sse.internal.get(again.section).sseEventSource.readyState, 2);
  transport.close();
});

test('test_spec_8_3_a_stream_address_off_this_origin_is_refused_before_anything_is_sent', async () => {
  const { provideEventSource } = await import('../../assets/shell/client.js');
  const sse = sseExtension();
  const { socket, transport } = connection();
  provideEventSource(sse.htmx, (path, init) => transport.fetch(path, init), null);
  const away = sse.htmx.createEventSource('http://example.invalid/a/animals/api/stream');
  let failed = false; away.onerror = () => { failed = true; };
  await tick();
  assert.equal(failed, true); assert.equal(away.readyState, 2);
  assert.equal(socket.sent.length, 0);
  transport.close();
});

test('test_spec_8_3_a_background_refresh_that_cannot_be_sent_shows_no_warning', async () => {
  const { sendErrorIsTheirs } = await import('../../assets/shell/client.js');
  // htmx.trigger dispatches a script-made event, which is never trusted.
  const refresh = { requestConfig: { verb: 'get', triggeringEvent: new CustomEvent('sse:append') } };
  assert.equal(sendErrorIsTheirs(refresh), false);
  assert.equal(sendErrorIsTheirs({ requestConfig: { verb: 'get' } }), false, 'a load-time GET is nobody\'s');
  // A click is trusted; a POST may have changed something, however it started.
  assert.equal(sendErrorIsTheirs({ requestConfig: { verb: 'get', triggeringEvent: { isTrusted: true } } }), true);
  assert.equal(sendErrorIsTheirs({ requestConfig: { verb: 'post', triggeringEvent: new CustomEvent('submit') } }), true);
  assert.equal(sendErrorIsTheirs({}), true, 'an unknown request is reported');
});

test('test_spec_8_3_malformed_response_closes_all_pending_requests_without_plaintext_fallback', async () => {
  const { socket, transport } = connection();
  const promise = transport.fetch('/a/hello/api/node'); await tick();
  const refused = assert.rejects(promise, /channel/);
  socket.reply({ id: 1, kind: 'chunk' }, 'body before head');
  await refused; assert.equal(transport.closed, true);
});

// ---------------------------------------------------------------------------------------
// The pairing screen (§7.2) and the refusal screen (§8.1), over a document fake enough
// to hold what client.js does with one: elements with text, attributes, children,
// listeners and a hidden flag.
// ---------------------------------------------------------------------------------------

function element(tag) {
  const listeners = {}, attrs = {}, children = [];
  const el = {
    tagName: tag.toUpperCase(), textContent: '', value: '', hidden: false, disabled: false, dataset: {}, children,
    setAttribute(name, value) { attrs[name] = String(value); if (name === 'hidden') el.hidden = true; },
    getAttribute(name) { return attrs[name] ?? null; },
    addEventListener(name, fn) { (listeners[name] ||= []).push(fn); },
    fire(name, event = { preventDefault() {} }) { for (const fn of listeners[name] || []) fn(event); },
    append(...nodes) { children.push(...nodes); },
    insertBefore(node, before) { children.splice(Math.max(0, children.indexOf(before)), 0, node); },
    replaceChildren(...nodes) { children.splice(0, children.length, ...nodes); },
    focus() { el.focused = true; },
    querySelector(selector) { return el.children.find(c => selector === '.pv-glyph-label' && c.className === 'pv-glyph-label') || null; },
    get className() { return attrs.class || ''; }, set className(v) { attrs.class = v; },
    classList: {
      contains: name => (attrs.class || '').split(/\s+/).includes(name),
      remove: name => { attrs.class = (attrs.class || '').split(/\s+/).filter(c => c && c !== name).join(' '); },
    },
    get id() { return attrs.id || ''; }, set id(v) { attrs.id = v; },
    get type() { return attrs.type; }, set type(v) { attrs.type = v; },
    get tabIndex() { return attrs.tabindex; }, set tabIndex(v) { attrs.tabindex = v; },
  };
  return el;
}

/** The bootstrap's pairing markup as objects: sixteen keys, the fields, the regions. */
function pairingDocument() {
  const byId = {};
  const make = (id, tag = 'div') => { const el = element(tag); el.id = id; byId[id] = el; return el; };
  const keys = [];
  for (let index = 0; index < 16; index++) {
    const key = element('button'); key.className = 'pv-pad-key'; key.dataset.glyph = String(index);
    const label = element('span'); label.className = 'pv-glyph-label'; label.textContent = ['Unicorn', 'Headphones', 'Pizza', 'UFO', 'Guitar', 'Mushroom', 'Diamond', 'Fox', 'Lightning', 'Hot Pepper', 'Flamingo', 'Artist Palette', 'Pineapple', 'Maple Leaf', 'Game Die', 'Strawberry'][index];
    key.append(label); keys.push(key);
  }
  const section = make('pv-pair', 'section'); section.hidden = true;
  make('pv-chosen', 'output'); make('pv-pair-status', 'p'); make('pv-words', 'input'); make('pv-label', 'input');
  make('pv-pair-form', 'form'); make('pv-pair-submit', 'button'); make('pv-undo', 'button'); make('pv-clear', 'button');
  const heading = make('pv-heading', 'h1'); heading.className = 'pv-quiet';
  const connecting = make('pv-connecting', 'p'); connecting.className = 'pv-quiet';
  const body = element('body'); body.dataset = { name: 'Study', node: 'k7m2q9xf' };
  const quiet = () => [heading, connecting].filter(el => el.classList.contains('pv-quiet'));
  return { body, keys, byId, getElementById: id => byId[id] || null, querySelectorAll: selector => selector === '.pv-quiet' ? quiet() : keys, createElement: element };
}

test('test_spec_7_2_pad_and_word_field_yield_the_same_sixteen_bits', async () => {
  const { pairingScreen } = await import('../../assets/shell/client.js');
  const { encodeCode } = await import('../../assets/shell/pair.js');
  Object.defineProperty(globalThis, 'navigator', { value: { userAgent: 'Synthetic/1.0 (Android)' }, configurable: true, writable: true });
  const sent = [];
  const doc = pairingDocument();
  const screen = pairingScreen({ doc, pair: async (code, label) => { sent.push({ code, label }); return {}; }, onPaired() {} });
  assert.equal(doc.byId['pv-pair'].hidden, false, 'the screen shows');
  assert.equal(doc.byId['pv-connecting'].getAttribute('hidden'), '');
  assert.equal(doc.byId['pv-label'].value, 'Android phone');
  // Four taps on the pad — Fox, Strawberry, Pizza, Game Die — are 0x7F2E, exactly as
  // typing the two words that render the same code.
  const code = 0x7F2E, words = encodeCode(code).words.join(' ');
  for (const index of [7, 15, 2, 14]) doc.keys[index].fire('click');
  assert.equal(doc.byId['pv-chosen'].textContent, 'Fox, Strawberry, Pizza, Game Die (4 of 4)');
  assert.equal(screen.code(), code);
  doc.keys[0].fire('click');
  assert.equal(screen.code(), code, 'a fifth tap changes nothing');
  screen.undo(); screen.undo();
  assert.equal(doc.byId['pv-chosen'].textContent, 'Fox, Strawberry (2 of 4)');
  assert.equal(screen.code(), null, 'two taps and an empty field send nothing');
  doc.byId['pv-words'].value = words.toUpperCase().replace(' ', '-');
  assert.equal(screen.code(), code, 'the field is case- and punctuation-insensitive');
  screen.clear();
  assert.equal(doc.byId['pv-chosen'].textContent, 'none yet');
  doc.byId['pv-label'].value = '  Pixel 9 ';
  assert.equal(await screen.submit(), true);
  assert.deepEqual(sent, [{ code, label: 'Pixel 9' }]);
  assert.match(doc.byId['pv-pair-status'].textContent, /^Paired/);

  // The three outcomes are said in the status region; a wrong code re-enables Pair.
  for (const [thrown, expected] of [
    ['pairing is closed on the node; open it there and try again', /closed on the space/],
    ['the pairing code did not match; check the code on the node and try again', /did not match.*five attempts/],
    ['the node is busy with another pairing, saw too many attempts, or replaced the code; read the code on the node now and try again in a moment', /busy with another pairing, there were too many tries, or a new code/],
    ['cannot pair: the node ended the connection (1006)', /^cannot pair: the space ended the connection \(1006\)$/],
    ['cannot pair: this browser will not keep the pairing; enable site storage and try again', /site storage/],
    ['cannot pair: the node stopped answering; check that you are on its network and try again', /^cannot pair: the space stopped answering/],
  ]) {
    const failing = pairingScreen({ doc, pair: async () => { throw new Error(thrown); } });
    doc.byId['pv-words'].value = words;
    assert.equal(await failing.submit(), false);
    assert.match(doc.byId['pv-pair-status'].textContent, expected);
    assert.equal(doc.byId['pv-pair-submit'].disabled, false);
  }
  const empty = pairingScreen({ doc, pair: async () => ({}) });
  doc.byId['pv-words'].value = '';
  assert.equal(await empty.submit(), false);
  assert.match(doc.byId['pv-pair-status'].textContent, /Tap the four emoji/);
  doc.byId['pv-words'].value = 'not a code at all';
  assert.equal(await empty.submit(), false);
  assert.match(doc.byId['pv-pair-status'].textContent, /not recognized/);
});

test('the_pairing_screen_gives_pair_back_when_the_space_falls_silent', async () => {
  const { pairingScreen } = await import('../../assets/shell/client.js');
  const { encodeCode } = await import('../../assets/shell/pair.js');
  const saved = { WebSocket: globalThis.WebSocket, location: globalThis.location, localStorage: globalThis.localStorage, isSecureContext: globalThis.isSecureContext };
  try {
    globalThis.location = { href: 'http://192.0.2.1:8420/', origin: 'http://192.0.2.1:8420', protocol: 'http:', host: '192.0.2.1:8420' };
    const values = new Map();
    globalThis.localStorage = { getItem: key => values.get(key) ?? null, setItem: (key, value) => values.set(key, value), removeItem: key => values.delete(key) };
    globalThis.isSecureContext = false;
    const opened = [];
    // A socket that never opens, and one that opens and then sends nothing.
    for (const [opens, expected] of [[false, /^cannot pair: the space did not answer/], [true, /^cannot pair: the space stopped answering/]]) {
      globalThis.WebSocket = class extends EventTarget {
        constructor(url) {
          super(); this.url = url; this.closes = 0; opened.push(this);
          if (opens) setTimeout(() => this.dispatchEvent(new Event('open')), 0);
        }
        send() {}
        close() { this.closes++; }
      };
      const doc = pairingDocument();
      const screen = pairingScreen({ doc, timeout: 50, onPaired() { assert.fail('nothing paired'); } });
      doc.byId['pv-words'].value = encodeCode(0x7F2E).words.join(' ');
      assert.equal(await screen.submit(), false);
      assert.match(doc.byId['pv-pair-status'].textContent, expected);
      assert.equal(doc.byId['pv-pair-submit'].disabled, false, 'Pair can be pressed again');
      assert.equal(opened.at(-1).url, 'ws://192.0.2.1:8420/ws/pair');
      assert.equal(opened.at(-1).closes, 1, 'the socket is closed once');
      assert.equal(values.get('pv:device'), undefined);
    }
  } finally {
    Object.assign(globalThis, saved);
  }
});

test('test_spec_7_7_pairing_screen_lifts_the_bootstraps_quiet_delay', async () => {
  const { pairingScreen } = await import('../../assets/shell/client.js');
  const doc = pairingDocument();
  assert.equal(doc.byId['pv-heading'].classList.contains('pv-quiet'), true);
  pairingScreen({ doc, pair: async () => {} });
  // A device that has to pair reads the heading now, and the connecting status gives way.
  assert.equal(doc.byId['pv-heading'].classList.contains('pv-quiet'), false);
  assert.equal(doc.byId['pv-connecting'].classList.contains('pv-quiet'), false);
  assert.equal(doc.byId['pv-connecting'].getAttribute('hidden'), '');
  assert.equal(doc.byId['pv-pair'].hidden, false);
});

test('test_spec_8_1_refusal_screen_has_no_dismiss', async () => {
  const { showFailure } = await import('../../assets/shell/client.js');
  const { identityRefusal } = await import('../../assets/shell/channel.js');
  const record = { node: { id: 'abcdefgh', ed25519: Buffer.alloc(32, 1).toString('base64') } };
  const hello = JSON.stringify({ cert: Buffer.from(JSON.stringify({ node_pub: Buffer.alloc(32, 2).toString('base64') })).toString('base64') });
  const error = identityRefusal(record, hello);
  const doc = pairingDocument();
  doc.body.dataset = { name: 'Study', node: 'abcdefgh' };
  const removed = [];
  showFailure(error, doc, { removeItem: key => removed.push(key) });
  const [main] = doc.body.children;
  assert.equal(doc.body.children.length, 1, 'the whole document is the refusal');
  assert.equal(main.focused, true);
  const [title, message, text, list, forget] = main.children;
  assert.equal(title.textContent, 'Space identity could not be verified');
  assert.equal(message.getAttribute('role'), 'alert');
  assert.match(text.textContent, /no override/);
  const buttons = main.children.filter(c => c.tagName === 'BUTTON');
  assert.equal(buttons.length, 1, 'one action and no dismiss');
  assert.equal(forget, buttons[0]);
  assert.match(forget.textContent, /Forget this pairing and pair again/);
  assert.ok(!main.children.some(c => /continue|dismiss|ignore|anyway/i.test(c.textContent)));
  const terms = list.children.filter((_, i) => i % 2 === 0).map(c => c.textContent);
  const values = list.children.filter((_, i) => i % 2 === 1).map(c => c.textContent);
  assert.deepEqual(terms, ['Space', 'Pinned key fingerprint', 'Presented key fingerprint']);
  assert.equal(values[0], 'Study (abcdefgh)', 'the space is named');
  assert.match(values[1], /^[0-9a-f]{64}$/);
  assert.match(values[2], /^[0-9a-f]{64}$/);
  assert.notEqual(values[1], values[2]);
  globalThis.sessionStorage = { removeItem() {} };
  globalThis.location = { reload() { doc.reloaded = true; } };
  forget.fire('click');
  assert.deepEqual(removed, ['pv:device'], 'forgetting wipes the pairing and nothing else');
  assert.equal(doc.reloaded, true);
});

test('test_spec_8_1_forgetting_a_pairing_deletes_its_key_handles_before_the_reload', async () => {
  const { showFailure } = await import('../../assets/shell/client.js');
  const record = { node: { id: 'abcdefgh', ed25519: Buffer.alloc(32, 1).toString('base64') } };
  const hello = JSON.stringify({ cert: Buffer.from(JSON.stringify({ node_pub: Buffer.alloc(32, 2).toString('base64') })).toString('base64') });
  const database = indexedDb();
  const keys = keyHolder({ isSecureContext: true, crypto: webcrypto, indexedDB: database });
  await keys.save('b3nn8t2q', await keys.generate());
  const doc = pairingDocument();
  doc.body.dataset = { name: 'Study', node: 'abcdefgh' };
  const removed = [];
  showFailure(identityRefusal(record, hello), doc, { removeItem: key => removed.push(key) }, keys);
  const forget = doc.body.children[0].children.find(child => child.tagName === 'BUTTON');
  let reloads = 0, heldAtReload;
  globalThis.sessionStorage = { removeItem() {} };
  globalThis.location = { reload() { reloads++; heldAtReload = database.stores.get('device').size; } };
  const reloaded = async count => { for (let turn = 0; turn < 2000 && reloads < count; turn++) await tick(); };
  forget.fire('click');
  assert.deepEqual(removed, ['pv:device']);
  await reloaded(1);
  assert.equal(reloads, 1);
  assert.equal(heldAtReload, 0, 'the handles were gone when the page reloaded');
  // A key store that refuses does not keep the person on the refusal screen.
  await keys.save('b3nn8t2q', await keys.generate());
  database.broken = true;
  forget.fire('click');
  await reloaded(2);
  assert.equal(reloads, 2);
});

test('test_a_refused_device_is_offered_the_one_action_that_lets_it_pair_again', async () => {
  const { showFailure } = await import('../../assets/shell/client.js');
  const error = await handshakeEndedBy(closed(4403, 'session refused; pair this device again'));
  const doc = pairingDocument();
  const removed = [];
  showFailure(error, doc, { removeItem: key => removed.push(key) }, null);
  const [main] = doc.body.children;
  assert.equal(main.focused, true);
  const [title, message] = main.children;
  assert.equal(title.textContent, 'This space did not accept this device');
  assert.equal(message.getAttribute('role'), 'alert');
  assert.equal(message.textContent, error.message);
  const buttons = main.children.filter(child => child.tagName === 'BUTTON');
  assert.equal(buttons.length, 1);
  assert.equal(buttons[0].textContent, 'Forget this pairing and pair again');
  assert.ok(!main.children.some(child => child.tagName === 'DL'), 'no fingerprints: the space was verified or never answered');
  globalThis.sessionStorage = { removeItem() {} };
  globalThis.location = { reload() { doc.reloaded = true; } };
  buttons[0].fire('click');
  assert.deepEqual(removed, ['pv:device']);
  assert.equal(doc.reloaded, true, 'the reload finds no pairing and shows the pairing screen');
});

test('test_a_space_that_serves_its_owner_alone_offers_no_button_that_would_lose_the_pairing', async () => {
  const { showFailure } = await import('../../assets/shell/client.js');
  const error = await handshakeEndedBy(closed(4403, 'this node serves its owner alone until it is re-admitted'));
  const doc = pairingDocument();
  showFailure(error, doc, { removeItem() { assert.fail('nothing is removed'); } }, null);
  const [main] = doc.body.children;
  const [title, message] = main.children;
  assert.equal(title.textContent, 'This space is not answering devices');
  assert.equal(message.textContent, error.message);
  assert.equal(main.children.filter(child => child.tagName === 'BUTTON').length, 0);
});

test('test_any_other_failure_keeps_the_plain_screen_with_no_forget_button', async () => {
  const { showFailure } = await import('../../assets/shell/client.js');
  const doc = pairingDocument();
  showFailure(await handshakeEndedBy(closed(1006, '')), doc, { removeItem() { assert.fail('nothing is removed'); } }, null);
  const [main] = doc.body.children;
  assert.equal(main.children[0].textContent, 'Cannot open this app');
  assert.equal(main.children.filter(child => child.tagName === 'BUTTON').length, 0);
});

test('test_spec_8_3_1_after_a_swap_focus_lands_on_the_new_heading_and_the_menu_follows', () => {
  const page = framedPage();
  installNavigation(page.doc, page.win);
  const fire = (name, detail) => { const event = new Event(name, { cancelable: true }); event.detail = detail; page.doc.dispatchEvent(event); return event; };
  const response = '<title>What I know — Privatium</title><header><ul id="pv-app-menu" class="pv-menu-app" hx-swap-oob="true"><li><a href="/a/animals/teach">Teach</a></li></ul></header>'
    + '<main id="main" hx-boost="true"><h1>What I know</h1></main>';
  // htmx fires beforeSwap on the swap target, so `elt` is the body there, as for any
  // boosted request; the link that asked is `requestConfig.elt`.
  const detail = boosted(page.link, '/a/animals/knowledge', 'get', { serverResponse: response, shouldSwap: true, isError: false, target: page.doc.body, xhr: { status: 200 } });
  detail.elt = page.doc.body;
  fire('htmx:beforeSwap', detail);
  // htmx takes the response's main region in place of the frame's, scrolled to the top.
  assert.equal(detail.target, page.main);
  assert.equal(detail.selectOverride, '#main');
  assert.equal(detail.swapOverride, 'outerHTML show:window:top');
  assert.equal(detail.shouldSwap, true);
  // The response reaches htmx whole, title and out-of-band menu included: htmx sets the
  // window title from it and swaps #pv-app-menu, so page-specific items follow the page.
  assert.equal(detail.serverResponse, response);
  assert.equal(detail.ignoreTitle, undefined);

  // htmx swaps; the frame then focuses the new page's heading, once.
  const heading = fakeElement('h1');
  const next = fakeElement('main', { id: 'main', 'hx-boost': 'true' }, [heading]);
  next.ownerDocument = heading.ownerDocument = page.doc;
  page.doc.main = next;
  fire('htmx:afterSettle', {});
  assert.equal(page.doc.activeElement, heading);
  assert.equal(heading.getAttribute('tabindex'), '-1');
  page.doc.activeElement = null;
  fire('htmx:afterSettle', {});
  assert.equal(page.doc.activeElement, null, 'a later settle, a fragment say, moves nothing');

  // A page with a field marked autofocus focuses it, as a fresh load would.
  const field = fakeElement('input', { id: 'animal', autofocus: '' });
  const form = fakeElement('main', { id: 'main', 'hx-boost': 'true' }, [fakeElement('h1'), field]);
  form.ownerDocument = field.ownerDocument = page.doc;
  fire('htmx:beforeSwap', boosted(next, '/a/animals/teach', 'get', { serverResponse: '<main id="main"><h1>Teach</h1></main>', xhr: { status: 200 } }));
  page.doc.main = form;
  fire('htmx:afterSettle', {});
  assert.equal(page.doc.activeElement, field);
  assert.equal(field.hasAttribute('tabindex'), false);

  // A page without a heading focuses the main region itself.
  const bare = fakeElement('main', { id: 'main', 'hx-boost': 'true' });
  bare.ownerDocument = page.doc;
  fire('htmx:beforeSwap', boosted(field, '/a/animals/', 'get', { serverResponse: '<main id="main"></main>', xhr: { status: 200 } }));
  page.doc.main = bare;
  fire('htmx:afterSettle', {});
  assert.equal(page.doc.activeElement, bare);

  // A page the node answered with an error status is swapped in, so its heading says what
  // went wrong; a response that is not a page leaves the frame alone and is opened instead.
  const missing = boosted(bare, '/a/animals/nowhere', 'get', { serverResponse: '<main id="main"><h1>Not found</h1></main>', shouldSwap: false, isError: true, xhr: { status: 404 } });
  fire('htmx:beforeSwap', missing);
  assert.equal(missing.shouldSwap, true);
  assert.equal(missing.isError, false);
  const file = boosted(bare, '/a/animals/export.csv', 'get', { serverResponse: 'id,name\n', shouldSwap: true, xhr: { status: 200 } });
  fire('htmx:beforeSwap', file);
  assert.equal(file.shouldSwap, false);
  assert.deepEqual(page.win.location.assigned, ['http://192.0.2.1:8420/a/animals/export.csv']);
});
