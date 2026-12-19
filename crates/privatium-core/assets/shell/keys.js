// Project:  Privatium™  |  File: crates/privatium-core/assets/shell/keys.js
// Authors:  Gabriel Mongefranco (@gabrielmongefranco)
// Created:  2026-12-07  |  Modified: 2026-12-07
// Summary:  Device keys that scripts cannot read (spec/protocol.md §7.6): the two private
//           keys as non-extractable WebCrypto handles, kept in IndexedDB under the device
//           ID, and the two operations a session needs from them (§8.3). Only a page on a
//           secure context has a key holder; everywhere else pairing keeps key bytes.
//           See main README.md for full license information.

const DATABASE = 'pv-keys';
const STORE = 'device';
const unavailable = () => new Error('Cannot use key storage in this browser. Enable site storage for this page and try again.');

function isHandle(key, algorithm) {
  return key !== null && typeof key === 'object' && key.type === 'private' && key.extractable === false && key.algorithm?.name === algorithm;
}

/**
 * The holder of this origin's device keys, or null when the page is not a secure context
 * or the browser has no `crypto.subtle` or no IndexedDB. `scope` is the global object,
 * replaceable by a test.
 *
 * - `generate()` resolves to `{ signing, agreement, ed25519, x25519 }`: the two private
 *   keys as handles that cannot be exported, and the two 32-byte public keys. Resolves
 *   to null when the browser lacks Ed25519 or X25519.
 * - `save(device, keys)` keeps the two handles under a device ID; `load(device)` resolves
 *   to `{ signing, agreement }`, or to null when nothing usable is kept under that ID.
 * - `remove(device)` deletes one entry, `keepOnly(device)` every other entry, and
 *   `clear()` all of them.
 * - `agree(agreement, publicKey)` resolves to the 32-byte X25519 shared secret with a
 *   32-byte public key, and rejects for a key that gives an all-zero secret. The caller
 *   wipes the result.
 * - `sign(signing, message)` resolves to the 64-byte Ed25519 signature over `message`.
 *
 * Every storage call rejects with one fixed message when the browser refuses it, and no
 * call logs, returns or sends a private key.
 */
export function keyHolder(scope = globalThis) {
  let subtle, factory;
  // Reading either property throws in a browser that blocks site data for the page.
  try { subtle = scope.crypto?.subtle; factory = scope.indexedDB; } catch { return null; }
  if (scope.isSecureContext !== true || !subtle || !factory) return null;

  /** Run `work(store)` in one transaction; resolve to its request's result once committed. */
  async function transact(mode, work) {
    try {
      const database = await new Promise((resolve, reject) => {
        const request = factory.open(DATABASE, 1);
        request.onupgradeneeded = () => request.result.createObjectStore(STORE);
        request.onsuccess = () => resolve(request.result);
        request.onerror = request.onblocked = () => reject(unavailable());
      });
      try {
        return await new Promise((resolve, reject) => {
          const transaction = database.transaction(STORE, mode);
          const request = work(transaction.objectStore(STORE));
          transaction.oncomplete = () => resolve(request.result);
          transaction.onerror = transaction.onabort = () => reject(unavailable());
        });
      } finally { database.close(); }
    } catch { throw unavailable(); }
  }

  return Object.freeze({
    async generate() {
      try {
        const signing = await subtle.generateKey({ name: 'Ed25519' }, false, ['sign', 'verify']);
        const agreement = await subtle.generateKey({ name: 'X25519' }, false, ['deriveBits']);
        if (!isHandle(signing.privateKey, 'Ed25519') || !isHandle(agreement.privateKey, 'X25519')) return null;
        return { signing: signing.privateKey, agreement: agreement.privateKey,
          ed25519: new Uint8Array(await subtle.exportKey('raw', signing.publicKey)),
          x25519: new Uint8Array(await subtle.exportKey('raw', agreement.publicKey)) };
      } catch { return null; }
    },
    async save(device, keys) {
      await transact('readwrite', store => store.put({ signing: keys.signing, agreement: keys.agreement }, device));
    },
    async load(device) {
      const kept = await transact('readonly', store => store.get(device));
      if (!isHandle(kept?.signing, 'Ed25519') || !isHandle(kept?.agreement, 'X25519')) return null;
      return { signing: kept.signing, agreement: kept.agreement };
    },
    async remove(device) { await transact('readwrite', store => store.delete(device)); },
    async keepOnly(device) {
      await transact('readwrite', store => {
        const listing = store.getAllKeys();
        listing.onsuccess = () => { for (const key of listing.result) if (key !== device) store.delete(key); };
        return listing;
      });
    },
    async clear() { await transact('readwrite', store => store.clear()); },
    async agree(agreement, publicKey) {
      const theirs = await subtle.importKey('raw', publicKey, { name: 'X25519' }, false, []);
      const secret = new Uint8Array(await subtle.deriveBits({ name: 'X25519', public: theirs }, agreement, 256));
      if (secret.length !== 32 || secret.every(byte => byte === 0)) throw new Error('Cannot use this key agreement. Pair this device again.');
      return secret;
    },
    async sign(signing, message) {
      return new Uint8Array(await subtle.sign({ name: 'Ed25519' }, signing, message));
    },
  });
}
