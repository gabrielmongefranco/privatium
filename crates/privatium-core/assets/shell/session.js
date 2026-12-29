// Project:  Privatium™  |  File: crates/privatium-core/assets/shell/session.js
// Authors:  Gabriel Mongefranco (@gabrielmongefranco)
// Created:  2026-09-05  |  Modified: 2026-12-28
// Summary:  Browser session keys, authenticated frames, and single-use client handshake for
//           spec/protocol.md §8, unsigned for a device that holds key bytes and signed for
//           one whose keys are handles (§8.3). No storage or network side effects.
//           See main README.md for full license information.

import { x25519, ed25519 } from './vendor/noble/curves/ed25519.js';
import { sha256 } from './vendor/noble/hashes/sha2.js';
import { extract, expand } from './vendor/noble/hashes/hkdf.js';
import { concatBytes, bytesToHex } from './vendor/noble/hashes/utils.js';
import { chacha20poly1305 } from './vendor/noble/ciphers/chacha.js';

const utf8 = new TextEncoder();
const text = new TextDecoder('utf-8', { fatal: true });
const MAX_HELLO_BYTES = 8192;
const LIMIT = 2 ** 32;
const error = code => new Error(`cannot use session: ${code}; close connection and reconnect`);
const pinned = () => new Error('cannot establish session: pinned identity verification failed; explicitly re-pair to proceed');
/** How far ahead of this device's clock a certificate may be dated (spec/protocol.md §2.3.2). */
const CLOCK_ALLOWANCE = 86400000;
const clock = () => new Error('Cannot connect: this device and the space disagree about the date and time by more than a day. Correct the clock that is wrong and try again.');
const validId = id => typeof id === 'string' && id.length === 8 && /^[0-9abcdefghjkmnpqrstvwxyz]{8}$/.test(id);
const isObject = value => value !== null && typeof value === 'object' && !Array.isArray(value);

function keyBytes(value) {
  if (!(value instanceof Uint8Array) || value.length !== 32) throw error('invalid key');
  return value;
}

/** Standard padded base64 of a byte array, as every key travels on the wire. */
export function base64(value) {
  return btoa(Array.from(value, b => String.fromCharCode(b)).join(''));
}

/**
 * Decode standard padded base64, refusing any string that is not the one encoding of its
 * bytes; with `length`, refusing any other byte count. Throws without echoing the input.
 */
export function decode64(value, length) {
  if (typeof value !== 'string' || value.length > MAX_HELLO_BYTES ||
      (length !== undefined && value.length !== Math.ceil(length / 3) * 4)) throw error('invalid encoding');
  const bytes = Uint8Array.from(atob(value), c => c.charCodeAt(0));
  if ((length !== undefined && bytes.length !== length) || base64(bytes) !== value) throw error('invalid encoding');
  return bytes;
}

function parseHello(hello) {
  if (typeof hello !== 'string' || hello.length > MAX_HELLO_BYTES || utf8.encode(hello).length > MAX_HELLO_BYTES) throw error('invalid hello');
  let value;
  try { value = JSON.parse(hello); } catch { throw error('invalid hello'); }
  if (!isObject(value)) throw error('invalid hello');
  if (value.v !== 1) throw error('protocol version differs; use a pv/1 client');
  return value;
}

/**
 * Derive c2s/s2c Uint8Array keys from four X25519 keys and the two protocol IDs.
 * Ephemerals must be fresh for each connection. Throws on invalid or low-order keys;
 * never logs, persists, or transmits secrets. Caller must wipe returned keys after use.
 */
export function derive(myStatic, theirStatic, myEphemeral, theirEphemeral, nodeId, deviceId) {
  if (!validId(nodeId) || !validId(deviceId)) throw error('invalid identity');
  let ss;
  try {
    try { ss = x25519.getSharedSecret(keyBytes(myStatic), keyBytes(theirStatic)); }
    catch { throw error('invalid key agreement'); }
    return schedule(ss, myEphemeral, theirEphemeral, nodeId, deviceId);
  } finally { ss?.fill(0); }
}

/**
 * The key schedule of §8 from `ss`, the X25519 secret of the two static keys, and this
 * connection's ephemeral keys. An all-zero `ss` is refused, as the curve refuses the
 * low-order key that gives one. The caller owns and wipes `ss`.
 */
function schedule(ss, myEphemeral, theirEphemeral, nodeId, deviceId) {
  if (!validId(nodeId) || !validId(deviceId)) throw error('invalid identity');
  let ee, input, prk;
  try {
    if (keyBytes(ss).every(byte => byte === 0)) throw error('invalid key');
    ee = x25519.getSharedSecret(keyBytes(myEphemeral), keyBytes(theirEphemeral));
    input = concatBytes(ss, ee);
    const salt = sha256(utf8.encode([nodeId, deviceId].sort().join('') + 'pv/1 session'));
    prk = extract(sha256, input, salt);
    return { c2s: expand(sha256, prk, utf8.encode('pv/1 c2s'), 32),
      s2c: expand(sha256, prk, utf8.encode('pv/1 s2c'), 32) };
  } catch { throw error('invalid key agreement'); }
  finally { for (const bytes of [ee, input, prk]) bytes?.fill(0); }
}

