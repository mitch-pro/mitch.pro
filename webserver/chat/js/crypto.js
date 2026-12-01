// End-to-end encryption for the chat client.
//
// All of the cryptography is matrix-sdk-crypto (Rust, compiled to WebAssembly,
// vendored under /chat/vendor/; see tools/vendor-matrix-crypto.sh). This
// module only moves data between it and the homeserver:
//
//   * every sync's to-device events, device-list changes and one-time-key
//     counts go into `receiveSyncChanges`;
//   * the machine's outgoing requests (key upload/query/claim, to-device
//     messages, signatures, backup uploads) are sent and acknowledged with
//     `markRequestAsSent`;
//   * room events are decrypted with `decryptRoomEvent`, and outgoing events
//     in encrypted rooms are encrypted after the room key has been shared with
//     every member's devices.
//
// The crypto store is IndexedDB, named per device (`mitch-chat-<device>`), so a
// new device id always starts with a fresh store instead of failing with an
// "account in the store doesn't match" error.

import * as sdk from '../vendor/matrix-sdk-crypto-wasm-19.0.1/index.js';
import { Emitter } from './util.js';

const enc = encodeURIComponent;
const WASM_URL = new URL('../vendor/matrix-sdk-crypto-wasm-19.0.1/pkg/matrix_sdk_crypto_wasm_bg.wasm', import.meta.url);

export { sdk };

// Settings objects may be consumed by the call they're passed to, so each
// call gets a new one.
const decryptSettings = () => new sdk.DecryptionSettings(sdk.TrustRequirement.Untrusted);

export function storePrefix(deviceId) { return `mitch-chat-${deviceId}`; }

/** Deletes the IndexedDB crypto store of a device this browser no longer uses. */
export function deleteStore(deviceId) {
  const prefix = storePrefix(deviceId);
  return Promise.all([`${prefix}::matrix-sdk-crypto`, `${prefix}::matrix-sdk-crypto-meta`].map(name => new Promise(resolve => {
    try {
      const r = indexedDB.deleteDatabase(name);
      r.onsuccess = r.onerror = r.onblocked = () => resolve();
    } catch (_) { resolve(); }
  })));
}

async function storeExists(deviceId) {
  if (!indexedDB.databases) return true; // can't tell; assume it's there
  try {
    const names = new Set((await indexedDB.databases()).map(d => d.name));
    return names.has(`${storePrefix(deviceId)}::matrix-sdk-crypto`);
  } catch (_) {
    return true;
  }
}

const VISIBILITY = {
  invited: sdk.HistoryVisibility.Invited,
  joined: sdk.HistoryVisibility.Joined,
  shared: sdk.HistoryVisibility.Shared,
  world_readable: sdk.HistoryVisibility.WorldReadable,
};

export class Crypto extends Emitter {
  /**
   * Throws an Error with code 'store-lost' when this browser lost the crypto
   * store of a device whose keys are already on the server (site data partly
   * cleared). A new store can't take over that device: the server keeps the
   * old identity keys. The caller signs in as a new device instead.
   */
  static async create(api, userId, deviceId) {
    if (!(await storeExists(deviceId))) {
      const q = await api.post('keys/query', { device_keys: { [userId]: [deviceId] } }).catch(() => null);
      if (q && q.device_keys && q.device_keys[userId] && q.device_keys[userId][deviceId]) {
        const err = new Error('The encryption store for this device is gone.');
        err.code = 'store-lost';
        throw err;
      }
    }
    await sdk.initAsync(WASM_URL);
    const machine = await sdk.OlmMachine.initialize(new sdk.UserId(userId), new sdk.DeviceId(deviceId), storePrefix(deviceId));
    return new Crypto(api, machine, userId, deviceId);
  }

  constructor(api, machine, userId, deviceId) {
    super();
    this.api = api;
    this.machine = machine;
    this.userId = userId;
    this.deviceId = deviceId;
    this.outgoingRunning = null;
    this.outgoingAgain = false;
    this.roomLocks = new Map();
    machine.registerRoomKeyUpdatedCallback(async infos => {
      this.emit('room-keys', infos.map(i => ({ roomId: i.roomId.toString(), sessionId: i.sessionId })));
    });
    machine.registerDevicesUpdatedCallback(async users => this.emit('devices', users));
    machine.registerUserIdentityUpdatedCallback(async id => this.emit('identity', id.toString()));
  }

  /** Startup: device keys may have changed while this tab was closed. */
  async start() {
    await this.machine.markAllTrackedUsersAsDirty();
    await this.processOutgoing();
  }

  // ── Requests ─────────────────────────────────────────────────

