// Project:  Privatium™  |  File: crates/privatium-core/tests/js/keys.test.mjs
// Authors:  Gabriel Mongefranco (@gabrielmongefranco)
// Created:  2026-12-07  |  Modified: 2026-12-07
// Summary:  keys.js against spec/protocol.md §7.6: device keys as handles that cannot be
//           exported, kept and found by device ID, and the two operations a session needs
//           from them (§8.3) checked against the pure-JS curve. Where the page is not a
//           secure context, or the browser lacks a part, there is no key holder at all.
//           See main README.md for full license information.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { webcrypto } from 'node:crypto';
import { keyHolder } from '../../assets/shell/keys.js';
import { ed25519, x25519 } from '../../assets/shell/vendor/noble/curves/ed25519.js';
import { indexedDb } from './harness.mjs';

const scope = (changes = {}) => ({ isSecureContext: true, crypto: webcrypto, indexedDB: indexedDb(), ...changes });

test('test_spec_7_6_no_key_holder_outside_a_secure_context_or_without_its_parts', () => {
  assert.equal(keyHolder(scope({ isSecureContext: false })), null);
  assert.equal(keyHolder(scope({ isSecureContext: undefined })), null);
  assert.equal(keyHolder(scope({ crypto: { getRandomValues() {} } })), null, 'no crypto.subtle');
  assert.equal(keyHolder(scope({ indexedDB: undefined })), null);
  const refusing = scope();
  Object.defineProperty(refusing, 'indexedDB', { get() { throw new Error('denied'); } });
  assert.equal(keyHolder(refusing), null, 'a browser that throws on the property has no key store');
  assert.equal(keyHolder({}), null);
  assert.ok(keyHolder(scope()));
});

test('test_spec_7_6_generated_keys_cannot_be_exported_and_match_their_public_keys', async () => {
  const holder = keyHolder(scope());
  const keys = await holder.generate();
  assert.equal(keys.ed25519.length, 32);
  assert.equal(keys.x25519.length, 32);
  for (const key of [keys.signing, keys.agreement]) {
    assert.equal(key.type, 'private');
    assert.equal(key.extractable, false);
    for (const format of ['pkcs8', 'jwk', 'raw']) await assert.rejects(webcrypto.subtle.exportKey(format, key));
  }
  // The agreement handle gives the same secret the pure-JS curve gives the other side.
  const other = new Uint8Array(32).fill(9);
  assert.deepEqual(await holder.agree(keys.agreement, x25519.getPublicKey(other)), x25519.getSharedSecret(other, keys.x25519));
  await assert.rejects(holder.agree(keys.agreement, new Uint8Array(32)), 'a low-order key is refused');
  const message = new TextEncoder().encode('synthetic message');
  const signature = await holder.sign(keys.signing, message);
  assert.equal(signature.length, 64);
  assert.ok(ed25519.verify(signature, message, keys.ed25519, { zip215: false }));
});

test('test_spec_7_6_a_browser_without_either_curve_generates_nothing', async () => {
  const subtle = { generateKey: async () => { throw new DOMException('unsupported', 'NotSupportedError'); } };
  assert.equal(await keyHolder(scope({ crypto: { subtle } })).generate(), null);
});

test('test_spec_7_6_handles_are_kept_and_found_by_device_id', async () => {
  const database = indexedDb();
  const holder = keyHolder(scope({ indexedDB: database }));
  assert.equal(await holder.load('b3nn8t2q'), null);
  const first = await holder.generate(), second = await holder.generate();
  await holder.save('b3nn8t2q', first);
  await holder.save('c4pp9v3r', second);
  const loaded = await holder.load('b3nn8t2q');
  assert.equal(loaded.signing, first.signing);
  assert.equal(loaded.agreement, first.agreement);
  assert.deepEqual(Object.keys(loaded).sort(), ['agreement', 'signing'], 'only the two private handles are kept');
  // Another holder over the same origin storage finds them: a later page load does.
  assert.ok(await keyHolder(scope({ indexedDB: database })).load('c4pp9v3r'));
  await holder.keepOnly('c4pp9v3r');
  assert.equal(await holder.load('b3nn8t2q'), null);
  assert.ok(await holder.load('c4pp9v3r'));
  await holder.remove('c4pp9v3r');
  assert.equal(await holder.load('c4pp9v3r'), null);
  await holder.save('b3nn8t2q', first);
  await holder.clear();
  assert.equal(await holder.load('b3nn8t2q'), null);
});

test('test_spec_7_6_an_entry_that_is_not_two_unexportable_private_keys_is_not_loaded', async () => {
  const database = indexedDb();
  const holder = keyHolder(scope({ indexedDB: database }));
  const good = await holder.generate();
  await holder.save('b3nn8t2q', good);
  const entries = database.stores.get('device');
  const exportable = await webcrypto.subtle.generateKey({ name: 'Ed25519' }, true, ['sign', 'verify']);
  for (const bad of [{}, 'text', { signing: good.signing }, { signing: good.agreement, agreement: good.signing },
    { signing: exportable.privateKey, agreement: good.agreement }, { signing: exportable.publicKey, agreement: good.agreement }]) {
    entries.set('b3nn8t2q', bad);
    assert.equal(await holder.load('b3nn8t2q'), null);
  }
});

test('test_spec_7_6_a_key_store_that_fails_rejects_and_names_no_stored_value', async () => {
  const database = indexedDb();
  const holder = keyHolder(scope({ indexedDB: database }));
  const keys = await holder.generate();
  database.broken = true;
  for (const attempt of [holder.save('b3nn8t2q', keys), holder.load('b3nn8t2q'), holder.remove('b3nn8t2q'), holder.keepOnly('b3nn8t2q'), holder.clear()]) {
    await assert.rejects(attempt, error => /key storage/.test(error.message) && !error.message.includes('unavailable'));
  }
});
