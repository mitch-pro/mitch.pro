// Matrix secret storage (SSSS, `m.secret_storage.v1.aes-hmac-sha2`), with
// WebCrypto. Secrets (the cross-signing private keys and the key-backup key)
// are stored as account data on the homeserver, encrypted with a 32-byte key
// the server never sees. The user holds that key as a recovery key ("EsTc …")
// or derives it from a passphrase (PBKDF2-SHA512).
//
// Same format as Element and Cinny, so backups made by either client open here
// and the other way round.

import { base64ToBytes, bytesToBase64, randomString } from './util.js';

export const ALGORITHM = 'm.secret_storage.v1.aes-hmac-sha2';
export const PBKDF2_ITERATIONS = 500000;

const B58 = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';

function base58Decode(text) {
  let n = 0n;
  for (const ch of text) {
    const i = B58.indexOf(ch);
    if (i < 0) return null;
    n = n * 58n + BigInt(i);
  }
  const bytes = [];
  while (n > 0n) { bytes.unshift(Number(n & 0xffn)); n >>= 8n; }
  for (const ch of text) { if (ch === B58[0]) bytes.unshift(0); else break; }
  return Uint8Array.from(bytes);
}

function base58Encode(bytes) {
  let n = 0n;
  for (const b of bytes) n = (n << 8n) | BigInt(b);
  let out = '';
  while (n > 0n) { out = B58[Number(n % 58n)] + out; n /= 58n; }
  for (const b of bytes) { if (b === 0) out = B58[0] + out; else break; }
  return out;
}

/** Recovery key text to its 32 key bytes, or null if it isn't one. */
export function decodeRecoveryKey(text) {
  const raw = base58Decode(String(text || '').replace(/\s+/g, ''));
  if (!raw || raw.length !== 35 || raw[0] !== 0x8b || raw[1] !== 0x01) return null;
  let parity = 0;
  for (const b of raw) parity ^= b;
  if (parity !== 0) return null;
  return raw.slice(2, 34);
}

export function encodeRecoveryKey(key32) {
  const buf = new Uint8Array(35);
  buf[0] = 0x8b; buf[1] = 0x01;
  buf.set(key32, 2);
  let parity = 0;
  for (let i = 0; i < 34; i++) parity ^= buf[i];
  buf[34] = parity;
  return (base58Encode(buf).match(/.{1,4}/g) || []).join(' ');
}

export async function deriveFromPassphrase(passphrase, salt, iterations, bits = 256) {
  const te = new TextEncoder();
  const material = await crypto.subtle.importKey('raw', te.encode(passphrase), 'PBKDF2', false, ['deriveBits']);
  const out = await crypto.subtle.deriveBits({ name: 'PBKDF2', salt: te.encode(salt), iterations, hash: 'SHA-512' }, material, bits);
  return new Uint8Array(out);
}