/** One directional key/counter. Any failure requires closing the whole connection. */
export class Frame {
  #key; #direction; #counter = 0; #limit; #closed = false;

  /**
   * Copy a 32-byte key and own its counter from zero. Direction is 1 (c2s) or 2 (s2c).
   * Optional lower frame budget supports boundary tests; it cannot exceed 2^32.
   * Never construct a second sender with the same key. Throws on invalid inputs.
   */
  constructor(key, direction, limit = LIMIT) {
    keyBytes(key);
    if (![1, 2].includes(direction) || !Number.isSafeInteger(limit) || limit < 1 || limit > LIMIT) throw error('invalid frame parameters');
    this.#key = key.slice(); this.#direction = direction; this.#limit = limit;
  }

  #crypt(bytes, opening) {
    if (this.#closed || this.#counter >= this.#limit) { this.close(); throw error('closed'); }
    try {
      if (!(bytes instanceof Uint8Array)) throw error('invalid frame');
      const nonce = new Uint8Array(12), view = new DataView(nonce.buffer);
      view.setUint32(0, this.#direction, false);
      view.setBigUint64(4, BigInt(this.#counter++), false);
      const cipher = chacha20poly1305(this.#key, nonce);
      const result = opening ? cipher.decrypt(bytes) : cipher.encrypt(bytes);
      if (this.#counter === this.#limit) this.close();
      return result;
    } catch { this.close(); throw error('frame authentication failed'); }
  }

  /** Seal one Uint8Array with no associated data; returns ciphertext plus tag. */
  seal(plaintext) { return this.#crypt(plaintext, false); }

  /** Authenticate next ciphertext; throws permanently on tampering, replay, or disorder. */
  open(ciphertext) { return this.#crypt(ciphertext, true); }

  /** Wipe owned key and permanently refuse future frames. No I/O. */
  close() { this.#closed = true; this.#key.fill(0); }

  /** True at exhaustion or after failure/close; transport closes even after a valid last frame. */
  get closed() { return this.#closed; }
}

/**
 * The Node ID of an Ed25519 public key (spec/protocol.md §2.1, §2.2): the first 40 bits of
 * SHA-256 over the key as eight lowercase Crockford Base32 characters. A device's own ID
 * and a node's are derived the same way.
 */
export function nodeId(publicKey) {
  const alphabet = '0123456789abcdefghjkmnpqrstvwxyz';
  let bits = 0n;
  for (const byte of sha256(publicKey).slice(0, 5)) bits = (bits << 8n) | BigInt(byte);
  let id = '';
  for (let i = 7; i >= 0; i--) id += alphabet[Number((bits >> BigInt(i * 5)) & 31n)];
  return id;
}

/**
 * Verify a base64 node certificate (spec/protocol.md §2.3.1) against `pins.cluster`, the
 * pinned cluster public key, for the node `id` that `pins.id` names, at `now` in UTC
 * milliseconds. Throws the pinned-identity error on any failure and returns nothing, except
 * for an authentic certificate dated more than a day ahead of `now` (§2.3.2), which throws
 * an error saying that this device and the space disagree about the date and time.
 */
export function verifyCertificate(encoded, pins, id, now) {
  let ahead = false;
  try {
    if (!Number.isFinite(now) || !validId(id) || pins.id !== id) throw pinned();
    const raw = decode64(encoded);
    if (raw.length > 4096) throw pinned();
    const cert = JSON.parse(text.decode(raw));
    if (!isObject(cert)) throw pinned();
    const fields = ['node_id', 'node_pub', 'cluster_id', 'issued_at', 'expires_at', 'sig'];
    if (fields.some(k => typeof cert[k] !== 'string')) throw pinned();
    const publicKey = decode64(cert.node_pub, 32), signature = decode64(cert.sig, 64);
    const canonical = JSON.stringify({ node_id: cert.node_id, node_pub: cert.node_pub,
      cluster_id: cert.cluster_id, issued_at: cert.issued_at, expires_at: cert.expires_at });
    if (!ed25519.verify(signature, utf8.encode(canonical), pins.cluster, { zip215: false }) ||
        ed25519.Point.fromBytes(publicKey).isSmallOrder() ||
        cert.node_id !== id || cert.node_id !== nodeId(publicKey) || cert.cluster_id !== nodeId(pins.cluster)) throw pinned();
    const issued = Date.parse(cert.issued_at), expires = Date.parse(cert.expires_at);
    if (!Number.isFinite(issued) || !Number.isFinite(expires) ||
        new Date(issued).toISOString() !== cert.issued_at || new Date(expires).toISOString() !== cert.expires_at ||
        expires - issued !== 180 * 86400000 || now >= expires) throw pinned();
    ahead = issued - now > CLOCK_ALLOWANCE;
  } catch { throw pinned(); }
  if (ahead) throw clock();
}

/**
 * Start a single-use client handshake using device ID, static secret, and stored pins
 * {id, cluster, x25519}. Public keys and secret are Uint8Arrays; pins come only from pairing.
 * Returns {hello, finish(nodeHello, utcMilliseconds), close()}. finish returns {confirm,
 * send, receive}; first authenticated inbound frame proves the node holds its static key.
 * Throws without a confirmation on certificate mismatch. Uses getRandomValues, no subtle,
 * network, storage, or UI. Caller closes the connection on every error and disposes frames.
 */
export function clientHandshake(deviceId, staticKey, storedPins) {
  const secret = keyBytes(staticKey).slice();
  const steps = begin(deviceId, storedPins, secret,
    (pins, ephemeral, nodeEphemeral, id) => derive(secret, pins.x25519, ephemeral, nodeEphemeral, id, deviceId));
  return Object.freeze({ hello: steps.hello, close: steps.close, finish(nodeHello, now = Date.now()) {
    const { transcript, send, receive } = steps.open(nodeHello, now);
    return { confirm: sealConfirm({ confirm: transcript }, send, receive), send, receive };
  } });
}

/**
 * The same handshake for a device whose keys are handles and which declared signed
 * sessions when it paired (spec/protocol.md §7.6, §8.3). `sharedSecret` is the X25519
 * secret of the device's static key and the pinned node key, which only the handle can
 * compute; this function copies it and the caller wipes its own. `sign(bytes)` resolves
 * to the device's 64-byte Ed25519 signature over `bytes`.
 * Returns {hello, finish(nodeHello, utcMilliseconds), close()}. finish resolves to
 * {confirm, send, receive} with the signature inside the confirm. It rejects, with no
 * confirm and both frames closed, on a certificate mismatch, which it checks before it
 * asks for a signature, and when `sign` fails. Caller closes the connection on every error.
 */
export function signedClientHandshake(deviceId, sharedSecret, storedPins, sign) {
  if (typeof sign !== 'function') throw error('invalid key');
  const ss = keyBytes(sharedSecret).slice();
  const steps = begin(deviceId, storedPins, ss,
    (pins, ephemeral, nodeEphemeral, id) => schedule(ss, ephemeral, nodeEphemeral, id, deviceId));
  return Object.freeze({ hello: steps.hello, close: steps.close, async finish(nodeHello, now = Date.now()) {
    const { transcript, send, receive } = steps.open(nodeHello, now);
    let signature;
    try {
      signature = await sign(utf8.encode('pv/1 confirm ' + transcript));
      if (!(signature instanceof Uint8Array) || signature.length !== 64) throw error('signing failed');
    } catch { send.close(); receive.close(); throw error('signing failed'); }
    return { confirm: sealConfirm({ confirm: transcript, sig: base64(signature) }, send, receive), send, receive };
  } });
}

/**
 * What both handshakes share: the client hello, and on the node's hello the certificate
 * check, the two frames and the confirm hash. `secret` is the caller's copy of its
 * long-term secret, wiped here on every path that ends the handshake. `keysFor(pins,
 * ephemeral, nodeEphemeral, nodeId)` returns the session keys from it.
 */
function begin(deviceId, storedPins, secret, keysFor) {
  const ephemeral = new Uint8Array(32);
  let closed = false, hello, pins;
  function close() { closed = true; secret.fill(0); ephemeral.fill(0); }
  try {
    if (!validId(deviceId) || !validId(storedPins?.id)) throw error('invalid identity');
    pins = { id: storedPins.id, cluster: keyBytes(storedPins.cluster).slice(), x25519: keyBytes(storedPins.x25519).slice() };
  } catch (failure) { close(); throw failure; }
  try {
    globalThis.crypto.getRandomValues(ephemeral);
    hello = JSON.stringify({ dev: deviceId, e: base64(x25519.getPublicKey(ephemeral)), v: 1 });
  } catch { close(); throw error('secure random source unavailable'); }
  /** Single use: resolve the node's hello into `{ transcript, send, receive }` or throw. */
  function open(nodeHello, now) {
    if (closed) throw error('closed');
    let keys, send, receive, completed = false;
    try {
      const node = parseHello(nodeHello);
      verifyCertificate(node.cert, pins, node.id, now);
      keys = keysFor(pins, ephemeral, decode64(node.e, 32), node.id);
      send = new Frame(keys.c2s, 1); receive = new Frame(keys.s2c, 2);
      const transcript = bytesToHex(sha256(utf8.encode(hello + nodeHello)));
      completed = true;
      return { transcript, send, receive };
    } finally {
      keys?.c2s.fill(0); keys?.s2c.fill(0); close();
      if (!completed) { send?.close(); receive?.close(); }
    }
  }
  return { hello, close, open };
}

/** Seal the confirm as the first client frame; a failure closes both frames. */
function sealConfirm(body, send, receive) {
  try { return send.seal(utf8.encode(JSON.stringify(body))); }
  catch (failure) { send.close(); receive.close(); throw failure; }
}
