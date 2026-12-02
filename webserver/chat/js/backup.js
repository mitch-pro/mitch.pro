// Encrypted-message backup, restore and device transfer for /chat/.
//
// This is the same scheme as the old client's e2ee-backup.js (documented in
// docs/matrix-e2ee.md) and is compatible with it in both directions:
//
//   * Backup: secret storage (ssss.js) holds the cross-signing private keys
//     and the key-backup key, encrypted with a key derived from the user's
//     passphrase (or the recovery key). Room keys are uploaded to the
//     homeserver's key backup, encrypted to the backup public key.
//   * Transfer: a new device sends `com.mitch.e2ee.transfer_request` to the
//     account's other devices. One that is already set up shows a card; on
//     approval it cross-signs the new device and sends its room keys plus the
//     backup key as Olm-encrypted `com.mitch.e2ee.transfer_keys` messages.
//   * Restore: passphrase or recovery key unlocks secret storage; the device
//     imports the cross-signing keys, signs itself and downloads the backup.
//
// Neither the passphrase nor any private key is sent to the server in the
// clear. Transfer requests are untrusted input (any device on the account can
// send one, including one created with a stolen token), so fields are
// validated and shown as text only, and keys are only accepted when they came
// Olm-encrypted from our own user and answer the request id we generated.

import { el, local, canonicalJson, describeBrowser, cleanText, timeAgo, localpart, unpadded } from './util.js';
import { SecretStorage, encodeRecoveryKey } from './ssss.js';
import { sdk } from './crypto.js';
import { modal, button, errorLine, toast } from './ui.js';

export const TYPE_REQUEST = 'com.mitch.e2ee.transfer_request';
export const TYPE_RESPONSE = 'com.mitch.e2ee.transfer_response';
export const TYPE_KEYS = 'com.mitch.e2ee.transfer_keys';
const BACKUP_ALGORITHM = 'm.megolm_backup.v1.curve25519-aes-sha2';
const REQUEST_TTL_MS = 14 * 24 * 60 * 60 * 1000;
const RESEND_AFTER_MS = 6 * 60 * 60 * 1000;
const SNOOZE_MS = 24 * 60 * 60 * 1000;
const DISMISS_MS = 7 * 24 * 60 * 60 * 1000;
const CHUNK_BYTES = 48 * 1024;
const MIN_PASSPHRASE = 8;
const DEVICE_ID_RE = /^[A-Za-z0-9_.~-]{1,64}$/;
const enc = encodeURIComponent;

/** Validates a transfer request's content. Returns a normalized request or null. */
export function validateRequest(content, ownDeviceId, now) {
  if (!content || typeof content !== 'object') return null;
  const id = cleanText(content.request_id, 64);
  const deviceId = typeof content.device_id === 'string' ? content.device_id : '';
  if (!id || !DEVICE_ID_RE.test(deviceId) || deviceId === ownDeviceId) return null;
  const ts = Number(content.client_ts);
  if (!Number.isFinite(ts) || ts > now + 5 * 60 * 1000 || now - ts > REQUEST_TTL_MS) return null;
  return { request_id: id, device_id: deviceId, summary: cleanText(content.summary, 80) || 'Unknown browser', client_ts: ts };
}

/** Splits exported sessions into batches whose JSON stays under maxBytes. */
export function chunkSessions(sessions, maxBytes) {
  const chunks = [];
  let current = [];
  let size = 0;
  for (const s of sessions) {
    const len = JSON.stringify(s).length + 1;
    if (current.length && size + len > maxBytes) { chunks.push(current); current = []; size = 0; }
    current.push(s);
    size += len;
  }
  if (current.length) chunks.push(current);
  return chunks;
}

export class Backup {
  constructor(client, notices) {
    this.client = client;
    this.crypto = client.crypto;
    this.api = client.api;
    this.machine = client.crypto.machine;
    this.notices = notices;
    this.ssss = new SecretStorage(client.api, client.userId);
    this.userId = client.userId;
    this.deviceId = client.deviceId;
    this.receiving = { done: 0, chunks: new Set(), count: 0 };
    this.backupFetches = new Set();
    client.on('to-device', ev => this.onToDevice(ev));
    client.on('utd', (room, ev) => this.fetchFromBackup(room, ev));
    this.crypto.on('backup-gone', () => this.run());
  }

