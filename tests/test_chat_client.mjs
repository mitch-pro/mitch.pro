// Run: node tests/test_chat_client.mjs
// Checks the pure parts of the /chat/ client (webserver/chat/js): secret
// storage crypto, recovery keys, Markdown output, reply fallbacks, transfer
// request validation, canonical JSON and the blob MIME allowlist. The
// end-to-end flows (sync, encryption, backup, transfer) need a homeserver and
// a browser; see docs/chat-client.md.
import assert from 'node:assert/strict';
import { encodeRecoveryKey, decodeRecoveryKey, encryptSecret, decryptSecret, checkKey, deriveFromPassphrase } from '../webserver/chat/js/ssss.js';
import { markdownToHtml, stripReplyFallback } from '../webserver/chat/js/format.js';
import { canonicalJson, safeMime, base64ToBytes, bytesToBase64 } from '../webserver/chat/js/util.js';
import { validateRequest, chunkSessions } from '../webserver/chat/js/backup.js';

const now = 1_800_000_000_000;

// Recovery keys.
const key = Uint8Array.from({ length: 32 }, (_, i) => (i * 13 + 5) & 0xff);
const encoded = encodeRecoveryKey(key);
assert.match(encoded, /^E\S{3}( \S{1,4})+$/);
assert.deepEqual(decodeRecoveryKey(encoded), key);
assert.deepEqual(decodeRecoveryKey(encoded.replace(/ /g, '')), key);
assert.equal(decodeRecoveryKey(encoded.slice(0, -1) + (encoded.endsWith('A') ? 'B' : 'A')), null);
assert.equal(decodeRecoveryKey('a passphrase, not a key'), null);

// Secret storage: round trip, MAC check, key check.
const secret = await encryptSecret(key, 'm.cross_signing.master', 'private-key-base64');
assert.equal(await decryptSecret(key, 'm.cross_signing.master', secret), 'private-key-base64');
await assert.rejects(decryptSecret(key, 'm.cross_signing.self_signing', secret), /bad MAC/, 'secret name is bound in');
const tampered = { ...secret, ciphertext: bytesToBase64(base64ToBytes(secret.ciphertext).map((b, i) => (i === 0 ? b ^ 1 : b))) };
await assert.rejects(decryptSecret(key, 'm.cross_signing.master', tampered), /bad MAC/);
const check = await encryptSecret(key, '', '\0'.repeat(32));
assert.equal(base64ToBytes(check.iv)[8] & 0x80, 0, 'iv bit 63 cleared');
assert.equal(await checkKey(key, { iv: check.iv, mac: check.mac }), true);
assert.equal(await checkKey(key.map(b => b ^ 1), { iv: check.iv, mac: check.mac }), false);

// PBKDF2 is deterministic for a salt.
const a = await deriveFromPassphrase('hunter2 hunter2', 'salt', 1000);
const b = await deriveFromPassphrase('hunter2 hunter2', 'salt', 1000);
assert.deepEqual(a, b);
assert.equal(a.length, 32);

// Markdown.
assert.equal(markdownToHtml('plain text'), null);
assert.equal(markdownToHtml('two\nlines'), null);
assert.equal(markdownToHtml('**bold** and *it*'), '<strong>bold</strong> and <em>it</em>');
assert.equal(markdownToHtml('`<b>` stays code'), '<code>&lt;b&gt;</code> stays code');
assert.equal(markdownToHtml('<script>x</script> **y**'), '&lt;script&gt;x&lt;/script&gt; <strong>y</strong>');
assert.equal(markdownToHtml('```js\nlet a = 1 < 2;\n```'), '<pre><code class="language-js">let a = 1 &lt; 2;</code></pre>');
assert.equal(markdownToHtml('> quoted\nafter'), '<blockquote>quoted</blockquote>after');
assert.equal(markdownToHtml('see https://example.com/a?b=1&c=2 ok'), 'see <a href="https://example.com/a?b=1&amp;c=2">https://example.com/a?b=1&amp;c=2</a> ok');
assert.equal(markdownToHtml('[x](javascript:alert(1))'), null, 'only http(s) links become links');
assert.equal(markdownToHtml('||spoiler||'), '<span data-mx-spoiler>spoiler</span>');
assert.equal(markdownToHtml('snake_case_name'), null);

// Reply fallbacks.
assert.equal(stripReplyFallback('> <@a:x> hi\n> there\n\nreply'), 'reply');
assert.equal(stripReplyFallback('> just a quote'), '> just a quote');

// Transfer requests are untrusted input.
const good = { request_id: 'abc', device_id: 'NEWDEV', client_ts: now - 1000, summary: 'Chrome on Linux' };
assert.deepEqual(validateRequest(good, 'OLD', now), { request_id: 'abc', device_id: 'NEWDEV', summary: 'Chrome on Linux', client_ts: now - 1000 });
assert.equal(validateRequest(good, 'NEWDEV', now), null);
assert.equal(validateRequest({ ...good, device_id: '../x' }, 'OLD', now), null);
assert.equal(validateRequest({ ...good, client_ts: now - 15 * 86400000 }, 'OLD', now), null);
assert.equal(validateRequest({ ...good, summary: 'x\u0000y'.repeat(50) }, 'OLD', now).summary.length, 80);
const chunks = chunkSessions(Array.from({ length: 50 }, (_, i) => ({ id: i, pad: 'x'.repeat(100) })), 1000);
assert.ok(chunks.length > 1 && chunks.flat().length === 50);
assert.ok(chunks.every(c => JSON.stringify(c).length <= 1000 + 200));

// Canonical JSON (signed backup auth data).
assert.equal(canonicalJson({ b: 1, a: { d: [2, { z: 1, y: 2 }], c: 'x' } }), '{"a":{"c":"x","d":[2,{"y":2,"z":1}]},"b":1}');

// Blob types that could render as a page are dropped.
assert.equal(safeMime('image/png'), 'image/png');
assert.equal(safeMime('text/html'), 'application/octet-stream');
assert.equal(safeMime('image/svg+xml'), 'application/octet-stream');
assert.equal(safeMime('text/plain; charset=utf-8'), 'text/plain');

console.log('chat client tests passed');