  /** Sends one machine request and acknowledges it. */
  async send(req) {
    const T = sdk.RequestType;
    let res;
    switch (req.type) {
      case T.KeysUpload: res = await this.api.post('keys/upload', req.body); break;
      case T.KeysQuery: res = await this.api.post('keys/query', req.body); break;
      case T.KeysClaim: res = await this.api.post('keys/claim', req.body); break;
      case T.SignatureUpload: res = await this.api.post('keys/signatures/upload', req.body); break;
      case T.ToDevice: res = await this.api.put(`sendToDevice/${enc(req.event_type)}/${enc(req.txn_id)}`, req.body); break;
      case T.RoomMessage: res = await this.api.put(`rooms/${enc(req.room_id)}/send/${enc(req.event_type)}/${enc(req.txn_id)}`, req.body); break;
      case T.KeysBackup: res = await this.api.put(`room_keys/keys?version=${enc(req.version)}`, req.body); break;
      default: throw new Error(`unknown request type ${req.type}`);
    }
    if (req.id) await this.machine.markRequestAsSent(req.id, req.type, JSON.stringify(res));
    return res;
  }

  /** Sends everything the machine has queued. Concurrent calls coalesce. */
  processOutgoing() {
    if (this.outgoingRunning) { this.outgoingAgain = true; return this.outgoingRunning; }
    this.outgoingRunning = (async () => {
      try {
        do {
          this.outgoingAgain = false;
          const reqs = await this.machine.outgoingRequests();
          for (const req of reqs) {
            try { await this.send(req); } catch (e) { console.warn('[chat crypto] request failed', req.type, e); }
          }
          await this.backupKeys();
        } while (this.outgoingAgain);
      } finally {
        this.outgoingRunning = null;
      }
    })();
    return this.outgoingRunning;
  }

  /** Uploads room keys to the server backup while backup is enabled. */
  async backupKeys() {
    for (let i = 0; i < 20; i++) {
      const req = await this.machine.backupRoomKeys();
      if (!req) return;
      try { await this.send(req); } catch (e) {
        console.warn('[chat crypto] backup upload failed', e);
        if (e.errcode === 'M_WRONG_ROOM_KEYS_VERSION' || e.status === 404) this.emit('backup-gone');
        return;
      }
    }
  }

  // ── Sync ─────────────────────────────────────────────────────

  /**
   * Feeds one sync response to the machine. Returns the to-device events
   * after decryption as { type, sender, content, encrypted }.
   */
  async receiveSync(sync) {
    const toDevice = (sync.to_device && sync.to_device.events) || [];
    const lists = sync.device_lists || {};
    const changed = new sdk.DeviceLists(
      (lists.changed || []).map(u => new sdk.UserId(u)),
      (lists.left || []).map(u => new sdk.UserId(u)),
    );
    const counts = new Map(Object.entries(sync.device_one_time_keys_count || {}));
    const fallback = sync['device_unused_fallback_key_types'] || sync['org.matrix.msc2732.device_unused_fallback_key_types'];
    const processed = await this.machine.receiveSyncChanges(
      JSON.stringify(toDevice), changed, counts, fallback ? new Set(fallback) : undefined, decryptSettings(),
    );
    const out = [];
    for (const p of processed) {
      let ev;
      try { ev = JSON.parse(p.rawEvent); } catch (_) { continue; }
      const T = sdk.ProcessedToDeviceEventType;
      if (p.type === T.Decrypted) {
        out.push({ type: ev.type, sender: p.encryptionInfo.sender.toString(), senderDevice: p.encryptionInfo.senderDevice && p.encryptionInfo.senderDevice.toString(), content: ev.content || {}, encrypted: true });
      } else if (p.type === T.PlainText) {
        out.push({ type: ev.type, sender: ev.sender, content: ev.content || {}, encrypted: false });
      }
    }
    this.processOutgoing();
    return out;
  }

  // ── Rooms ────────────────────────────────────────────────────

  /**
   * Decrypts an m.room.encrypted event. Returns { type, content, senderDevice,
   * shield } or throws an Error with `.code` (a sdk.DecryptionErrorCode).
   */
  async decrypt(roomId, event) {
    try {
      const res = await this.machine.decryptRoomEvent(JSON.stringify(event), new sdk.RoomId(roomId), decryptSettings());
      const clear = JSON.parse(res.event);
      let shield = null;
      try {
        const s = res.shieldState(false);
        if (s.color !== sdk.ShieldColor.None) shield = { red: s.color === sdk.ShieldColor.Red, message: s.message || '' };
      } catch (_) { /* shield is informational */ }
      return { type: clear.type, content: clear.content || {}, senderDevice: res.senderDevice && res.senderDevice.toString(), shield };
    } catch (e) {
      const err = new Error((e && e.description) || String(e && e.message || e));
      err.code = e && e.code;
      err.withheld = e && e.withheldCode;
      throw err;
    }
  }