  k(name) { return `mitch_chat_e2ee_${name}_${this.userId}`; }

  // ── State ────────────────────────────────────────────────────

  async serverBackup() {
    try { return await this.api.get('room_keys/version'); } catch (e) { if (e.status === 404) return null; throw e; }
  }

  async otherDevices() {
    const res = await this.api.get('devices');
    return (res.devices || []).filter(d => d.device_id !== this.deviceId);
  }

  /** Runs once after the first sync: shows whatever the account needs. */
  async run() {
    try {
      await this.crypto.processOutgoing();
      const [key, info, verified] = await Promise.all([this.ssss.defaultKey(), this.serverBackup(), this.crypto.thisDeviceVerified()]);
      this.state = { key, info, verified };
      for (const id of ['status', 'passphrase']) this.notices.hide(id);

      if (!key) {
        this.card('setup', 'Encrypted message backup is off.', [button('Set up', () => this.openSetup(), 'primary')]);
        if (Date.now() - (Number(local.get(this.k('setup_snooze'))) || 0) > SNOOZE_MS) this.openSetup();
        return;
      }
      if (!verified && local.get(this.k(`transferred_${this.deviceId}`))) {
        // Keys arrived from another device, but that device couldn't verify
        // this one (it had no self-signing key). Don't ask again.
        this.card('unverified', 'This device has your messages but isn\'t verified. Enter your passphrase or recovery key to verify it.',
          [button('Enter it', () => this.openUnlock(), 'primary')]);
      } else if (!verified) {
        const others = await this.otherDevices();
        if (!others.length) {
          this.card('no-other', 'Enter your passphrase or recovery key to read your encrypted messages on this device.',
            [this.resetButton(), button('Enter it', () => this.openUnlock(), 'primary')], false);
          if (!local.get(this.k(`unlock_prompted_${this.deviceId}`))) {
            local.set(this.k(`unlock_prompted_${this.deviceId}`), '1');
            this.openUnlock();
          }
          return;
        }
        await this.requestTransfer();
        this.card('waiting', 'Approve this device on one of your other devices to read your encrypted messages here.',
          [this.resetButton(), button('Use passphrase or recovery key', () => this.openUnlock())], false);
        return;
      }
      // Verified. Make sure backup runs with the key this device holds.
      if (info) {
        const ok = await this.resumeBackup(info);
        if (!ok) {
          this.card('backup-off', 'Message backup isn\'t running on this device.',
            [button('Turn on', () => this.openUnlock('Enter your passphrase or recovery key to turn on message backup.'), 'primary')]);
        }
      }
      if (!key.desc.passphrase) {
        this.card('no-passphrase', 'Your backup has no passphrase.', [button('Add one', () => this.openAddPassphrase(), 'primary')], true, 'passphrase');
      }
      this.showPendingRequests();
    } catch (e) {
      console.warn('[chat backup] status check failed', e);
    }
  }

  /** A status card. Dismissible cards stay hidden on this device for a week. */
  card(state, text, actions, dismissible = true, slot = 'status') {
    const dk = this.k(`dismiss_${state}`);
    if (dismissible && Date.now() - (Number(local.get(dk)) || 0) < DISMISS_MS) return;
    this.notices.show(slot, [el('p', { text }), actions && actions.length ? el('div', { class: 'notice-actions' }, actions) : null],
      dismissible ? { dismiss: () => local.set(dk, String(Date.now())) } : {});
  }

  resetButton() { return button('Reset backup', () => this.openSetup({ reset: true })); }

  // ── Backup on/off ────────────────────────────────────────────

