/*
 * Encrypted-message backup for the chat client (Cinny).
 *
 * Cinny exposes its MatrixClient as `window.__mxClient`. This script adds, on
 * top of that client:
 *
 *   1. Backup setup. A user with no secret storage picks a passphrase; we
 *      create the recovery key, cross-signing keys and server-side key backup,
 *      and make them save the recovery key.
 *   2. Restore by passphrase or recovery key. This is the only way a new
 *      device gets old message history: devices never hand keys to each other.
 *
 * The pure helpers at the top are exported for tests (tests/e2ee-backup.test.js).
 * Behaviour and security notes: docs/matrix-e2ee.md.
 */
(function (root) {
  'use strict';

  const SETUP_SNOOZE_MS = 24 * 60 * 60 * 1000;
  const DISMISS_MS = 7 * 24 * 60 * 60 * 1000;
  const MIN_PASSPHRASE = 8;

  // ── Pure helpers ────────────────────────────────────────────────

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

  /** Matrix recovery key ("EsTc ...") to its 32 key bytes, or null if invalid. */
  function decodeRecoveryKey(text) {
    const raw = base58Decode(String(text || '').replace(/\s+/g, ''));
    if (!raw || raw.length !== 35 || raw[0] !== 0x8b || raw[1] !== 0x01) return null;
    let parity = 0;
    for (const b of raw) parity ^= b;
    if (parity !== 0) return null;
    return raw.slice(2, 34);
  }

  function encodeRecoveryKey(key32) {
    const buf = new Uint8Array(35);
    buf[0] = 0x8b; buf[1] = 0x01;
    buf.set(key32, 2);
    let parity = 0;
    for (let i = 0; i < 34; i++) parity ^= buf[i];
    buf[34] = parity;
    return (base58Encode(buf).match(/.{1,4}/g) || []).join(' ');
  }

  /** PBKDF2-SHA512 passphrase derivation used by Matrix secret storage (m.pbkdf2). */
  async function derivePassphraseKey(passphrase, salt, iterations, bits) {
    const enc = new TextEncoder();
    const material = await crypto.subtle.importKey('raw', enc.encode(passphrase), 'PBKDF2', false, ['deriveBits']);
    const out = await crypto.subtle.deriveBits(
      { name: 'PBKDF2', salt: enc.encode(salt), iterations, hash: 'SHA-512' },
      material,
      bits || 256
    );
    return new Uint8Array(out);
  }

  const helpers = { base58Decode, base58Encode, decodeRecoveryKey, encodeRecoveryKey };
  if (typeof module !== 'undefined' && module.exports) { module.exports = helpers; return; }
  if (!root || !root.document) return;

  // ── Browser-only part ───────────────────────────────────────────

  const store = {
    get(key) { try { return localStorage.getItem(key); } catch (_) { return null; } },
    set(key, value) { try { localStorage.setItem(key, value); } catch (_) {} },
    del(key) { try { localStorage.removeItem(key); } catch (_) {} },
  };

  function el(tag, attrs, children) {
    const node = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs || {})) {
      if (k === 'class') node.className = v;
      else if (k === 'text') node.textContent = v;
      else if (k.startsWith('on')) node.addEventListener(k.slice(2), v);
      else if (v !== false && v != null) node.setAttribute(k, v === true ? '' : v);
    }
    for (const c of [].concat(children || [])) if (c != null) node.append(c.nodeType ? c : document.createTextNode(String(c)));
    return node;
  }

  function whenBody(fn) {
    if (document.body) fn();
    else document.addEventListener('DOMContentLoaded', fn, { once: true });
  }

  let stackEl = null;
  function stack() {
    if (!stackEl) {
      stackEl = el('div', { id: 'mitch-e2ee-stack', 'aria-live': 'polite' });
      whenBody(() => document.body.append(stackEl));
    }
    return stackEl;
  }

  /** A notification card in the top-right stack. Returns { el, set, close }. */
  function card(id) {
    let node = id && stack().querySelector(`[data-card="${id}"]`);
    if (!node) {
      node = el('div', { class: 'mitch-e2ee-card', role: 'status' });
      if (id) node.dataset.card = id;
      stack().append(node);
    }
    return {
      el: node,
      set(children) { node.replaceChildren(...[].concat(children).filter(Boolean)); },
      close() { node.remove(); },
    };
  }

  function button(label, onclick, kind) {
    return el('button', { type: 'button', class: `mitch-e2ee-btn${kind ? ' ' + kind : ''}`, onclick, text: label });
  }

  /** Opens the replace-backup flow for people who lost every way in. */
  function resetButton() {
    return button('Reset backup', () => openSetup({ reset: true }));
  }

  /** A centered modal. Returns { el, body, close }. */
  function modal(title, dismissible) {
    const body = el('div', { class: 'mitch-e2ee-modal-body' });
    const panel = el('div', { class: 'mitch-e2ee-modal', role: 'dialog', 'aria-modal': 'true', 'aria-label': title }, [
      el('h2', { text: title }),
      body,
    ]);
    const overlay = el('div', { class: 'mitch-e2ee-overlay' }, [panel]);
    const close = () => { overlay.remove(); document.removeEventListener('keydown', onKey); };
    const onKey = e => { if (e.key === 'Escape' && dismissible) close(); };
    document.addEventListener('keydown', onKey);
    whenBody(() => document.body.append(overlay));
    return { el: overlay, body, close };
  }

  function errorLine() {
    return el('p', { class: 'mitch-e2ee-error', role: 'alert' });
  }

  // ── Client access ───────────────────────────────────────────────

  let client = null;
  const heldKeys = new Map(); // secret-storage key id -> Uint8Array, filled when the user unlocks
  const k = name => `mitch_e2ee_${name}_${client ? client.getUserId() : ''}`;

  function ownIds() { return { userId: client.getUserId(), deviceId: client.getDeviceId() }; }
  function cryptoApi() { return client && client.getCrypto && client.getCrypto(); }

  /**
   * Cinny only answers secret-storage key requests from keys it cached in its
   * own UI flows. Consult the keys this script holds first, then fall back.
   */
  function installKeyCallback() {
    const cb = client.cryptoCallbacks;
    if (!cb || cb.__mitchWrapped) return;
    const original = cb.getSecretStorageKey;
    cb.getSecretStorageKey = async function (opts, name) {
      for (const id of Object.keys((opts && opts.keys) || {})) if (heldKeys.has(id)) return [id, heldKeys.get(id)];
      return original ? original.call(this, opts, name) : null;
    };
    cb.__mitchWrapped = true;
  }

  async function authUploadDeviceSigningKeys(makeRequest) {
    // First upload is authorised by the server (see routes/matrix.rs). A reset
    // of existing keys needs the site password.
    try {
      await makeRequest(null);
    } catch (e) {
      if (!(e && e.httpStatus === 401 && e.data && e.data.session)) throw e;
      const password = await askSitePassword();
      const localpart = client.getUserId().slice(1).split(':')[0];
      await makeRequest({ type: 'm.login.password', identifier: { type: 'm.id.user', user: localpart }, password, session: e.data.session });
    }
  }

  function askSitePassword() {
    return new Promise((resolve, reject) => {
      const m = modal('Confirm your password', true);
      const input = el('input', { type: 'password', autocomplete: 'current-password', class: 'mitch-e2ee-input', 'aria-label': 'Site password' });
      const form = el('form', { class: 'mitch-e2ee-form', onsubmit: e => { e.preventDefault(); m.close(); resolve(input.value); } }, [
        el('p', { text: 'Enter your mitch.pro password to replace your existing encryption keys.' }),
        input,
        el('a', { class: 'mitch-e2ee-link-a', href: '/enroll/?mode=reset', target: '_blank', rel: 'noopener', text: 'Forgot your password?' }),
        el('div', { class: 'mitch-e2ee-actions' }, [
          button('Cancel', () => { m.close(); reject(new Error('Cancelled')); }),
          el('button', { type: 'submit', class: 'mitch-e2ee-btn primary', text: 'Continue' }),
        ]),
      ]);
      m.body.append(form);
      input.focus();
    });
  }

  // ── State ───────────────────────────────────────────────────────

  async function assess() {
    const api = cryptoApi();
    if (!api) return null;
    const { userId, deviceId } = ownIds();
    const secret = await api.getSecretStorageStatus();
    const verification = await api.getDeviceVerificationStatus(userId, deviceId);
    let backupVersion = await api.getActiveSessionBackupVersion();
    return {
      hasSecretStorage: !!(secret && secret.defaultKeyId),
      verified: !!(verification && verification.crossSigningVerified),
      backupVersion,
    };
  }

  // ── Banner (persistent status line on this device) ──────────────

  const banner = {
    /**
     * Shows a status card with an x. `state` names what it is about; closing
     * it hides that state on this device for a week. `slot` lets two cards
     * (status, passphrase) be on screen at once.
     */
    show(text, actions, state, slot) {
      const dismissKey = k('dismiss_' + state);
      if (Date.now() - (Number(store.get(dismissKey)) || 0) < DISMISS_MS) return;
      const c = card(slot || 'banner');
      const close = el('button', {
        type: 'button', class: 'mitch-e2ee-x', 'aria-label': 'Dismiss',
        onclick: () => { store.set(dismissKey, String(Date.now())); c.close(); },
        text: '\u00d7',
      });
      c.set([close, el('p', { text }), actions && actions.length ? el('div', { class: 'mitch-e2ee-actions' }, actions) : null]);
      c.el.dataset.state = state || '';
    },
    hide(slot) { const n = stack().querySelector(`[data-card="${slot || 'banner'}"]`); if (n) n.remove(); },
  };

  // ── Setup ───────────────────────────────────────────────────────

  /** `reset` replaces an existing backup whose recovery key was lost. Old backed-up history is not recoverable. */
  function openSetup(opts) {
    const reset = !!(opts && opts.reset);
    const m = modal(reset ? 'Start a new backup' : 'Back up your encrypted messages', true);
    const err = errorLine();
    const pass = el('input', { type: 'password', class: 'mitch-e2ee-input', autocomplete: 'new-password', 'aria-label': 'Passphrase', minlength: String(MIN_PASSPHRASE), required: true });
    const confirm = el('input', { type: 'password', class: 'mitch-e2ee-input', autocomplete: 'new-password', 'aria-label': 'Confirm passphrase', required: true });
    const submit = el('button', { type: 'submit', class: 'mitch-e2ee-btn primary', text: 'Create backup' });
    const form = el('form', { class: 'mitch-e2ee-form', onsubmit: async e => {
      e.preventDefault();
      err.textContent = '';
      if (pass.value.length < MIN_PASSPHRASE) { err.textContent = `Use at least ${MIN_PASSPHRASE} characters.`; return; }
      if (pass.value !== confirm.value) { err.textContent = 'The passphrases don\'t match.'; return; }
      submit.disabled = true;
      submit.textContent = 'Creating…';
      try {
        const encoded = await createBackup(pass.value, reset);
        showRecoveryKey(m, encoded);
      } catch (ex) {
        console.error('[e2ee] setup failed', ex);
        err.textContent = 'Couldn\'t create the backup. ' + (ex && ex.message ? ex.message : 'Try again.');
        submit.disabled = false;
        submit.textContent = 'Create backup';
      }
    } }, [
      el('p', { text: reset
        ? 'This replaces your current backup. Messages that are only in the old backup can\'t be restored, your other devices will need to be verified again, and you\'ll be asked for your mitch.pro password. Choose a new passphrase.'
        : 'Choose a passphrase. You\'ll use it, or a recovery key we\'ll show you next, to read your encrypted messages on a new device.' }),
      el('label', {}, ['Passphrase', pass]),
      el('label', {}, ['Confirm passphrase', confirm]),
      err,
      el('div', { class: 'mitch-e2ee-actions' }, [
        button('Not now', () => { store.set(k('setup_snooze'), String(Date.now())); m.close(); }),
        submit,
      ]),
    ]);
    m.body.append(form);
    pass.focus();
  }

  function showRecoveryKey(m, encoded) {
    const saved = el('input', { type: 'checkbox', id: 'mitch-e2ee-saved' });
    const done = el('button', { type: 'button', class: 'mitch-e2ee-btn primary', disabled: true, text: 'Done', onclick: () => { m.close(); banner.hide(); } });
    saved.addEventListener('change', () => { done.disabled = !saved.checked; });
    m.body.replaceChildren(
      el('p', { text: 'Save this recovery key somewhere safe, such as a password manager. If you forget your passphrase it is the only other way to read your encrypted messages on a new device.' }),
      el('code', { class: 'mitch-e2ee-key', text: encoded }),
      el('div', { class: 'mitch-e2ee-actions start' }, [
        button('Copy', async ev => { try { await navigator.clipboard.writeText(encoded); ev.target.textContent = 'Copied'; } catch (_) { ev.target.textContent = 'Copy failed'; } }),
        button('Download', () => {
          const url = URL.createObjectURL(new Blob([`mitch.pro chat recovery key\n\n${encoded}\n`], { type: 'text/plain' }));
          const a = el('a', { href: url, download: 'mitch-pro-recovery-key.txt' });
          document.body.append(a); a.click(); a.remove();
          setTimeout(() => URL.revokeObjectURL(url), 1000);
        }),
      ]),
      el('label', { class: 'mitch-e2ee-check', for: 'mitch-e2ee-saved' }, [saved, ' I saved my recovery key']),
      el('div', { class: 'mitch-e2ee-actions' }, [done])
    );
  }

  /** Creates secret storage, cross-signing keys and server-side backup. Returns the encoded recovery key. */
  async function createBackup(passphrase, reset) {
    const api = cryptoApi();
    const recovery = await api.createRecoveryKeyFromPassphrase(passphrase);
    if (!recovery || !recovery.encodedPrivateKey) throw new Error('Couldn\'t create a recovery key.');
    // Order matters. Replace secret storage first so it has a key we hold; the
    // SDK stores new cross-signing keys into the *default* key, and when an old
    // key exists (a reset) it would ask for that key, which may be lost.
    await api.bootstrapSecretStorage({
      createSecretStorageKey: async () => recovery,
      setupNewSecretStorage: true,
      setupNewKeyBackup: true,
    });
    await api.bootstrapCrossSigning({ authUploadDeviceSigningKeys, setupNewCrossSigning: !!reset });
    // Make sure the (new) cross-signing keys and the backup key are in secret storage.
    await api.bootstrapSecretStorage({});
    await api.checkKeyBackupAndEnable();
    store.del(k('setup_snooze'));
    banner.hide();
    return recovery.encodedPrivateKey;
  }

  // ── Add a passphrase to a backup that only has a recovery key ──

  /** Whether this device already holds every key needed to re-wrap secret storage. */
  async function hasKeysLocally() {
    const api = cryptoApi();
    const st = await api.getCrossSigningStatus();
    const c = st.privateKeysCachedLocally;
    let backupKey = null;
    try { backupKey = await api.getSessionBackupPrivateKey(); } catch (_) {}
    return !!(c.masterKey && c.selfSigningKey && c.userSigningKey && backupKey);
  }

  /** Re-encrypts secret storage under a key derived from a new passphrase. Returns the new recovery key. */
  async function addPassphrase(passphrase, currentKey) {
    const api = cryptoApi();
    if (currentKey) {
      const { keyId, key } = await secretKeyFromInput(currentKey.trim());
      heldKeys.set(keyId, key);
      await api.bootstrapCrossSigning({});
      try { await api.crossSignDevice(client.getDeviceId()); } catch (_) { /* already signed */ }
      await api.loadSessionBackupPrivateKeyFromSecretStorage();
    }
    const recovery = await api.createRecoveryKeyFromPassphrase(passphrase);
    await api.bootstrapSecretStorage({ createSecretStorageKey: async () => recovery, setupNewSecretStorage: true });
    await api.checkKeyBackupAndEnable();
    banner.hide('passphrase');
    return recovery.encodedPrivateKey;
  }

  async function openAddPassphrase() {
    const m = modal('Add a passphrase to your backup', true);
    const err = errorLine();
    const needsKey = !(await hasKeysLocally());
    const current = el('input', { type: 'password', class: 'mitch-e2ee-input', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Current recovery key', required: needsKey });
    const pass = el('input', { type: 'password', class: 'mitch-e2ee-input', autocomplete: 'new-password', 'aria-label': 'New passphrase', minlength: String(MIN_PASSPHRASE), required: true });
    const confirm = el('input', { type: 'password', class: 'mitch-e2ee-input', autocomplete: 'new-password', 'aria-label': 'Confirm passphrase', required: true });
    const submit = el('button', { type: 'submit', class: 'mitch-e2ee-btn primary', text: 'Add passphrase' });
    const reset = el('button', { type: 'button', class: 'mitch-e2ee-link', text: 'I don\'t have my recovery key', onclick: () => { m.close(); openSetup({ reset: true }); } });
    m.body.append(el('form', { class: 'mitch-e2ee-form', onsubmit: async e => {
      e.preventDefault();
      err.textContent = '';
      if (pass.value.length < MIN_PASSPHRASE) { err.textContent = `Use at least ${MIN_PASSPHRASE} characters.`; return; }
      if (pass.value !== confirm.value) { err.textContent = 'The passphrases don\'t match.'; return; }
      submit.disabled = true;
      submit.textContent = 'Working…';
      try {
        showRecoveryKey(m, await addPassphrase(pass.value, needsKey ? current.value : ''));
      } catch (ex) {
        console.error('[e2ee] add passphrase failed', ex);
        err.textContent = ex && ex.message ? ex.message : 'Couldn\'t add a passphrase.';
        submit.disabled = false;
        submit.textContent = 'Add passphrase';
      }
    } }, [
      el('p', { text: 'Your backup only has a recovery key. Add a passphrase so you can restore your messages without it. You\'ll get a new recovery key to save.' }),
      needsKey ? el('label', {}, ['Current recovery key', current]) : null,
      el('label', {}, ['New passphrase', pass]),
      el('label', {}, ['Confirm passphrase', confirm]),
      err,
      el('div', { class: 'mitch-e2ee-actions' }, [
        needsKey ? reset : null,
        button('Not now', () => { store.set(k('passphrase_snooze'), String(Date.now())); m.close(); }),
        submit,
      ]),
    ]));
    (needsKey ? current : pass).focus();
  }

  // ── Unlock with passphrase or recovery key ──────────────────────

  async function secretKeyFromInput(text) {
    const tuple = await client.secretStorage.getKey(null);
    if (!tuple) throw new Error('No backup found on your account.');
    const [keyId, info] = tuple;
    const candidates = [];
    const asRecovery = decodeRecoveryKey(text);
    if (asRecovery) candidates.push(asRecovery);
    if (info.passphrase && info.passphrase.salt && info.passphrase.iterations) {
      candidates.push(await derivePassphraseKey(text, info.passphrase.salt, info.passphrase.iterations, info.passphrase.bits));
    }
    for (const key of candidates) {
      if (await client.secretStorage.checkKey(key, info)) return { keyId, key };
    }
    throw new Error('That passphrase or recovery key is wrong.');
  }

  /** Verifies this device from secret storage, then restores the backed-up room keys. */
  async function restoreWithSecret(text, onProgress) {
    const api = cryptoApi();
    const { keyId, key } = await secretKeyFromInput(text.trim());
    // Held for this page load only so later key requests work; never stored.
    heldKeys.set(keyId, key);
    await api.bootstrapCrossSigning({});
    try { await api.crossSignDevice(client.getDeviceId()); } catch (_) { /* already signed */ }
    await api.loadSessionBackupPrivateKeyFromSecretStorage();
    await api.checkKeyBackupAndEnable();
    await api.restoreKeyBackup(onProgress ? { progressCallback: onProgress } : undefined);
  }

  function openUnlock(intro) {
    const m = modal('Restore your encrypted messages', true);
    const err = errorLine();
    const input = el('input', { type: 'password', class: 'mitch-e2ee-input', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Passphrase or recovery key', required: true });
    const submit = el('button', { type: 'submit', class: 'mitch-e2ee-btn primary', text: 'Restore' });
    m.body.append(el('form', { class: 'mitch-e2ee-form', onsubmit: async e => {
      e.preventDefault();
      err.textContent = '';
      submit.disabled = true;
      submit.textContent = 'Restoring…';
      try {
        await restoreWithSecret(input.value, p => { submit.textContent = `Restoring ${p.successes || 0} of ${p.total || '?'}…`; });
        m.close();
        banner.hide();
        flash('Messages restored.');
      } catch (ex) {
        err.textContent = ex && ex.message ? ex.message : 'Couldn\'t restore.';
        submit.disabled = false;
        submit.textContent = 'Restore';
      }
    } }, [
      el('p', { text: intro || 'Enter your backup passphrase or recovery key.' }),
      input,
      err,
      el('div', { class: 'mitch-e2ee-actions' }, [
        el('button', { type: 'button', class: 'mitch-e2ee-link', text: 'I don\'t have either', onclick: () => { m.close(); openSetup({ reset: true }); } }),
        button('Cancel', () => m.close()),
        submit,
      ]),
    ]));
    input.focus();
  }

  function flash(text) {
    const c = card('flash');
    c.set(el('p', { text }));
    setTimeout(() => c.close(), 6000);
  }

  // ── New device ──────────────────────────────────────────────────

  /** An unverified device restores history only with the passphrase or recovery key. */
  function runNewDevice() {
    banner.show('Enter your passphrase or recovery key to read your encrypted messages on this device.', [resetButton(), button('Enter it', () => openUnlock())], 'no-other');
    if (!store.get(k('unlock_prompted_' + ownIds().deviceId))) {
      store.set(k('unlock_prompted_' + ownIds().deviceId), '1');
      openUnlock('Enter your backup passphrase or recovery key to read your encrypted messages on this device.');
    }
  }

  // ── Startup ─────────────────────────────────────────────────────

  /** A backup made without a passphrase (e.g. by Cinny's own setup) gets a prompt to add one. */
  async function checkPassphrase() {
    const tuple = await client.secretStorage.getKey(null);
    if (!tuple || tuple[1].passphrase) return;
    banner.show('Your backup has no passphrase.', [button('Add one', () => openAddPassphrase())], 'no-passphrase', 'passphrase');
    const snoozed = Number(store.get(k('passphrase_snooze'))) || 0;
    if (Date.now() - snoozed > SETUP_SNOOZE_MS) openAddPassphrase();
  }

  async function run() {
    try {
      const state = await assess();
      if (!state) return;
      if (!state.hasSecretStorage) {
        const snoozed = Number(store.get(k('setup_snooze'))) || 0;
        banner.show('Encrypted message backup is off.', [button('Set up', () => openSetup())], 'setup');
        if (Date.now() - snoozed > SETUP_SNOOZE_MS) openSetup();
        return;
      }
      await checkPassphrase();
      if (!state.verified) { runNewDevice(); return; }
      if (!state.backupVersion) {
        try { await cryptoApi().checkKeyBackupAndEnable(); } catch (_) {}
        if (!(await cryptoApi().getActiveSessionBackupVersion())) {
          banner.show('Message backup is not running on this device.', [button('Turn on', () => openUnlock('Enter your passphrase or recovery key to turn message backup on.'))], 'backup-off');
        }
      }
    } catch (e) {
      console.error('[e2ee] startup check failed', e);
    }
  }

  function attach(c) {
    client = c;
    installKeyCallback();
    // Leftovers from the removed device-to-device transfer.
    for (const name of ['outreq', 'pending', 'handled', 'dismiss_waiting', 'dismiss_declined']) store.del(k(name));
    const start = () => run();
    const state = c.getSyncState && c.getSyncState();
    if (state === 'PREPARED' || state === 'SYNCING') start();
    else {
      const onSync = s => { if (s === 'PREPARED' || s === 'SYNCING') { c.removeListener('sync', onSync); start(); } };
      c.on('sync', onSync);
    }
  }

  // The bundle assigns the client right before it starts syncing; hook the
  // assignment so the script attaches as early as possible.
  let existing = root.__mxClient;
  Object.defineProperty(root, '__mxClient', {
    configurable: true,
    get() { return existing; },
    set(v) { existing = v; if (v && v !== client) { try { attach(v); } catch (e) { console.error('[e2ee] attach failed', e); } } },
  });
  if (existing) attach(existing);

  root.mitchE2ee = { openSetup, openUnlock, openAddPassphrase };
})(typeof window !== 'undefined' ? window : globalThis);