async function deriveKeys(key32, name) {
  const base = await crypto.subtle.importKey('raw', key32, 'HKDF', false, ['deriveBits']);
  const bits = new Uint8Array(await crypto.subtle.deriveBits(
    { name: 'HKDF', salt: new Uint8Array(32), info: new TextEncoder().encode(name), hash: 'SHA-256' }, base, 512,
  ));
  const aes = await crypto.subtle.importKey('raw', bits.slice(0, 32), { name: 'AES-CTR' }, false, ['encrypt', 'decrypt']);
  const hmac = await crypto.subtle.importKey('raw', bits.slice(32), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign', 'verify']);
  return { aes, hmac };
}

/** Encrypts a secret string. `ivBytes` is only for tests. */
export async function encryptSecret(key32, name, plaintext, ivBytes) {
  const iv = ivBytes || crypto.getRandomValues(new Uint8Array(16));
  iv[8] &= 0x7f; // spec: clear bit 63 so the counter can't wrap
  const { aes, hmac } = await deriveKeys(key32, name);
  const ct = new Uint8Array(await crypto.subtle.encrypt({ name: 'AES-CTR', counter: iv, length: 64 }, aes, new TextEncoder().encode(plaintext)));
  const mac = new Uint8Array(await crypto.subtle.sign('HMAC', hmac, ct));
  return { iv: bytesToBase64(iv), ciphertext: bytesToBase64(ct), mac: bytesToBase64(mac) };
}

export async function decryptSecret(key32, name, data) {
  const { aes, hmac } = await deriveKeys(key32, name);
  const ct = base64ToBytes(data.ciphertext);
  const ok = await crypto.subtle.verify('HMAC', hmac, base64ToBytes(data.mac), ct);
  if (!ok) throw new Error('bad MAC');
  const pt = await crypto.subtle.decrypt({ name: 'AES-CTR', counter: base64ToBytes(data.iv), length: 64 }, aes, ct);
  return new TextDecoder().decode(pt);
}

/** True when key32 is the key a descriptor was made for (its iv/mac check). */
export async function checkKey(key32, desc) {
  if (!desc || !desc.iv || !desc.mac) return true; // very old keys have no check
  const res = await encryptSecret(key32, '', '\0'.repeat(32), base64ToBytes(desc.iv));
  return res.mac.replace(/=+$/, '') === String(desc.mac).replace(/=+$/, '');
}

/** Account-data access for secret storage. `api` is an Api, `userId` ours. */
export class SecretStorage {
  constructor(api, userId) {
    this.api = api;
    this.userId = userId;
  }

  async defaultKey() {
    const d = await this.api.accountData(this.userId, 'm.secret_storage.default_key');
    if (!d || !d.key) return null;
    const desc = await this.api.accountData(this.userId, `m.secret_storage.key.${d.key}`);
    if (!desc || desc.algorithm !== ALGORITHM) return null;
    return { id: d.key, desc };
  }

  /**
   * Turns what the user typed (recovery key or passphrase) into the default
   * key's bytes. Throws with a user-facing message when it doesn't match.
   */
  async keyFromInput(text) {
    const k = await this.defaultKey();
    if (!k) throw new Error('No backup found on your account.');
    let key = decodeRecoveryKey(text);
    if (!key && k.desc.passphrase && k.desc.passphrase.algorithm === 'm.pbkdf2') {
      const p = k.desc.passphrase;
      key = await deriveFromPassphrase(String(text), p.salt, p.iterations, p.bits || 256);
    }
    if (!key || !(await checkKey(key, k.desc))) {
      throw new Error(k.desc.passphrase ? 'That passphrase or recovery key doesn\'t match.' : 'That recovery key doesn\'t match.');
    }
    return { id: k.id, key, desc: k.desc };
  }

  async get(name, keyId, key32) {
    const data = await this.api.accountData(this.userId, name);
    const entry = data && data.encrypted && data.encrypted[keyId];
    if (!entry) return null;
    return decryptSecret(key32, name, entry);
  }

  async store(name, keyId, key32, value) {
    const entry = await encryptSecret(key32, name, value);
    await this.api.setAccountData(this.userId, name, { encrypted: { [keyId]: entry } });
  }

  /**
   * Creates a new key (not yet the default). With a passphrase the key is derived from it,
   * otherwise it's random. Returns { id, key }.
   */
  async createKey(passphrase) {
    let key;
    let passInfo;
    if (passphrase) {
      const salt = randomString(32);
      key = await deriveFromPassphrase(passphrase, salt, PBKDF2_ITERATIONS);
      passInfo = { algorithm: 'm.pbkdf2', salt, iterations: PBKDF2_ITERATIONS, bits: 256 };
    } else {
      key = crypto.getRandomValues(new Uint8Array(32));
    }
    const id = randomString(32);
    const check = await encryptSecret(key, '', '\0'.repeat(32));
    const desc = { algorithm: ALGORITHM, iv: check.iv, mac: check.mac, ...(passInfo ? { passphrase: passInfo } : {}) };
    await this.api.setAccountData(this.userId, `m.secret_storage.key.${id}`, desc);
    return { id, key, desc };
  }

  /** Makes a key the default. Done last, once every secret is stored under it. */
  setDefault(id) {
    return this.api.setAccountData(this.userId, 'm.secret_storage.default_key', { key: id });
  }
}