  /** Starts uploading room keys with the stored backup key, if it matches the server's backup. */
  async resumeBackup(info) {
    const keys = await this.machine.getBackupKeys();
    const key = keys && keys.decryptionKey;
    if (!key || !info || info.algorithm !== BACKUP_ALGORITHM) return false;
    if (key.megolmV1PublicKey.publicKeyBase64 !== (info.auth_data || {}).public_key) return false;
    if (keys.backupVersion !== info.version) await this.machine.saveBackupDecryptionKey(key, info.version);
    await this.machine.enableBackupV1(key.megolmV1PublicKey.publicKeyBase64, info.version);
    this.backupKey = key;
    this.backupVersion = info.version;
    this.crypto.processOutgoing();
    return true;
  }

  async enableBackup(key, info) {
    if (key.megolmV1PublicKey.publicKeyBase64 !== (info.auth_data || {}).public_key) throw new Error('The backup key doesn\'t match the backup on the server.');
    await this.machine.saveBackupDecryptionKey(key, info.version);
    await this.machine.enableBackupV1(key.megolmV1PublicKey.publicKeyBase64, info.version);
    this.backupKey = key;
    this.backupVersion = info.version;
    this.crypto.processOutgoing();
  }

  /** Downloads every session in the server backup and imports it. */
  async restoreAll(onProgress) {
    if (!this.backupKey) return 0;
    const res = await this.api.get(`room_keys/keys?version=${enc(this.backupVersion)}`);
    const total = Object.values(res.rooms || {}).reduce((n, r) => n + Object.keys(r.sessions || {}).length, 0);
    let imported = 0;
    let batch = new Map(); // room id -> Map(session id -> session)
    let inBatch = 0;
    const flush = async () => {
      if (!inBatch) return;
      const keys = new Map([...batch].map(([rid, sessions]) => [new sdk.RoomId(rid), sessions]));
      const r = await this.machine.importBackedUpRoomKeys(keys, () => {}, this.backupVersion);
      imported += r.importedCount;
      batch = new Map();
      inBatch = 0;
      if (onProgress) onProgress(imported, total);
    };
    for (const [roomId, room] of Object.entries(res.rooms || {})) {
      for (const [sid, data] of Object.entries(room.sessions || {})) {
        const s = data.session_data || {};
        try {
          const clear = JSON.parse(this.backupKey.decryptV1(s.ephemeral, s.mac, s.ciphertext));
          if (!batch.has(roomId)) batch.set(roomId, new Map());
          batch.get(roomId).set(sid, clear);
          inBatch++;
        } catch (_) { /* a session we can't decrypt is skipped */ }
        if (inBatch >= 500) await flush();
      }
    }
    await flush();
    this.client.retryAllDecryption();
    return imported;
  }

  /** On an undecryptable event, fetch just that session from the backup. */
  async fetchFromBackup(room, ev) {
    const sid = ev.raw.content && ev.raw.content.session_id;
    if (!this.backupKey || !sid || this.backupFetches.has(sid)) return;
    this.backupFetches.add(sid);
    try {
      const data = await this.api.get(`room_keys/keys/${enc(room.id)}/${enc(sid)}?version=${enc(this.backupVersion)}`);
      const s = data.session_data || {};
      const clear = JSON.parse(this.backupKey.decryptV1(s.ephemeral, s.mac, s.ciphertext));
      await this.machine.importBackedUpRoomKeys(new Map([[new sdk.RoomId(room.id), new Map([[sid, clear]])]]), () => {}, this.backupVersion);
    } catch (_) { /* not in the backup */ }
  }

  // ── Setup ────────────────────────────────────────────────────

