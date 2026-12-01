// Run: node tests/test_e2ee_backup.mjs
// Checks the pure helpers in webserver/matrix/e2ee-backup.js: recovery-key
// encoding and base58.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const h = createRequire(import.meta.url)('../webserver/matrix/e2ee-backup.js');

// Recovery key round trip, and rejection of damaged keys.
const key = Uint8Array.from({ length: 32 }, (_, i) => (i * 7 + 3) & 0xff);
const encoded = h.encodeRecoveryKey(key);
assert.match(encoded, /^(\S{1,4} )+\S{1,4}$/);
assert.deepEqual(h.decodeRecoveryKey(encoded), key);
assert.deepEqual(h.decodeRecoveryKey(encoded.replace(/ /g, '')), key);
assert.equal(h.decodeRecoveryKey(encoded.slice(0, -1) + (encoded.endsWith('A') ? 'B' : 'A')), null);
assert.equal(h.decodeRecoveryKey('not a recovery key'), null);
assert.equal(h.decodeRecoveryKey(''), null);

// base58 keeps leading zero bytes.
assert.deepEqual(h.base58Decode(h.base58Encode(Uint8Array.from([0, 0, 1, 2]))), Uint8Array.from([0, 0, 1, 2]));

console.log('e2ee-backup helpers ok');