  /** Serializes key sharing per room so concurrent sends don't race. */
  withRoomLock(roomId, fn) {
    const prev = this.roomLocks.get(roomId) || Promise.resolve();
    const next = prev.then(fn, fn);
    this.roomLocks.set(roomId, next.catch(() => {}));
    return next;
  }

  /**
   * Makes sure every current device of `members` has this device's room key,
   * then returns the encrypted content for (type, content).
   */
  encrypt(room, type, content) {
    return this.withRoomLock(room.id, async () => {
      await this.shareRoomKey(room);
      const out = await this.machine.encryptRoomEvent(new sdk.RoomId(room.id), type, JSON.stringify(content));
      return JSON.parse(out);
    });
  }

  async shareRoomKey(room) {
    // wasm-bindgen takes ownership of the UserId objects passed in an array,
    // so every call gets a fresh array.
    const targets = room.encryptionTargets();
    const members = () => targets.map(u => new sdk.UserId(u));
    await this.machine.updateTrackedUsers(members());
    // Device lists for newly tracked users must be known before sharing.
    await this.processOutgoing();
    const claim = await this.machine.getMissingSessions(members());
    if (claim) await this.send(claim);
    const settings = new sdk.EncryptionSettings();
    settings.historyVisibility = VISIBILITY[room.historyVisibility()] ?? sdk.HistoryVisibility.Shared;
    const enc = room.encryption() || {};
    if (enc.rotation_period_ms) settings.rotationPeriod = BigInt(enc.rotation_period_ms) * 1000n;
    if (enc.rotation_period_msgs) settings.rotationPeriodMessages = BigInt(enc.rotation_period_msgs);
    settings.sharingStrategy = sdk.CollectStrategy.allDevices();
    const reqs = await this.machine.shareRoomKey(new sdk.RoomId(room.id), members(), settings);
    for (const r of reqs) await this.send(r);
  }

  // ── Attachments ──────────────────────────────────────────────

  /** Encrypts file bytes. Returns { data: Uint8Array, info } for m.file-style `file` objects. */
  encryptAttachment(bytes) {
    const encd = sdk.Attachment.encrypt(bytes);
    const info = JSON.parse(encd.mediaEncryptionInfo);
    return { data: encd.encryptedData, info };
  }

  decryptAttachment(bytes, file) {
    const info = { v: file.v, key: file.key, iv: file.iv, hashes: file.hashes };
    return sdk.Attachment.decrypt(new sdk.EncryptedAttachment(bytes, JSON.stringify(info)));
  }

  // ── Devices and identity ─────────────────────────────────────

  async ownDevices() {
    const devs = await this.machine.getUserDevices(new sdk.UserId(this.userId), 5);
    return devs.devices();
  }

  async device(userId, deviceId) {
    return this.machine.getDevice(new sdk.UserId(userId), new sdk.DeviceId(deviceId), 5);
  }

  async thisDeviceVerified() {
    const d = await this.device(this.userId, this.deviceId);
    return !!(d && d.isCrossSignedByOwner());
  }

  async crossSigningStatus() {
    const s = await this.machine.crossSigningStatus();
    return { master: s.hasMaster, selfSigning: s.hasSelfSigning, userSigning: s.hasUserSigning };
  }

  /** Signs another of our devices with the self-signing key. */
  async crossSignDevice(deviceId) {
    const d = await this.device(this.userId, deviceId);
    if (!d) throw new Error('That device is no longer signed in.');
    const req = await d.verify();
    await this.send(req);
  }

  /** Sends an Olm-encrypted to-device message to one of our devices. */
  async sendEncryptedToDevice(userId, deviceId, type, content) {
    await this.machine.updateTrackedUsers([new sdk.UserId(userId)]);
    await this.processOutgoing();
    const claim = await this.machine.getMissingSessions([new sdk.UserId(userId)]);
    if (claim) await this.send(claim);
    const d = await this.device(userId, deviceId);
    if (!d) throw new Error('That device is no longer signed in.');
    const payload = await d.encryptToDeviceEvent(type, content);
    const body = { messages: { [userId]: { [deviceId]: JSON.parse(payload) } } };
    await this.api.put(`sendToDevice/m.room.encrypted/${enc(this.api.txn())}`, body);
  }
}