  openSetup({ reset = false } = {}) {
    const m = modal(reset ? 'Start a new backup' : 'Back up your encrypted messages');
    m.onClose(() => { if (!reset) local.set(this.k('setup_snooze'), String(Date.now())); });
    const pass = el('input', { type: 'password', autocomplete: 'new-password', minlength: MIN_PASSPHRASE, required: true });
    const pass2 = el('input', { type: 'password', autocomplete: 'new-password', required: true });
    const err = errorLine();
    const submit = el('button', { type: 'submit', class: 'btn primary', text: 'Create backup' });
    const form = el('form', {
      onsubmit: async e => {
        e.preventDefault();
        err.set('');
        if (pass.value.length < MIN_PASSPHRASE) return err.set(`Use at least ${MIN_PASSPHRASE} characters.`);
        if (pass.value !== pass2.value) return err.set('The passphrases don\'t match.');
        submit.disabled = true;
        submit.textContent = 'Creating…';
        try {
          const recovery = await this.createBackup(pass.value, reset);
          this.showRecoveryKey(m, recovery);
        } catch (ex) {
          if (ex.message !== 'Cancelled') err.set(`Couldn't create the backup. ${ex.message || ''}`);
          submit.disabled = false;
          submit.textContent = 'Create backup';
        }
      },
    }, [
      el('p', {
        text: reset
          ? 'This replaces your current backup. Messages that are only in the old backup can\'t be restored, and your other devices will need to be set up again.'
          : 'Choose a passphrase. You\'ll need it (or the recovery key you get next) to read your encrypted messages on a new device. It isn\'t sent to the server and can\'t be reset.',
      }),
      el('label', { class: 'field' }, [el('span', { text: 'Passphrase' }), pass]),
      el('label', { class: 'field' }, [el('span', { text: 'Confirm passphrase' }), pass2]),
      err.node,
      el('div', { class: 'dialog-actions' }, [button(reset ? 'Cancel' : 'Not now', () => m.close()), submit]),
    ]);
    m.body.append(form);
    pass.focus();
  }

  showRecoveryKey(m, recovery) {
    const saved = el('input', { type: 'checkbox' });
    const done = el('button', { type: 'button', class: 'btn primary', text: 'Done', disabled: true, onclick: () => { m.close(); this.run(); } });
    saved.addEventListener('change', () => { done.disabled = !saved.checked; });
    m.body.replaceChildren(
      el('p', { text: 'This is your recovery key. It works like the passphrase. Keep it somewhere safe, outside this browser.' }),
      el('code', { class: 'recovery-key', text: recovery }),
      el('div', { class: 'dialog-actions start' }, [
        button('Copy', () => navigator.clipboard.writeText(recovery).then(() => toast('Copied'))),
        button('Download', () => {
          const a = el('a', { href: URL.createObjectURL(new Blob([`${recovery}\n`], { type: 'text/plain' })), download: 'chat-recovery-key.txt' });
          a.click();
          setTimeout(() => URL.revokeObjectURL(a.href), 1000);
        }),
      ]),
      el('label', { class: 'check' }, [saved, el('span', { text: 'I saved my recovery key' })]),
      el('div', { class: 'dialog-actions' }, [done]),
    );
  }

  /** Creates cross-signing keys, secret storage and a server backup. Returns the recovery key text. */
  async createBackup(passphrase, reset) {
    await this.crypto.processOutgoing();
    const ss = await this.ssss.createKey(passphrase);

    // Cross-signing: new keys, uploaded with the server's help on first setup
    // (routes/matrix.rs auto_auth_first_cross_signing_upload), or with the
    // site password when replacing existing ones.
    const status = await this.crypto.crossSigningStatus();
    if (reset || !status.master) {
      const reqs = await this.machine.bootstrapCrossSigning(true);
      if (reqs.uploadKeysRequest) await this.crypto.send(reqs.uploadKeysRequest);
      await this.uploadSigningKeys(JSON.parse(reqs.uploadSigningKeysRequest.body));
      await this.crypto.send(reqs.uploadSignaturesRequest);
    }
    const exp = await this.machine.exportCrossSigningKeys();
    if (!exp || !exp.masterKey) throw new Error('This device doesn\'t have the cross-signing keys.');
    await this.ssss.store('m.cross_signing.master', ss.id, ss.key, exp.masterKey);
    await this.ssss.store('m.cross_signing.self_signing', ss.id, ss.key, exp.self_signing_key);
    await this.ssss.store('m.cross_signing.user_signing', ss.id, ss.key, exp.userSigningKey);

    const bk = sdk.BackupDecryptionKey.createRandomKey();
    const authData = { public_key: bk.megolmV1PublicKey.publicKeyBase64 };
    const sigs = await this.machine.sign(canonicalJson(authData));
    authData.signatures = JSON.parse(sigs.asJSON());
    const created = await this.api.post('room_keys/version', { algorithm: BACKUP_ALGORITHM, auth_data: authData });
    await this.ssss.store('m.megolm_backup.v1', ss.id, ss.key, bk.toBase64());
    await this.ssss.setDefault(ss.id);
    await this.enableBackup(bk, { version: created.version, auth_data: authData });
    this.notices.hide('status');
    return encodeRecoveryKey(ss.key);
  }

  /**
   * POST keys/device_signing/upload. A 401 with a UIA session means the
   * account already had cross-signing keys: ask for the site password, which
   * the server translates to the Matrix one.
   */
  async uploadSigningKeys(body) {
    try {
      await this.api.post('keys/device_signing/upload', body);
    } catch (e) {
      if (!(e.status === 401 && e.body && e.body.session)) throw e;
      const password = await askSitePassword();
      await this.api.post('keys/device_signing/upload', {
        ...body,
        auth: { type: 'm.login.password', identifier: { type: 'm.id.user', user: localpart(this.userId) }, password, session: e.body.session },
      });
    }
  }

  // ── Restore ──────────────────────────────────────────────────

  openUnlock(intro) {
    const m = modal('Unlock encrypted messages');
    const input = el('input', { type: 'password', autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Passphrase or recovery key' });
    const err = errorLine();
    const status = el('p', { class: 'field-hint', role: 'status' });
    const submit = el('button', { type: 'submit', class: 'btn primary', text: 'Unlock' });
    const form = el('form', {
      onsubmit: async e => {
        e.preventDefault();
        err.set('');
        submit.disabled = true;
        status.textContent = 'Checking…';
        try {
          const n = await this.restoreWithSecret(input.value, (done, total) => { status.textContent = `Restoring messages… ${done} of ${total}`; });
          m.close();
          toast(n ? `Restored ${n} message keys.` : 'This device is now verified.');
          this.run();
        } catch (ex) {
          err.set(ex.message || 'Couldn\'t unlock.');
          status.textContent = '';
          submit.disabled = false;
        }
      },
    }, [
      el('p', { text: intro || 'Enter your backup passphrase or recovery key.' }),
      el('label', { class: 'field' }, [el('span', { text: 'Passphrase or recovery key' }), input]),
      status,
      err.node,
      el('div', { class: 'dialog-actions' }, [button('Cancel', () => m.close()), submit]),
    ]);
    m.body.append(form);
    input.focus();
  }

  async restoreWithSecret(text, onProgress) {
    const { id, key } = await this.ssss.keyFromInput(text);
    // Our own identity must be known before its private keys can be imported.
    await this.machine.updateTrackedUsers([new sdk.UserId(this.userId)]);
    await this.crypto.processOutgoing();
    const [master, selfSigning, userSigning] = await Promise.all(
      ['m.cross_signing.master', 'm.cross_signing.self_signing', 'm.cross_signing.user_signing'].map(n => this.ssss.get(n, id, key)),
    );
    if (master || selfSigning) {
      await this.machine.importCrossSigningKeys(master && unpadded(master), selfSigning && unpadded(selfSigning), userSigning && unpadded(userSigning));
      try { await this.crypto.crossSignDevice(this.deviceId); } catch (e) { console.warn('[chat backup] self-sign failed', e); }
    }
    const backupB64 = await this.ssss.get('m.megolm_backup.v1', id, key);
    const info = await this.serverBackup();
    if (!backupB64 || !info) return 0;
    await this.enableBackup(sdk.BackupDecryptionKey.fromBase64(backupB64), info);
    return this.restoreAll(onProgress);
  }

  // ── Add a passphrase ─────────────────────────────────────────

  openAddPassphrase() {
    const m = modal('Add a passphrase to your backup');
    const pass = el('input', { type: 'password', autocomplete: 'new-password' });
    const pass2 = el('input', { type: 'password', autocomplete: 'new-password' });
    const err = errorLine();
    const submit = el('button', { type: 'submit', class: 'btn primary', text: 'Add passphrase' });
    m.body.append(el('form', {
      onsubmit: async e => {
        e.preventDefault();
        err.set('');
        if (pass.value.length < MIN_PASSPHRASE) return err.set(`Use at least ${MIN_PASSPHRASE} characters.`);
        if (pass.value !== pass2.value) return err.set('The passphrases don\'t match.');
        submit.disabled = true;
        try {
          const recovery = await this.addPassphrase(pass.value);
          this.notices.hide('passphrase');
          this.showRecoveryKey(m, recovery);
        } catch (ex) {
          err.set(ex.message || 'Couldn\'t add the passphrase.');
          submit.disabled = false;
        }
      },
    }, [
      el('p', { text: 'Your backup only has a recovery key. Add a passphrase so you can restore your messages without it. You\'ll get a new recovery key to save.' }),
      el('label', { class: 'field' }, [el('span', { text: 'Passphrase' }), pass]),
      el('label', { class: 'field' }, [el('span', { text: 'Confirm passphrase' }), pass2]),
      err.node,
      el('div', { class: 'dialog-actions' }, [button('Cancel', () => m.close()), submit]),
    ]));
  }

  /** Re-encrypts the secrets this device holds under a key derived from a new passphrase. */
  async addPassphrase(passphrase) {
    const exp = await this.machine.exportCrossSigningKeys();
    const keys = await this.machine.getBackupKeys();
    if (!exp || !exp.masterKey || !keys || !keys.decryptionKey) {
      throw new Error('Unlock your backup on this device first (use your recovery key), then add a passphrase.');
    }
    const ss = await this.ssss.createKey(passphrase);
    await this.ssss.store('m.cross_signing.master', ss.id, ss.key, exp.masterKey);
    await this.ssss.store('m.cross_signing.self_signing', ss.id, ss.key, exp.self_signing_key);
    await this.ssss.store('m.cross_signing.user_signing', ss.id, ss.key, exp.userSigningKey);
    await this.ssss.store('m.megolm_backup.v1', ss.id, ss.key, keys.decryptionKey.toBase64());
    await this.ssss.setDefault(ss.id);
    return encodeRecoveryKey(ss.key);
  }

  // ── Transfer: new device side ────────────────────────────────

  async requestTransfer() {
    const last = local.json(this.k('outreq'), null);
    const now = Date.now();
    if (last && last.device_id === this.deviceId && now - last.sent < RESEND_AFTER_MS) return last.request_id;
    const requestId = Array.from(crypto.getRandomValues(new Uint8Array(12)), b => b.toString(16).padStart(2, '0')).join('');
    local.setJson(this.k('outreq'), { request_id: requestId, device_id: this.deviceId, sent: now });
    const content = { request_id: requestId, device_id: this.deviceId, client_ts: now, summary: describeBrowser(navigator.userAgent) };
    await this.api.put(`sendToDevice/${enc(TYPE_REQUEST)}/${enc(this.api.txn())}`, { messages: { [this.userId]: { '*': content } } });
    return requestId;
  }

  async onToDevice(ev) {
    if (ev.sender !== this.userId) return;
    try {
      if (ev.type === TYPE_REQUEST && !ev.encrypted) this.onRequest(ev.content);
      else if (ev.type === TYPE_RESPONSE) this.onResponse(ev.content);
      else if (ev.type === TYPE_KEYS && ev.encrypted) await this.onKeys(ev.content);
    } catch (e) {
      console.warn('[chat backup] to-device handling failed', e);
    }
  }

  onResponse(content) {
    const out = local.json(this.k('outreq'), null);
    if (!out || !content || content.request_id !== out.request_id) return;
    if (content.status === 'declined') {
      local.del(this.k('outreq'));
      this.card('declined', 'Your other device declined the transfer.', [this.resetButton(), button('Use passphrase or recovery key', () => this.openUnlock())], false);
    }
  }

  async onKeys(content) {
    const out = local.json(this.k('outreq'), null);
    if (!out || !content || content.request_id !== out.request_id) return;
    const index = Number(content.chunk_index);
    const count = Number(content.chunk_count);
    const r = this.receiving;
    if (!Number.isInteger(index) || !Number.isInteger(count) || count < 1 || index < 0 || index >= count || r.chunks.has(index)) return;
    r.chunks.add(index);
    r.count = count;
    try {
      const xs = content.cross_signing;
      if (xs && typeof xs.self_signing === 'string') {
        // Only accepted if they match the account's published public keys
        // (importCrossSigningKeys checks that).
        try {
          await this.machine.updateTrackedUsers([new sdk.UserId(this.userId)]);
          await this.crypto.processOutgoing();
          await this.machine.importCrossSigningKeys(null, unpadded(xs.self_signing), typeof xs.user_signing === 'string' ? unpadded(xs.user_signing) : null);
        } catch (e) { console.warn('[chat backup] cross-signing keys not imported', e); }
      }
      if (content.backup && content.backup.key && content.backup.version) {
        const info = await this.serverBackup();
        if (info && String(info.version) === String(content.backup.version)) {
          await this.enableBackup(sdk.BackupDecryptionKey.fromBase64(content.backup.key), info);
        }
      }
      const sessions = Array.isArray(content.sessions) ? content.sessions : [];
      if (sessions.length) {
        const res = await this.machine.importExportedRoomKeys(JSON.stringify(sessions), () => {});
        r.done += res.importedCount;
      }
    } catch (e) {
      console.warn('[chat backup] import failed', e);
      r.chunks.delete(index);
      this.card('import-failed', 'Couldn\'t import some messages from your other device.', [], false);
      return;
    }
    if (r.chunks.size < r.count) {
      this.notices.show('status', el('p', { text: `Restoring messages from your other device… ${r.chunks.size} of ${r.count}` }));
      return;
    }
    local.del(this.k('outreq'));
    local.set(this.k(`transferred_${this.deviceId}`), String(Date.now()));
    this.notices.hide('status');
    toast(r.done ? `Restored ${r.done} message keys from your other device.` : 'This device is now set up.');
    this.client.retryAllDecryption();
    if (this.backupKey) this.restoreAll().catch(() => {});
    // The other device cross-signs us; re-check once that has synced.
    setTimeout(() => this.run(), 3000);
  }

  // ── Transfer: existing device side ───────────────────────────

  pending() { return local.json(this.k('pending'), []); }
  savePending(list) { local.setJson(this.k('pending'), list.slice(-20)); }
  handled() { return local.json(this.k('handled'), []); }
  markHandled(id) { local.setJson(this.k('handled'), this.handled().concat(id).slice(-60)); }

  onRequest(content) {
    const req = validateRequest(content, this.deviceId, Date.now());
    if (!req || this.handled().includes(req.request_id)) return;
    this.savePending(this.pending().filter(p => p.device_id !== req.device_id && p.request_id !== req.request_id).concat(req));
    this.showRequestCard(req);
  }

  showPendingRequests() {
    const now = Date.now();
    const live = this.pending().filter(p => now - p.client_ts < REQUEST_TTL_MS);
    this.savePending(live);
    for (const req of live) this.showRequestCard(req);
  }

  async showRequestCard(req) {
    const id = `req-${req.request_id}`;
    const lines = [
      el('p', { class: 'notice-title', text: 'Transfer messages to a new device?' }),
      el('p', { text: `${req.summary}, requested ${timeAgo(req.client_ts)}.` }),
    ];
    try {
      const info = await this.api.get(`devices/${enc(req.device_id)}`);
      const details = [];
      if (info.display_name) details.push(`Name: ${cleanText(info.display_name, 80)}`);
      if (info.last_seen_ip) details.push(`IP: ${cleanText(info.last_seen_ip, 64)}`);
      if (details.length) lines.push(el('p', { class: 'notice-detail', text: details.join(' · ') }));
    } catch (_) {
      // The device is gone: the request is stale.
      this.finish(req);
      return;
    }
    lines.push(el('p', { class: 'notice-detail', text: 'The browser name comes from the new device. If this wasn\'t you, decline and sign that device out from your account\'s device list.' }));
    lines.push(el('div', { class: 'notice-actions' }, [
      button('Decline', () => this.decline(req, id)),
      button('Transfer messages', () => this.approve(req, id), 'primary'),
    ]));
    this.notices.show(id, lines);
  }

  finish(req) {
    this.markHandled(req.request_id);
    this.savePending(this.pending().filter(p => p.request_id !== req.request_id));
  }

  async decline(req, id) {
    this.finish(req);
    this.notices.hide(id);
    try {
      await this.api.put(`sendToDevice/${enc(TYPE_RESPONSE)}/${enc(this.api.txn())}`,
        { messages: { [this.userId]: { [req.device_id]: { request_id: req.request_id, status: 'declined' } } } });
    } catch (_) { /* best effort */ }
  }

  async approve(req, id) {
    const say = t => this.notices.show(id, el('p', { text: t }));
    say('Preparing transfer…');
    try {
      await this.machine.updateTrackedUsers([new sdk.UserId(this.userId)]);
      await this.crypto.processOutgoing();
      let verified = false;
      try { await this.crypto.crossSignDevice(req.device_id); verified = true; } catch (e) { console.warn('[chat backup] could not cross-sign the new device', e); }

      const exported = JSON.parse(await this.machine.exportRoomKeys(() => true));
      const chunks = chunkSessions(exported, CHUNK_BYTES);
      let backup;
      const keys = await this.machine.getBackupKeys();
      if (keys && keys.decryptionKey && keys.backupVersion) backup = { version: keys.backupVersion, key: keys.decryptionKey.toBase64() };
      // The self-signing and user-signing keys let the new device verify the
      // account's later devices itself (what Element's secret sharing gives a
      // verified device). The master key stays in secret storage.
      let crossSigning;
      const xs = await this.machine.exportCrossSigningKeys();
      if (xs && xs.self_signing_key) crossSigning = { self_signing: xs.self_signing_key, user_signing: xs.userSigningKey || undefined };
      const total = chunks.length || 1;
      for (let i = 0; i < total; i++) {
        say(`Sending messages… ${i + 1} of ${total}`);
        await this.crypto.sendEncryptedToDevice(this.userId, req.device_id, TYPE_KEYS, {
          request_id: req.request_id, chunk_index: i, chunk_count: total, total_sessions: exported.length,
          sessions: chunks[i] || [], ...(i === 0 && backup ? { backup } : {}), ...(i === 0 && crossSigning ? { cross_signing: crossSigning } : {}),
        });
      }
      this.finish(req);
      say(verified ? 'Transferred. The new device is verified.' : 'Transferred. The new device is not verified yet.');
      setTimeout(() => this.notices.hide(id), 6000);
    } catch (e) {
      console.error('[chat backup] transfer failed', e);
      this.notices.show(id, [el('p', { text: `Couldn't transfer messages. ${e.message || ''}` }),
        el('div', { class: 'notice-actions' }, [button('Close', () => this.notices.hide(id))])]);
    }
  }
}

function askSitePassword() {
  return new Promise((resolve, reject) => {
    const m = modal('Confirm your password');
    let settled = false;
    m.onClose(() => { if (!settled) reject(new Error('Cancelled')); });
    const input = el('input', { type: 'password', autocomplete: 'current-password', 'aria-label': 'Site password' });
    m.body.append(el('form', { onsubmit: e => { e.preventDefault(); settled = true; m.close(); resolve(input.value); } }, [
      el('p', { text: 'Enter your mitch.pro password to replace your existing encryption keys.' }),
      input,
      el('p', {}, [el('a', { href: '/enroll/?mode=reset', target: '_blank', rel: 'noopener', text: 'Forgot your password?' })]),
      el('div', { class: 'dialog-actions' }, [button('Cancel', () => m.close()), el('button', { type: 'submit', class: 'btn primary', text: 'Continue' })]),
    ]));
    input.focus();
  });
}

